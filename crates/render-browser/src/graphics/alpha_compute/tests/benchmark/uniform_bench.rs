//! Bounded same-host comparison for general uniform folding, against the
//! exact existing direct CPU path and independent full raster oracle.
use super::*;
use crate::graphics::alpha_compute::cpu_inplace::CpuResidentAlpha;
use crate::graphics::alpha_compute::cpu_inplace::uniform::{UniformResidentAlpha, UniformStats};

#[derive(Clone, Copy, Debug)]
enum CpuPath {
    DirectFullPrepared,
    DirectFullLower,
    DirectDirtyPrepared,
    DirectDirtyLower,
    UniformFullPrepared,
    UniformFullLower,
    UniformDirtyPrepared,
    UniformDirtyLower,
}

impl CpuPath {
    const ALL: [Self; 8] = [
        Self::DirectFullPrepared,
        Self::DirectFullLower,
        Self::DirectDirtyPrepared,
        Self::DirectDirtyLower,
        Self::UniformFullPrepared,
        Self::UniformFullLower,
        Self::UniformDirtyPrepared,
        Self::UniformDirtyLower,
    ];
}

#[derive(Clone, Copy, Debug)]
struct CpuSample {
    ns: u128,
    uniform: Option<UniformStats>,
}

fn lower(display: &DisplayList) -> Arc<AlphaPlan> {
    Arc::new(AlphaPlan::lower(display, Color::WHITE).unwrap())
}

struct Input<'a> {
    display: &'a DisplayList,
    plan: &'a Arc<AlphaPlan>,
    expected: &'a [Color],
    pixels: u64,
}

impl Input<'_> {
    fn candidate(&self, include_lower: bool) -> Arc<AlphaPlan> {
        if include_lower {
            lower(self.display)
        } else {
            Arc::clone(self.plan)
        }
    }
}

struct Residents {
    direct: [CpuResidentAlpha; 2],
    uniform: [UniformResidentAlpha; 2],
    direct_addresses: [*const Color; 2],
    uniform_addresses: [*const Color; 2],
}

impl Residents {
    fn new(plan: &Arc<AlphaPlan>, pixels: &[Color]) -> Self {
        let mut direct = [CpuResidentAlpha::default(), CpuResidentAlpha::default()];
        let mut uniform = [
            UniformResidentAlpha::default(),
            UniformResidentAlpha::default(),
        ];
        for value in &mut direct {
            value.render(Arc::clone(plan)).unwrap();
            assert_eq!(value.pixels(), pixels);
        }
        for value in &mut uniform {
            value.render(Arc::clone(plan)).unwrap();
            assert_eq!(value.pixels(), pixels);
        }
        let direct_addresses = [direct[0].pixels().as_ptr(), direct[1].pixels().as_ptr()];
        let uniform_addresses = [uniform[0].pixels().as_ptr(), uniform[1].pixels().as_ptr()];
        Self {
            direct,
            uniform,
            direct_addresses,
            uniform_addresses,
        }
    }

    fn direct_step(&mut self, path: CpuPath, input: &Input<'_>) -> CpuSample {
        let start = Instant::now();
        let ns = match path {
            CpuPath::DirectFullPrepared | CpuPath::DirectFullLower => {
                let candidate = input.candidate(matches!(path, CpuPath::DirectFullLower));
                let mut resident = CpuResidentAlpha::default();
                let stats = resident.render(candidate).unwrap();
                let ns = start.elapsed().as_nanos();
                assert_eq!(stats.surface_allocations, 1);
                assert_eq!(stats.dirty_pixels, input.pixels);
                assert_eq!(resident.pixels(), input.expected);
                ns
            }
            CpuPath::DirectDirtyPrepared | CpuPath::DirectDirtyLower => {
                let slot = usize::from(matches!(path, CpuPath::DirectDirtyLower));
                let candidate = input.candidate(slot == 1);
                let resident = &mut self.direct[slot];
                let stats = resident.render(candidate).unwrap();
                let ns = start.elapsed().as_nanos();
                assert_eq!(stats.surface_allocations, 0);
                assert_eq!(stats.dirty_pixels, 480);
                assert_eq!(resident.pixels().as_ptr(), self.direct_addresses[slot]);
                assert_eq!(resident.pixels(), input.expected);
                ns
            }
            _ => unreachable!(),
        };
        CpuSample { ns, uniform: None }
    }

