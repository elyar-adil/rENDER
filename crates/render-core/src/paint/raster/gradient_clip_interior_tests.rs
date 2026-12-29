//! Exact independent conservative-gradient clip raster oracle.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn reference_linear_gradient(
    surface: &mut Surface,
    gradient: &LinearGradient,
    offset: PhysicalPoint,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let rect = translate_rect(gradient.rect, offset);
    let Some(visible) = intersection(Some(rect), clip.map_or(rect, |c| c.rect)) else {
        return true;
    };
    let start = translate_point(gradient.start, offset);
    let end = translate_point(gradient.end, offset);
    let direction_x = end.x - start.x;
    let direction_y = end.y - start.y;
    let length_squared = direction_x * direction_x + direction_y * direction_y;
    if length_squared <= f32::EPSILON {
        return fill_rect(surface, visible, gradient.stops[0].color, clip, control);
    }
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let rect_clip = clip.and_then(RectCellClip::of);
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        for x in left..right {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let point_x = u32_to_f32(x) + 0.5 - start.x;
            let point_y = u32_to_f32(y) + 0.5 - start.y;
            let progress = (point_x * direction_x + point_y * direction_y) / length_squared;
            let color = gradient_color_at(&gradient.stops, progress, gradient.repeating);
            if let Some(index) = surface.index(x, y) {
                surface.pixels[index] = blend(surface.pixels[index], color, coverage);
            }
        }
    }
    true
}

struct CancelAfter {
    calls: AtomicUsize,
    limit: usize,
}

impl CancelAfter {
    fn new(limit: usize) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            limit,
        }
    }
}

impl RasterControl for CancelAfter {
    fn is_cancelled(&self) -> bool {
        self.calls.fetch_add(1, Ordering::Relaxed) >= self.limit
    }
}

fn gradient(start: PhysicalPoint, end: PhysicalPoint, repeating: bool) -> LinearGradient {
    LinearGradient {
        rect: PhysicalRect::new(-1.5, -2.25, 82.5, 45.75),
        start,
        end,
        stops: vec![
            super::super::display_list::GradientStop {
                offset: -0.0,
                color: Color::rgba(20, 144, 251, 31),
            },
            super::super::display_list::GradientStop {
                offset: 0.25,
                color: Color::rgba(211, 173, 11, 200),
            },
            super::super::display_list::GradientStop {
                offset: 0.25,
                color: Color::TRANSPARENT,
            },
            super::super::display_list::GradientStop {
                offset: 0.81,
                color: Color::rgb(177, 21, 99),
            },
        ],
        repeating,
    }
}

fn patterned() -> Surface {
    let mut surface = Surface::new(84, 48, Color::TRANSPARENT);
    for (index, pixel) in surface.pixels_mut().iter_mut().enumerate() {
        let value = u8::try_from(index % 256).unwrap();
        *pixel = Color::rgba(value, value.rotate_left(2), 255 - value, value);
    }
    surface
}

fn point(x: f32, y: f32) -> PhysicalPoint {
    PhysicalPoint { x, y }
}

