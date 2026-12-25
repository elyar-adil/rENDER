//! Deliberately ignored, bounded microbenchmark. The timings are valid only
//! for the logged adapter and this same-host synthetic primitive workload.
//! No window/compositor presentation, browser navigation, physical GPU, Skia
//! or Chrome comparison is measured here. Readback is outside all timings.

mod skia_export;
mod uniform_bench;

use super::super::reuse::{DeviceEpoch, ResidentReuse, ReuseStats};
use super::*;
use render_core::layout::PhysicalPoint;
use render_core::paint::{NoRasterCancellation, PaintScene, RasterRequest, RetainedFrame};
use std::sync::Arc;
use std::time::Instant;

const WARMUP: usize = 3;
const SAMPLES: usize = 21;

#[derive(Clone, Copy, Debug)]
enum Case {
    Sparse,
    Overlap,
}

#[derive(Clone, Copy, Debug)]
enum Path {
    CpuFull,
    CpuRetained,
    CpuUnchanged,
    ComputeFresh,
    ComputeDirty,
    ComputeRepairDirty,
    ComputeReuseDirty,
    ComputeUnchanged,
}

impl Path {
    const ALL: [Self; 8] = [
        Self::CpuFull,
        Self::CpuRetained,
        Self::CpuUnchanged,
        Self::ComputeFresh,
        Self::ComputeDirty,
        Self::ComputeRepairDirty,
        Self::ComputeReuseDirty,
        Self::ComputeUnchanged,
    ];
}

#[derive(Debug)]
struct Sample {
    ns: u128,
    compute: Option<Stats>,
    reuse: Option<ReuseStats>,
}

fn fixture(width: u16, height: u16, case: Case, changed: bool) -> DisplayList {
    let mut items = Vec::new();
    let mut push = |rect, color| {
        let ordinal = u32::try_from(items.len()).unwrap();
        items.push(item(rect, color, ordinal));
    };
    match case {
        Case::Sparse => {
            for row in 0..height.div_ceil(128) {
                for col in 0..width.div_ceil(128) {
                    let x = f32::from(col * 128);
                    let y = f32::from(row * 128);
                    push(
                        PhysicalRect::new(x + 8.0, y + 8.0, 112.0, 112.0),
                        Color::rgb(24, 45, 80),
                    );
                    push(
                        PhysicalRect::new(x + 12.0, y + 12.0, 100.0, 90.0),
                        Color::rgba(64, 126, 219, 96),
                    );
                    push(
                        PhysicalRect::new(x + 32.0, y + 32.0, 64.0, 64.0),
                        Color::rgba(211, 187, 25, 128),
                    );
                }
            }
        }
        Case::Overlap => {
            for i in 0..8u8 {
                push(
                    PhysicalRect::new(0.0, 0.0, f32::from(width), f32::from(height)),
                    Color::rgba(13 * i + 17, 23 * i + 31, 27 * i + 7, 21 * i + 80),
                );
            }
        }
    }
    let color = if changed {
        Color::rgba(210, 5, 79, 173)
    } else {
        Color::rgba(16, 207, 143, 173)
    };
    // Both states deliberately share the exact same item ID and bounds.
    // Changing only this overlay changes precisely one physical tile.
    push(PhysicalRect::new(36.0, 42.0, 20.0, 24.0), color);
    list(f32::from(width), f32::from(height), items)
}

fn complete(renderer: &mut ResidentAlpha<'_>, display: &DisplayList) -> Stats {
    let plan = AlphaPlan::lower(display, Color::WHITE).expect("bounded benchmark");
    let stats = renderer.render(&plan).expect("compute benchmark submit");
    // Submission returns asynchronously. The timing boundary is completion,
    // not command enqueue, and includes plan lowering and metadata upload.
    renderer
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("compute benchmark completion");
    assert_eq!(stats.cpu_viewport_upload_bytes, 0);
    stats
}

fn retained_seed(display: &Arc<DisplayList>) -> RetainedFrame {
    let scene = PaintScene::from_shared_display_list(Arc::clone(display));
    assert!(scene.is_tile_safe());
    let previous = CpuRasterizer.rasterize(display, Color::WHITE, &NoGlyphMasks);
    assert_eq!(previous.diagnostics, []);
    RetainedFrame::new(
        scene,
        PhysicalPoint::default(),
        Color::WHITE,
        previous.surface,
    )
}

fn retained_step(
    display: &Arc<DisplayList>,
    retained: &RetainedFrame,
    unchanged: bool,
) -> (RetainedFrame, u128) {
    let start = Instant::now();
    let scene = PaintScene::from_shared_display_list(Arc::clone(display));
    let damage = scene.damage_from(retained.scene());
    let output = CpuRasterizer
        .rasterize_request(
            RasterRequest::new(&scene, Color::WHITE, &NoGlyphMasks)
                .with_retained_damage(retained, &damage),
            &NoRasterCancellation,
        )
        .expect("existing retained CPU path");
    let diagnostics = output.diagnostics;
    let frame = RetainedFrame::new(
        scene,
        PhysicalPoint::default(),
        Color::WHITE,
        output.surface,
    );
    let ns = start.elapsed().as_nanos();
    assert!(!damage.is_full_repaint());
    assert_eq!(damage.is_empty(), unchanged);
    assert_eq!(diagnostics, []);
    (frame, ns)
}

