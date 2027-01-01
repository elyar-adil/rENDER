//! GPU presentation through a wgpu/D3D12 swapchain.
//!
//! The compositor worker composes a page surface on the CPU and hands it to
//! [`GpuPresenter`] through the [`PlatformPresenter`] contract. The presenter
//! uploads the frame into a texture, draws one fullscreen triangle through a
//! wgpu render pipeline, and presents the window swapchain. That keeps the
//! presentation on the shell's event thread after the worker result passes
//! current-page acceptance, while the GPU queue executes the final blit.
//!
//! The softbuffer presenter remains the fallback when no adapter/surface is
//! available, so a machine without a usable D3D12 device still runs the shell.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use render_core::paint::Surface;
use winit::window::Window;

use crate::compositor::{PackedPageOverlay, PlatformPresenter};

const SHADER: &str = r"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(0) @binding(0) var frame_texture: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0),
    );
    var output: VertexOutput;
    output.position = vec4<f32>(positions[index], 0.0, 1.0);
    output.uv = uvs[index];
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(frame_texture, frame_sampler, input.uv);
}
";

/// wgpu requires buffer-copy rows to start on a 256-byte boundary.
const COPY_BYTES_PER_ROW_ALIGNMENT: usize = 256;

/// Bound outstanding submissions rather than waiting for every frame on
/// the app event thread. A rejected third submission is retried with the
/// latest accepted CPU frame; no stale pending frame is queued here.
const MAX_GPU_IN_FLIGHT: u64 = 2;

#[derive(Default)]
struct GpuSubmissions {
    submitted: u64,
    completed: Arc<AtomicU64>,
}

impl GpuSubmissions {
    fn in_flight(&self) -> u64 {
        self.submitted
            .saturating_sub(self.completed.load(Ordering::Acquire))
    }

    fn can_submit(&self) -> bool {
        self.in_flight() < MAX_GPU_IN_FLIGHT
    }

    fn next_serial(&self) -> Result<u64, String> {
        self.submitted
            .checked_add(1)
            .ok_or_else(|| "GPU submission serial overflow".to_owned())
    }

    fn record(&mut self, queue: &wgpu::Queue, serial: u64) {
        self.submitted = serial;
        let completed = Arc::clone(&self.completed);
        queue.on_submitted_work_done(move || {
            // Queue completion is ordered. Even if callbacks are delivered
            // in an unexpected order, a late old callback cannot release a
            // newer submission's slot.
            completed.fetch_max(serial, Ordering::Release);
        });
    }
}

#[derive(Default)]
struct GpuHealth {
    failure: Mutex<Option<String>>,
}

impl GpuHealth {
    fn fail(&self, message: String) {
        let mut failure = self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if failure.is_none() {
            *failure = Some(message);
        }
    }

    fn error(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Mutually exclusive state of the most recent native presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentationState {
    Ready,
    DrawablePending,
    Backpressure,
}

/// A wgpu swapchain presenter for the browser window.
pub struct GpuPresenter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    frame_format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    base: Vec<u32>,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    adapter_name: String,
    backend: String,
    presented_frames: u64,
    skipped_frames: u64,
    backpressured_frames: u64,
    presentation_state: PresentationState,
    submissions: GpuSubmissions,
    health: Arc<GpuHealth>,
    synchronous_benchmark: bool,
    trace_presentations: bool,
}

impl GpuPresenter {
    /// Creates the GPU surface on the current thread.
    ///
    /// The shell's event thread retains the presenter and only submits
    /// current-identity accepted pixels. On a machine with no usable GPU
    /// adapter this returns an error and the shell uses softbuffer.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error when the window surface, adapter, device
    /// or pipeline cannot be created.
    pub fn new(window: Arc<Window>) -> Result<Self, String> {
        Self::new_with_mode(window, false)
    }

