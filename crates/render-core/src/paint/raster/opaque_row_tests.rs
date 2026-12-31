//! Independent exact production row regression tests.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

// The production helper intentionally admits only one caller at once. Run the
// two actual-helper participation tests independently of one another.
static HELPER_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Frozen legacy implementation of fill_rect at the reviewed source parent.
// Keep the float blend and original coverage/cancellation ordering unchanged.
fn reference_fill_rect(
    surface: &mut Surface,
    rect: PhysicalRect,
    color: Color,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    if color.alpha == 0 || rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return true;
    }
    let Some(rect) = intersection(Some(rect), clip.map_or(rect, |c| c.rect)) else {
        return true;
    };
    let rect_clip = clip.and_then(RectCellClip::of);
    let mut left = floor_to_u32(rect.origin.x);
    let mut top = floor_to_u32(rect.origin.y);
    let mut right = ceil_to_u32(rect.right().min(u32_to_f32(surface.width)));
    let mut bottom = ceil_to_u32(rect.bottom().min(u32_to_f32(surface.height)));
    if let Some(rect_clip) = rect_clip {
        left = left.max(floor_to_u32(rect_clip.left));
        top = top.max(floor_to_u32(rect_clip.top));
        right = right.min(ceil_to_u32(rect_clip.right));
        bottom = bottom.min(ceil_to_u32(rect_clip.bottom));
    }
    let (fast_left, fast_right, fast_top, fast_bottom) =
        full_coverage_interior(clip, rect_clip, (left, right, top, bottom));
    let width = usize::try_from(surface.width).unwrap_or(usize::MAX);
    for y in fast_top..fast_bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let Some(start) = usize::try_from(y)
            .ok()
            .and_then(|row| row.checked_mul(width))
            .and_then(|row| row.checked_add(usize::try_from(fast_left).ok()?))
        else {
            continue;
        };
        let Some(end) = usize::try_from(y)
            .ok()
            .and_then(|row| row.checked_mul(width))
            .and_then(|row| row.checked_add(usize::try_from(fast_right).ok()?))
        else {
            continue;
        };
        let Some(row) = surface.pixels.get_mut(start..end) else {
            continue;
        };
        if color.alpha == u8::MAX {
            row.fill(color);
        } else {
            for pixel in row {
                *pixel = blend(*pixel, color, 1.0);
            }
        }
    }
    // The clip edge cells, plus everything when the clip is not rect-only.
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let interior_row = y >= fast_top && y < fast_bottom;
        let (first_end, second_start) = if interior_row {
            (fast_left, fast_right)
        } else {
            (right, right)
        };
        for (start, end) in [(left, first_end), (second_start, right)] {
            for x in start..end {
                let coverage = pixel_coverage(clip, rect_clip, x, y);
                if coverage <= 0.0 {
                    continue;
                }
                if let Some(index) = surface.index(x, y) {
                    surface.pixels[index] = blend(surface.pixels[index], color, coverage);
                }
            }
        }
    }
    true
}

#[test]
fn full_coverage_opaque_integer_matches_actual_float_blend_exhaustively() {
    let mut count = 0u32;
    for alpha in 0..=u8::MAX {
        for source in 0..=u8::MAX {
            let src = Color::rgba(source, 255 - source, source.rotate_left(3), alpha);
            let row = FullCoverageAlpha::new(src);
            for destination in 0..=u8::MAX {
                let dst = Color::rgb(destination, 255 - destination, destination.rotate_left(5));
                assert_eq!(row.over_opaque(dst), blend(dst, src, 1.0));
                count += 1;
            }
        }
    }
    assert_eq!(count, 16_777_216);
    eprintln!("OPAQUE_ROW_EXHAUSTIVE_PASS {count} actual legacy floating blend combinations");
}

