//! Direct ordered, scissored rectangle raster on a resident texture.
//!
//! No CPU viewport bitmap is constructed or uploaded by this renderer. The
//! caller owns the device epoch through the lifetime of this prototype.

use super::{OpaqueRect, OpaqueScenePlan, PixelRect};

const INSTANCE_BYTES: usize = 20;
const SHADER: &str = r"
struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) color: vec4<f32>,
};
@vertex
fn vs_main(@builtin(vertex_index) i: u32,
           @location(0) bounds: vec4<f32>,
           @location(1) color: vec4<f32>) -> Out {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(0, 0), vec2<f32>(1, 0), vec2<f32>(0, 1),
        vec2<f32>(0, 1), vec2<f32>(1, 0), vec2<f32>(1, 1));
    let point = mix(bounds.xy, bounds.zw, corners[i]);
    var out: Out;
    out.position = vec4<f32>(point, 0, 1);
    out.color = color;
    return out;
}
@fragment
fn fs_main(input: Out) -> @location(0) vec4<f32> {
    return input.color;
}
";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DrawStats {
    dirty_tiles: usize,
    total_tiles: usize,
    draw_calls: usize,
    geometry_bytes: usize,
    cpu_viewport_upload_bytes: usize,
}

struct ResidentOpaque<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    texture: Option<wgpu::Texture>,
    previous: Option<OpaqueScenePlan>,
}

impl<'a> ResidentOpaque<'a> {
    fn new(device: &'a wgpu::Device, queue: &'a wgpu::Queue) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rENDER direct opaque rectangle shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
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
        ];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rENDER direct opaque rectangle pipeline"),
            layout: None,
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
        });
        Self {
            device,
            queue,
            pipeline,
            texture: None,
            previous: None,
        }
    }

    fn render(&mut self, plan: &OpaqueScenePlan) -> Result<DrawStats, String> {
        let limits = self.device.limits();
        if plan.width > limits.max_texture_dimension_2d
            || plan.height > limits.max_texture_dimension_2d
        {
            return Err("opaque viewport exceeds GPU dimension limits".to_owned());
        }
        let recreate = self
            .previous
            .as_ref()
            .is_none_or(|old| old.width != plan.width || old.height != plan.height);
        let dirty = plan.dirty_indices(if recreate {
            None
        } else {
            self.previous.as_ref()
        });
        let mut stats = DrawStats {
            dirty_tiles: dirty.len(),
            total_tiles: plan.tiles.len(),
            ..DrawStats::default()
        };
        if dirty.is_empty() {
            return Ok(stats);
        }
        // One instance buffer for every dirty tile, one draw range per tile.
        // Replay a tile's background followed by its original paint order.
        let (bytes, ranges) = instance_batch(plan, &dirty)?;
        let size =
            u64::try_from(bytes.len()).map_err(|_| "opaque geometry size overflow".to_owned())?;
        if size > limits.max_buffer_size {
            return Err("opaque geometry exceeds GPU buffer size limits".to_owned());
        }
        if recreate {
            self.texture = Some(create_resident_texture(self.device, plan));
        }
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| "missing resident texture".to_owned())?;
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let instances = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rENDER opaque dirty tile rectangle instances"),
            size,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&instances, 0, &bytes);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rENDER resident opaque tile encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rENDER resident opaque tile pass"),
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
            for (tile, range) in dirty.into_iter().zip(ranges) {
                let PixelRect {
                    left,
                    top,
                    right,
                    bottom,
                } = plan.tiles[tile].bounds;
                pass.set_scissor_rect(left, top, right - left, bottom - top);
                pass.draw(0..6, range);
                stats.draw_calls += 1;
            }
        }
        self.queue.submit(Some(encoder.finish()));
        self.previous = Some(plan.clone());
        stats.geometry_bytes = bytes.len();
        // The only upload above is instance geometry, never viewport pixels.
        Ok(stats)
    }
}

