//! Exact A/B checks for skipping canonical transparent pixels in component
//! filters. All geometries and inputs here are independently authored.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::document::{Document, DocumentRenderOptions};
use crate::layout::{PhysicalPoint, PhysicalSize};
use crate::paint::display_list::{DisplayCommand, FilterEffect, FilterOperation};
use crate::paint::{PaintScene, RasterControl, RasterRequest};

use super::{
    Color, CpuRasterizer, NoGlyphMasks, REFERENCE_COLOR_FILTERS, RasterCancelled, Surface,
    apply_filter_effect, apply_filter_effect_full,
};

struct RestoreReference(bool);

impl Drop for RestoreReference {
    fn drop(&mut self) {
        REFERENCE_COLOR_FILTERS.with(|flag| flag.set(self.0));
    }
}

fn color_reference<T>(reference: bool, run: impl FnOnce() -> T) -> T {
    let _restore = RestoreReference(REFERENCE_COLOR_FILTERS.with(|flag| flag.replace(reference)));
    run()
}

fn assert_raw_equal(actual: &Surface, expected: &Surface, context: &str) {
    assert_eq!(
        (actual.width(), actual.height(), actual.pixels().len()),
        (expected.width(), expected.height(), expected.pixels().len()),
        "{context}"
    );
    let mismatch = actual
        .pixels()
        .iter()
        .zip(expected.pixels())
        .position(|(actual, expected)| actual != expected);
    assert!(
        mismatch.is_none(),
        "{context}: first differing raw RGBA pixel {mismatch:?}"
    );
}

fn sample_surface(width: u32, height: u32) -> Surface {
    let mut surface = Surface::new(width, height, Color::TRANSPARENT);
    for (index, pixel) in surface.pixels_mut().iter_mut().enumerate() {
        *pixel = match index % 11 {
            0..=2 => Color::TRANSPARENT,
            3 => Color::rgba(20, 40, 60, 0),
            4 => Color::rgba(255, 19, 101, 0),
            5 => Color::rgba(0, 0, 0, 127),
            6 => Color::rgba(1, 2, 3, 1),
            7 => Color::rgba(227, 93, 18, 255),
            8 => Color::rgba(19, 141, 251, 190),
            9 => Color::rgba(101, 255, 77, 45),
            _ => Color::WHITE,
        };
    }
    surface
}

#[test]
fn component_filters_canonical_zero_and_hidden_rgb_match_original_bits() {
    let amounts = [
        f32::NEG_INFINITY,
        -f32::MAX,
        -17.75,
        -0.0,
        0.0,
        f32::MIN_POSITIVE,
        0.001,
        0.5,
        1.0,
        1.17,
        255.0,
        f32::MAX,
        f32::INFINITY,
        f32::NAN,
    ];
    for (width, height) in [(0, 0), (0, 7), (9, 0), (1, 1), (19, 13), (73, 61)] {
        for amount in amounts {
            for operation in [
                FilterOperation::Brightness(amount),
                FilterOperation::Grayscale(amount),
                FilterOperation::Saturate(amount),
            ] {
                let effect = FilterEffect {
                    operations: vec![operation],
                };
                let original = sample_surface(width, height);
                let mut expected = original.clone();
                color_reference(true, || apply_filter_effect_full(&mut expected, &effect));
                let mut actual = original;
                color_reference(false, || apply_filter_effect_full(&mut actual, &effect));
                assert_raw_equal(&actual, &expected, &format!("{effect:?} {width}x{height}"));
            }
        }
    }
    // A separately asserted hidden channel would catch an accidental alpha-only skip.
    let mut hidden = Surface::new(1, 1, Color::rgba(20, 40, 60, 0));
    apply_filter_effect_full(
        &mut hidden,
        &FilterEffect {
            operations: vec![FilterOperation::Brightness(2.0)],
        },
    );
    assert_eq!(hidden.pixel(0, 0), Some(Color::rgba(40, 80, 120, 0)));
}

#[test]
fn component_filter_order_with_spatial_effects_matches_original_bits() {
    let mut sparse = Surface::new(144, 96, Color::TRANSPARENT);
    for y in 37..55 {
        for x in 67..78 {
            let index = sparse.index(x, y).expect("fixture pixel");
            sparse.pixels[index] = Color::rgba(51, 193, 119, 186);
        }
    }
    let hidden = sparse.index(64, 57).expect("hidden fixture pixel");
    sparse.pixels[hidden] = Color::rgba(139, 10, 205, 0);
    let operations = [
        FilterEffect {
            operations: vec![
                FilterOperation::Brightness(1.4),
                FilterOperation::Grayscale(0.37),
                FilterOperation::Saturate(2.0),
            ],
        },
        FilterEffect {
            operations: vec![
                FilterOperation::Saturate(1.73),
                FilterOperation::Blur(1.5),
                FilterOperation::Brightness(0.83),
                FilterOperation::DropShadow {
                    offset_x: -5.25,
                    offset_y: 3.5,
                    blur: 2.0,
                    color: Color::rgba(70, 32, 112, 175),
                },
                FilterOperation::Grayscale(0.63),
                FilterOperation::Saturate(0.9),
            ],
        },
        FilterEffect {
            operations: vec![
                FilterOperation::DropShadow {
                    offset_x: 5.0,
                    offset_y: -8.0,
                    blur: 0.0,
                    color: Color::rgba(200, 64, 19, 205),
                },
                FilterOperation::Brightness(1.2),
                FilterOperation::Grayscale(0.21),
                FilterOperation::Blur(2.25),
                FilterOperation::Saturate(1.7),
            ],
        },
    ];
    for original in [
        sparse,
        sample_surface(144, 96),
        Surface::new(144, 96, Color::rgba(92, 151, 73, 255)),
        Surface::new(144, 96, Color::TRANSPARENT),
    ] {
        for effect in &operations {
            let mut expected = original.clone();
            color_reference(true, || apply_filter_effect(&mut expected, effect));
            let mut actual = original.clone();
            color_reference(false, || apply_filter_effect(&mut actual, effect));
            assert_raw_equal(&actual, &expected, &format!("{effect:?}"));
        }
    }
}