fn compute_step(
    renderer: &mut ResidentAlpha<'_>,
    display: &DisplayList,
    path: Path,
    validate: bool,
) -> Sample {
    if matches!(path, Path::ComputeFresh) {
        // Device and pipeline remain warm. This measures a fresh texture,
        // including creation, not an adapter/driver cold-start.
        renderer.previous = None;
        renderer.texture = None;
    }
    let start = Instant::now();
    let stats = if matches!(path, Path::ComputeRepairDirty) {
        let plan = AlphaPlan::lower(display, Color::WHITE).expect("bounded repair benchmark");
        let stats = renderer
            .render_repairs(&plan)
            .expect("repair benchmark submit");
        renderer
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("repair benchmark completion");
        stats
    } else {
        complete(renderer, display)
    };
    let ns = start.elapsed().as_nanos();
    assert_eq!(stats.cpu_viewport_upload_bytes, 0);
    match path {
        Path::ComputeFresh => assert_eq!(stats.dirty_tiles, stats.total_tiles),
        Path::ComputeDirty => {
            assert_eq!(stats.dirty_tiles, 1);
            assert_eq!(stats.dirty_pixels, 128 * 128);
            assert_eq!(stats.dispatch_invocations, 128 * 128);
        }
        Path::ComputeRepairDirty => {
            assert_eq!(stats.dirty_tiles, 1);
            assert_eq!(stats.dirty_pixels, 480);
            assert_eq!(stats.dispatch_invocations, 576);
        }
        Path::ComputeUnchanged => {
            assert_eq!(stats.dirty_tiles, 0);
            assert_eq!(stats.metadata_bytes + stats.command_bytes, 0);
            assert_eq!(stats.pixel_work, 0);
            assert_eq!(stats.dirty_pixels, 0);
            assert_eq!(stats.dispatch_invocations, 0);
        }
        Path::CpuFull | Path::CpuRetained | Path::CpuUnchanged | Path::ComputeReuseDirty => {
            unreachable!()
        }
    }
    if validate {
        assert_cpu_pixels(renderer, display, Color::WHITE);
    }
    Sample {
        ns,
        compute: Some(stats),
        reuse: None,
    }
}

fn reuse_step(renderer: &mut ResidentReuse<'_>, display: &DisplayList, validate: bool) -> Sample {
    let start = Instant::now();
    let plan = AlphaPlan::lower(display, Color::WHITE).expect("bounded reuse benchmark");
    // The resident reuse path completes submission before returning stats.
    let stats = renderer.render(&plan).expect("resident reuse completion");
    let ns = start.elapsed().as_nanos();
    assert_eq!(stats.draw.dirty_tiles, 1);
    assert_eq!(stats.draw.dirty_pixels, 480);
    assert_eq!(stats.draw.dispatch_invocations, 576);
    assert_eq!(stats.draw.cpu_viewport_upload_bytes, 0);
    assert_eq!(
        stats.upload_bytes,
        stats.draw.metadata_bytes + stats.draw.command_bytes
    );
    assert_eq!(stats.buffer_allocations + stats.bind_group_builds, 0);
    assert!(!stats.texture_recreated);
    if validate {
        assert_cpu_pixels(&renderer.base, display, Color::WHITE);
    }
    Sample {
        ns,
        compute: Some(stats.draw),
        reuse: Some(stats),
    }
}

fn print_samples(case: Case, width: u16, height: u16, path: Path, samples: &[Sample]) {
    assert_eq!(samples.len(), SAMPLES);
    let mut sorted: Vec<u128> = samples.iter().map(|sample| sample.ns).collect();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    let p95 = sorted[(sorted.len() * 95).div_ceil(100) - 1];
    eprintln!(
        "GPU_ALPHA_BENCH case={case:?} width={width} height={height} path={path:?} samples={} median_ns={median} p95_ns={p95}",
        samples.len()
    );
    for (index, sample) in samples.iter().enumerate() {
        eprintln!(
            "GPU_ALPHA_BENCH_SAMPLE case={case:?} width={width} height={height} path={path:?} index={index} ns={} compute={:?} reuse={:?}",
            sample.ns, sample.compute, sample.reuse
        );
    }
}

struct Comparators<'a> {
    fresh: ResidentAlpha<'a>,
    dirty: ResidentAlpha<'a>,
    repair_dirty: ResidentAlpha<'a>,
    reuse_dirty: ResidentReuse<'a>,
    unchanged: ResidentAlpha<'a>,
    retained: RetainedFrame,
    retained_unchanged: RetainedFrame,
}

