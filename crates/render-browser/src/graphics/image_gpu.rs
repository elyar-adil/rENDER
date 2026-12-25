//! Experimental still-image tile renderer. Texture uploads are immutable
//! source assets only (never a composed CPU viewport). All target draws are
//! ordered, scissored raster commands on a resident surface.

use std::sync::Arc;

use super::PixelRect;
use super::image_scene::{ImageAsset, ImageScene, TileCommand};

const INSTANCE_BYTES: usize = 40;
const SHADER: &str = r"
@group(0) @binding(0) var asset_texture: texture_2d<f32>;
struct Out {
  @builtin(position) position: vec4<f32>,
  @location(0) @interpolate(flat) color: vec4<f32>,
  @location(1) @interpolate(flat) mapping: vec4<u32>,
  @location(2) @interpolate(flat) kind: u32,
};
@vertex
fn vs_main(@builtin(vertex_index) index: u32,
           @location(0) bounds: vec4<f32>,
           @location(1) color: vec4<f32>,
           @location(2) mapping: vec4<u32>,
           @location(3) kind: u32) -> Out {
  let corners = array<vec2<f32>, 6>(
    vec2<f32>(0, 0), vec2<f32>(1, 0), vec2<f32>(0, 1),
    vec2<f32>(0, 1), vec2<f32>(1, 0), vec2<f32>(1, 1));
  var out: Out;
  out.position = vec4<f32>(mix(bounds.xy, bounds.zw, corners[index]), 0, 1);
  out.color = color;
  out.mapping = mapping;
  out.kind = kind;
  return out;
}
@fragment
fn fs_main(input: Out) -> @location(0) vec4<f32> {
  if input.kind == 0u { return input.color; }
  let device = vec2<u32>(input.position.xy);
  let source = input.mapping.xy + (device - input.mapping.zw);
  return textureLoad(asset_texture, vec2<i32>(source), 0);
}
";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ImageDrawStats {
    total_tiles: usize,
    dirty_tiles: usize,
    draw_calls: usize,
    geometry_bytes: usize,
    asset_uploads: usize,
    asset_upload_bytes: usize,
    evicted_assets: usize,
    resident_asset_bytes: usize,
    cpu_viewport_upload_bytes: usize,
}

struct GpuAsset {
    snapshot: Arc<ImageAsset>,
    // Retain the physical resource across frames (also retained by bind group).
    _texture: wgpu::Texture,
    binding: wgpu::BindGroup,
}

struct ResidentImageScene<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    // Rectangles use a shader branch that never samples the dummy texture.
    _dummy_texture: wgpu::Texture,
    dummy: wgpu::BindGroup,
    texture: Option<wgpu::Texture>,
    assets: Vec<GpuAsset>,
    previous: Option<ImageScene>,
}

fn asset_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rENDER immutable opaque image"),
        size: extent(width, height),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn target_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rENDER resident image tile target"),
        size: extent(width, height),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn bind_asset(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    texture: &wgpu::Texture,
) -> wgpu::BindGroup {
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rENDER opaque image texture binding"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&view),
        }],
    })
}

