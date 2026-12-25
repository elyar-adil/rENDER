//! Test-only fixed-block exact uniform-row proof and adaptive fallback audit.
//! No live dispatch. A failed full scan can conservatively disable future
//! proofs for that row without changing any pixel. Sampling is rejection only.
use super::*;
use std::hint::black_box;
use std::time::Instant;

const WIDTHS: [usize; 10] = [8, 32, 64, 65, 128, 256, 512, 1279, 1280, 2560];
const BLOCKS: [usize; 3] = [64, 128, 256];
const WARMUP: usize = 3;
const SAMPLES: usize = 21;

#[derive(Clone, Copy)]
enum Proof {
    Uniform(Color),
    FastReject,
    FullReject,
}

fn prove(row: &[Color]) -> Proof {
    let Some(&first) = row.first() else {
        return Proof::FastReject;
    };
    if first.alpha != u8::MAX || row[row.len() / 2] != first || row.last() != Some(&first) {
        return Proof::FastReject;
    }
    if row.iter().all(|&pixel| pixel == first) {
        Proof::Uniform(first)
    } else {
        Proof::FullReject
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stats {
    proven_blocks: usize,
    proven_pixels: usize,
    direct_pixels: usize,
    fast_rejects: usize,
    full_rejects: usize,
    disabled_blocks: usize,
}

impl Stats {
    fn add(&mut self, other: Self) {
        self.proven_blocks += other.proven_blocks;
        self.proven_pixels += other.proven_pixels;
        self.direct_pixels += other.direct_pixels;
        self.fast_rejects += other.fast_rejects;
        self.full_rejects += other.full_rejects;
        self.disabled_blocks += other.disabled_blocks;
    }
}

fn direct(alpha: &FullCoverageAlpha, row: &mut [Color], stats: &mut Stats) {
    alpha.paint_row(row);
    stats.direct_pixels += row.len();
}

fn try_block(alpha: &FullCoverageAlpha, block: &mut [Color], stats: &mut Stats) -> bool {
    match prove(block) {
        Proof::Uniform(color) => {
            block.fill(alpha.over_opaque(color));
            stats.proven_blocks += 1;
            stats.proven_pixels += block.len();
            false
        }
        Proof::FastReject => {
            stats.fast_rejects += 1;
            direct(alpha, block, stats);
            false
        }
        Proof::FullReject => {
            stats.full_rejects += 1;
            direct(alpha, block, stats);
            true
        }
    }
}

fn blocks(alpha: &FullCoverageAlpha, row: &mut [Color], size: usize, adaptive: bool) -> Stats {
    let mut stats = Stats::default();
    let mut enabled = true;
    let mut chunks = row.chunks_exact_mut(size);
    for block in &mut chunks {
        if enabled {
            let full_reject = try_block(alpha, block, &mut stats);
            if adaptive && full_reject {
                // A late mismatch has paid the scan cost once. Stop proving
                // future blocks in this row only; direct replay is exact.
                enabled = false;
            }
        } else {
            stats.disabled_blocks += 1;
            direct(alpha, block, &mut stats);
        }
    }
    let tail = chunks.into_remainder();
    direct(alpha, tail, &mut stats);
    stats
}

#[derive(Clone, Copy, Debug)]
enum Path {
    Direct,
    Whole128,
    Blocks64,
    Blocks128,
    Blocks256,
    Adaptive64,
    Adaptive128,
    Adaptive256,
}

impl Path {
    const ALL: [Self; 8] = [
        Self::Direct,
        Self::Whole128,
        Self::Blocks64,
        Self::Blocks128,
        Self::Blocks256,
        Self::Adaptive64,
        Self::Adaptive128,
        Self::Adaptive256,
    ];
}

fn paint(alpha: &FullCoverageAlpha, row: &mut [Color], path: Path) -> Stats {
    match path {
        Path::Direct => {
            let mut stats = Stats::default();
            direct(alpha, row, &mut stats);
            stats
        }
        Path::Whole128 => {
            let mut stats = Stats::default();
            if row.len() >= 128 {
                try_block(alpha, row, &mut stats);
            } else {
                direct(alpha, row, &mut stats);
            }
            stats
        }
        Path::Blocks64 => blocks(alpha, row, 64, false),
        Path::Blocks128 => blocks(alpha, row, 128, false),
        Path::Blocks256 => blocks(alpha, row, 256, false),
        Path::Adaptive64 => blocks(alpha, row, 64, true),
        Path::Adaptive128 => blocks(alpha, row, 128, true),
        Path::Adaptive256 => blocks(alpha, row, 256, true),
    }
}

#[derive(Clone, Copy, Debug)]
enum Pattern {
    Uniform,
    DenseVarying,
    HiddenMismatch,
    MixedAlpha,
    TransparentUniform,
    Runs,
    EveryBlockLateMismatch,
}

impl Pattern {
    const ALL: [Self; 7] = [
        Self::Uniform,
        Self::DenseVarying,
        Self::HiddenMismatch,
        Self::MixedAlpha,
        Self::TransparentUniform,
        Self::Runs,
        Self::EveryBlockLateMismatch,
    ];
}

fn byte(value: usize) -> u8 {
    u8::try_from(value % 256).unwrap()
}

fn input_row(width: usize, pattern: Pattern, ordinal: usize) -> Vec<Color> {
    let first = Color::rgb(byte(ordinal * 17 + 33), byte(ordinal * 41 + 51), 193);
    let second = Color::rgb(first.red ^ 0x80, first.green, first.blue);
    let mut row = vec![first; width];
    match pattern {
        Pattern::Uniform => {}
        Pattern::DenseVarying => {
            for (index, pixel) in row.iter_mut().enumerate() {
                *pixel = Color::rgb(
                    first.red ^ byte(index * 71),
                    first.green ^ byte(index * 17),
                    first.blue ^ byte(index * 19),
                );
            }
        }
        Pattern::HiddenMismatch => row[width - 2] = second,
        Pattern::MixedAlpha => row[width - 2].alpha = 127,
        Pattern::TransparentUniform => {
            row.fill(Color::rgba(first.red, first.green, first.blue, 128));
        }
        Pattern::Runs => row[width / 2..].fill(second),
        Pattern::EveryBlockLateMismatch => {
            // Deliberate worst case for 64-cell blocks: every block has a
            // hidden mismatch at its penultimate cell. Larger blocks also
            // contain these mismatches. Adaptive must bound paid scans.
            for chunk in row.as_chunks_mut::<64>().0 {
                chunk[62] = second;
            }
        }
    }
    row
}

#[test]
fn exact_blocks_tails_transparency_and_adaptive_rejection() {
    let mut pixels = 0usize;
    for width in WIDTHS {
        for pattern in Pattern::ALL {
            let input = input_row(width, pattern, 3);
            for path in Path::ALL {
                for alpha in [0, 1, 63, 127, 128, 254, 255] {
                    let source = Color::rgba(17, 143, 231, alpha);
                    let row_alpha = FullCoverageAlpha::new(source);
                    let expected: Vec<_> =
                        input.iter().map(|&dst| blend(dst, source, 1.0)).collect();
                    let mut output = input.clone();
                    let address = output.as_ptr();
                    let stats = paint(&row_alpha, &mut output, path);
                    assert_eq!(stats.direct_pixels + stats.proven_pixels, width);
                    assert_eq!(output, expected);
                    assert_eq!(output.as_ptr(), address);
                    if matches!(pattern, Pattern::TransparentUniform) {
                        assert_eq!(stats.proven_blocks, 0);
                    }
                    if matches!(
                        path,
                        Path::Adaptive64 | Path::Adaptive128 | Path::Adaptive256
                    ) {
                        assert!(stats.full_rejects <= 1);
                    }
                    pixels += width;
                }
            }
        }
    }
    let mut empty = [];
    let alpha = FullCoverageAlpha::new(Color::rgba(3, 4, 5, 127));
    for path in Path::ALL {
        assert_eq!(paint(&alpha, &mut empty, path), Stats::default());
    }
    eprintln!(
        "ROW_UNIFORM_BLOCK_PROOF_PASS {pixels} exact actual float pixels, tails, hidden mismatch, transparency, allocation pointer and bounded adaptive scans"
    );
}

fn sample(
    alpha: &FullCoverageAlpha,
    seed: &[Color],
    work: &mut [Color],
    expected: &[Color],
    width: usize,
    path: Path,
) -> (u128, Stats) {
    work.copy_from_slice(seed);
    let address = work.as_ptr();
    let mut stats = Stats::default();
    let start = Instant::now();
    for row in work.chunks_exact_mut(width) {
        stats.add(paint(alpha, black_box(row), path));
    }
    let ns = start.elapsed().as_nanos();
    assert_eq!(work, expected);
    assert_eq!(work.as_ptr(), address);
    assert_eq!(stats.direct_pixels + stats.proven_pixels, work.len());
    if matches!(
        path,
        Path::Adaptive64 | Path::Adaptive128 | Path::Adaptive256
    ) {
        assert!(stats.full_rejects <= work.len() / width);
    }
    (ns, stats)
}

fn report(width: usize, pattern: Pattern, path: Path, rows: usize, values: &[(u128, Stats)]) {
    assert_eq!(values.len(), SAMPLES);
    let mut times: Vec<_> = values.iter().map(|&(ns, _)| ns).collect();
    times.sort_unstable();
    eprintln!(
        "ROW_UNIFORM_BLOCK width={width} pattern={pattern:?} path={path:?} rows={rows} samples={} median_ns={} p95_ns={}",
        times.len(),
        times[times.len() / 2],
        times[(times.len() * 95).div_ceil(100) - 1]
    );
    for (index, (ns, stats)) in values.iter().enumerate() {
        assert_eq!(stats.direct_pixels + stats.proven_pixels, width * rows);
        eprintln!(
            "ROW_UNIFORM_BLOCK_SAMPLE width={width} pattern={pattern:?} path={path:?} rows={rows} index={index} ns={ns} stats={stats:?} avoided_blends={} surface_allocations=0",
            stats.proven_pixels - stats.proven_blocks
        );
    }
}

fn benchmark_case(width: usize, pattern: Pattern) {
    let rows = (32768 / width).clamp(8, 256);
    let seed: Vec<Color> = (0..rows)
        .flat_map(|ordinal| input_row(width, pattern, ordinal))
        .collect();
    let alpha = FullCoverageAlpha::new(Color::rgba(40, 120, 220, 129));
    let mut expected = seed.clone();
    for row in expected.chunks_exact_mut(width) {
        alpha.paint_row(row);
    }
    let mut work = seed.clone();
    let mut values: [Vec<(u128, Stats)>; 8] = std::array::from_fn(|_| Vec::new());
    for iteration in 0..(WARMUP + SAMPLES) {
        for offset in 0..Path::ALL.len() {
            let index = (iteration + offset) % Path::ALL.len();
            let path = Path::ALL[index];
            let result = sample(&alpha, &seed, &mut work, &expected, width, path);
            if iteration >= WARMUP {
                values[index].push(result);
            }
        }
    }
    for (path, values) in Path::ALL.into_iter().zip(&values) {
        report(width, pattern, path, rows, values);
    }
}

#[test]
#[ignore = "optimized same-host block threshold benchmark only"]
fn bounded_uniform_block_comparison() {
    assert_eq!(BLOCKS, [64, 128, 256]);
    for width in WIDTHS {
        for pattern in Pattern::ALL {
            benchmark_case(width, pattern);
        }
    }
    eprintln!(
        "ROW_UNIFORM_BLOCK_BENCH_PASS ten widths, seven patterns, eight paths, 11760 exact timed row-set samples; no live dispatch"
    );
}
