use super::*;
use std::time::Instant;

/// Independent previous per-cell source and coverage loop, including raw
/// transparent RGB and each original destination-row cancellation check.
fn reference(
    dst: &mut Surface,
    src: &Surface,
    origin_x: i64,
    origin_y: i64,
    (left, right, top, bottom): PixelBounds,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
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
            let (Some(sx), Some(sy)) = (
                i64::from(x)
                    .checked_sub(origin_x)
                    .and_then(|v| u32::try_from(v).ok()),
                i64::from(y)
                    .checked_sub(origin_y)
                    .and_then(|v| u32::try_from(v).ok()),
            ) else {
                continue;
            };
            if let (Some(color), Some(index)) = (src.pixel(sx, sy), dst.index(x, y)) {
                dst.pixels[index] = blend(dst.pixels[index], color, coverage);
            }
        }
    }
    true
}

fn patterned(width: u32, height: u32, mode: u8) -> Surface {
    let mut surface = Surface::new(width, height, Color::TRANSPARENT);
    for (index, pixel) in surface.pixels.iter_mut().enumerate() {
        let state = u32::try_from(index)
            .expect("bounded test surface")
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        let [red, green, blue, alpha] = state.to_le_bytes();
        *pixel = Color::rgba(
            red,
            green,
            blue,
            match mode {
                0 => 255,
                1 => alpha,
                2 => 0,
                _ => {
                    if index % 17 < 15 {
                        255
                    } else {
                        alpha
                    }
                }
            },
        );
    }
    surface
}

#[test]
fn cached_image_row_reduction_matches_raw_scalar_for_all_clips_and_alpha_modes() {
    let area = PhysicalRect::new(2.25, 3.75, 77.5, 47.75);
    let rect = ClipRegion::rect(area);
    let mut rounded = ClipRegion::rect(area);
    rounded.set_shape(
        0,
        ClipShape::RoundedRect {
            rect: area,
            radii: CornerRadii {
                top_left: 13.0,
                top_right: 7.5,
                bottom_left: 18.0,
                bottom_right: 4.0,
            },
        },
    );
    let mut mixed = rect;
    mixed.set_shape(
        1,
        ClipShape::RoundedRect {
            rect: PhysicalRect::new(1.5, 4.25, 75.5, 42.25),
            radii: CornerRadii {
                top_left: 5.0,
                top_right: 14.5,
                bottom_left: 3.0,
                bottom_right: 10.0,
            },
        },
    );
    let mut ellipse = rect;
    ellipse.set_shape(
        1,
        ClipShape::Ellipse {
            center: PhysicalPoint { x: 36.25, y: 26.75 },
            radii: PhysicalSize {
                width: 35.0,
                height: 21.0,
            },
        },
    );
    let bounds = (0, 83, 0, 55);
    for source_mode in 0..4 {
        let src = patterned(76, 49, source_mode);
        for destination_mode in 0..4 {
            for (x, y) in [(0, 0), (-8, -6), (12, 9), (42, 30)] {
                for clip in [
                    None,
                    Some(&rect),
                    Some(&rounded),
                    Some(&mixed),
                    Some(&ellipse),
                ] {
                    let mut expected = patterned(83, 55, destination_mode);
                    let mut actual = expected.clone();
                    assert!(reference(&mut expected, &src, x, y, bounds, clip, None));
                    assert!(paint_cached_image_rows(
                        &mut actual,
                        &src,
                        x,
                        y,
                        bounds,
                        clip,
                        clip.and_then(RectCellClip::of),
                        None
                    ));
                    assert_eq!(
                        actual, expected,
                        "source mode {source_mode}, destination mode {destination_mode}, origin {x},{y}"
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "paired actual 3.26MP cached raster comparison"]
fn paired_opaque_image_3mp_row_replay() {
    let (w, h) = (2360, 1380);
    let bounds = (0, w, 0, h);
    let rect = ClipRegion::rect(PhysicalRect::new(
        0.25,
        0.5,
        w as f32 - 0.5,
        h as f32 - 0.75,
    ));
    let src = patterned(w, h, 0);
    let backdrop = Surface::new(w, h, Color::WHITE);
    let mut expected = backdrop.clone();
    let mut actual = backdrop.clone();
    let mut old = Vec::new();
    let mut new = Vec::new();
    for i in 0..25 {
        expected.pixels.copy_from_slice(&backdrop.pixels);
        actual.pixels.copy_from_slice(&backdrop.pixels);
        let run_old = |dst: &mut Surface| {
            let t = Instant::now();
            assert!(reference(dst, &src, 0, 0, bounds, Some(&rect), None));
            t.elapsed().as_micros()
        };
        let run_new = |dst: &mut Surface| {
            let t = Instant::now();
            assert!(paint_cached_image_rows(
                dst,
                &src,
                0,
                0,
                bounds,
                Some(&rect),
                RectCellClip::of(&rect),
                None
            ));
            t.elapsed().as_micros()
        };
        if i % 2 == 0 {
            old.push(run_old(&mut expected));
            new.push(run_new(&mut actual));
        } else {
            new.push(run_new(&mut actual));
            old.push(run_old(&mut expected));
        }
        assert_eq!(actual, expected);
    }
    old.sort_unstable();
    new.sort_unstable();
    eprintln!(
        "cached image opaque 2360x1380 raw exact 25 paired runs, old median={}us p95={}us, new median={}us p95={}us",
        old[12], old[23], new[12], new[23]
    );
}