    fn uniform_step(&mut self, path: CpuPath, input: &Input<'_>) -> CpuSample {
        let start = Instant::now();
        let (ns, stats) = match path {
            CpuPath::UniformFullPrepared | CpuPath::UniformFullLower => {
                let candidate = input.candidate(matches!(path, CpuPath::UniformFullLower));
                let mut resident = UniformResidentAlpha::default();
                let stats = resident.render(candidate).unwrap();
                let ns = start.elapsed().as_nanos();
                assert_eq!(stats.surface_allocations, 1);
                assert_eq!(stats.dirty_pixels, input.pixels);
                assert_eq!(resident.pixels(), input.expected);
                (ns, stats)
            }
            CpuPath::UniformDirtyPrepared | CpuPath::UniformDirtyLower => {
                let slot = usize::from(matches!(path, CpuPath::UniformDirtyLower));
                let candidate = input.candidate(slot == 1);
                let resident = &mut self.uniform[slot];
                let stats = resident.render(candidate).unwrap();
                let ns = start.elapsed().as_nanos();
                assert_eq!(stats.surface_allocations, 0);
                assert_eq!(stats.dirty_pixels, 480);
                assert_eq!(resident.pixels().as_ptr(), self.uniform_addresses[slot]);
                assert_eq!(resident.pixels(), input.expected);
                (ns, stats)
            }
            _ => unreachable!(),
        };
        CpuSample {
            ns,
            uniform: Some(stats),
        }
    }
}

fn report(case: Case, width: u16, height: u16, path: CpuPath, samples: &[CpuSample]) {
    assert_eq!(samples.len(), SAMPLES);
    let mut values = samples.iter().map(|sample| sample.ns).collect::<Vec<_>>();
    values.sort_unstable();
    eprintln!(
        "CPU_UNIFORM_BENCH case={case:?} width={width} height={height} path={path:?} samples={} median_ns={} p95_ns={}",
        values.len(),
        values[values.len() / 2],
        values[(values.len() * 95).div_ceil(100) - 1]
    );
    for (index, sample) in samples.iter().enumerate() {
        eprintln!(
            "CPU_UNIFORM_SAMPLE case={case:?} width={width} height={height} path={path:?} index={index} ns={} uniform={:?}",
            sample.ns, sample.uniform
        );
    }
}

fn run_case(case: Case, width: u16, height: u16) {
    let a = fixture(width, height, case, false);
    let b = fixture(width, height, case, true);
    let a_ref = CpuRasterizer.rasterize(&a, Color::WHITE, &NoGlyphMasks);
    let b_ref = CpuRasterizer.rasterize(&b, Color::WHITE, &NoGlyphMasks);
    assert_eq!(a_ref.diagnostics, []);
    assert_eq!(b_ref.diagnostics, []);
    let a_plan = lower(&a);
    let b_plan = lower(&b);
    let mut residents = Residents::new(&a_plan, a_ref.surface.pixels());
    let pixels = u64::from(width) * u64::from(height);
    let a_input = Input {
        display: &a,
        plan: &a_plan,
        expected: a_ref.surface.pixels(),
        pixels,
    };
    let b_input = Input {
        display: &b,
        plan: &b_plan,
        expected: b_ref.surface.pixels(),
        pixels,
    };
    let mut data: [Vec<CpuSample>; 8] = std::array::from_fn(|_| Vec::new());
    for i in 0..(WARMUP + SAMPLES) {
        let input = if i.is_multiple_of(2) {
            &b_input
        } else {
            &a_input
        };
        for offset in 0..CpuPath::ALL.len() {
            let index = (i + offset) % CpuPath::ALL.len();
            let path = CpuPath::ALL[index];
            let sample = match path {
                CpuPath::DirectFullPrepared
                | CpuPath::DirectFullLower
                | CpuPath::DirectDirtyPrepared
                | CpuPath::DirectDirtyLower => residents.direct_step(path, input),
                _ => residents.uniform_step(path, input),
            };
            if let Some(stats) = sample.uniform
                && matches!(case, Case::Overlap)
            {
                assert!(stats.folded_alpha_commands > 0 && stats.avoided_pixel_blends > 0);
            }
            if i >= WARMUP {
                data[index].push(sample);
            }
        }
    }
    for (path, samples) in CpuPath::ALL.into_iter().zip(&data) {
        report(case, width, height, path, samples);
    }
}

#[test]
#[ignore = "optimized same-host CPU benchmark"]
fn exact_uniform_folding_benchmark_against_direct_cpu() {
    for (w, h) in [(640, 360), (1280, 720)] {
        for case in [Case::Sparse, Case::Overlap] {
            run_case(case, w, h);
        }
    }
    eprintln!(
        "CPU_UNIFORM_BENCH_PASS four neutral fixtures, eight paths, 21 samples, independent exact CPU output each sample; no Skia/GPU/Chrome comparison"
    );
}