impl<'a> Comparators<'a> {
    fn new(epoch: &'a DeviceEpoch, a: &Arc<DisplayList>) -> Self {
        let make =
            || ResidentAlpha::new(&epoch.device, &epoch.queue).expect("compute requirements");
        let mut result = Self {
            fresh: make(),
            dirty: make(),
            repair_dirty: make(),
            reuse_dirty: ResidentReuse::new(epoch).expect("reuse epoch"),
            unchanged: make(),
            retained: retained_seed(a),
            retained_unchanged: retained_seed(a),
        };
        let dirty = complete(&mut result.dirty, a);
        let unchanged = complete(&mut result.unchanged, a);
        let repair = complete(&mut result.repair_dirty, a);
        let reuse = result
            .reuse_dirty
            .render(&AlphaPlan::lower(a, Color::WHITE).unwrap())
            .expect("seed reusable resources");
        assert_eq!(reuse.draw.dirty_tiles, reuse.draw.total_tiles);
        assert_eq!(dirty.dirty_tiles, dirty.total_tiles);
        assert_eq!(repair.dirty_tiles, repair.total_tiles);
        assert_eq!(unchanged.dirty_tiles, unchanged.total_tiles);
        result
    }

    fn step(
        &mut self,
        path: Path,
        display: &Arc<DisplayList>,
        unchanged: &Arc<DisplayList>,
        expected: &[Color],
        validate: bool,
    ) -> Sample {
        match path {
            Path::CpuFull => {
                let start = Instant::now();
                let output = CpuRasterizer.rasterize(display, Color::WHITE, &NoGlyphMasks);
                let ns = start.elapsed().as_nanos();
                assert_eq!(output.diagnostics, []);
                assert_eq!(output.surface.pixels(), expected);
                Sample {
                    ns,
                    compute: None,
                    reuse: None,
                }
            }
            Path::CpuRetained => {
                let (retained, ns) = retained_step(display, &self.retained, false);
                assert_eq!(retained.surface().pixels(), expected);
                self.retained = retained;
                Sample {
                    ns,
                    compute: None,
                    reuse: None,
                }
            }
            Path::CpuUnchanged => {
                let (retained, ns) = retained_step(unchanged, &self.retained_unchanged, true);
                assert_eq!(
                    retained.surface().pixels(),
                    self.retained_unchanged.surface().pixels()
                );
                self.retained_unchanged = retained;
                Sample {
                    ns,
                    compute: None,
                    reuse: None,
                }
            }
            Path::ComputeFresh => compute_step(&mut self.fresh, display, path, validate),
            Path::ComputeDirty => compute_step(&mut self.dirty, display, path, validate),
            Path::ComputeRepairDirty => {
                compute_step(&mut self.repair_dirty, display, path, validate)
            }
            Path::ComputeReuseDirty => reuse_step(&mut self.reuse_dirty, display, validate),
            Path::ComputeUnchanged => compute_step(&mut self.unchanged, unchanged, path, validate),
        }
    }
}

fn benchmark_case(epoch: &DeviceEpoch, width: u16, height: u16, case: Case) {
    let a = Arc::new(fixture(width, height, case, false));
    let b = Arc::new(fixture(width, height, case, true));
    let expected_a = CpuRasterizer.rasterize(&a, Color::WHITE, &NoGlyphMasks);
    let expected_b = CpuRasterizer.rasterize(&b, Color::WHITE, &NoGlyphMasks);
    assert_eq!(expected_a.diagnostics, []);
    assert_eq!(expected_b.diagnostics, []);
    assert_ne!(expected_a.surface.pixels(), expected_b.surface.pixels());
    let mut comparators = Comparators::new(epoch, &a);
    let mut samples: [Vec<Sample>; Path::ALL.len()] = std::array::from_fn(|_| Vec::new());
    for iteration in 0..(WARMUP + SAMPLES) {
        let (display, expected) = if iteration.is_multiple_of(2) {
            (&b, expected_b.surface.pixels())
        } else {
            (&a, expected_a.surface.pixels())
        };
        // Rotate path order per iteration to reduce fixed-order bias. Each
        // comparator owns independent resident state for the same transition.
        for offset in 0..Path::ALL.len() {
            let index = (iteration + offset) % Path::ALL.len();
            let path = Path::ALL[index];
            let validate = iteration == 0 || iteration + 1 == WARMUP + SAMPLES;
            let sample = comparators.step(path, display, &a, expected, validate);
            if iteration >= WARMUP {
                samples[index].push(sample);
            }
        }
    }
    for (path, series) in Path::ALL.into_iter().zip(&samples) {
        print_samples(case, width, height, path, series);
    }
}

#[test]
#[ignore = "requires an actual wgpu adapter and optimized test build"]
fn bounded_direct_alpha_cpu_and_compute_benchmark() {
    let (device, queue) = device();
    let epoch = DeviceEpoch::new(device, queue);
    eprintln!(
        "GPU_ALPHA_BENCH_SCOPE synthetic primitive microbenchmark; logged adapter only; optimized hosted profile required; no presentation, readback in timing, Skia or Chrome comparison"
    );
    for (width, height) in [(640, 360), (1280, 720)] {
        for case in [Case::Sparse, Case::Overlap] {
            benchmark_case(&epoch, width, height, case);
        }
    }
    eprintln!(
        "GPU_ALPHA_BENCH_PASS four fixtures, eight paths, 21 samples each and exact pixel controls"
    );
}
