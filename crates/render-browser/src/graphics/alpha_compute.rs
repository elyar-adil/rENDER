//! Test-only ordered integer source-over compute on a resident `RGBA8Uint` texture.
//! All sources have full pixel coverage over an opaque backdrop. No floating
//! point blend, CPU viewport upload or production presentation is involved.

use super::{
    Ineligible, MAX_COMMANDS, MAX_PIXEL_COUNT, MAX_TILE_REFS, PixelRect, TILE_EDGE,
    clip_to_viewport, to_rgba, viewport_axis,
};
use render_core::paint::{Color, DisplayCommand, DisplayList};

const MAX_TILE_COMMANDS: usize = 4096;
// Whole-scene conservative bound: tile pixels times (1 + ordered commands).
// Applied incrementally during lowering, before any GPU resource work.
const MAX_PIXEL_WORK: u64 = 64 * 1024 * 1024;
const TILE_BYTES: usize = 7 * 4;
const COMMAND_BYTES: usize = 5 * 4;
const WORKGROUP_EDGE: u32 = 8;

const SHADER: &str = r"
@group(0) @binding(0) var<storage, read> tiles: array<u32>;
@group(0) @binding(1) var<storage, read> rects: array<u32>;
@group(0) @binding(2) var output_texture: texture_storage_2d<rgba8uint, write>;

fn channels(packed: u32) -> vec4<u32> {
    return vec4<u32>(packed & 255u, (packed >> 8u) & 255u,
                     (packed >> 16u) & 255u, packed >> 24u);
}