const PAGE: &str = r"<!doctype html><style>
*{box-sizing:border-box}html,body{margin:0}body{background:#edf4f8}
.stage{position:relative;height:600px;overflow:hidden}
.outer{position:absolute;left:23px;top:19px;width:155px;height:90px;
  overflow:hidden;opacity:.73;transform:translate(.5px,1.25px) rotate(-7deg)}
.card{position:absolute;width:62px;height:43px;background:#317cae;
  filter:brightness(1.17) grayscale(.3) saturate(1.35)}
.a{left:12px;top:8px}.b{left:130px;top:60px}
.mixed{left:171px;top:117px;filter:brightness(.83) blur(2px)
  saturate(1.3) drop-shadow(-4px 3px 1.5px #273b6ab8) grayscale(.4)}
.dense{left:11px;top:263px;width:85%;height:180px;filter:saturate(1.1)}
.off{left:900px;top:35px}
</style><div class=stage><div class=outer><div class='card a'></div>
<div class='card b'></div></div><div class='card mixed'></div>
<div class='card dense'></div><div class='card off'></div></div>";

fn document_output(
    reference: bool,
    dpr: f32,
    scroll: f32,
) -> crate::document::DocumentRenderOutput {
    let mut options = DocumentRenderOptions::default();
    options.layout.viewport = PhysicalSize {
        width: 320.0,
        height: 220.0,
    };
    options.device_scale = dpr;
    options.scroll_offset = PhysicalPoint { x: 0.0, y: scroll };
    color_reference(reference, || {
        Document::parse(PAGE).render_reference(options)
    })
}

#[test]
fn component_filter_document_exact_raster_geometry_diagnostics_and_scroll() {
    for dpr in [1.0, 1.25, 2.0] {
        for scroll in [0.0, 87.5, 271.0] {
            let before = document_output(true, dpr, scroll);
            let after = document_output(false, dpr, scroll);
            assert!(after.display.list.items().iter().any(|item| {
                matches!(&item.command, DisplayCommand::PushStackingContext(context)
                    if context.filter.as_ref().is_some_and(|effect| effect.operations.iter().any(|op|
                        matches!(op, FilterOperation::Brightness(_) | FilterOperation::Grayscale(_) | FilterOperation::Saturate(_)))))
            }), "actual CSS component-filter layer required");
            assert_raw_equal(
                &after.raster.surface,
                &before.raster.surface,
                "actual document",
            );
            assert_eq!(after.layout, before.layout);
            assert_eq!(after.display, before.display);
            assert_eq!(after.diagnostics, before.diagnostics);
            assert_eq!(after.paint_viewport_origin, before.paint_viewport_origin);
        }
    }
}

struct CancelAfter {
    checks: AtomicUsize,
    limit: usize,
}

impl RasterControl for CancelAfter {
    fn is_cancelled(&self) -> bool {
        self.checks.fetch_add(1, Ordering::Relaxed) >= self.limit
    }
}

#[test]
fn component_filter_stack_keeps_cooperative_cancel_checks_and_results() {
    let rendered = document_output(false, 1.0, 0.0);
    let scene = PaintScene::from_display_list(rendered.display.list);
    let mut saw_cancel = false;
    let mut saw_success = false;
    for limit in [0, 1, 13, 43, 257, 2_000, usize::MAX] {
        let run = |reference| {
            let control = CancelAfter {
                checks: AtomicUsize::new(0),
                limit,
            };
            let result = color_reference(reference, || {
                CpuRasterizer.rasterize_request(
                    RasterRequest::new(&scene, Color::WHITE, &NoGlyphMasks),
                    &control,
                )
            });
            (result, control.checks.load(Ordering::Relaxed))
        };
        let (before, checks_before) = run(true);
        let (after, checks_after) = run(false);
        assert_eq!(after, before, "cancel threshold {limit}");
        assert_eq!(checks_after, checks_before, "cancel checks at {limit}");
        saw_cancel |= after == Err(RasterCancelled);
        saw_success |= after.is_ok();
    }
    assert!(saw_cancel && saw_success);
}