#[test]
fn gradient_interior_frozen_raster_pixels_and_cancel_calls_are_exact() {
    let rect = PhysicalRect::new(2.3, 3.75, 76.5, 36.25);
    let rect_clip = ClipRegion::rect(rect);
    let mut rounded_clip = ClipRegion::rect(rect);
    rounded_clip.shapes[0] = ClipShape::RoundedRect {
        rect,
        radii: CornerRadii {
            top_left: 6.5,
            top_right: 2.5,
            bottom_left: 5.25,
            bottom_right: 9.75,
        },
    };
    let mixed_clip = combine_clip(
        Some(&rounded_clip),
        &ClipRegion::rect(PhysicalRect::new(5.5, 4.25, 69.75, 35.0)),
    )
    .unwrap();
    let (multi_rounded, polygon, circle, ellipse) = further_clips(&rounded_clip);
    let clips = [
        None,
        Some(&rect_clip),
        Some(&rounded_clip),
        Some(&mixed_clip),
        Some(&multi_rounded),
        Some(&polygon),
        Some(&circle),
        Some(&ellipse),
    ];
    let pairs = [
        (point(-3.5, 0.0), point(83.0, -0.0)),
        (point(85.25, 19.5), point(-1.0, 19.5)),
        (point(0.0, -4.5), point(-0.0, 50.25)),
        (point(42.0, 50.25), point(42.0, -4.5)),
        (point(40.5, 0.5), point(70.5, 0.5)),
        (point(0.5, 20.5), point(0.5, 10.5)),
        (point(1.5, 2.5), point(80.0, 32.0)),
        (point(1.5, 2.5), point(80.0, 2.500_001)),
        (point(4.25, 3.0), point(4.25, 3.0)),
    ];
    let mut count = 0;
    for (start, end) in pairs {
        for repeating in [false, true] {
            let mut gradient = gradient(start, end, repeating);
            for stop_case in 0..3 {
                if stop_case == 1 {
                    gradient.stops.truncate(2);
                    gradient.stops[1].offset = -0.0;
                } else if stop_case == 2 {
                    gradient.stops.truncate(1);
                }
                for offset in [point(0.0, 0.0), point(0.25, -0.75)] {
                    for clip in &clips {
                        for limit in [0, 1, 17, 80] {
                            let mut old = patterned();
                            let mut new = old.clone();
                            let before = new.pixels().as_ptr();
                            let old_cancel = CancelAfter::new(limit);
                            let new_cancel = CancelAfter::new(limit);
                            assert_eq!(
                                reference_linear_gradient(
                                    &mut old,
                                    &gradient,
                                    offset,
                                    *clip,
                                    Some(&old_cancel)
                                ),
                                paint_linear_gradient(
                                    &mut new,
                                    &gradient,
                                    offset,
                                    *clip,
                                    Some(&new_cancel)
                                )
                            );
                            assert_eq!(old, new);
                            assert_eq!(new.pixels().as_ptr(), before);
                            assert_eq!(
                                old_cancel.calls.load(Ordering::Relaxed),
                                new_cancel.calls.load(Ordering::Relaxed)
                            );
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(count, 3456);
    eprintln!(
        "GRADIENT_INTERIOR_EXACT_PASS {count} actual frozen raster surfaces/offsets/clips/cancel; exact Color and pointer"
    );
}

fn further_clips(rounded: &ClipRegion) -> (ClipRegion, ClipRegion, ClipRegion, ClipRegion) {
    let inner = PhysicalRect::new(5.25, 3.75, 69.5, 36.0);
    let mut second_rounded = ClipRegion::rect(inner);
    second_rounded.shapes[0] = ClipShape::RoundedRect {
        rect: inner,
        radii: CornerRadii {
            top_left: 3.5,
            top_right: 7.0,
            bottom_left: 4.0,
            bottom_right: 7.25,
        },
    };
    let multi_rounded = combine_clip(Some(rounded), &second_rounded).unwrap();
    let mut polygon = ClipRegion::rect(inner);
    polygon.shapes[0] = ClipShape::polygon(
        [
            point(5.5, 4.0),
            point(74.0, 6.0),
            point(61.0, 39.5),
            point(9.0, 33.5),
        ],
        super::super::display_list::ClipFillRule::EvenOdd,
    );
    let polygon = combine_clip(Some(rounded), &polygon).unwrap();
    let mut circle = ClipRegion::rect(inner);
    circle.shapes[0] = ClipShape::Circle {
        center: point(39.0, 21.5),
        radius: 19.25,
    };
    let mut ellipse = ClipRegion::rect(inner);
    ellipse.shapes[0] = ClipShape::Ellipse {
        center: point(39.0, 21.5),
        radii: crate::layout::PhysicalSize {
            width: 32.5,
            height: 17.25,
        },
    };
    (multi_rounded, polygon, circle, ellipse)
}

fn make_pair(rect: PhysicalRect, radius: f32, two_rounded: bool) -> ClipRegion {
    let mut clip = ClipRegion::rect(rect);
    clip.shapes[0] = ClipShape::RoundedRect {
        rect,
        radii: CornerRadii {
            top_left: radius,
            top_right: radius * 0.75,
            bottom_left: radius * 0.5,
            bottom_right: radius * 0.25,
        },
    };
    let second = PhysicalRect::new(
        rect.origin.x + 0.5,
        rect.origin.y + 0.25,
        rect.size.width - 1.0,
        rect.size.height - 0.5,
    );
    clip.shapes[1] = if two_rounded {
        ClipShape::RoundedRect {
            rect: second,
            radii: CornerRadii {
                top_left: radius * 0.25,
                top_right: radius * 0.5,
                bottom_left: radius * 0.75,
                bottom_right: radius,
            },
        }
    } else {
        ClipShape::Rect(second)
    };
    clip.shape_count = 2;
    clip
}

#[test]
fn gradient_interior_proof_matches_every_old_sample_including_huge_cells() {
    let mut count = 0;
    let mut proven = 0;
    for base in [0, 2_097_149, 4_194_301, 8_388_603] {
        let coord = u32_to_f32(base);
        let rect = PhysicalRect::new(coord + 0.125, coord + 0.375, 28.5, 20.25);
        for radius in [0.0, 0.125, 1.25, 6.75, 40.0] {
            for two_rounded in [false, true] {
                let clip = make_pair(rect, radius, two_rounded);
                let old_rect = RectCellClip::of(&clip);
                let proof = GradientClipInterior::new(Some(&clip), old_rect);
                for x in base..base + 32 {
                    for y in base..base + 24 {
                        let expected = pixel_coverage(Some(&clip), old_rect, x, y);
                        if proof.is_some_and(|bounds| bounds.covers(x, y)) {
                            assert_eq!(expected.to_bits(), 1.0_f32.to_bits());
                            assert_eq!(
                                clip_coverage(
                                    Some(&clip),
                                    u32_to_f32(x) + 0.5,
                                    u32_to_f32(y) + 0.5
                                )
                                .to_bits(),
                                1.0_f32.to_bits()
                            );
                            proven += 1;
                        }
                        count += 1;
                    }
                }
            }
        }
    }
    assert_eq!(count, 30_720);
    assert!(proven > 0 && proven < count);
    eprintln!(
        "GRADIENT_INTERIOR_PROOF_PASS {count} old coverage cells including high fractional and normalized radii; {proven} exact fully covered cells"
    );
}

#[test]
fn gradient_interior_rejects_every_unsupported_or_unsafe_clip() {
    let rect = PhysicalRect::new(0.0, 0.0, 84.0, 48.0);
    let rect_clip = ClipRegion::rect(rect);
    assert!(GradientClipInterior::new(None, None).is_none());
    assert!(GradientClipInterior::new(Some(&rect_clip), RectCellClip::of(&rect_clip)).is_none());
    let mut rounded = make_pair(rect, 4.0, true);
    rounded.shape_count = 1;
    assert!(GradientClipInterior::new(Some(&rounded), None).is_none());
    let (multi, polygon, circle, ellipse) = further_clips(&rounded);
    assert!(GradientClipInterior::new(Some(&multi), None).is_some());
    for clip in [&polygon, &circle, &ellipse] {
        assert!(GradientClipInterior::new(Some(clip), None).is_none());
    }
    for radius in [f32::NAN, f32::INFINITY, -1.0, 1000.0] {
        let invalid = make_pair(rect, radius, true);
        assert!(GradientClipInterior::new(Some(&invalid), None).is_none());
    }
    for invalid in [
        PhysicalRect::new(f32::NAN, 0.0, 84.0, 48.0),
        PhysicalRect::new(0.0, f32::INFINITY, 84.0, 48.0),
        PhysicalRect::new(0.0, 0.0, 0.0, 48.0),
        PhysicalRect::new(0.0, 0.0, f32::INFINITY, 48.0),
    ] {
        let clip = make_pair(invalid, 1.0, true);
        assert!(GradientClipInterior::new(Some(&clip), None).is_none());
    }
    let large = make_pair(
        PhysicalRect::new(8_388_600.0, 8_388_600.0, 24.0, 24.0),
        0.0,
        true,
    );
    let proof = GradientClipInterior::new(Some(&large), None).unwrap();
    assert!(!proof.covers(1 << 23, 8_388_603));
    assert!(!proof.covers(8_388_603, 1 << 23));
    assert!(!proof.covers(u32::MAX, u32::MAX));
    // Near a float rounding boundary a sample can reach x+1; never claim
    // that cell when its far edge equals an exclusive bound.
    let rounding = GradientClipInterior {
        left: 0.0,
        top: 0.0,
        right: 4_194_304.0,
        bottom: 8.0,
    };
    assert!(!rounding.covers(4_194_303, 3));
    eprintln!(
        "GRADIENT_INTERIOR_REJECT_PASS exact unsupported shapes, nonfinite/invalid geometry, huge cells and exclusive far edge"
    );
}

#[test]
fn opaque_two_stop_rows_match_frozen_gradient_pixels_and_cancellation() {
    let clip_a = ClipRegion::rect(PhysicalRect::new(2.3, 3.75, 76.5, 36.25));
    let clip_b = combine_clip(
        Some(&clip_a),
        &ClipRegion::rect(PhysicalRect::new(5.5, 4.25, 69.75, 35.0)),
    )
    .unwrap();
    let mut clip_c = clip_a;
    clip_c.shapes[0] = ClipShape::RoundedRect {
        rect: clip_a.rect,
        radii: CornerRadii {
            top_left: 4.0,
            top_right: 7.0,
            bottom_left: 3.0,
            bottom_right: 2.0,
        },
    };
    let clips = [None, Some(&clip_a), Some(&clip_b), Some(&clip_c)];
    let mut count = 0;
    for (start, end) in [
        (point(-4.5, 0.0), point(85.0, 0.0)),
        (point(85.0, 1.5), point(-0.0, 1.5)),
        (point(0.0, -3.0), point(-0.0, 51.0)),
        (point(1.5, 2.5), point(80.0, 32.0)),
        (point(4.25, 3.0), point(4.25, 3.0)),
        (point(f32::MIN, f32::MAX), point(f32::MAX, f32::MIN)),
    ] {
        let mut gradient = gradient(start, end, false);
        gradient.stops.truncate(2);
        gradient.stops[0].color = Color::rgb(23, 191, 30);
        gradient.stops[1].color = Color::rgb(245, 13, 199);
        for (a, b) in [
            (0.0, 1.0),
            (0.25, 0.81),
            (0.5, 0.5),
            (-0.5, 1.5),
            (0.7, 0.3),
        ] {
            gradient.stops[0].offset = a;
            gradient.stops[1].offset = b;
            for offset in [point(0.0, 0.0), point(0.25, -0.75)] {
                for clip in clips {
                    for limit in [0, 1, 17, 80] {
                        let mut old = patterned();
                        let mut new = old.clone();
                        let old_cancel = CancelAfter::new(limit);
                        let new_cancel = CancelAfter::new(limit);
                        assert_eq!(
                            reference_linear_gradient(
                                &mut old,
                                &gradient,
                                offset,
                                clip,
                                Some(&old_cancel)
                            ),
                            paint_linear_gradient(
                                &mut new,
                                &gradient,
                                offset,
                                clip,
                                Some(&new_cancel)
                            ),
                        );
                        assert_eq!(new, old);
                        assert_eq!(
                            old_cancel.calls.load(Ordering::Relaxed),
                            new_cancel.calls.load(Ordering::Relaxed)
                        );
                        count += 1;
                    }
                }
            }
        }
    }
    assert_eq!(count, 960);
    eprintln!("OPAQUE_TWO_STOP_GRADIENT_EXACT {count} frozen surfaces and cancellation counts");
}