@compute @workgroup_size(8, 8, 1)
fn replay(@builtin(global_invocation_id) id: vec3<u32>) {
    let t = id.z * 7u;
    let x = tiles[t] + id.x;
    let y = tiles[t + 1u] + id.y;
    if x >= tiles[t + 2u] || y >= tiles[t + 3u] {
        return;
    }
    let first = tiles[t + 4u];
    let count = tiles[t + 5u];
    var rgb = channels(tiles[t + 6u]).rgb;
    for (var i = 0u; i < count; i += 1u) {
        let r = (first + i) * 5u;
        if x >= rects[r] && y >= rects[r + 1u] &&
           x < rects[r + 2u] && y < rects[r + 3u] {
            let src = channels(rects[r + 4u]);
            // Exact bounded integer rounding after EACH source, not once at end.
            rgb = (src.rgb * src.a + rgb * (255u - src.a) + vec3<u32>(127u)) /
                  vec3<u32>(255u);
        }
    }
    textureStore(output_texture, vec2<i32>(i32(x), i32(y)), vec4<u32>(rgb, 255u));
}
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AlphaRect {
    bounds: PixelRect,
    rgba: [u8; 4],
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AlphaTile {
    bounds: PixelRect,
    commands: Vec<AlphaRect>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AlphaPlan {
    width: u32,
    height: u32,
    background: [u8; 4],
    tiles: Vec<AlphaTile>,
}

fn area(bounds: PixelRect) -> u64 {
    u64::from(bounds.right - bounds.left) * u64::from(bounds.bottom - bounds.top)
}

impl AlphaPlan {
    fn lower(list: &DisplayList, background: Color) -> Result<Self, Ineligible> {
        let width = viewport_axis(list.viewport.width).ok_or(Ineligible::Viewport)?;
        let height = viewport_axis(list.viewport.height).ok_or(Ineligible::Viewport)?;
        let mut work = u64::from(width) * u64::from(height);
        if work > MAX_PIXEL_COUNT || list.items().len() > MAX_COMMANDS {
            return Err(Ineligible::Budget);
        }
        if background.alpha != u8::MAX {
            return Err(Ineligible::Background);
        }
        let columns = width.div_ceil(TILE_EDGE);
        let rows = height.div_ceil(TILE_EDGE);
        let mut tiles = Vec::new();
        for row in 0..rows {
            for col in 0..columns {
                let left = col * TILE_EDGE;
                let top = row * TILE_EDGE;
                tiles.push(AlphaTile {
                    bounds: PixelRect {
                        left,
                        top,
                        right: (left + TILE_EDGE).min(width),
                        bottom: (top + TILE_EDGE).min(height),
                    },
                    commands: Vec::new(),
                });
            }
        }
        let space = list.items().first().map(|item| item.coordinate_space);
        let mut refs = 0usize;
        for item in list.items() {
            if Some(item.coordinate_space) != space {
                return Err(Ineligible::CoordinateSpace);
            }
            let DisplayCommand::SolidRect { rect, color } = &item.command else {
                return Err(Ineligible::UnsupportedCommand);
            };
            if item.bounds != *rect {
                return Err(Ineligible::Geometry);
            }
            let Some(bounds) = clip_to_viewport(*rect, width, height)? else {
                continue;
            };
            for row in bounds.top / TILE_EDGE..=(bounds.bottom - 1) / TILE_EDGE {
                for col in bounds.left / TILE_EDGE..=(bounds.right - 1) / TILE_EDGE {
                    let index =
                        usize::try_from(row * columns + col).map_err(|_| Ineligible::Budget)?;
                    let tile = &mut tiles[index];
                    refs = refs.checked_add(1).ok_or(Ineligible::Budget)?;
                    work = work
                        .checked_add(area(tile.bounds))
                        .ok_or(Ineligible::Budget)?;
                    if refs > MAX_TILE_REFS
                        || work > MAX_PIXEL_WORK
                        || tile.commands.len() >= MAX_TILE_COMMANDS
                    {
                        return Err(Ineligible::Budget);
                    }
                    tile.commands.push(AlphaRect {
                        bounds: bounds.intersect(tile.bounds).ok_or(Ineligible::Geometry)?,
                        rgba: to_rgba(*color),
                    });
                }
            }
        }
        Ok(Self {
            width,
            height,
            background: to_rgba(background),
            tiles,
        })
    }

    fn dirty_indices(&self, previous: Option<&Self>) -> Vec<usize> {
        let Some(previous) = previous.filter(|old| {
            old.width == self.width
                && old.height == self.height
                && old.background == self.background
        }) else {
            return (0..self.tiles.len()).collect();
        };
        self.tiles
            .iter()
            .zip(&previous.tiles)
            .enumerate()
            .filter_map(|(index, (new, old))| (new != old).then_some(index))
            .collect()
    }
}

fn append_words(bytes: &mut Vec<u8>, words: &[u32]) {
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
}

fn bounds_words(bounds: PixelRect) -> [u32; 4] {
    [bounds.left, bounds.top, bounds.right, bounds.bottom]
}

struct Batch {
    tiles: Vec<u8>,
    commands: Vec<u8>,
    pixel_work: u64,
}

impl Batch {
    fn build(plan: &AlphaPlan, dirty: &[usize]) -> Result<Self, Ineligible> {
        let mut result = Self {
            tiles: Vec::new(),
            commands: Vec::new(),
            pixel_work: 0,
        };
        for &index in dirty {
            let tile = &plan.tiles[index];
            let first = u32::try_from(result.commands.len() / COMMAND_BYTES)
                .map_err(|_| Ineligible::Budget)?;
            let count = u32::try_from(tile.commands.len()).map_err(|_| Ineligible::Budget)?;
            let work = area(tile.bounds)
                .checked_mul(u64::from(count) + 1)
                .ok_or(Ineligible::Budget)?;
            result.pixel_work = result
                .pixel_work
                .checked_add(work)
                .ok_or(Ineligible::Budget)?;
            if result.pixel_work > MAX_PIXEL_WORK {
                return Err(Ineligible::Budget);
            }
            append_words(&mut result.tiles, &bounds_words(tile.bounds));
            append_words(
                &mut result.tiles,
                &[first, count, u32::from_le_bytes(plan.background)],
            );
            for rect in &tile.commands {
                append_words(&mut result.commands, &bounds_words(rect.bounds));
                append_words(&mut result.commands, &[u32::from_le_bytes(rect.rgba)]);
            }
        }
        // Storage binding cannot have zero size. No shader reads this sentinel.
        if result.commands.is_empty() {
            result.commands.resize(COMMAND_BYTES, 0);
        }
        Ok(result)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stats {
    total_tiles: usize,
    dirty_tiles: usize,
    metadata_bytes: usize,
    command_bytes: usize,
    pixel_work: u64,
    cpu_viewport_upload_bytes: usize,
}

struct ResidentAlpha<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    texture: Option<wgpu::Texture>,
    previous: Option<AlphaPlan>,
}

fn storage_buffer(device: &wgpu::Device, queue: &wgpu::Queue, bytes: &[u8]) -> wgpu::Buffer {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rENDER alpha compute input"),
        size: u64::try_from(bytes.len()).expect("bounded storage length"),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&buffer, 0, bytes);
    buffer
}

impl<'a> ResidentAlpha<'a> {
    fn new(device: &'a wgpu::Device, queue: &'a wgpu::Queue) -> Result<Self, Ineligible> {
        let limits = device.limits();
        if limits.max_compute_workgroup_size_x < WORKGROUP_EDGE
            || limits.max_compute_workgroup_size_y < WORKGROUP_EDGE
            || limits.max_compute_workgroup_size_z < 1
            || limits.max_compute_invocations_per_workgroup < WORKGROUP_EDGE * WORKGROUP_EDGE
            || limits.max_storage_buffers_per_shader_stage < 2
            || limits.max_storage_textures_per_shader_stage < 1
            || limits.max_bind_groups < 1
            || limits.max_bindings_per_bind_group < 3
        {
            return Err(Ineligible::Budget);
        }
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rENDER exact alpha compute WGSL"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("rENDER exact alpha tile compute"),
            layout: None,
            module: &shader,
            entry_point: Some("replay"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        Ok(Self {
            device,
            queue,
            pipeline,
            texture: None,
            previous: None,
        })
    }

    fn render(&mut self, plan: &AlphaPlan) -> Result<Stats, Ineligible> {
        let limits = self.device.limits();
        if plan.width > limits.max_texture_dimension_2d
            || plan.height > limits.max_texture_dimension_2d
        {
            return Err(Ineligible::Budget);
        }
        let recreate = self
            .previous
            .as_ref()
            .is_none_or(|old| old.width != plan.width || old.height != plan.height);
        let dirty = plan.dirty_indices(self.previous.as_ref());
        let mut stats = Stats {
            total_tiles: plan.tiles.len(),
            dirty_tiles: dirty.len(),
            ..Stats::default()
        };
        if dirty.is_empty() {
            return Ok(stats);
        }
        let z = u32::try_from(dirty.len()).map_err(|_| Ineligible::Budget)?;
        let groups = TILE_EDGE.div_ceil(WORKGROUP_EDGE);
        if z > limits.max_compute_workgroups_per_dimension
            || groups > limits.max_compute_workgroups_per_dimension
        {
            return Err(Ineligible::Budget);
        }
        let batch = Batch::build(plan, &dirty)?;
        for bytes in [&batch.tiles, &batch.commands] {
            let len = u64::try_from(bytes.len()).map_err(|_| Ineligible::Budget)?;
            if len > limits.max_buffer_size || len > limits.max_storage_buffer_binding_size {
                return Err(Ineligible::Budget);
            }
        }
        // All host-side admission checks are complete before mutation or upload.
        if recreate {
            self.texture = Some(self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("rENDER persistent integer alpha texture"),
                size: wgpu::Extent3d {
                    width: plan.width,
                    height: plan.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Uint,
                usage: wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            }));
        }
        let view = self
            .texture
            .as_ref()
            .expect("resident texture")
            .create_view(&wgpu::TextureViewDescriptor::default());
        let tiles = storage_buffer(self.device, self.queue, &batch.tiles);
        let commands = storage_buffer(self.device, self.queue, &batch.commands);
        let layout = self.pipeline.get_bind_group_layout(0);
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rENDER alpha dirty tile inputs"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: tiles.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: commands.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
            ],
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(groups, groups, z);
        }
        self.queue.submit(Some(encoder.finish()));
        self.previous = Some(plan.clone());
        stats.metadata_bytes = batch.tiles.len();
        stats.command_bytes = batch.commands.len();
        stats.pixel_work = batch.pixel_work;
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    mod benchmark;

    use super::*;
    use crate::graphics::tests::{item, list};
    use render_core::layout::PhysicalRect;
    use render_core::paint::{
        ClipShape, CpuRasterizer, ImagePaint, ImageResourceId, NoGlyphMasks, PaintCoordinateSpace,
    };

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
        .expect("GPU_ALPHA_UNAVAILABLE: no compatible wgpu adapter");
        let info = adapter.get_info();
        eprintln!(
            "GPU_ALPHA_ADAPTER name={} backend={:?} type={:?}",
            info.name, info.backend, info.device_type
        );
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .expect("GPU_ALPHA_UNAVAILABLE: no usable wgpu device")
    }

    fn assert_cpu_pixels(renderer: &ResidentAlpha<'_>, list: &DisplayList, background: Color) {
        let expected = CpuRasterizer.rasterize(list, background, &NoGlyphMasks);
        assert_eq!(expected.diagnostics, []);
        let width = expected.surface.width();
        let height = expected.surface.height();
        let row_bytes = (width * 4).next_multiple_of(256);
        let readback = renderer.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("direct alpha tile pixel readback"),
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
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        renderer.queue.submit(Some(encoder.finish()));
        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            tx.send(result).expect("readback receiver");
        });
        renderer
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("GPU alpha readback poll");
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("GPU alpha readback callback")
            .expect("map alpha GPU pixels");
        let actual = slice.get_mapped_range().expect("mapped alpha GPU pixels");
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
    }

    fn checked(renderer: &mut ResidentAlpha<'_>, display: &DisplayList, color: Color) -> Stats {
        let plan = AlphaPlan::lower(display, color).expect("eligible alpha fixture");
        let stats = renderer.render(&plan).expect("integer compute replay");
        assert_eq!(stats.cpu_viewport_upload_bytes, 0);
        assert!(stats.pixel_work <= MAX_PIXEL_WORK);
        assert_cpu_pixels(renderer, display, color);
        eprintln!("GPU_ALPHA_DRAW {stats:?}");
        stats
    }

    #[test]
    fn alpha_plan_rejects_unproved_geometry_and_expensive_scenes() {
        let rect = PhysicalRect::new(0.0, 0.0, 4.0, 4.0);
        let solid = item(rect, Color::rgba(1, 2, 3, 128), 0);
        assert_eq!(
            AlphaPlan::lower(&list(9.0, 9.0, vec![solid.clone()]), Color::TRANSPARENT),
            Err(Ineligible::Background)
        );
        let fractional = item(PhysicalRect::new(0.5, 0.0, 4.0, 4.0), Color::BLACK, 0);
        assert_eq!(
            AlphaPlan::lower(&list(9.0, 9.0, vec![fractional]), Color::WHITE),
            Err(Ineligible::Geometry)
        );
        let mut viewport = solid.clone();
        viewport.coordinate_space = PaintCoordinateSpace::Viewport;
        assert_eq!(
            AlphaPlan::lower(&list(9.0, 9.0, vec![solid.clone(), viewport]), Color::WHITE),
            Err(Ineligible::CoordinateSpace)
        );
        #[allow(
            clippy::default_trait_access,
            reason = "the CornerRadii type is not re-exported"
        )]
        let rounded_clip = DisplayCommand::PushClip(ClipShape::RoundedRect {
            rect,
            radii: Default::default(),
        });
        for command in [
            DisplayCommand::PushClip(ClipShape::Rect(rect)),
            rounded_clip,
            DisplayCommand::Image(ImagePaint {
                resource: ImageResourceId(1),
                source: rect,
                destination: rect,
                interpolate: false,
                content_revision: None,
            }),
            DisplayCommand::PopTransform,
            DisplayCommand::PopStackingContext,
        ] {
            let mut bad = solid.clone();
            bad.command = command;
            assert_eq!(
                AlphaPlan::lower(&list(9.0, 9.0, vec![bad]), Color::WHITE),
                Err(Ineligible::UnsupportedCommand)
            );
        }
        assert_eq!(
            AlphaPlan::lower(
                &list(9.0, 9.0, vec![solid; MAX_TILE_COMMANDS + 1]),
                Color::WHITE
            ),
            Err(Ineligible::Budget)
        );
        let full = item(
            PhysicalRect::new(0.0, 0.0, 4096.0, 4096.0),
            Color::rgba(1, 2, 3, 128),
            0,
        );
        assert!(
            AlphaPlan::lower(&list(4096.0, 4096.0, vec![full.clone(); 3]), Color::WHITE).is_ok()
        );
        assert_eq!(
            AlphaPlan::lower(&list(4096.0, 4096.0, vec![full; 4]), Color::WHITE),
            Err(Ineligible::Budget)
        );
    }

    #[test]
    fn alpha_batch_is_ordered_and_encodes_only_dirty_tiles() {
        let rect = PhysicalRect::new(125.0, 0.0, 8.0, 2.0);
        let plan = AlphaPlan::lower(
            &list(
                257.0,
                129.0,
                vec![
                    item(rect, Color::rgba(1, 2, 3, 4), 0),
                    item(rect, Color::rgba(5, 6, 7, 8), 1),
                ],
            ),
            Color::WHITE,
        )
        .unwrap();
        let batch = Batch::build(&plan, &[1, 5]).unwrap();
        assert_eq!(batch.tiles.len(), 2 * TILE_BYTES);
        assert_eq!(batch.commands.len(), 2 * COMMAND_BYTES);
        assert_eq!(&batch.commands[16..20], &[1, 2, 3, 4]);
        assert_eq!(&batch.commands[36..40], &[5, 6, 7, 8]);
        assert_eq!(batch.pixel_work, 128 * 128 * 3 + 1);
        assert_eq!(&batch.tiles[16..24], &[0, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(&batch.tiles[44..52], &[2, 0, 0, 0, 0, 0, 0, 0]);
    }

    fn alpha_grid() -> DisplayList {
        // Exercise every source alpha with independently varied source and
        // destination channels; use a real CPU raster as the pixel oracle.
        let mut commands = Vec::new();
        for index in 0..256u32 {
            let channel = |value| u8::try_from(value % 256u32).unwrap();
            let rect = PhysicalRect::new(
                f32::from(channel(index % 16)),
                f32::from(channel(index / 16)),
                1.0,
                1.0,
            );
            commands.push(item(
                rect,
                Color::rgb(
                    channel(index * 71),
                    channel(index * 17 + 31),
                    channel(index * 113 + 213),
                ),
                index * 3,
            ));
            commands.push(item(
                rect,
                Color::rgba(
                    channel(index * 13 + 16),
                    channel(index * 43 + 73),
                    channel(index * 97 + 11),
                    channel(index),
                ),
                index * 3 + 1,
            ));
            commands.push(item(
                rect,
                Color::rgba(
                    channel(index * 29 + 255),
                    channel(index * 17 + 3),
                    channel(index * 59 + 72),
                    channel(index * 53 + 127),
                ),
                index * 3 + 2,
            ));
        }
        list(16.0, 16.0, commands)
    }

    #[test]
    #[ignore = "requires an actual wgpu adapter"]
    fn resident_alpha_compute_matches_cpu_pixels_order_damage_and_resize() {
        let (device, queue) = device();
        let mut renderer = ResidentAlpha::new(&device, &queue).expect("compute limits");
        let all_alpha = alpha_grid();
        assert_eq!(
            checked(&mut renderer, &all_alpha, Color::WHITE).dirty_tiles,
            1
        );
        for dpr in [1u8, 2] {
            let rect = PhysicalRect::new(120.0, 110.0, 20.0, 19.0);
            let red = item(rect, Color::rgba(231, 19, 77, 127), 0);
            let blue = item(
                PhysicalRect::new(128.0, 115.0, 5.0, 4.0),
                Color::rgba(7, 117, 211, 128),
                1,
            );
            let zero = item(rect, Color::rgba(12, 34, 56, 0), 2);
            let solid = item(PhysicalRect::new(127.0, 127.0, 6.0, 3.0), Color::BLACK, 3);
            let scale = f32::from(dpr);
            let scene = |commands| list(257.0, 129.0, commands).scaled(scale);
            let a = scene(vec![zero.clone(), red.clone(), blue.clone(), solid.clone()]);
            let initial = checked(&mut renderer, &a, Color::WHITE);
            assert_eq!(initial.total_tiles, if dpr == 1 { 6 } else { 15 });
            assert_eq!(initial.dirty_tiles, initial.total_tiles);
            let unchanged = checked(&mut renderer, &a, Color::WHITE);
            assert_eq!(unchanged.dirty_tiles, 0);
            assert_eq!(unchanged.metadata_bytes + unchanged.command_bytes, 0);
            let reordered = scene(vec![zero.clone(), blue, red.clone(), solid.clone()]);
            assert_eq!(
                checked(&mut renderer, &reordered, Color::WHITE).dirty_tiles,
                1
            );
            let moved = scene(vec![
                zero,
                red.clone(),
                item(
                    PhysicalRect::new(145.0, 116.0, 4.0, 4.0),
                    Color::rgba(7, 117, 211, 128),
                    1,
                ),
                solid,
            ]);
            assert_eq!(checked(&mut renderer, &moved, Color::WHITE).dirty_tiles, 1);
            let removed = scene(vec![red]);
            assert!(checked(&mut renderer, &removed, Color::WHITE).dirty_tiles > 0);
            let recolored = checked(&mut renderer, &removed, Color::rgb(8, 42, 93));
            assert_eq!(recolored.dirty_tiles, recolored.total_tiles);
            let empty = scene(vec![]);
            assert!(checked(&mut renderer, &empty, Color::rgb(8, 42, 93)).dirty_tiles > 0);
        }
        eprintln!("GPU_ALPHA_COMPUTE_PASS exact resident pixels and damage, DPR1/2");
    }
}
