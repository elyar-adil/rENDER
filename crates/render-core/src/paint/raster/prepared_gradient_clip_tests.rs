//! Exact independent prepared-gradient clip raster oracle.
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
fn prepared_clip_frozen_raster_pixels_and_cancel_calls_are_exact() {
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
        Some(rect_clip),
        Some(rounded_clip),
        Some(mixed_clip),
        Some(multi_rounded),
        Some(polygon),
        Some(circle),
        Some(ellipse),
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
                                    clip.as_ref(),
                                    Some(&old_cancel)
                                ),
                                paint_linear_gradient(
                                    &mut new,
                                    &gradient,
                                    offset,
                                    clip.as_ref(),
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
        "PREPARED_GRADIENT_CLIP_EXACT_PASS {count} actual frozen raster surfaces/offsets/clips/cancel; exact Color and pointer"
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

#[test]
fn prepared_clip_exact_invariant_at_fractional_and_huge_cells() {
    let rect = PhysicalRect::new(1.3, 2.75, 70.5, 35.25);
    let rect_clip = ClipRegion::rect(rect);
    let mut rounded = rect_clip;
    rounded.shapes[0] = ClipShape::RoundedRect {
        rect,
        radii: CornerRadii {
            top_left: 7.25,
            top_right: 5.5,
            bottom_left: 12.0,
            bottom_right: 3.25,
        },
    };
    let mixed = combine_clip(
        Some(&rounded),
        &ClipRegion::rect(PhysicalRect::new(3.5, 4.25, 65.5, 31.5)),
    )
    .unwrap();
    let (multi, polygon, circle, ellipse) = further_clips(&rounded);
    let large_rect = PhysicalRect::new(8_388_602.0, 8_388_603.0, 32.0, 32.0);
    let large = ClipRegion::rect(large_rect);
    let mut large_rounded = large;
    large_rounded.shapes[0] = ClipShape::RoundedRect {
        rect: large_rect,
        radii: CornerRadii {
            top_left: 3.0,
            top_right: 4.0,
            bottom_left: 5.0,
            bottom_right: 7.0,
        },
    };
    let large_mixed = combine_clip(Some(&large), &large_rounded).unwrap();
    let clips = [
        None,
        Some(rect_clip),
        Some(rounded),
        Some(mixed),
        Some(multi),
        Some(polygon),
        Some(circle),
        Some(ellipse),
        Some(large),
        Some(large_rounded),
        Some(large_mixed),
    ];
    let mut count = 0;
    for clip in &clips {
        let old_rect = clip.as_ref().and_then(RectCellClip::of);
        let prepared = PreparedGradientClip::new(clip.as_ref());
        for x in (0..84).chain([8_388_602, 8_388_607, 8_388_608, 8_388_630, u32::MAX]) {
            for y in (0..48).chain([8_388_603, 8_388_607, 8_388_608, 8_388_630, u32::MAX]) {
                assert_eq!(
                    pixel_coverage(clip.as_ref(), old_rect, x, y).to_bits(),
                    prepared.coverage(x, y).to_bits()
                );
                count += 1;
            }
        }
    }
    assert_eq!(count, 51_887);
    eprintln!(
        "PREPARED_GRADIENT_CLIP_INVARIANT_PASS {count} bit-exact coverage cells including huge coordinates and complex clips"
    );
}