fn pipeline(device: &wgpu::Device, layout: &wgpu::BindGroupLayout) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("rENDER opaque image tile shader"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("rENDER opaque image pipeline layout"),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    let attributes = [
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Unorm8x4,
            offset: 16,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32x4,
            offset: 20,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 36,
            shader_location: 3,
        },
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("rENDER ordered opaque image/rectangle pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: INSTANCE_BYTES as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &attributes,
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rgba8Unorm,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn same_asset(a: &Arc<ImageAsset>, b: &Arc<ImageAsset>) -> bool {
    // Identity is exact, including bytes. A restarted catalog with the same
    // numeric generation cannot accidentally reuse a different texture.
    Arc::ptr_eq(a, b) || a.as_ref() == b.as_ref()
}

impl<'a> ResidentImageScene<'a> {
    fn new(device: &'a wgpu::Device, queue: &'a wgpu::Queue) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rENDER opaque image texture layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let pipeline = pipeline(device, &layout);
        let dummy_texture = asset_texture(device, 1, 1);
        let dummy = bind_asset(device, &layout, &dummy_texture);
        Self {
            device,
            queue,
            pipeline,
            layout,
            _dummy_texture: dummy_texture,
            dummy,
            texture: None,
            assets: Vec::new(),
            previous: None,
        }
    }

    fn sync_assets(&mut self, scene: &ImageScene, stats: &mut ImageDrawStats) {
        let old_count = self.assets.len();
        self.assets.retain(|entry| {
            scene
                .assets
                .iter()
                .any(|asset| same_asset(&entry.snapshot, asset))
        });
        stats.evicted_assets = old_count - self.assets.len();
        for asset in &scene.assets {
            if self
                .assets
                .iter()
                .any(|entry| same_asset(&entry.snapshot, asset))
            {
                continue;
            }
            let texture = asset_texture(self.device, asset.width, asset.height);
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 0, y: 0, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &asset.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(asset.width * 4),
                    rows_per_image: Some(asset.height),
                },
                extent(asset.width, asset.height),
            );
            let binding = bind_asset(self.device, &self.layout, &texture);
            self.assets.push(GpuAsset {
                snapshot: Arc::clone(asset),
                _texture: texture,
                binding,
            });
            stats.asset_uploads += 1;
            stats.asset_upload_bytes += asset.rgba.len();
        }
        stats.resident_asset_bytes = self
            .assets
            .iter()
            .map(|entry| entry.snapshot.rgba.len())
            .sum();
    }

    fn render(&mut self, scene: &ImageScene) -> Result<ImageDrawStats, String> {
        let limits = self.device.limits();
        if scene.width > limits.max_texture_dimension_2d
            || scene.height > limits.max_texture_dimension_2d
            || scene.assets.iter().any(|asset| {
                asset.width > limits.max_texture_dimension_2d
                    || asset.height > limits.max_texture_dimension_2d
            })
        {
            return Err("image tile texture exceeds adapter dimensions".to_owned());
        }
        let recreate = self
            .previous
            .as_ref()
            .is_none_or(|old| old.width != scene.width || old.height != scene.height);
        let dirty = scene.dirty_indices(if recreate {
            None
        } else {
            self.previous.as_ref()
        });
        let mut stats = ImageDrawStats {
            total_tiles: scene.tiles.len(),
            dirty_tiles: dirty.len(),
            ..ImageDrawStats::default()
        };
        // Check the entire geometry budget before mutating texture state.
        let batch = build_batch(scene, &dirty)?;
        let bytes = u64::try_from(batch.bytes.len())
            .map_err(|_| "image tile geometry overflow".to_owned())?;
        if bytes > limits.max_buffer_size {
            return Err("image tile geometry exceeds adapter limit".to_owned());
        }
        self.sync_assets(scene, &mut stats);
        if dirty.is_empty() {
            self.previous = Some(scene.clone());
            return Ok(stats);
        }
        if recreate {
            self.texture = Some(target_texture(self.device, scene.width, scene.height));
        }
        let target = self
            .texture
            .as_ref()
            .ok_or_else(|| "missing resident image tile target".to_owned())?;
        let instances = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rENDER ordered image tile instances"),
            size: bytes,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&instances, 0, &batch.bytes);
        self.draw_batch(target, &instances, &batch, recreate)?;

        self.previous = Some(scene.clone());
        stats.geometry_bytes = batch.bytes.len();
        stats.draw_calls = batch.draws.len();
        Ok(stats)
    }
    fn draw_batch(
        &self,
        target: &wgpu::Texture,
        instances: &wgpu::Buffer,
        batch: &Batch,
        recreate: bool,
    ) -> Result<(), String> {
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rENDER image tile replay"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: if recreate {
                            wgpu::LoadOp::Clear(wgpu::Color::BLACK)
                        } else {
                            wgpu::LoadOp::Load
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_vertex_buffer(0, instances.slice(..));
            for draw in &batch.draws {
                let bounds = draw.scissor;
                pass.set_scissor_rect(
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                );
                let binding = if let Some(asset) = &draw.asset {
                    &self
                        .assets
                        .iter()
                        .find(|entry| same_asset(&entry.snapshot, asset))
                        .ok_or_else(|| "missing resident asset".to_owned())?
                        .binding
                } else {
                    &self.dummy
                };
                pass.set_bind_group(0, binding, &[]);
                pass.draw(0..6, draw.index..draw.index + 1);
            }
        }
        self.queue.submit(Some(encoder.finish()));
        Ok(())
    }
}

