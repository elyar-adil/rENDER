//! Exact raw RGBA and document regression oracle for alpha-zero mask sampling.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::document::{Document, DocumentRenderOptions};
use crate::dom::NodeId;
use crate::image::{
    DecodedImage, ImageLimits, ImageResourceKey, ImageResources, ImageSelectionContext, ImageSource,
};
use crate::layout::{PhysicalPoint, PhysicalRect, PhysicalSize};
use crate::paint::display_list::{
    ConicGradient, DisplayCommand, FilterEffect, FilterOperation, GradientStop, ImageResourceId,
    LinearGradient, MaskImage, MaskLayer, RadialGradient,
};
use crate::paint::{PaintScene, RasterControl, RasterRequest};

use super::{
    Color, CpuRasterizer, NoGlyphMasks, REFERENCE_MASK_ALPHA_ZERO, RasterCancelled, Surface,
    apply_layer_effects, apply_mask_coverage, apply_mask_image, mask_coverage, tile_axis,
};

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the sampled image coordinates are clamped to the tile"
)]
pub(super) fn original_mask_image(
    surface: &mut Surface,
    mask: &MaskLayer,
    offset: PhysicalPoint,
    images: Option<&ImageResources>,
) {
    let tile = mask.tile;
    if tile.size.width <= 0.0 || tile.size.height <= 0.0 {
        return;
    }
    for y in 0..surface.height() {
        for x in 0..surface.width() {
            let document_x = super::u32_to_f32(x) + 0.5 - offset.x;
            let document_y = super::u32_to_f32(y) + 0.5 - offset.y;
            let mut coverage = 0.0;
            if document_x >= mask.clip.origin.x
                && document_y >= mask.clip.origin.y
                && document_x < mask.clip.origin.x + mask.clip.size.width
                && document_y < mask.clip.origin.y + mask.clip.size.height
            {
                let local_x = tile_axis(document_x, tile.origin.x, tile.size.width, mask.repeat_x);
                let local_y = tile_axis(document_y, tile.origin.y, tile.size.height, mask.repeat_y);
                if let (Some(local_x), Some(local_y)) = (local_x, local_y) {
                    coverage = mask_coverage(&mask.image, tile, local_x, local_y, images);
                }
            }
            apply_mask_coverage(surface, x, y, coverage);
        }
    }
}

struct RestoreReference(bool);

impl Drop for RestoreReference {
    fn drop(&mut self) {
        REFERENCE_MASK_ALPHA_ZERO.with(|flag| flag.set(self.0));
    }
}

fn mask_reference<T>(reference: bool, run: impl FnOnce() -> T) -> T {
    let _restore = RestoreReference(REFERENCE_MASK_ALPHA_ZERO.with(|flag| flag.replace(reference)));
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
        "{context}: raw RGBA mismatch {mismatch:?}"
    );
}

fn mixed_surface(width: u32, height: u32) -> Surface {
    let mut surface = Surface::new(width, height, Color::TRANSPARENT);
    for (index, pixel) in surface.pixels_mut().iter_mut().enumerate() {
        *pixel = match index % 7 {
            0 => Color::TRANSPARENT,
            1 => Color::rgba(213, 17, 95, 0),
            2 => Color::rgba(27, 198, 221, 0),
            3 => Color::rgba(2, 3, 4, 1),
            4 => Color::rgba(87, 91, 23, 127),
            5 => Color::rgba(11, 222, 91, 254),
            _ => Color::rgba(99, 142, 241, 255),
        };
    }
    surface
}

fn stops() -> Vec<GradientStop> {
    vec![
        GradientStop {
            offset: 0.0,
            color: Color::rgba(17, 29, 81, 0),
        },
        GradientStop {
            offset: 0.37,
            color: Color::rgba(201, 62, 19, 133),
        },
        GradientStop {
            offset: 0.82,
            color: Color::WHITE,
        },
        GradientStop {
            offset: 1.0,
            color: Color::rgba(77, 191, 24, 25),
        },
    ]
}

fn image_resources() -> (ImageResources, ImageResourceId) {
    let mut resources = ImageResources::default();
    let image = DecodedImage::from_pixels(
        3,
        2,
        vec![
            Color::TRANSPARENT,
            Color::rgba(150, 70, 30, 63),
            Color::WHITE,
            Color::rgba(10, 90, 220, 0),
            Color::rgba(20, 80, 120, 192),
            Color::BLACK,
        ],
    )
    .unwrap();
    let id = resources
        .insert(
            ImageResourceKey {
                owner: NodeId::from_u64(1),
                requested_url: url::Url::parse("https://example.test/neutral-mask.png").unwrap(),
                source_snapshot: String::new(),
                source: ImageSource::CssMask,
                selection_context: ImageSelectionContext::default(),
            },
            image,
            ImageLimits::default(),
        )
        .unwrap();
    (resources, id)
}

