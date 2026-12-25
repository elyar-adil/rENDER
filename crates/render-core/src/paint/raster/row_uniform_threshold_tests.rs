//! Proof and measured threshold exploration for a possible uniform opaque
//! row source-over shortcut. This module is not a live raster dispatch.
use super::*;
use std::hint::black_box;
use std::time::Instant;

const WIDTHS: [usize; 8] = [8, 32, 64, 128, 256, 512, 1280, 2560];
const THRESHOLDS: [usize; 5] = [16, 32, 64, 128, 256];
const SAMPLES: usize = 21;
const WARMUP: usize = 3;

fn uniform_opaque_color(row: &[Color], minimum: usize) -> Option<Color> {
    if row.len() < minimum {
        return None;
    }
    let &first = row.first()?;
    if first.alpha != u8::MAX || row[row.len() / 2] != first || row.last() != Some(&first) {
        return None;
    }
    // These samples reject obvious nonuniform rows cheaply, but are NEVER
    // the proof. Every cell must be exactly the same opaque Color.
    row.iter().all(|&pixel| pixel == first).then_some(first)
}

fn candidate(alpha: &FullCoverageAlpha, row: &mut [Color], minimum: usize) -> bool {
    if let Some(uniform) = uniform_opaque_color(row, minimum) {
        row.fill(alpha.over_opaque(uniform));
        true
    } else {
        alpha.paint_row(row);
        false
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
}

impl Pattern {
    const ALL: [Self; 6] = [
        Self::Uniform,
        Self::DenseVarying,
        Self::HiddenMismatch,
        Self::MixedAlpha,
        Self::TransparentUniform,
        Self::Runs,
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
        Pattern::HiddenMismatch => {
            // First, middle and last match. This late different cell must
            // be detected by the full proof, not by a sample shortcut.
            row[width - 2] = second;
        }
        Pattern::MixedAlpha => row[width - 2].alpha = 127,
        Pattern::TransparentUniform => {
            row.fill(Color::rgba(first.red, first.green, first.blue, 128));
        }
        Pattern::Runs => row[width / 2..].fill(second),
    }
    row
}

#[test]
fn uniform_proof_rejects_hidden_mismatch_and_all_mixed_destinations() {
    let mut pixels = 0usize;
    for width in WIDTHS {
        for pattern in Pattern::ALL {
            let input = input_row(width, pattern, 3);
            for minimum in THRESHOLDS {
                let uniform = width >= minimum && matches!(pattern, Pattern::Uniform);
                assert_eq!(uniform_opaque_color(&input, minimum).is_some(), uniform);
                for alpha in [0, 1, 63, 127, 128, 254, 255] {
                    let source = Color::rgba(17, 143, 231, alpha);
                    let row_alpha = FullCoverageAlpha::new(source);
                    let expected: Vec<_> =
                        input.iter().map(|&dst| blend(dst, source, 1.0)).collect();
                    let mut output = input.clone();
                    assert_eq!(candidate(&row_alpha, &mut output, minimum), uniform);
                    assert_eq!(output, expected);
                    pixels += width;
                }
            }
        }
    }
    assert_eq!(uniform_opaque_color(&[], 0), None);
    eprintln!(
        "ROW_UNIFORM_PROOF_PASS {pixels} exact actual float pixels, hidden mismatch/alpha fallback, 5 thresholds"
    );
}

fn sample(
    row_alpha: &FullCoverageAlpha,
    seed: &[Color],
    work: &mut [Color],
    expected: &[Color],
    width: usize,
    minimum: Option<usize>,
) -> (u128, usize) {
    work.copy_from_slice(seed);
    let mut proven = 0usize;
    let start = Instant::now();
    for row in work.chunks_exact_mut(width) {
        if let Some(minimum) = minimum {
            proven += usize::from(candidate(row_alpha, black_box(row), minimum));
        } else {
            row_alpha.paint_row(black_box(row));
        }
    }
    let ns = start.elapsed().as_nanos();
    assert_eq!(work, expected);
    (ns, proven)
}

fn report(
    width: usize,
    pattern: Pattern,
    minimum: Option<usize>,
    rows: usize,
    values: &[(u128, usize)],
) {
    assert_eq!(values.len(), SAMPLES);
    let mut times: Vec<_> = values.iter().map(|&(ns, _)| ns).collect();
    times.sort_unstable();
    eprintln!(
        "ROW_UNIFORM_THRESHOLD width={width} pattern={pattern:?} minimum={minimum:?} rows={rows} samples={} median_ns={} p95_ns={}",
        times.len(),
        times[times.len() / 2],
        times[(times.len() * 95).div_ceil(100) - 1]
    );
    for (index, (ns, proven)) in values.iter().enumerate() {
        eprintln!(
            "ROW_UNIFORM_THRESHOLD_SAMPLE width={width} pattern={pattern:?} minimum={minimum:?} rows={rows} index={index} ns={ns} proven={proven}"
        );
    }
}

fn benchmark_case(width: usize, pattern: Pattern) {
    let rows = (32768 / width).clamp(8, 256);
    let seed: Vec<Color> = (0..rows)
        .flat_map(|ordinal| input_row(width, pattern, ordinal))
        .collect();
    let row_alpha = FullCoverageAlpha::new(Color::rgba(40, 120, 220, 129));
    let mut expected = seed.clone();
    for row in expected.chunks_exact_mut(width) {
        row_alpha.paint_row(row);
    }
    let mut work = seed.clone();
    let paths = [None, Some(16), Some(32), Some(64), Some(128), Some(256)];
    let mut values: [Vec<(u128, usize)>; 6] = std::array::from_fn(|_| Vec::new());
    for iteration in 0..(WARMUP + SAMPLES) {
        for offset in 0..paths.len() {
            let index = (iteration + offset) % paths.len();
            let minimum = paths[index];
            let (ns, proven) = sample(&row_alpha, &seed, &mut work, &expected, width, minimum);
            let expect =
                if minimum.is_some_and(|min| width >= min) && matches!(pattern, Pattern::Uniform) {
                    rows
                } else {
                    0
                };
            assert_eq!(proven, expect);
            if iteration >= WARMUP {
                values[index].push((ns, proven));
            }
        }
    }
    for (minimum, values) in paths.into_iter().zip(&values) {
        report(width, pattern, minimum, rows, values);
    }
}

#[test]
#[ignore = "optimized same-host threshold benchmark only"]
fn bounded_uniform_threshold_comparison() {
    for width in WIDTHS {
        for pattern in Pattern::ALL {
            benchmark_case(width, pattern);
        }
    }
    eprintln!(
        "ROW_UNIFORM_THRESHOLD_PASS eight widths, six patterns, baseline and five thresholds, 6048 exact timed row-set samples; no live dispatch"
    );
}