fn create_resident_texture(device: &wgpu::Device, plan: &OpaqueScenePlan) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rENDER persistent opaque tile texture"),
        size: wgpu::Extent3d {
            width: plan.width,
            height: plan.height,
            depth_or_array_layers: 1,
        },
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

type DrawRanges = Vec<std::ops::Range<u32>>;

fn instance_batch(
    plan: &OpaqueScenePlan,
    dirty: &[usize],
) -> Result<(Vec<u8>, DrawRanges), String> {
    let mut bytes = Vec::new();
    let mut ranges = Vec::with_capacity(dirty.len());
    for &index in dirty {
        let begin = u32::try_from(bytes.len() / INSTANCE_BYTES)
            .map_err(|_| "opaque instance count overflow".to_owned())?;
        let tile = &plan.tiles[index];
        append_instance(
            &mut bytes,
            OpaqueRect {
                bounds: tile.bounds,
                rgba: plan.background,
            },
            plan.width,
            plan.height,
        );
        for &command in &tile.commands {
            append_instance(&mut bytes, command, plan.width, plan.height);
        }
        let end = u32::try_from(bytes.len() / INSTANCE_BYTES)
            .map_err(|_| "opaque instance count overflow".to_owned())?;
        ranges.push(begin..end);
    }
    Ok((bytes, ranges))
}