fn mask_images(tile: PhysicalRect, resource: ImageResourceId) -> Vec<MaskImage> {
    let mut images = Vec::new();
    for repeating in [false, true] {
        images.push(MaskImage::Linear(LinearGradient {
            rect: tile,
            start: tile.origin,
            end: PhysicalPoint {
                x: tile.right(),
                y: tile.bottom(),
            },
            stops: stops(),
            interpolation: None,
            repeating,
        }));
        images.push(MaskImage::Radial(RadialGradient {
            rect: tile,
            center: tile.origin,
            radius_x: 4.25,
            radius_y: 3.75,
            stops: stops(),
            interpolation: None,
            repeating,
        }));
        images.push(MaskImage::Conic(ConicGradient {
            rect: tile,
            center: tile.origin,
            from_angle: 0.73,
            stops: stops(),
            interpolation: None,
            repeating,
        }));
    }
    images.push(MaskImage::Raster {
        resource,
        destination: tile,
    });
    images.push(MaskImage::Raster {
        resource: ImageResourceId(u64::MAX),
        destination: tile,
    });
    images
}

#[test]
fn all_mask_sources_preserve_hidden_rgb_and_partial_opaque_pixels() {
    let (resources, resource) = image_resources();
    let tile = PhysicalRect::new(-1.25, 2.75, 6.5, 5.25);
    let count = resources.len();
    let bytes = resources.decoded_bytes();
    let source_pixels = resources.get(resource).unwrap().pixels().to_vec();
    let repeats = [(false, false), (true, false), (false, true), (true, true)];
    for image in mask_images(tile, resource) {
        for (repeat_x, repeat_y) in repeats {
            let mask = MaskLayer {
                image: image.clone(),
                tile,
                clip: PhysicalRect::new(-2.25, 1.5, 12.5, 9.75),
                repeat_x,
                repeat_y,
            };
            let offsets = [
                PhysicalPoint::default(),
                PhysicalPoint { x: -0.75, y: 1.25 },
            ];
            for offset in offsets {
                for original in [
                    mixed_surface(15, 11),
                    Surface::new(15, 11, Color::rgba(157, 29, 218, 0)),
                    Surface::new(15, 11, Color::rgba(21, 182, 79, 255)),
                ] {
                    for images in [None, Some(&resources)] {
                        let mut expected = original.clone();
                        original_mask_image(&mut expected, &mask, offset, images);
                        let mut actual = original.clone();
                        apply_mask_image(&mut actual, &mask, offset, images);
                        assert_raw_equal(&actual, &expected, "all mask sources");
                    }
                }
            }
        }
    }
    assert_eq!(resources.len(), count);
    assert_eq!(resources.decoded_bytes(), bytes);
    assert_eq!(resources.get(resource).unwrap().pixels(), source_pixels);
}

#[test]
fn degenerate_nonfinite_masks_and_empty_surfaces_match_original() {
    let (resources, resource) = image_resources();
    let normal = PhysicalRect::new(1.0, 1.0, 7.0, 5.0);
    let mut candidates = mask_images(normal, resource);
    candidates.extend([
        MaskImage::Linear(LinearGradient {
            rect: normal,
            start: PhysicalPoint {
                x: f32::NAN,
                y: 1.0,
            },
            end: PhysicalPoint {
                x: f32::INFINITY,
                y: 1.0,
            },
            stops: stops(),
            interpolation: None,
            repeating: true,
        }),
        MaskImage::Radial(RadialGradient {
            rect: normal,
            center: PhysicalPoint::default(),
            radius_x: f32::NAN,
            radius_y: f32::INFINITY,
            stops: stops(),
            interpolation: None,
            repeating: false,
        }),
        MaskImage::Conic(ConicGradient {
            rect: normal,
            center: PhysicalPoint::default(),
            from_angle: f32::NAN,
            stops: Vec::new(),
            interpolation: None,
            repeating: true,
        }),
    ]);
    for image in candidates {
        for tile in [
            normal,
            PhysicalRect::new(0.0, 0.0, 0.0, 5.0),
            PhysicalRect::new(0.0, 0.0, -1.0, 5.0),
            PhysicalRect::new(f32::NAN, 0.0, f32::NAN, 5.0),
            PhysicalRect::new(0.0, f32::INFINITY, 7.0, f32::INFINITY),
        ] {
            let mask = MaskLayer {
                image: image.clone(),
                tile,
                clip: PhysicalRect::new(-10.0, -10.0, 30.0, 30.0),
                repeat_x: true,
                repeat_y: true,
            };
            for offset in [
                PhysicalPoint::default(),
                PhysicalPoint {
                    x: f32::NAN,
                    y: f32::NEG_INFINITY,
                },
            ] {
                for original in [
                    mixed_surface(13, 9),
                    mixed_surface(0, 0),
                    mixed_surface(0, 3),
                    mixed_surface(3, 0),
                ] {
                    let mut expected = original.clone();
                    original_mask_image(&mut expected, &mask, offset, Some(&resources));
                    let mut actual = original;
                    apply_mask_image(&mut actual, &mask, offset, Some(&resources));
                    assert_raw_equal(&actual, &expected, "degenerate mask");
                }
            }
        }
    }
}

