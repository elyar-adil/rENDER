//! Independent exact production row regression tests.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    rounded_clip.shapes[0] = ClipShape::RoundedRect {
        rect: bounds,
        radii: CornerRadii {
            top_left: 4.5,
            top_right: 7.0,
            bottom_right: 3.0,
            bottom_left: 5.5,
        },
    };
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
fn opaque_block_proof_rejects_hidden_mismatch_and_transparency() {
    let base = Color::rgb(17, 73, 109);
    let mut block = [base; 128];
    assert!(matches!(
        FullCoverageAlpha::prove_opaque_block(&block),
        OpaqueBlockProof::Uniform(color) if color == base
    ));
    for position in [1, 63, 65, 126] {
        block[position] = Color::rgb(17, 73, 110);
        assert!(matches!(
            FullCoverageAlpha::prove_opaque_block(&block),
            OpaqueBlockProof::FullReject
        ));
        block[position] = base;
    }
    for position in [0, 64, 127] {
        block[position] = Color::rgba(17, 73, 109, 254);
        assert!(matches!(
            FullCoverageAlpha::prove_opaque_block(&block),
            OpaqueBlockProof::FastReject
        ));
        block[position] = base;
    }
    block.fill(Color::rgba(17, 73, 109, 200));
    assert!(matches!(
        FullCoverageAlpha::prove_opaque_block(&block),
        OpaqueBlockProof::FastReject
    ));
    eprintln!("OPAQUE_ROW_BLOCK_PROOF_PASS all-cell proof and exact reject classes");
}

fn adaptive_pattern(width: usize, pattern: usize) -> Vec<Color> {
    let base = Color::rgb(17, 73, 109);
    let changed = Color::rgb(173, 79, 19);
    (0..width)
        .map(|x| {
            let value = u8::try_from(x % 256).unwrap();
            match pattern {
                1 => Color::rgb(value, 255 - value, value.rotate_left(3)),
                2 if x == 126 => changed,
                3 if x % 128 == 126 => changed,
                4 if x % 128 == 126 => Color::rgba(17, 73, 109, 254),
                5 => Color::rgba(17, 73, 109, 126),
                6 if x >= width / 2 => changed,
                7 if x == width.saturating_sub(2) => changed,
                _ => base,
            }
        })
        .collect()
}

#[test]
fn adaptive_opaque_rows_match_direct_and_legacy_across_boundaries() {
    let mut pixels = 0;
    for width in [
        1, 64, 127, 128, 255, 511, 512, 513, 639, 640, 641, 1279, 1280, 2560,
    ] {
        for pattern in 0..8 {
            let initial = adaptive_pattern(width, pattern);
            for alpha in [0, 1, 63, 127, 128, 254, 255] {
                let source = Color::rgba(37, 219, 7, alpha);
                let mixer = FullCoverageAlpha::new(source);
                let mut actual = initial.clone();
                let pointer = actual.as_ptr();
                let mut direct = initial.clone();
                if width >= 512 {
                    mixer.paint_row_adaptive(&mut actual);
                } else {
                    mixer.paint_row(&mut actual);
                }
                mixer.paint_row(&mut direct);
                assert_eq!(actual.as_ptr(), pointer);
                assert_eq!(actual, direct);
                let legacy: Vec<_> = initial
                    .iter()
                    .map(|&pixel| blend(pixel, source, 1.0))
                    .collect();
                assert_eq!(actual, legacy);
                pixels += width;
            }
        }
    }
    assert_eq!(pixels, 512_400);
    eprintln!("OPAQUE_ROW_ADAPTIVE_EXACT_PASS {pixels} exact direct and legacy pixels");
}

#[test]
fn adaptive_wide_fill_rect_preserves_partial_surface_on_cancel() {
    let rect = PhysicalRect::new(0.0, 0.0, 641.0, 16.0);
    let clip = ClipRegion::rect(PhysicalRect::new(0.5, 0.5, 639.5, 14.5));
    let source = Color::rgba(123, 77, 219, 129);
    for pattern in [0, 1, 3, 4, 5] {
        let mut initial = Surface::new(641, 16, Color::WHITE);
        for row in initial.pixels_mut().chunks_mut(641) {
            row.copy_from_slice(&adaptive_pattern(641, pattern));
        }
        for clip in [None, Some(&clip)] {
            for limit in [0, 1, 5, 20, 40] {
                let mut old = initial.clone();
                let mut new = initial.clone();
                let old_cancel = CancelAfter::new(limit);
                let new_cancel = CancelAfter::new(limit);
                assert_eq!(
                    reference_fill_rect(&mut old, rect, source, clip, Some(&old_cancel)),
                    fill_rect(&mut new, rect, source, clip, Some(&new_cancel))
                );
                assert_eq!(
                    old_cancel.calls.load(Ordering::Relaxed),
                    new_cancel.calls.load(Ordering::Relaxed)
                );
                assert_eq!(old, new);
            }
        }
    }
    eprintln!("OPAQUE_ROW_ADAPTIVE_CANCEL_PASS wide rows and clipped edge cancellation exact");
}