/// Physical integer coordinates are bounded to 4096; conversions are exactly
/// representable before normalization. Pixel centers remain safely away from
/// the integer edges at these viewport sizes.
#[allow(
    clippy::cast_precision_loss,
    reason = "bounded integer device coordinates"
)]
fn append_instance(bytes: &mut Vec<u8>, command: OpaqueRect, width: u32, height: u32) {
    let x = |pixel: u32| (pixel as f32 / width as f32) * 2.0 - 1.0;
    let y = |pixel: u32| 1.0 - (pixel as f32 / height as f32) * 2.0;
    for edge in [
        x(command.bounds.left),
        y(command.bounds.top),
        x(command.bounds.right),
        y(command.bounds.bottom),
    ] {
        bytes.extend_from_slice(&edge.to_le_bytes());
    }
    bytes.extend_from_slice(&command.rgba);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::tests::{item, list};
    use render_core::layout::PhysicalRect;
    use render_core::paint::{Color, CpuRasterizer, DisplayList, NoGlyphMasks};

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
        .expect("GPU_OPAQUE_UNAVAILABLE: no compatible wgpu adapter");
        let info = adapter.get_info();
        eprintln!(
            "GPU_OPAQUE_ADAPTER name={} backend={:?} type={:?}",
            info.name, info.backend, info.device_type
        );
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .expect("GPU_OPAQUE_UNAVAILABLE: no usable wgpu device")
    }

    fn assert_cpu_pixels(renderer: &ResidentOpaque<'_>, list: &DisplayList, background: Color) {
        let expected = CpuRasterizer.rasterize(list, background, &NoGlyphMasks);
        assert_eq!(expected.diagnostics, []);
        let width = expected.surface.width();
        let height = expected.surface.height();
        let row_bytes = (width * 4).next_multiple_of(256);
        let readback = renderer.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("direct opaque tile pixel readback"),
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
            .expect("GPU opaque readback poll");
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("GPU opaque readback callback")
            .expect("map opaque GPU pixels");
        let actual = slice.get_mapped_range().expect("mapped opaque GPU pixels");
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

    fn render_checked(
        renderer: &mut ResidentOpaque<'_>,
        display: &DisplayList,
        background: Color,
    ) -> DrawStats {
        let plan = OpaqueScenePlan::lower(display, background).expect("fixture eligible");
        let stats = renderer.render(&plan).expect("direct GPU render");
        assert_eq!(stats.cpu_viewport_upload_bytes, 0);
        assert_eq!(stats.draw_calls, stats.dirty_tiles);
        assert_cpu_pixels(renderer, display, background);
        eprintln!("GPU_OPAQUE_DRAW {stats:?}");
        stats
    }

    #[test]
    fn batch_uploads_only_dirty_tile_geometry_in_order() {
        let rect = item(PhysicalRect::new(125.0, 0.0, 8.0, 2.0), Color::BLACK, 0);
        let plan = OpaqueScenePlan::lower(&list(257.0, 129.0, vec![rect]), Color::WHITE).unwrap();
        let (bytes, ranges) = instance_batch(&plan, &[1, 5]).unwrap();
        // Tile 1 replays background + intersecting command; tile 5 only background.
        assert_eq!(ranges, vec![0..2, 2..3]);
        assert_eq!(bytes.len(), 3 * INSTANCE_BYTES);
        assert_eq!(&bytes[16..20], &[255, 255, 255, 255]);
        assert_eq!(&bytes[36..40], &[0, 0, 0, 255]);
        assert_eq!(&bytes[56..60], &[255, 255, 255, 255]);
    }

    #[test]
    #[ignore = "requires an actual wgpu adapter"]
    fn resident_opaque_tiles_match_cpu_reference_and_replay_only_damage() {
        let (device, queue) = device();
        let mut renderer = ResidentOpaque::new(&device, &queue);
        let red = Color::rgb(231, 19, 77);
        let blue = Color::rgb(7, 117, 211);
        let white = Color::WHITE;
        let small = list(
            65.0,
            3.0,
            vec![
                item(PhysicalRect::new(0.0, 0.0, 29.0, 2.0), red, 0),
                item(PhysicalRect::new(20.0, 1.0, 50.0, 3.0), blue, 1),
            ],
        );
        let stats = render_checked(&mut renderer, &small, white);
        assert_eq!(stats.dirty_tiles, 1);
        assert_eq!(stats.geometry_bytes, INSTANCE_BYTES * 3);
        let unchanged = render_checked(&mut renderer, &small, white);
        assert_eq!(unchanged.dirty_tiles, 0);
        assert_eq!(unchanged.geometry_bytes, 0);
        for dpr in [1u8, 2] {
            let scale = f32::from(dpr);
            let seam = item(PhysicalRect::new(120.0, 110.0, 20.0, 19.0), red, 0);
            let overlay = item(PhysicalRect::new(128.0, 115.0, 5.0, 4.0), blue, 1);
            let base = list(257.0, 129.0, vec![seam.clone(), overlay]).scaled(scale);
            let initial = render_checked(&mut renderer, &base, white);
            let expected_tiles = if dpr == 1 { 6 } else { 15 };
            assert_eq!(initial.total_tiles, expected_tiles);
            assert_eq!(initial.dirty_tiles, expected_tiles);
            let moved = list(
                257.0,
                129.0,
                vec![
                    seam.clone(),
                    item(PhysicalRect::new(145.0, 116.0, 4.0, 4.0), blue, 1),
                ],
            )
            .scaled(scale);
            let changed = render_checked(&mut renderer, &moved, white);
            assert_eq!(changed.dirty_tiles, 1);
            assert_eq!(changed.geometry_bytes, INSTANCE_BYTES * 3);
            let removed = list(257.0, 129.0, vec![seam]).scaled(scale);
            let removal = render_checked(&mut renderer, &removed, white);
            assert_eq!(removal.dirty_tiles, 1);
            assert_eq!(removal.geometry_bytes, INSTANCE_BYTES * 2);
            let unchanged = render_checked(&mut renderer, &removed, white);
            assert_eq!(unchanged.geometry_bytes, 0);
            assert_eq!(unchanged.dirty_tiles, 0);
            let recolored = render_checked(&mut renderer, &removed, Color::rgb(8, 42, 93));
            assert_eq!(recolored.dirty_tiles, recolored.total_tiles);
        }
        eprintln!(
            "GPU_OPAQUE_PASS exact resident tile pixels and damage across 65x3, 257x129, DPR1/2"
        );
    }
}