    /// Preserve the existing synchronous GPU benchmark's measured contract:
    /// it still waits for each submitted frame's GPU work, rather than
    /// accidentally measuring only the new asynchronous submission cost.
    /// Production shell windows do not use this constructor.
    /// # Errors
    /// Returns the same initialization errors as the ordinary presenter.
    pub fn new_synchronous_for_benchmark(window: Arc<Window>) -> Result<Self, String> {
        Self::new_with_mode(window, true)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "device, swapchain, health and pipeline are initialized together"
    )]
    fn new_with_mode(window: Arc<Window>, synchronous_benchmark: bool) -> Result<Self, String> {
        let size = window.inner_size();
        let backends = if cfg!(target_os = "windows") {
            wgpu::Backends::DX12
        } else {
            wgpu::Backends::PRIMARY
        };
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(window)
            .map_err(|error| format!("create wgpu surface: {error}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|error| format!("request GPU adapter: {error}"))?;
        let adapter_info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("rENDER GPU presenter"),
            ..Default::default()
        }))
        .map_err(|error| format!("request GPU device: {error}"))?;
        let health = Arc::new(GpuHealth::default());
        let lost_health = Arc::clone(&health);
        device.set_device_lost_callback(move |reason, message| {
            lost_health.fail(format!("GPU device lost ({reason:?}): {message}"));
        });
        let error_health = Arc::clone(&health);
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            error_health.fail(format!("GPU device error: {error}"));
        }));
        let capabilities = surface.get_capabilities(&adapter);
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .or_else(|| capabilities.formats.first().copied())
            .ok_or_else(|| "the GPU surface exposes no texture format".to_owned())?;
        if size.width == 0 || size.height == 0 {
            return Err(format!(
                "the window has no GPU-presentable size ({}x{})",
                size.width, size.height
            ));
        }
        let mut config = surface
            .get_default_config(&adapter, size.width, size.height)
            .ok_or_else(|| "the GPU surface has no default configuration".to_owned())?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::AutoVsync;
        surface.configure(&device, &config);

        // Match the sampling format to the swapchain. When the surface is
        // sRGB, sampling an sRGB texture and writing to the sRGB target keeps
        // the compositor's byte values unchanged after the round trip.
        let frame_format = if config.format.is_srgb() {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };
        let resources = create_render_resources(
            &device,
            config.format,
            frame_format,
            config.width,
            config.height,
        );
        Ok(Self {
            device,
            queue,
            surface,
            config,
            frame_format,
            pipeline: resources.pipeline,
            bind_group_layout: resources.bind_group_layout,
            sampler: resources.sampler,
            texture: resources.texture,
            bind_group: resources.bind_group,
            base: Vec::new(),
            rgba: Vec::new(),
            width: 0,
            height: 0,
            adapter_name: adapter_info.name.clone(),
            backend: format!("{:?}", adapter_info.backend),
            presented_frames: 0,
            skipped_frames: 0,
            backpressured_frames: 0,
            presentation_state: PresentationState::Ready,
            submissions: GpuSubmissions::default(),
            health,
            synchronous_benchmark,
            trace_presentations: std::env::var_os("RENDER_DEBUG_PRESENT").is_some(),
        })
    }

    /// The adapter name and backend, as one line for the shell log.
    #[must_use]
    pub fn adapter_info(&self) -> String {
        format!("{} ({})", self.adapter_name, self.backend)
    }

    /// The name reported by the wgpu adapter.
    #[must_use]
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// The wgpu backend selected for the adapter, such as `Dx12`.
    #[must_use]
    pub fn backend(&self) -> &str {
        &self.backend
    }

    /// Number of frames handed to the swapchain, not a physical scanout
    /// count. The explicit synchronous benchmark also waits for their GPU
    /// completion before using this counter as its original success check.
    #[must_use]
    pub const fn presented_frames(&self) -> u64 {
        self.presented_frames
    }

    /// Number of frames skipped because the swapchain timed out or the window
    /// was occluded.
    #[must_use]
    pub const fn skipped_frames(&self) -> u64 {
        self.skipped_frames
    }

    fn poll_gpu(&mut self, wait: bool) -> Result<(), String> {
        if let Some(error) = self.health.error() {
            self.presentation_state = PresentationState::DrawablePending;
            return Err(error);
        }
        let mode = if wait {
            wgpu::PollType::wait_indefinitely()
        } else {
            wgpu::PollType::Poll
        };
        if let Err(error) = self.device.poll(mode) {
            self.presentation_state = PresentationState::DrawablePending;
            // A Poll/indefinite wait has no timeout or foreign submission
            // index. Treat a returned device polling error as fatal even if
            // the loss callback has not been delivered yet.
            let error = format!("poll GPU frame: {error}");
            self.health.fail(error.clone());
            return Err(error);
        }
        if let Some(error) = self.health.error() {
            self.presentation_state = PresentationState::DrawablePending;
            return Err(error);
        }
        Ok(())
    }

    /// Reserve a drawable and a bounded queue slot *before* any texture
    /// writes. Backpressure or occlusion therefore cannot accumulate staging
    /// uploads. The app retains/retries the newest accepted frame instead.
    fn prepare_drawable(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<Option<wgpu::SurfaceTexture>, String> {
        self.presentation_state = PresentationState::DrawablePending;
        self.poll_gpu(false)?;
        if !self.synchronous_benchmark && !self.submissions.can_submit() {
            self.presentation_state = PresentationState::Backpressure;
            self.backpressured_frames = self.backpressured_frames.saturating_add(1);
            if self.trace_presentations {
                eprintln!(
                    "render-browser GPU backpressure: in_flight={} skipped={}",
                    self.submissions.in_flight(),
                    self.backpressured_frames
                );
            }
            return Ok(None);
        }
        self.resize(width, height)?;
        let frame = self.acquire_frame()?;
        if frame.is_none() {
            self.skipped_frames = self.skipped_frames.saturating_add(1);
            if self.trace_presentations {
                eprintln!(
                    "render-browser GPU drawable unavailable: skipped={} presented={}",
                    self.skipped_frames, self.presented_frames
                );
            }
        }
        Ok(frame)
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Err(format!("cannot size the GPU surface to {width}x{height}"));
        }
        if self.config.width == width && self.config.height == height {
            return Ok(());
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        let (texture, bind_group) = create_frame_texture(
            &self.device,
            &self.bind_group_layout,
            &self.sampler,
            self.frame_format,
            width,
            height,
        );
        self.texture = texture;
        self.bind_group = bind_group;
        Ok(())
    }

    /// Acquires the next swapchain texture, reconfiguring once if the surface
    /// reports that it is outdated. `None` means the window is not drawable
    /// right now (minimized or occluded).
    fn acquire_frame(&self) -> Result<Option<wgpu::SurfaceTexture>, String> {
        let mut reconfigured = false;
        loop {
            match self.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => return Ok(Some(frame)),
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    if reconfigured {
                        return Err(
                            "GPU swapchain was still outdated after reconfiguration".to_owned()
                        );
                    }
                    self.surface.configure(&self.device, &self.config);
                    reconfigured = true;
                }
                wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                    return Ok(None);
                }
                wgpu::CurrentSurfaceTexture::Validation => {
                    return Err("GPU swapchain validation error".to_owned());
                }
            }
        }
    }

    fn upload_and_present(&mut self, drawable: wgpu::SurfaceTexture) -> Result<(), String> {
        let width = self.width;
        let height = self.height;
        if width == 0 || height == 0 || self.base.len() != frame_pixels(width, height)? {
            return Err("GPU base frame and surface sizes differ".to_owned());
        }
        fill_rgba(&self.base, width, height, &mut self.rgba)?;
        self.upload_rgba_region(0, 0, width, height, drawable)
    }

    /// Uploads one rectangle of the CPU frame and presents the window.
    ///
    /// A scroll frame differs from the previous one only inside the page
    /// rectangle, so rewriting the whole upload buffer and re-uploading the
    /// whole texture would convert and transfer the unchanged chrome again.
    fn upload_rgba_region(
        &mut self,
        origin_x: u32,
        origin_y: u32,
        width: u32,
        height: u32,
        drawable: wgpu::SurfaceTexture,
    ) -> Result<(), String> {
        self.upload_region(origin_x, origin_y, width, height)?;
        self.present_texture(drawable)
    }

    /// Converts and uploads one rectangle, without presenting.
    fn upload_region(
        &mut self,
        origin_x: u32,
        origin_y: u32,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        let row_bytes = rgba_row_bytes(self.width)?;
        let expected = row_bytes
            .checked_mul(
                usize::try_from(self.height)
                    .map_err(|_| "the GPU frame height does not fit in memory".to_owned())?,
            )
            .ok_or_else(|| "the GPU upload buffer overflows memory".to_owned())?;
        if self.rgba.len() != expected {
            return Err("GPU upload buffer and surface sizes differ".to_owned());
        }
        let Some(span) = upload_span(self.width, self.height, origin_x, origin_y, width, height)?
        else {
            return Ok(());
        };
        let data = self
            .rgba
            .get(span)
            .ok_or_else(|| "the GPU upload region lies outside the frame".to_owned())?;
        if self.trace_presentations {
            eprintln!(
                "render-browser GPU upload: full={} region={}x{} logical_bytes={} staging_bytes={}",
                origin_x == 0 && origin_y == 0 && width == self.width && height == self.height,
                width,
                height,
                u64::from(width)
                    .saturating_mul(u64::from(height))
                    .saturating_mul(4),
                data.len(),
            );
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: origin_x,
                    y: origin_y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(u32::try_from(row_bytes).map_err(|_| {
                    "the GPU row stride does not fit in a texture copy layout".to_owned()
                })?),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    /// Draws the uploaded texture and hands the swapchain image to the window.
    fn present_texture(&mut self, frame: wgpu::SurfaceTexture) -> Result<(), String> {
        let serial = self.submissions.next_serial()?;
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rENDER GPU presenter encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rENDER GPU presenter pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        self.submissions.record(&self.queue, serial);
        self.queue.present(frame);
        // Only the explicit historical GPU benchmark waits. The actual shell
        // performs a nonblocking error/callback poll and submits at most two
        // in-flight frames, allowing input and other app work to continue.
        self.poll_gpu(self.synchronous_benchmark)?;
        self.presented_frames = self.presented_frames.saturating_add(1);
        self.presentation_state = PresentationState::Ready;
        if self.trace_presentations {
            eprintln!(
                "render-browser GPU drawable submitted: frame={} {}x{} completed={} in_flight={}",
                self.presented_frames,
                self.width,
                self.height,
                self.submissions.completed.load(Ordering::Acquire),
                self.submissions.in_flight()
            );
        }
        Ok(())
    }
}

/// Pixel count of a full-window frame, with overflow reported as an error.
fn frame_pixels(width: u32, height: u32) -> Result<usize, String> {
    usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .ok_or_else(|| "the GPU frame dimensions overflow".to_owned())
}

/// Bytes in one GPU upload row, padded to wgpu's copy alignment.
fn rgba_row_bytes(width: u32) -> Result<usize, String> {
    let unpadded = usize::try_from(width)
        .map_err(|_| "the GPU frame width does not fit in memory".to_owned())?
        .checked_mul(4)
        .ok_or_else(|| "the GPU frame width overflows its row stride".to_owned())?;
    unpadded
        .checked_next_multiple_of(COPY_BYTES_PER_ROW_ALIGNMENT)
        .ok_or_else(|| "the GPU frame row stride overflows".to_owned())
}

/// The minimum staging span for a nonempty texture update: full stride
/// between rows, but only the requested pixels of the final row. Including
/// a full final row would read past the padded frame at a nonzero x origin
/// touching the bottom edge. The GPU layout still uses the original stride.
fn upload_span(
    frame_width: u32,
    frame_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<Option<std::ops::Range<usize>>, String> {
    if width == 0 || height == 0 {
        return Ok(None);
    }
    if x.checked_add(width).is_none_or(|right| right > frame_width)
        || y.checked_add(height)
            .is_none_or(|bottom| bottom > frame_height)
    {
        return Err("the GPU upload region lies outside the frame".to_owned());
    }
    let stride = rgba_row_bytes(frame_width)?;
    let to_usize = |value: u32| usize::try_from(value).ok();
    let span = (|| {
        let start = to_usize(y)?
            .checked_mul(stride)?
            .checked_add(to_usize(x)?.checked_mul(4)?)?;
        let size = to_usize(height - 1)?
            .checked_mul(stride)?
            .checked_add(to_usize(width)?.checked_mul(4)?)?;
        let end = start.checked_add(size)?;
        let frame_end = to_usize(frame_height)?.checked_mul(stride)?;
        (end <= frame_end).then_some(start..end)
    })();
    span.map(Some)
        .ok_or_else(|| "the GPU upload region overflows memory".to_owned())
}

fn channel(pixel: u32, shift: u32) -> u8 {
    u8::try_from((pixel >> shift) & 0xff).expect("a masked color channel always fits in u8")
}

/// Converts the compositor's packed ARGB frame into wgpu's padded RGBA8 rows.
///
/// The alpha byte is always opaque because the browser window frame is fully
/// composed. Padding bytes stay zero so a reused buffer cannot leak a previous
/// frame's pixels into the upload.
fn fill_rgba(frame: &[u32], width: u32, height: u32, rgba: &mut Vec<u8>) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(format!("cannot upload an empty {width}x{height} frame"));
    }
    let expected = frame_pixels(width, height)?;
    if frame.len() != expected {
        return Err(format!(
            "the GPU frame has {} pixels but {width}x{height} needs {expected}",
            frame.len()
        ));
    }
    let width = usize::try_from(width)
        .map_err(|_| "the GPU frame width does not fit in memory".to_owned())?;
    let height = usize::try_from(height)
        .map_err(|_| "the GPU frame height does not fit in memory".to_owned())?;
    let row_bytes = rgba_row_bytes(
        u32::try_from(width).map_err(|_| "the GPU frame width does not fit in u32".to_owned())?,
    )?;
    let total = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "the GPU upload buffer overflows memory".to_owned())?;
    rgba.clear();
    rgba.resize(total, 0);
    let row_pixels = width * 4;
    for (row, source) in frame.chunks_exact(width).enumerate() {
        let start = row * row_bytes;
        let destination = &mut rgba[start..start + row_pixels];
        for (pixel, output) in source.iter().zip(destination.as_chunks_mut::<4>().0) {
            output[0] = channel(*pixel, 16);
            output[1] = channel(*pixel, 8);
            output[2] = channel(*pixel, 0);
            output[3] = 0xff;
        }
    }
    Ok(())
}

