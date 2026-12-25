//! Export only the existing generic synthetic benchmark and independent
//! render-core CPU reference pixels. The optional native Skia program consumes
//! these exact commands; neither snapshots nor any website data are involved.

use super::*;
use crate::graphics::integer;
use std::fmt::Write;
use std::fs;
use std::path::Path;

fn opaque_subset(display: &DisplayList) -> DisplayList {
    let mut items = display.items().to_vec();
    for item in &mut items {
        let DisplayCommand::SolidRect { color, .. } = &mut item.command else {
            panic!("synthetic solid rectangles only");
        };
        color.alpha = 255;
    }
    DisplayList::from_items(display.dom_revision, display.viewport, items)
}

fn coordinate(value: f32) -> u32 {
    u32::try_from(integer(value).expect("exact physical integer coordinates")).expect("nonnegative")
}

fn export(root: &Path, name: &str, display: &DisplayList, expected: &[Color]) {
    let mut scene = String::new();
    writeln!(
        scene,
        "RGBA_RECT_V1 {} {} {}",
        coordinate(display.viewport.width),
        coordinate(display.viewport.height),
        display.items().len(),
    )
    .unwrap();
    for item in display.items() {
        let DisplayCommand::SolidRect { rect, color } = &item.command else {
            panic!("synthetic rectangle fixture only");
        };
        assert_eq!(item.bounds, *rect);
        writeln!(
            scene,
            "{} {} {} {} {} {} {} {}",
            coordinate(rect.origin.x),
            coordinate(rect.origin.y),
            coordinate(rect.right()),
            coordinate(rect.bottom()),
            color.red,
            color.green,
            color.blue,
            color.alpha
        )
        .unwrap();
    }
    let mut rgba = Vec::with_capacity(expected.len() * 4);
    for pixel in expected {
        assert_eq!(pixel.alpha, 255);
        rgba.extend_from_slice(&[pixel.red, pixel.green, pixel.blue, pixel.alpha]);
    }
    fs::write(root.join(format!("{name}.scene")), scene).expect("synthetic fixture manifest");
    fs::write(root.join(format!("{name}.rgba")), rgba).expect("CPU pixel reference");
}

fn report(name: &str, path: &str, samples: &[u128]) {
    assert_eq!(samples.len(), SAMPLES);
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    eprintln!(
        "RENDER_SKIA_CPU_BASELINE fixture={name} path={path} samples={} median_ns={} p95_ns={}",
        sorted.len(),
        sorted[sorted.len() / 2],
        sorted[(sorted.len() * 95).div_ceil(100) - 1]
    );
    for (i, ns) in samples.iter().enumerate() {
        eprintln!("RENDER_SKIA_CPU_SAMPLE fixture={name} path={path} index={i} ns={ns}");
    }
}

fn cpu_full(display: &DisplayList, expected: &[Color]) -> u128 {
    let start = Instant::now();
    let output = CpuRasterizer.rasterize(display, Color::WHITE, &NoGlyphMasks);
    let ns = start.elapsed().as_nanos();
    assert_eq!(output.diagnostics, []);
    assert_eq!(output.surface.pixels(), expected);
    ns
}

fn measure(root: &Path, name: &str, a: DisplayList, b: DisplayList, timed: bool) {
    let a = Arc::new(a);
    let b = Arc::new(b);
    let expected_a = CpuRasterizer.rasterize(&a, Color::WHITE, &NoGlyphMasks);
    let expected_b = CpuRasterizer.rasterize(&b, Color::WHITE, &NoGlyphMasks);
    assert_eq!(expected_a.diagnostics, []);
    assert_eq!(expected_b.diagnostics, []);
    assert_ne!(expected_a.surface.pixels(), expected_b.surface.pixels());
    export(root, &format!("{name}-a"), &a, expected_a.surface.pixels());
    export(root, &format!("{name}-b"), &b, expected_b.surface.pixels());
    if !timed {
        return;
    }
    let mut retained = retained_seed(&a);
    let mut full_samples = Vec::new();
    let mut dirty_samples = Vec::new();
    for i in 0..(WARMUP + SAMPLES) {
        let (display, expected) = if i.is_multiple_of(2) {
            (&b, expected_b.surface.pixels())
        } else {
            (&a, expected_a.surface.pixels())
        };
        let (full_ns, dirty_ns) = if i.is_multiple_of(2) {
            let full_ns = cpu_full(display, expected);
            let (frame, dirty_ns) = retained_step(display, &retained, false);
            assert_eq!(frame.surface().pixels(), expected);
            retained = frame;
            (full_ns, dirty_ns)
        } else {
            let (frame, dirty_ns) = retained_step(display, &retained, false);
            assert_eq!(frame.surface().pixels(), expected);
            retained = frame;
            (cpu_full(display, expected), dirty_ns)
        };
        if i >= WARMUP {
            full_samples.push(full_ns);
            dirty_samples.push(dirty_ns);
        }
    }
    report(name, "full", &full_samples);
    report(name, "retained_owned", &dirty_samples);
}

#[test]
#[ignore = "explicit neutral fixture export and optimized native comparison only"]
fn export_neutral_skia_fixtures_and_measure_actual_cpu() {
    let root = std::env::var_os("RENDER_GFX_SKIA_FIXTURE_DIR")
        .map(std::path::PathBuf::from)
        .expect("provide an empty pre-created output directory");
    assert!(root.is_absolute() && root.is_dir());
    assert!(fs::read_dir(&root).unwrap().next().is_none());
    let mode = std::env::var("RENDER_GFX_SKIA_FIXTURE_MODE").expect("explicit export or measure");
    let filter = std::env::var("RENDER_GFX_SKIA_FIXTURE_FILTER").ok();
    let timed = match mode.as_str() {
        "export" => {
            assert!(filter.is_none());
            false
        }
        "measure" => {
            assert!(filter.is_some());
            true
        }
        _ => panic!("unknown fixture mode"),
    };
    let mut count = 0;
    for (width, height) in [(640, 360), (1280, 720)] {
        for case in [Case::Sparse, Case::Overlap] {
            let a = fixture(width, height, case, false);
            let b = fixture(width, height, case, true);
            let label = match case {
                Case::Sparse => "sparse",
                Case::Overlap => "overlap",
            };
            let stem = format!("{label}-{width}x{height}");
            let opaque_a = opaque_subset(&a);
            let opaque_b = opaque_subset(&b);
            for (name, first, second) in [
                (format!("{stem}-alpha"), a, b),
                (format!("{stem}-opaque"), opaque_a, opaque_b),
            ] {
                if filter.as_ref().is_none_or(|selected| selected == &name) {
                    measure(&root, &name, first, second, timed);
                    count += 1;
                }
            }
        }
    }
    if timed {
        assert_eq!(count, 1);
        eprintln!(
            "RENDER_SKIA_MEASURE_PASS fixture={} two CPU paths, 21 samples each",
            filter.unwrap()
        );
    } else {
        assert_eq!(count, 8);
        eprintln!(
            "RENDER_SKIA_FIXTURE_PASS 8 neutral A/B fixture pairs, 16 exact CPU RGBA references"
        );
    }
}