struct Draw {
    scissor: PixelRect,
    index: u32,
    asset: Option<Arc<ImageAsset>>,
}

#[derive(Default)]
struct Batch {
    bytes: Vec<u8>,
    draws: Vec<Draw>,
}

fn build_batch(scene: &ImageScene, dirty: &[usize]) -> Result<Batch, String> {
    let mut batch = Batch::default();
    for &index in dirty {
        let tile = &scene.tiles[index];
        push_draw(
            &mut batch,
            tile.bounds,
            tile.bounds,
            scene.background,
            [0; 4],
            None,
            scene,
        )?;
        for command in &tile.commands {
            match command {
                TileCommand::Rect(rect) => {
                    push_draw(
                        &mut batch,
                        tile.bounds,
                        rect.bounds,
                        rect.rgba,
                        [0; 4],
                        None,
                        scene,
                    )?;
                }
                TileCommand::Image {
                    bounds,
                    source_x,
                    source_y,
                    asset,
                } => {
                    push_draw(
                        &mut batch,
                        tile.bounds,
                        *bounds,
                        [255; 4],
                        [*source_x, *source_y, bounds.left, bounds.top],
                        Some(Arc::clone(asset)),
                        scene,
                    )?;
                }
            }
        }
    }
    Ok(batch)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "bounded integer device coordinates"
)]
fn push_draw(
    batch: &mut Batch,
    scissor: PixelRect,
    bounds: PixelRect,
    color: [u8; 4],
    mapping: [u32; 4],
    asset: Option<Arc<ImageAsset>>,
    scene: &ImageScene,
) -> Result<(), String> {
    let index = u32::try_from(batch.draws.len())
        .map_err(|_| "image tile draw count overflow".to_owned())?;
    let x = |pixel: u32| (pixel as f32 / scene.width as f32) * 2.0 - 1.0;
    let y = |pixel: u32| 1.0 - (pixel as f32 / scene.height as f32) * 2.0;
    for edge in [
        x(bounds.left),
        y(bounds.top),
        x(bounds.right),
        y(bounds.bottom),
    ] {
        batch.bytes.extend_from_slice(&edge.to_le_bytes());
    }
    batch.bytes.extend_from_slice(&color);
    for value in mapping {
        batch.bytes.extend_from_slice(&value.to_le_bytes());
    }
    batch
        .bytes
        .extend_from_slice(&u32::from(asset.is_some()).to_le_bytes());
    batch.draws.push(Draw {
        scissor,
        index,
        asset,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::image_scene::tests::{clip_item, image_item, install_image};
    use crate::graphics::image_scene::{Catalog, ImageScene};
    use crate::graphics::tests::{item, list};
    use render_core::dom::{Dom, NodeId};
    use render_core::image::{ImageResources, ImageSource};
    use render_core::layout::{PhysicalPoint, PhysicalRect};
    use render_core::paint::{Color, CpuRasterizer, DisplayList, ImageResourceId, NoGlyphMasks};

    fn device() -> (wgpu::Device, wgpu::Queue) {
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
        .expect("GPU_IMAGE_UNAVAILABLE: no compatible wgpu adapter");
        let info = adapter.get_info();
        eprintln!(
            "GPU_IMAGE_ADAPTER name={} backend={:?} type={:?}",
            info.name, info.backend, info.device_type
        );
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .expect("GPU_IMAGE_UNAVAILABLE: no usable wgpu device")
    }

    fn fixture(
        dpr: u8,
        extra_width: u8,
        owner: NodeId,
        resource: ImageResourceId,
        moved: bool,
        image_visible: bool,
    ) -> DisplayList {
        let scale = f32::from(dpr);
        let rect = |x: f32, y: f32, w: f32, h: f32| {
            PhysicalRect::new(x * scale, y * scale, w * scale, h * scale)
        };
        let clip = rect(125.0, 125.0, 12.0, 9.0);
        let nested = rect(126.0, 125.0, 10.0, 8.0);
        let mut items = vec![
            item(rect(120.0, 121.0, 24.0, 13.0), Color::rgb(230, 14, 71), 0),
            clip_item(clip, true, 1),
            clip_item(nested, true, 2),
        ];
        if image_visible {
            let x = if moved { 128.0 } else { 124.0 };
            items.push(image_item(
                owner,
                resource,
                rect(x, 124.0, 12.0, 8.0),
                rect(2.0, 1.0, 12.0, 8.0),
                3,
            ));
        }
        items.push(item(
            rect(130.0, 126.0, 3.0, 2.0),
            Color::rgb(12, 211, 90),
            4,
        ));
        items.push(clip_item(nested, false, 5));
        items.push(clip_item(clip, false, 6));
        list(257.0 * scale + f32::from(extra_width), 129.0 * scale, items)
    }

    fn assert_cpu_pixels(
        renderer: &ResidentImageScene<'_>,
        display: &DisplayList,
        images: &ImageResources,
        background: Color,
    ) -> usize {
        let expected = CpuRasterizer.rasterize_viewport_with_images(
            display,
            background,
            &NoGlyphMasks,
            PhysicalPoint::default(),
            Some(images),
        );
        assert_eq!(expected.diagnostics, []);
        let width = expected.surface.width();
        let height = expected.surface.height();
        let row_bytes = (width * 4).next_multiple_of(256);
        let readback = renderer.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rENDER resident image exact readback"),
            size: u64::from(row_bytes) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = renderer
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: renderer.texture.as_ref().unwrap(),
                mip_level: 0,
                origin: wgpu::Origin3d { x: 0, y: 0, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_bytes),
                    rows_per_image: Some(height),
                },
            },
            extent(width, height),
        );
        renderer.queue.submit(Some(encoder.finish()));
        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            tx.send(result).expect("image readback receiver");
        });
        renderer
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("image readback poll");
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("image readback callback")
            .expect("map image readback");
        let actual = slice.get_mapped_range().expect("mapped image readback");
        let row_bytes = usize::try_from(row_bytes).unwrap();
        let width = usize::try_from(width).unwrap();
        for (y, row) in expected.surface.pixels().chunks_exact(width).enumerate() {
            for (x, color) in row.iter().enumerate() {
                let offset = y * row_bytes + x * 4;
                assert_eq!(
                    &actual[offset..offset + 4],
                    &[color.red, color.green, color.blue, color.alpha],
                    "at {x},{y}"
                );
            }
        }
        drop(actual);
        readback.unmap();
        expected.surface.pixels().len()
    }

    fn checked(
        renderer: &mut ResidentImageScene<'_>,
        catalog: &mut Catalog,
        display: &DisplayList,
        images: &ImageResources,
        pixels: &mut usize,
    ) -> ImageDrawStats {
        let scene = ImageScene::lower(display, Color::WHITE, images, catalog)
            .expect("image fixture eligible");
        let stats = renderer.render(&scene).expect("direct GPU image scene");
        assert_eq!(stats.cpu_viewport_upload_bytes, 0);
        assert_eq!(stats.geometry_bytes, stats.draw_calls * INSTANCE_BYTES);
        *pixels += assert_cpu_pixels(renderer, display, images, Color::WHITE);
        eprintln!("GPU_IMAGE_DRAW {stats:?}");
        stats
    }

    #[test]
    fn image_batch_preserves_rect_image_order_and_exact_source_map() {
        let mut dom = Dom::new();
        let owner = dom.create_element("img");
        let (resources, id) = install_image(owner, 8, 8, 1, 255, ImageSource::Element);
        let r = PhysicalRect::new(126.0, 126.0, 4.0, 4.0);
        let image = image_item(owner, id, r, PhysicalRect::new(2.0, 2.0, 4.0, 4.0), 1);
        let top = item(PhysicalRect::new(128.0, 128.0, 1.0, 1.0), Color::BLACK, 2);
        let display = list(257.0, 129.0, vec![image, top]);
        let plan =
            ImageScene::lower(&display, Color::WHITE, &resources, &mut Catalog::default()).unwrap();
        let batch = build_batch(&plan, &[4]).unwrap();
        assert_eq!(batch.draws.len(), 3);
        assert!(batch.draws[0].asset.is_none());
        assert!(batch.draws[1].asset.is_some());
        assert!(batch.draws[2].asset.is_none());
        // Image source offset advances by (2, 2) when clipped to tile (128,128).
        let map = batch.bytes[INSTANCE_BYTES + 20..INSTANCE_BYTES + 36]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| u32::from_le_bytes(*v))
            .collect::<Vec<_>>();
        assert_eq!(map, [4, 4, 128, 128]);
    }

    fn exercise_dpr(device: &wgpu::Device, queue: &wgpu::Queue, dpr: u8, pixels: &mut usize) {
        let mut renderer = ResidentImageScene::new(device, queue);
        let mut catalog = Catalog::default();
        let mut dom = Dom::new();
        let owner = dom.create_element("img");
        let asset_width = 32 * u32::from(dpr);
        let asset_height = 16 * u32::from(dpr);
        let asset_bytes = usize::try_from(asset_width * asset_height * 4).unwrap();
        let (first, id) = install_image(
            owner,
            asset_width,
            asset_height,
            11,
            255,
            ImageSource::Element,
        );
        let normal = fixture(dpr, 0, owner, id, false, true);
        let initial = checked(&mut renderer, &mut catalog, &normal, &first, pixels);
        assert_eq!(initial.dirty_tiles, initial.total_tiles);
        assert_eq!(initial.asset_uploads, 1);
        assert_eq!(initial.asset_upload_bytes, asset_bytes);
        assert_eq!(initial.resident_asset_bytes, asset_bytes);
        let unchanged = checked(&mut renderer, &mut catalog, &normal, &first, pixels);
        assert_eq!(unchanged.dirty_tiles, 0);
        assert_eq!(unchanged.geometry_bytes, 0);
        assert_eq!(unchanged.asset_uploads, 0);
        assert_eq!(unchanged.asset_upload_bytes, 0);
        let moved = fixture(dpr, 0, owner, id, true, true);
        let moved_stats = checked(&mut renderer, &mut catalog, &moved, &first, pixels);
        assert!(moved_stats.dirty_tiles > 0 && moved_stats.dirty_tiles < moved_stats.total_tiles);
        assert_eq!(moved_stats.asset_uploads, 0);
        assert_eq!(moved_stats.asset_upload_bytes, 0);
        assert_eq!(moved_stats.evicted_assets, 0);
        let resized = fixture(dpr, 1, owner, id, true, true);
        let resized_stats = checked(&mut renderer, &mut catalog, &resized, &first, pixels);
        assert_eq!(resized_stats.dirty_tiles, resized_stats.total_tiles);
        assert_eq!(resized_stats.asset_uploads, 0);
        assert_eq!(resized_stats.asset_upload_bytes, 0);
        let (replacement, same_id) = install_image(
            owner,
            asset_width,
            asset_height,
            97,
            255,
            ImageSource::Element,
        );
        assert_eq!(same_id, id);
        let replaced = checked(&mut renderer, &mut catalog, &resized, &replacement, pixels);
        assert_eq!(replaced.asset_uploads, 1);
        assert_eq!(replaced.asset_upload_bytes, asset_bytes);
        assert_eq!(replaced.evicted_assets, 1);
        assert_eq!(replaced.resident_asset_bytes, asset_bytes);
        let removed = fixture(dpr, 1, owner, id, true, false);
        let removal = checked(&mut renderer, &mut catalog, &removed, &replacement, pixels);
        assert_eq!(removal.asset_uploads, 0);
        assert_eq!(removal.asset_upload_bytes, 0);
        assert_eq!(removal.evicted_assets, 1);
        assert_eq!(removal.resident_asset_bytes, 0);
        let restored = checked(&mut renderer, &mut catalog, &resized, &replacement, pixels);
        assert_eq!(restored.asset_uploads, 1);
        assert_eq!(restored.asset_upload_bytes, asset_bytes);
    }

    #[test]
    #[ignore = "requires an actual wgpu adapter"]
    fn resident_images_and_rect_clips_match_cpu_reference_and_cache_generation() {
        let (device, queue) = device();
        let mut pixels = 0;
        for dpr in [1, 2] {
            exercise_dpr(&device, &queue, dpr, &mut pixels);
        }
        assert_eq!(pixels, 1_161_903);
        eprintln!(
            "GPU_IMAGE_PASS {pixels} exact pixels across 14 frames, DPR1/2, asset generations, clips and dirty replay"
        );
    }
}