#[test]
fn filter_then_mask_preserves_exact_raw_order() {
    let mut original = Surface::new(96, 83, Color::TRANSPARENT);
    for y in 6..23 {
        for x in 8..33 {
            let index = original.index(x, y).unwrap();
            original.pixels_mut()[index] = Color::rgba(113, 64, 195, 164);
        }
    }
    original.pixels_mut()[0] = Color::rgba(227, 4, 99, 0);
    let filter = FilterEffect {
        operations: vec![
            FilterOperation::Blur(2.25),
            FilterOperation::Brightness(1.2),
            FilterOperation::DropShadow {
                offset_x: -4.5,
                offset_y: 5.0,
                blur: 0.8,
                color: Color::rgba(25, 80, 159, 190),
            },
        ],
    };
    let tile = PhysicalRect::new(3.25, 9.75, 8.5, 6.25);
    let (resources, resource) = image_resources();
    for image in mask_images(tile, resource) {
        let mask = MaskLayer {
            image,
            tile,
            clip: PhysicalRect::new(-2.5, 0.5, 49.75, 47.0),
            repeat_x: true,
            repeat_y: true,
        };
        let offset = PhysicalPoint { x: -0.25, y: 1.5 };
        let mut expected = original.clone();
        mask_reference(true, || {
            apply_layer_effects(
                &mut expected,
                Some(&filter),
                Some(&mask),
                offset,
                Some(&resources),
            );
        });
        let mut actual = original.clone();
        mask_reference(false, || {
            apply_layer_effects(
                &mut actual,
                Some(&filter),
                Some(&mask),
                offset,
                Some(&resources),
            );
        });
        assert_raw_equal(&actual, &expected, "filter then mask");
    }
}

const PAGE: &str = r"<!doctype html><style>
*{box-sizing:border-box}html,body{margin:0}body{background:#e9edf4}
.stage{position:relative;height:600px;overflow:hidden}
.outer{position:absolute;left:23px;top:19px;width:155px;height:90px;
  overflow:hidden;opacity:.73;transform:translate(.5px,1.25px) rotate(-7deg)}
.panel{position:absolute;width:106px;height:76px;
  mask-size:23.5px 19.25px;mask-position:2.5px 1.75px;mask-repeat:repeat}
.tile{position:absolute;left:7px;top:9px;width:41px;height:28px;background:#317cae}
.a{left:12px;top:8px;mask-image:linear-gradient(37deg,transparent,#000 47%,#0008)}
.b{left:171px;top:117px;mask-image:radial-gradient(ellipse,#000,transparent);
  filter:blur(2px) drop-shadow(3px -2px 1px #315a6e99)}
.c{left:11px;top:263px;mask-image:conic-gradient(transparent,#000,#0008,transparent)}
.d{left:900px;top:35px;mask-image:linear-gradient(90deg,#000,transparent)}
</style><div class=stage><div class=outer><div class='panel a'><i class=tile></i></div></div>
<div class='panel b'><i class=tile></i></div><div class='panel c'><i class=tile></i></div>
<div class='panel d'><i class=tile></i></div></div>";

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
    mask_reference(reference, || {
        Document::parse(PAGE).render_reference(options)
    })
}

#[test]
fn mask_document_raster_geometry_diagnostics_and_scroll_match() {
    for dpr in [1.0, 1.25, 2.0] {
        for scroll in [0.0, 87.5, 271.0] {
            let before = document_output(true, dpr, scroll);
            let after = document_output(false, dpr, scroll);
            assert!(
                after.display.list.items().iter().any(|item| {
                    matches!(&item.command, DisplayCommand::PushStackingContext(context)
                        if context.mask.is_some())
                }),
                "actual CSS mask layer required"
            );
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
fn mask_stack_keeps_cooperative_cancel_checks_and_results() {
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
            let result = mask_reference(reference, || {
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