struct RenderResources {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

fn create_render_resources(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    frame_format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) -> RenderResources {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("rENDER GPU presenter shader"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("rENDER GPU presenter bindings"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("rENDER GPU presenter pipeline layout"),
        bind_group_layouts: &[Some(&bind_group_layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("rENDER GPU presenter pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("rENDER GPU presenter sampler"),
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let (texture, bind_group) = create_frame_texture(
        device,
        &bind_group_layout,
        &sampler,
        frame_format,
        width,
        height,
    );
    RenderResources {
        pipeline,
        bind_group_layout,
        sampler,
        texture,
        bind_group,
    }
}

fn create_frame_texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::BindGroup) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rENDER GPU presenter frame"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rENDER GPU presenter bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    (texture, bind_group)
}

impl PlatformPresenter for GpuPresenter {
    fn needs_present_retry(&self) -> bool {
        self.presentation_state != PresentationState::Ready || self.health.error().is_some()
    }

    fn retry_delay(&self) -> Duration {
        if self.presentation_state == PresentationState::Backpressure {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(50)
        }
    }

    fn device_failed(&self) -> bool {
        self.health.error().is_some()
    }

    fn present_frame(
        &mut self,
        frame: &[u32],
        width: u32,
        height: u32,
        damage: &[(u32, u32, u32, u32)],
    ) -> Result<(), String> {
        let expected = frame_pixels(width, height)?;
        if frame.len() != expected {
            return Err(format!(
                "the window frame has {} pixels but {width}x{height} needs {expected}",
                frame.len()
            ));
        }
        let row_bytes = rgba_row_bytes(width)?;
        let expected_rgba = row_bytes
            .checked_mul(
                usize::try_from(height)
                    .map_err(|_| "the GPU frame height does not fit in memory".to_owned())?,
            )
            .ok_or_else(|| "the GPU upload buffer overflows memory".to_owned())?;
        // A size change, a missing full base, a full-frame damage list, or a
        // large damaged fraction is cheaper through the one-shot full upload.
        let damaged_area: u64 = damage
            .iter()
            .map(|(_, _, width, height)| u64::from(*width) * u64::from(*height))
            .sum();
        if damage.is_empty()
            || self.width != width
            || self.height != height
            || self.base.len() != frame.len()
            || self.rgba.len() != expected_rgba
            || damaged_area.saturating_mul(4) >= u64::from(width) * u64::from(height) * 3
        {
            return self.present_full(frame, width, height);
        }
        let Some(drawable) = self.prepare_drawable(width, height)? else {
            return Ok(());
        };
        for &(x, y, region_width, region_height) in damage {
            let right = x.saturating_add(region_width).min(width);
            let bottom = y.saturating_add(region_height).min(height);
            if x >= right || y >= bottom {
                continue;
            }
            let region_width = right - x;
            let region_height = bottom - y;
            for row in y..bottom {
                let start = usize::try_from(row)
                    .ok()
                    .and_then(|row| row.checked_mul(usize::try_from(width).ok()?))
                    .and_then(|row| row.checked_add(usize::try_from(x).ok()?))
                    .ok_or_else(|| "the damaged rectangle overflows memory".to_owned())?;
                let end = start
                    .checked_add(usize::try_from(region_width).ok().ok_or_else(|| {
                        "the damaged rectangle width does not fit in memory".to_owned()
                    })?)
                    .ok_or_else(|| "the damaged rectangle overflows memory".to_owned())?;
                self.base
                    .get_mut(start..end)
                    .ok_or_else(|| "the damaged rectangle is outside the base frame".to_owned())?
                    .copy_from_slice(&frame[start..end]);
                let destination = usize::try_from(row)
                    .ok()
                    .and_then(|row| row.checked_mul(row_bytes))
                    .and_then(|row| row.checked_add(usize::try_from(x).ok()?.checked_mul(4)?))
                    .ok_or_else(|| {
                        "the damaged rectangle overflows the upload buffer".to_owned()
                    })?;
                let bytes = usize::try_from(region_width)
                    .ok()
                    .and_then(|width| width.checked_mul(4))
                    .ok_or_else(|| "the damaged rectangle width overflows".to_owned())?;
                let destination_row = self
                    .rgba
                    .get_mut(destination..destination + bytes)
                    .ok_or_else(|| {
                        "the damaged rectangle is outside the upload buffer".to_owned()
                    })?;
                for (pixel, output) in frame[start..end]
                    .iter()
                    .zip(destination_row.as_chunks_mut::<4>().0)
                {
                    output[0] = channel(*pixel, 16);
                    output[1] = channel(*pixel, 8);
                    output[2] = channel(*pixel, 0);
                    output[3] = 0xff;
                }
            }
            self.upload_region(x, y, region_width, region_height)?;
        }
        self.present_texture(drawable)
    }

    fn prefers_rgba_page(&self) -> bool {
        true
    }

    fn present_full(&mut self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
        let expected = frame_pixels(width, height)?;
        if frame.len() != expected {
            return Err(format!(
                "the window frame has {} pixels but {width}x{height} needs {expected}",
                frame.len()
            ));
        }
        let Some(drawable) = self.prepare_drawable(width, height)? else {
            return Ok(());
        };
        self.base.clear();
        self.base.extend_from_slice(frame);
        self.width = width;
        self.height = height;
        self.upload_and_present(drawable)
    }

    fn present_page(
        &mut self,
        page: &Surface,
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String> {
        self.present_packed_page_with_overlay(page, &[], origin_x, origin_y, None)
    }

    fn present_packed_page_with_overlay(
        &mut self,
        page: &Surface,
        _packed_rgb: &[u32],
        origin_x: u32,
        origin_y: u32,
        overlay: Option<&PackedPageOverlay>,
    ) -> Result<Duration, String> {
        let started = Instant::now();
        if self.width == 0 || self.height == 0 || self.rgba.is_empty() {
            return Err("no full window frame has been presented yet".to_owned());
        }
        if overlay.is_some_and(|patch| {
            !patch.fits_page(
                (self.width, self.height),
                (origin_x, origin_y),
                (page.width(), page.height()),
            )
        }) {
            return Err("native GPU overlay exceeds current page".to_owned());
        }
        let Some(drawable) = self.prepare_drawable(self.width, self.height)? else {
            return Ok(started.elapsed());
        };
        let row_bytes = rgba_row_bytes(self.width)?;
        let (copy_width, copy_height) = write_page_rgba(
            &mut self.rgba,
            row_bytes,
            self.width,
            self.height,
            page,
            origin_x,
            origin_y,
        )?;
        if let Some(patch) = overlay {
            write_overlay_rgba(&mut self.rgba, row_bytes, patch);
        }
        // `base` is only the source for a later full-window upload; the scroll
        // path updates the upload buffer directly so the unchanged chrome is
        // neither converted nor transferred again.
        self.upload_rgba_region(origin_x, origin_y, copy_width, copy_height, drawable)?;
        Ok(started.elapsed())
    }
}

fn write_overlay_rgba(rgba: &mut [u8], row_bytes: usize, patch: &PackedPageOverlay) {
    let count = patch.width as usize;
    for (row, pixels) in patch.pixels.chunks_exact(count).enumerate() {
        let start = (patch.y as usize + row) * row_bytes + patch.x as usize * 4;
        let output = &mut rgba[start..start + count * 4];
        for (&pixel, output) in pixels.iter().zip(output.as_chunks_mut::<4>().0) {
            let [_, red, green, blue] = pixel.to_be_bytes();
            *output = [red, green, blue, 0xff];
        }
    }
}

/// Converts one page rectangle into the padded RGBA upload buffer.
///
/// Returns the copied width and height. The page's opaque pixels replace the
/// corresponding window pixels; padding bytes and untouched chrome rows keep
/// the buffer's existing contents.
#[allow(
    clippy::cast_possible_truncation,
    reason = "page and window dimensions are bounded physical pixel counts"
)]
fn write_page_rgba(
    rgba: &mut [u8],
    row_bytes: usize,
    frame_width: u32,
    frame_height: u32,
    page: &Surface,
    origin_x: u32,
    origin_y: u32,
) -> Result<(u32, u32), String> {
    if frame_width == 0 || frame_height == 0 {
        return Err("cannot upload a page into a zero-sized frame".to_owned());
    }
    let expected = row_bytes
        .checked_mul(frame_height as usize)
        .ok_or_else(|| "the GPU upload buffer overflows memory".to_owned())?;
    if rgba.len() != expected {
        return Err("GPU upload buffer and surface sizes differ".to_owned());
    }
    let page_width = page.width() as usize;
    let copy_width = page_width.min(frame_width.saturating_sub(origin_x) as usize);
    let copy_height = (page.height() as usize).min(frame_height.saturating_sub(origin_y) as usize);
    let pixels = page.pixels();
    for row in 0..copy_height {
        let source_start = row * page_width;
        let destination_start = (origin_y as usize + row) * row_bytes + origin_x as usize * 4;
        let destination = &mut rgba[destination_start..destination_start + copy_width * 4];
        for (color, output) in pixels[source_start..source_start + copy_width]
            .iter()
            .zip(destination.as_chunks_mut::<4>().0)
        {
            output[0] = color.red;
            output[1] = color.green;
            output[2] = color.blue;
            output[3] = 0xff;
        }
    }
    Ok((
        u32::try_from(copy_width).map_err(|_| "the page width does not fit in u32".to_owned())?,
        u32::try_from(copy_height).map_err(|_| "the page height does not fit in u32".to_owned())?,
    ))
}

#[cfg(test)]
mod tests {
    use render_core::paint::{Color, Surface};

    use super::{
        COPY_BYTES_PER_ROW_ALIGNMENT, SHADER, fill_rgba, rgba_row_bytes, upload_span,
        write_page_rgba,
    };

    /// The shader is validated by naga during module creation in the live
    /// path; this cheap test catches an accidental edit before a GPU run.
    #[test]
    fn shader_source_has_both_entry_points() {
        assert!(SHADER.contains("fn vs_main"));
        assert!(SHADER.contains("fn fs_main"));
        assert!(SHADER.contains("textureSample"));
    }

    /// wgpu rejects a texture upload whose rows are not 256-byte aligned, so
    /// the conversion helper must pad every row, including the last one.
    #[test]
    fn rgba_rows_use_the_copy_alignment() {
        assert_eq!(rgba_row_bytes(1), Ok(COPY_BYTES_PER_ROW_ALIGNMENT));
        assert_eq!(rgba_row_bytes(64), Ok(COPY_BYTES_PER_ROW_ALIGNMENT));
        assert_eq!(rgba_row_bytes(65), Ok(COPY_BYTES_PER_ROW_ALIGNMENT * 2));
        assert_eq!(rgba_row_bytes(0), Ok(0));
    }

    #[test]
    fn upload_spans_allow_bottom_edge_and_padded_rows() {
        assert_eq!(upload_span(64, 2, 1, 1, 63, 1), Ok(Some(260..512)));
        assert_eq!(upload_span(65, 3, 64, 2, 1, 1), Ok(Some(1280..1284)));
        assert_eq!(upload_span(65, 3, 1, 1, 64, 2), Ok(Some(516..1284)));
        assert_eq!(upload_span(65, 3, 0, 0, 65, 3), Ok(Some(0..1284)));
        assert_eq!(upload_span(65, 3, 0, 0, 0, 3), Ok(None));
        assert_eq!(upload_span(65, 3, 0, 0, 65, 0), Ok(None));
        assert!(upload_span(65, 3, 64, 2, 2, 1).is_err());
        assert!(upload_span(65, 3, 1, 2, 1, 2).is_err());
        assert!(upload_span(u32::MAX, 3, u32::MAX, 0, 1, 1).is_err());
        assert!(upload_span(65, u32::MAX, 0, u32::MAX, 1, 1).is_err());
        assert!(upload_span(u32::MAX, u32::MAX, 0, 0, u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn upload_span_replays_exact_pixels_without_final_row_padding() {
        let mut rgba = Vec::new();
        let frame = (0..195).map(|pixel| pixel * 257).collect::<Vec<_>>();
        fill_rgba(&frame, 65, 3, &mut rgba).unwrap();
        let stride = rgba_row_bytes(65).unwrap();
        for (x, y, width, height) in [(1, 0, 5, 2), (1, 1, 64, 2), (64, 2, 1, 1), (0, 0, 65, 3)] {
            let span = upload_span(65, 3, x, y, width, height).unwrap().unwrap();
            let data = &rgba[span];
            let bytes = usize::try_from(width).unwrap() * 4;
            let rows = usize::try_from(height).unwrap();
            for row in 0..rows {
                let original =
                    (usize::try_from(y).unwrap() + row) * stride + usize::try_from(x).unwrap() * 4;
                assert_eq!(
                    &data[row * stride..row * stride + bytes],
                    &rgba[original..original + bytes],
                );
            }
            assert_eq!(data.len(), (rows - 1) * stride + bytes);
        }
    }

    /// Runs only on a runner explicitly selected for graphics validation.
    /// An absent device is a failed validation, not a successful skipped copy.
    #[test]
    #[ignore = "requires an actual wgpu adapter"]
    fn offscreen_partial_texture_upload_preserves_every_pixel() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .expect("GPU_VALIDATION_UNAVAILABLE: no compatible wgpu adapter");
        let info = adapter.get_info();
        eprintln!(
            "GPU_VALIDATION_ADAPTER name={} backend={:?} type={:?}",
            info.name, info.backend, info.device_type
        );
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("GPU_VALIDATION_UNAVAILABLE: no usable wgpu device");
        let width = 65;
        let height = 3;
        let stride = u32::try_from(rgba_row_bytes(width).unwrap()).unwrap();
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("partial texture transfer validation"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let base = (0..width * height)
            .map(|pixel| pixel * 257)
            .collect::<Vec<_>>();
        let updated = base
            .iter()
            .map(|pixel| pixel ^ 0x00ff_ffff)
            .collect::<Vec<_>>();
        let mut base_rgba = Vec::new();
        let mut updated_rgba = Vec::new();
        fill_rgba(&base, width, height, &mut base_rgba).unwrap();
        fill_rgba(&updated, width, height, &mut updated_rgba).unwrap();
        let copy = |x, y| wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        };
        let layout = |rows| wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: Some(rows),
        };
        // Establish the previous full frame through the old safe upload.
        queue.write_texture(copy(0, 0), &base_rgba, layout(height), extent);
        // Nonzero x, multiple padded rows, bottom edge; includes the last pixel.
        let span = upload_span(width, height, 1, 1, 64, 2).unwrap().unwrap();
        queue.write_texture(
            copy(1, 1),
            &updated_rgba[span],
            layout(2),
            wgpu::Extent3d {
                width: 64,
                height: 2,
                depth_or_array_layers: 1,
            },
        );
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("partial texture transfer readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("partial texture transfer readback"),
        });
        encoder.copy_texture_to_buffer(
            copy(0, 0),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: layout(height),
            },
            extent,
        );
        queue.submit([encoder.finish()]);
        assert_partial_readback(
            &device,
            &readback,
            stride,
            extent,
            &base_rgba,
            &updated_rgba,
        );
        eprintln!("GPU_VALIDATION_PASS all 195 pixels match, including unchanged edges");
    }

    fn assert_partial_readback(
        device: &wgpu::Device,
        readback: &wgpu::Buffer,
        stride: u32,
        extent: wgpu::Extent3d,
        base_rgba: &[u8],
        updated_rgba: &[u8],
    ) {
        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            tx.send(result).expect("readback result receiver");
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("poll GPU readback");
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("readback callback")
            .expect("map GPU readback");
        let actual = slice.get_mapped_range().expect("mapped GPU readback range");
        let stride = usize::try_from(stride).unwrap();
        for y in 0..usize::try_from(extent.height).unwrap() {
            for x in 0..usize::try_from(extent.width).unwrap() {
                let offset = y * stride + x * 4;
                let expected = if x > 0 && y > 0 {
                    updated_rgba
                } else {
                    base_rgba
                };
                assert_eq!(&actual[offset..offset + 4], &expected[offset..offset + 4]);
            }
        }
        drop(actual);
        readback.unmap();
    }

    /// The upload must reorder the compositor's ARGB words into RGBA bytes,
    /// force opaque alpha, and leave padding clear.
    #[test]
    fn argb_frame_converts_to_padded_rgba8() {
        let frame = [0x0011_2233, 0x00a0_b0c0];
        let mut rgba = vec![0xaa; 1024];
        fill_rgba(&frame, 2, 1, &mut rgba).expect("two pixels fit a two-column row");
        assert_eq!(
            rgba.len(),
            COPY_BYTES_PER_ROW_ALIGNMENT,
            "one two-pixel row still occupies a full aligned row"
        );
        assert_eq!(
            &rgba[..8],
            &[0x11, 0x22, 0x33, 0xff, 0xa0, 0xb0, 0xc0, 0xff]
        );
        assert!(
            rgba[8..].iter().all(|byte| *byte == 0),
            "row padding must be zero even when the output buffer is reused"
        );
    }

    #[test]
    fn frame_conversion_rejects_a_mismatched_surface() {
        let mut rgba = Vec::new();
        let error = fill_rgba(&[0x0011_2233], 2, 2, &mut rgba).expect_err("short frame");
        assert!(error.contains("needs 4"));
    }

    /// A scroll frame updates only the page rectangle of the upload buffer.
    /// The conversion must leave the chrome rows and row padding untouched,
    /// and it must clip a page that extends past the window.
    #[test]
    fn a_page_region_is_written_into_the_padded_frame_buffer() {
        let row_bytes = COPY_BYTES_PER_ROW_ALIGNMENT;
        let page = Surface::new(2, 2, Color::rgb(0x11, 0x22, 0x33));
        let mut rgba = vec![0_u8; row_bytes * 3];
        let copied = write_page_rgba(&mut rgba, row_bytes, 3, 3, &page, 1, 1)
            .expect("the page fits the frame");
        assert_eq!(copied, (2, 2));
        for row in 0..2 {
            for column in 0..2 {
                let offset = (1 + row) * row_bytes + (1 + column) * 4;
                assert_eq!(&rgba[offset..offset + 4], &[0x11, 0x22, 0x33, 0xff]);
            }
        }
        assert!(
            rgba[..4].iter().all(|byte| *byte == 0),
            "a pixel outside the page keeps the previous frame"
        );

        let oversized = Surface::new(4, 4, Color::rgb(1, 2, 3));
        let clipped = write_page_rgba(&mut rgba, row_bytes, 3, 3, &oversized, 2, 2)
            .expect("the overlap is still written");
        assert_eq!(clipped, (1, 1));
        let offset = 2 * row_bytes + 2 * 4;
        assert_eq!(&rgba[offset..offset + 4], &[1, 2, 3, 0xff]);
    }

    #[test]
    fn accepted_overlay_rgba_matches_complete_window_without_touching_padding() {
        use super::{PackedPageOverlay, write_overlay_rgba};
        let width = 5;
        let height = 8;
        let row_bytes = rgba_row_bytes(width).unwrap();
        let chrome = 0x0055_6611;
        let raw = Color::rgba(12, 78, 31, 40);
        let page = Surface::new(width, 6, raw);
        let patch = PackedPageOverlay {
            x: 3,
            y: 3,
            width: 2,
            height: 4,
            pixels: vec![0x00bc_a548; 8],
        };
        assert!(patch.fits_page((width, height), (0, 2), (width, 6)));
        let mut reference = vec![chrome; (width * height) as usize];
        let mut actual = Vec::new();
        fill_rgba(&reference, width, height, &mut actual).unwrap();
        write_page_rgba(&mut actual, row_bytes, width, height, &page, 0, 2).unwrap();
        write_overlay_rgba(&mut actual, row_bytes, &patch);
        for y in 2..height {
            for x in 0..width {
                reference[(y * width + x) as usize] = if x >= 3 && (3..7).contains(&y) {
                    0x00bc_a548
                } else {
                    0x000c_4e1f
                };
            }
        }
        let mut expected = Vec::new();
        fill_rgba(&reference, width, height, &mut expected).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn gpu_submission_slots_are_bounded_and_late_callbacks_cannot_rewind() {
        use super::{GpuHealth, GpuSubmissions, MAX_GPU_IN_FLIGHT};
        use std::sync::atomic::Ordering;

        let mut submissions = GpuSubmissions::default();
        assert_eq!(submissions.in_flight(), 0);
        for serial in 1..=MAX_GPU_IN_FLIGHT {
            assert!(submissions.can_submit());
            assert_eq!(submissions.next_serial().unwrap(), serial);
            submissions.submitted = serial;
        }
        assert!(!submissions.can_submit());
        submissions.completed.fetch_max(1, Ordering::Release);
        assert!(submissions.can_submit());
        submissions.submitted = MAX_GPU_IN_FLIGHT + 1;
        assert!(!submissions.can_submit());
        submissions
            .completed
            .fetch_max(MAX_GPU_IN_FLIGHT, Ordering::Release);
        submissions.completed.fetch_max(1, Ordering::Release);
        assert_eq!(submissions.in_flight(), 1);
        submissions
            .completed
            .fetch_max(MAX_GPU_IN_FLIGHT + 1, Ordering::Release);
        assert_eq!(submissions.in_flight(), 0);

        let health = GpuHealth::default();
        assert!(health.error().is_none());
        health.fail("actual first device error".to_owned());
        health.fail("later device error".to_owned());
        assert_eq!(health.error().as_deref(), Some("actual first device error"));
    }

    /// Requires actual GPU queue callbacks and a real device destruction,
    /// never substitutes a fabricated completion or error. The on-device
    /// validation lane explicitly enables ignored GPU tests.
    #[test]
    #[ignore = "requires an actual wgpu adapter"]
    fn actual_gpu_nonblocking_poll_completes_submissions_and_reports_device_loss() {
        use super::{GpuHealth, GpuSubmissions};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .expect("actual GPU adapter required");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("actual GPU device");
        let health = Arc::new(GpuHealth::default());
        let lost_health = Arc::clone(&health);
        device.set_device_lost_callback(move |reason, message| {
            lost_health.fail(format!("actual GPU lost ({reason:?}): {message}"));
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("actual nonblocking queue validation"),
            size: 4096,
            usage: wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut submissions = GpuSubmissions::default();
        for _ in 0..2 {
            assert!(submissions.can_submit());
            let mut encoder =
                device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            encoder.clear_buffer(&buffer, 0, None);
            let serial = submissions.next_serial().unwrap();
            queue.submit(Some(encoder.finish()));
            submissions.record(&queue, serial);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while submissions.in_flight() != 0 {
            device
                .poll(wgpu::PollType::Poll)
                .expect("nonblocking actual GPU poll");
            assert!(
                Instant::now() < deadline,
                "actual GPU submission callback timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(submissions.can_submit());
        assert!(health.error().is_none());
        device.destroy();
        let deadline = Instant::now() + Duration::from_secs(5);
        while health.error().is_none() {
            let _ = device.poll(wgpu::PollType::Poll);
            assert!(
                Instant::now() < deadline,
                "actual GPU device-loss callback timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