#[test]
fn mixed_alpha_rows_preserve_every_rgba_and_transparent_fallback() {
    let mut original = Vec::new();
    for alpha in 0..=u8::MAX {
        original.push(Color::rgba(alpha, 255 - alpha, alpha.rotate_left(2), alpha));
        original.push(Color::rgb(255 - alpha, alpha, alpha.rotate_left(3)));
    }
    for alpha in 0..=u8::MAX {
        let src = Color::rgba(27, 191, 99, alpha);
        let mut row = original.clone();
        FullCoverageAlpha::new(src).paint_row(&mut row);
        let expected: Vec<_> = original
            .iter()
            .map(|&pixel| blend(pixel, src, 1.0))
            .collect();
        assert_eq!(row, expected);
    }
    eprintln!("OPAQUE_ROW_MIXED_PASS 131072 exact mixed alpha pixels");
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

fn patterned_surface() -> Surface {
    let mut surface = Surface::new(41, 29, Color::WHITE);
    for (index, pixel) in surface.pixels_mut().iter_mut().enumerate() {
        let v = u8::try_from(index % 256).unwrap();
        let alpha = if index.is_multiple_of(3) { 255 } else { v };
        *pixel = Color::rgba(v, 255 - v, v.rotate_left(3), alpha);
    }
    surface
}

#[test]
fn full_coverage_rows_clips_and_cancellation_match_legacy_path() {
    let bounds = PhysicalRect::new(1.25, 0.75, 35.5, 25.5);
    let rect_clip = ClipRegion::rect(bounds);
    let mut rounded_clip = ClipRegion::rect(bounds);
    rounded_clip.set_shape(
        0,
        ClipShape::RoundedRect {
            rect: bounds,
            radii: CornerRadii {
                top_left: 4.5,
                top_right: 7.0,
                bottom_right: 3.0,
                bottom_left: 5.5,
            },
        },
    );
    let variants = [None, Some(rect_clip), Some(rounded_clip)];
    let rects = [
        PhysicalRect::new(0.0, 0.0, 41.0, 29.0),
        PhysicalRect::new(3.5, 4.25, 25.75, 15.5),
        PhysicalRect::new(38.25, 25.0, 7.0, 7.0),
    ];
    for clip in &variants {
        for rect in rects {
            for alpha in [0, 1, 63, 127, 128, 254, 255] {
                let color = Color::rgba(24, 151, 217, alpha);
                let mut old = patterned_surface();
                let mut new = old.clone();
                for _ in 0..3 {
                    assert_eq!(
                        reference_fill_rect(&mut old, rect, color, clip.as_ref(), None),
                        fill_rect(&mut new, rect, color, clip.as_ref(), None)
                    );
                    assert_eq!(old, new);
                }
                // Compare the actual partial surface and exact number/order of
                // row cancellation checks, not only the bool returned.
                for limit in [0, 1, 5, 27, 60] {
                    let mut old = patterned_surface();
                    let mut new = old.clone();
                    let old_cancel = CancelAfter::new(limit);
                    let new_cancel = CancelAfter::new(limit);
                    assert_eq!(
                        reference_fill_rect(
                            &mut old,
                            rect,
                            color,
                            clip.as_ref(),
                            Some(&old_cancel)
                        ),
                        fill_rect(&mut new, rect, color, clip.as_ref(), Some(&new_cancel))
                    );
                    assert_eq!(
                        old_cancel.calls.load(Ordering::Relaxed),
                        new_cancel.calls.load(Ordering::Relaxed)
                    );
                    assert_eq!(old, new);
                }
            }
        }
    }
    eprintln!(
        "OPAQUE_ROW_CLIP_CANCEL_PASS exact legacy pixels and cancellation for mixed destinations, clipped/fractional/rounded geometry and repeated paint"
    );
}

#[test]
fn translated_mixed_alpha_rows_match_original_float_reference() {
    let mut original = Vec::new();
    let mut source = Vec::new();
    for i in 0..131_072usize {
        let v = u8::try_from(i % 256).unwrap();
        let a = u8::try_from((i / 256) % 256).unwrap();
        original.push(Color::rgba(v, a, v ^ a, if i < 65_536 { 255 } else { a }));
        source.push(Color::rgba(a, v, 255 - a, a ^ v));
    }
    for opacity in [0.0, 0.125, 0.5, 0.999, 1.0, 1.25] {
        let expected = original
            .iter()
            .zip(&source)
            .map(|(&d, &s)| {
                if s.alpha == 0 {
                    d
                } else {
                    blend(d, s, opacity)
                }
            })
            .collect::<Vec<_>>();
        let mut actual = original.clone();
        blend_translated_row(&mut actual, &source, opacity);
        assert_eq!(actual, expected);
    }
}

#[test]
fn independent_blit_rows_match_serial_clip_and_alpha() {
    #[derive(Default)]
    struct Control(std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>);
    impl RasterControl for Control {
        fn is_cancelled(&self) -> bool {
            self.0.lock().unwrap().insert(std::thread::current().id());
            false
        }
        fn allow_parallel_rows(&self) -> bool {
            true
        }
    }
    let _exclusive = HELPER_TEST.lock().unwrap();
    let mut source = Surface::new(1250, 850, Color::TRANSPARENT);
    for (i, pixel) in source.pixels_mut().iter_mut().enumerate() {
        let v = u8::try_from(i % 256).unwrap();
        *pixel = Color::rgba(v, 255 - v, v.rotate_left(3), v);
    }
    let mut dest = Surface::new(1210, 800, Color::WHITE);
    for (i, pixel) in dest.pixels_mut().iter_mut().enumerate() {
        let v = u8::try_from(i % 256).unwrap();
        *pixel = Color::rgba(
            v,
            255 - v,
            v.rotate_left(4),
            if i % 3 == 0 { v } else { 255 },
        );
    }
    for opacity in [0.4, 1.0] {
        let mut serial = dest.clone();
        let mut parallel = dest.clone();
        let clip = Some(PhysicalRect::new(21.25, 17.5, 1150.5, 755.25));
        let control = Control::default();
        let bounds = (8, 14, 1230, 830);
        assert!(blit_translated(
            &mut serial,
            &source,
            bounds,
            false,
            -7,
            -4,
            opacity,
            clip,
            None
        ));
        assert!(blit_translated(
            &mut parallel,
            &source,
            bounds,
            false,
            -7,
            -4,
            opacity,
            clip,
            Some(&control)
        ));
        assert_eq!(serial.pixels(), parallel.pixels());
        assert_eq!(
            control.0.lock().unwrap().len(),
            2,
            "actual helper participated"
        );
    }
}

#[test]
fn parallel_gradient_rows_match_original_pixel_order() {
    #[derive(Default)]
    struct Control(std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>);
    impl RasterControl for Control {
        fn is_cancelled(&self) -> bool {
            self.0.lock().unwrap().insert(std::thread::current().id());
            false
        }
        fn allow_parallel_rows(&self) -> bool {
            true
        }
    }
    let _exclusive = HELPER_TEST.lock().unwrap();
    let rect = PhysicalRect::new(4.25, 6.875, 1180.75, 690.25);
    let gradient = LinearGradient {
        rect,
        start: PhysicalPoint {
            x: 101.25,
            y: -17.5,
        },
        end: PhysicalPoint {
            x: 1191.75,
            y: 673.625,
        },
        stops: vec![
            super::super::display_list::GradientStop {
                offset: 0.0,
                color: Color::rgba(133, 22, 89, 85),
            },
            super::super::display_list::GradientStop {
                offset: 0.33,
                color: Color::rgba(5, 155, 210, 217),
            },
            super::super::display_list::GradientStop {
                offset: 1.0,
                color: Color::WHITE,
            },
        ],
        repeating: false,
    };
    let clip = ClipRegion::rect(PhysicalRect::new(14.125, 23.375, 1094.875, 644.5));
    let mut reference = Surface::new(1240, 720, Color::WHITE);
    let mut parallel = reference.clone();
    let visible = intersection(Some(rect), clip.rect).unwrap();
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right());
    let bottom = ceil_to_u32(visible.bottom());
    let start = gradient.start;
    let dx = gradient.end.x - start.x;
    let dy = gradient.end.y - start.y;
    let squared = dx * dx + dy * dy;
    let rect_clip = RectCellClip::of(&clip);
    for y in top..bottom {
        for x in left..right {
            let coverage = pixel_coverage(Some(&clip), rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let px = u32_to_f32(x) + 0.5 - start.x;
            let py = u32_to_f32(y) + 0.5 - start.y;
            let progress = (px * dx + py * dy) / squared;
            let color = gradient_color_at(&gradient.stops, progress, gradient.repeating);
            let index = reference.index(x, y).unwrap();
            reference.pixels[index] = blend(reference.pixels[index], color, coverage);
        }
    }
    let control = Control::default();
    assert!(paint_linear_gradient(
        &mut parallel,
        &gradient,
        PhysicalPoint::default(),
        Some(&clip),
        Some(&control)
    ));
    assert_eq!(reference.pixels(), parallel.pixels());
    assert_eq!(
        control.0.lock().unwrap().len(),
        2,
        "actual helper participated"
    );
}

#[test]
fn scoped_row_helper_reuses_worker_and_does_not_queue_a_competing_request() {
    let helper = RowHelper::new().expect("one private test helper");
    let lease = helper.reserve().expect("idle helper");
    assert!(
        helper.reserve().is_none(),
        "busy helper falls back to the caller"
    );
    let worker_id = lease.0.pool.install(|| std::thread::current().id());
    drop(lease);
    let second = helper.reserve().expect("released helper");
    assert_eq!(
        second.0.pool.install(|| std::thread::current().id()),
        worker_id
    );
    drop(second);

    // The exact drawing test uses a real borrowed disjoint surface slice.
    let _exclusive = HELPER_TEST.lock().unwrap();
    let mut colors = vec![Color::TRANSPARENT; 1024];
    let paint = |pixels: &mut [Color], first: usize| {
        for (index, row) in pixels.as_chunks_mut::<32>().0.iter_mut().enumerate() {
            row.fill(Color::rgb(u8::try_from(first + index).unwrap(), 17, 42));
        }
        true
    };
    assert!(paint_independent_rows(&mut colors, 32, 0, true, paint));
    assert!(
        colors
            .as_chunks::<32>()
            .0
            .iter()
            .enumerate()
            .all(|(i, row)| {
                row.iter()
                    .all(|pixel| *pixel == Color::rgb(u8::try_from(i).unwrap(), 17, 42))
            })
    );
}
