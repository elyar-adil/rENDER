use super::*;

fn dense_shadow_reference(
    shape: &PreparedRoundedShape,
    origin: (i64, i64),
    dimensions: (usize, usize),
    radius: usize,
    inset: bool,
    control: Option<&dyn RasterControl>,
) -> Option<Vec<u8>> {
    build_box_shadow_mask(
        shape,
        origin,
        dimensions,
        radius,
        inset,
        ShadowMaskPlan::default(),
        control,
    )
    .map(|mask| mask.pixels)
}

fn expanded_shadow(mask: &BoxShadowCoverageMask, height: usize) -> Vec<u8> {
    (0..height)
        .flat_map(|y| {
            let row = mask.row(y).unwrap();
            (0..mask.width + mask.plan.columns.omitted)
                .map(move |x| row[mask.plan.columns.retained_index(x)])
        })
        .collect()
}

fn frozen_vertical(
    line: &[u8],
    alpha: &mut [u8],
    width: usize,
    height: usize,
    radius: usize,
    reciprocal: Option<u64>,
) {
    for x in 0..width {
        let first_high = radius.min(height - 1);
        let mut sum = 0_u64;
        for y in 0..=first_high {
            sum += u64::from(line[y * width + x]);
        }
        for y in 0..height {
            let low = y.saturating_sub(radius);
            let high = y.saturating_add(radius).min(height - 1);
            alpha[y * width + x] = average_channel(sum, high - low + 1, reciprocal);
            let next_y = y + 1;
            if next_y < height {
                let next_high = next_y.saturating_add(radius).min(height - 1);
                if next_high > high {
                    sum += u64::from(line[next_high * width + x]);
                }
                if low < next_y.saturating_sub(radius) {
                    sum -= u64::from(line[low * width + x]);
                }
            }
        }
    }
}

#[test]
fn blocked_vertical_blur_matches_frozen_columns() {
    for (width, height) in [
        (1, 1025),
        (7, 3),
        (511, 31),
        (512, 29),
        (513, 65),
        (2360, 137),
    ] {
        let source = (0..width * height)
            .map(|i| u8::try_from((i * 37 + i / 7) % 256).unwrap())
            .collect::<Vec<_>>();
        for radius in [1_usize, 3, 17, 128, 1024] {
            for zero_padding in [false, true] {
                let reciprocal = zero_padding
                    .then(|| ((1_u64 << 32) / u64::try_from(2 * radius + 1).unwrap()) + 1);
                let mut expected = vec![0; source.len()];
                let mut actual = expected.clone();
                frozen_vertical(&source, &mut expected, width, height, radius, reciprocal);
                assert!(blur_alpha_columns(
                    &source,
                    &mut actual,
                    width,
                    height,
                    radius,
                    reciprocal,
                    None
                ));
                assert_eq!(
                    actual, expected,
                    "{width}x{height}, radius={radius}, zero padding={zero_padding}"
                );
            }
        }
    }
}

#[test]
fn shadow_cache_key_preserves_exact_fractional_grid_translation() {
    let dimensions = (91, 77);
    let radius = 9;
    for inset in [false, true] {
        for (x, y) in [(3.125, 11.75), (3.015_625, -4.765_625), (-11.0, -10.5)] {
            let rect = PhysicalRect::new(x, y, 61.25, 43.5);
            let radii = CornerRadii {
                top_left: 7.125,
                top_right: 4.75,
                bottom_right: 2.5,
                bottom_left: 9.015_625,
            };
            let shape = PreparedRoundedShape::new(rect, radii);
            let origin = (floor_to_i64(x) - 10, floor_to_i64(y) - 10);
            let key = BoxShadowMaskKey::new(&shape, origin, dimensions, radius, inset);
            assert!(key.translated);
            let reference =
                dense_shadow_reference(&shape, origin, dimensions, radius, inset, None).unwrap();
            let cached = make_box_shadow_mask(&shape, key, origin, None).unwrap();
            assert_eq!(expanded_shadow(&cached, dimensions.1), reference);
            for (dx, dy) in [(26, 64), (-640, 300), (32_768, -32_768), (65_500, 65_000)] {
                let moved = PreparedRoundedShape::new(
                    translate_rect(
                        rect,
                        PhysicalPoint {
                            x: i64_to_f32(dx),
                            y: i64_to_f32(dy),
                        },
                    ),
                    radii,
                );
                let moved_origin = (origin.0 + dx, origin.1 + dy);
                let moved_key =
                    BoxShadowMaskKey::new(&moved, moved_origin, dimensions, radius, inset);
                if moved_key.translated {
                    let expected = dense_shadow_reference(
                        &moved,
                        moved_origin,
                        dimensions,
                        radius,
                        inset,
                        None,
                    )
                    .unwrap();
                    assert_eq!(key, moved_key);
                    assert_eq!(expected, reference);
                    let reused =
                        make_box_shadow_mask(&moved, moved_key, moved_origin, None).unwrap();
                    assert!(Arc::ptr_eq(&cached, &reused));
                }
            }
        }
    }
    // A non-grid radius, a huge-coordinate shape or a change of physical
    // pixel phase cannot alias a normalized key.
    let shape = PreparedRoundedShape::new(
        PhysicalRect::new(3.1, 2.0, 60.0, 40.0),
        CornerRadii::default(),
    );
    let key = BoxShadowMaskKey::new(&shape, (0, 0), dimensions, radius, false);
    assert!(!key.translated);
    let moved = PreparedRoundedShape::new(
        PhysicalRect::new(4.1, 2.0, 60.0, 40.0),
        CornerRadii::default(),
    );
    assert_ne!(
        key,
        BoxShadowMaskKey::new(&moved, (1, 0), dimensions, radius, false)
    );
    let half = PreparedRoundedShape::new(
        PhysicalRect::new(3.5, 2.0, 60.0, 40.0),
        CornerRadii::default(),
    );
    let quarter = PreparedRoundedShape::new(
        PhysicalRect::new(3.25, 2.0, 60.0, 40.0),
        CornerRadii::default(),
    );
    assert_ne!(
        BoxShadowMaskKey::new(&half, (0, 0), dimensions, radius, false),
        BoxShadowMaskKey::new(&quarter, (0, 0), dimensions, radius, false)
    );
    let huge = PreparedRoundedShape::new(
        PhysicalRect::new(1_000_000.0, 2.0, 60.0, 40.0),
        CornerRadii::default(),
    );
    assert!(!BoxShadowMaskKey::new(&huge, (1_000_000, 0), dimensions, radius, false).translated);
}

#[test]
fn shadow_cache_is_bounded_and_never_caches_cancelled_masks() {
    struct Cancelled;
    impl RasterControl for Cancelled {
        fn is_cancelled(&self) -> bool {
            true
        }
    }

    let shape = PreparedRoundedShape::new(
        PhysicalRect::new(1.125, 2.75, 53.25, 63.5),
        CornerRadii::default(),
    );
    let key = BoxShadowMaskKey::new(&shape, (-123, -345), (87, 101), 7, false);
    assert!(make_box_shadow_mask(&shape, key, (-123, -345), Some(&Cancelled)).is_none());
    let mut cache = BoxShadowMaskCache::default();
    for i in 0..80 {
        let key = BoxShadowMaskKey { radius: i, ..key };
        cache.insert(
            key,
            Arc::new(BoxShadowCoverageMask {
                pixels: vec![0_u8; 256 * 1024],
                width: 1,
                plan: ShadowMaskPlan::default(),
            }),
        );
    }
    assert_eq!(cache.bytes, BOX_SHADOW_CACHE_BYTES);
    assert_eq!(cache.entries.len(), 32);
    assert_eq!(cache.entries.len(), cache.order.len());
    assert!(
        !cache
            .entries
            .contains_key(&BoxShadowMaskKey { radius: 0, ..key })
    );
    let oversized = BoxShadowMaskKey { radius: 99, ..key };
    cache.insert(
        oversized,
        Arc::new(BoxShadowCoverageMask {
            pixels: vec![0_u8; BOX_SHADOW_CACHE_MASK_BYTES + 1],
            width: 1,
            plan: ShadowMaskPlan::default(),
        }),
    );
    assert!(!cache.entries.contains_key(&oversized));
    assert_eq!(cache.bytes, BOX_SHADOW_CACHE_BYTES);
}

#[test]
fn grid_translation_masks_match_at_many_positions_and_phases() {
    let mut seed = 0x54c7_71d3_u32;
    let mut next = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed
    };
    for index in 0..36 {
        let coordinate = |n: u32| (i64_to_f32(i64::from(n % 4096) - 2048)) / 64.0;
        let rect = PhysicalRect::new(
            coordinate(next()),
            coordinate(next()),
            48.0 + coordinate(next()).abs(),
            48.0 + coordinate(next()).abs(),
        );
        let corner = |n: u32| f32::from(u16::try_from(n % 512).unwrap()) / 64.0;
        let radii = CornerRadii {
            top_left: corner(next()),
            top_right: corner(next()),
            bottom_right: corner(next()),
            bottom_left: corner(next()),
        };
        let dimensions = (104, 104);
        let shape = PreparedRoundedShape::new(rect, radii);
        let origin = (
            floor_to_i64(rect.origin.x) - 10,
            floor_to_i64(rect.origin.y) - 10,
        );
        let radius = 1 + usize::try_from(next() % 10).unwrap();
        let inset = index % 2 == 0;
        let key = BoxShadowMaskKey::new(&shape, origin, dimensions, radius, inset);
        assert!(key.translated);
        let expected =
            dense_shadow_reference(&shape, origin, dimensions, radius, inset, None).unwrap();
        for (dx, dy) in [(-59_000_i64, 1000_i64), (123, -456), (42_000, -30_000)] {
            let moved = PreparedRoundedShape::new(
                translate_rect(
                    rect,
                    PhysicalPoint {
                        x: i64_to_f32(dx),
                        y: i64_to_f32(dy),
                    },
                ),
                radii,
            );
            let moved_origin = (origin.0 + dx, origin.1 + dy);
            let moved_key = BoxShadowMaskKey::new(&moved, moved_origin, dimensions, radius, inset);
            assert_eq!(moved_key, key);
            assert_eq!(
                dense_shadow_reference(&moved, moved_origin, dimensions, radius, inset, None)
                    .unwrap(),
                expected
            );
        }
    }
}

#[test]
fn shadow_mask_cancellation_never_publishes_interrupted_blur() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct StopAfter(AtomicUsize);
    impl RasterControl for StopAfter {
        fn is_cancelled(&self) -> bool {
            self.0.fetch_add(1, Ordering::Relaxed) >= 120
        }
    }
    let shape = PreparedRoundedShape::new(
        PhysicalRect::new(8.031_25, -19.125, 71.625, 39.75),
        CornerRadii {
            top_left: 8.75,
            top_right: 4.5,
            bottom_right: 6.125,
            bottom_left: 7.75,
        },
    );
    let origin = (-21, -44);
    let key = BoxShadowMaskKey::new(&shape, origin, (83, 103), 17, true);
    let control = StopAfter(AtomicUsize::new(0));
    assert!(make_box_shadow_mask(&shape, key, origin, Some(&control)).is_none());
    let cache = BOX_SHADOW_MASK_CACHE.get().unwrap();
    assert!(!cache.lock().unwrap().entries.contains_key(&key));
    let expected =
        dense_shadow_reference(&shape, origin, key.dimensions, key.radius, key.inset, None)
            .unwrap();
    let retried = make_box_shadow_mask(&shape, key, origin, None).unwrap();
    assert_eq!(expanded_shadow(&retried, key.dimensions.1), expected);
}

#[test]
fn compact_tall_shadow_cache_stays_exact_across_integer_scroll() {
    let rect = PhysicalRect::new(13.25, -48.5, 592.0, 3000.0);
    let radii = CornerRadii {
        top_left: 13.25,
        top_right: 15.5,
        bottom_left: 22.0,
        bottom_right: 9.25,
    };
    let shape = PreparedRoundedShape::new(rect, radii);
    // This ordinary high-DPR scroll mask used to exceed the per-mask cache cap.
    let dimensions = (672, 1840);
    let origin = (-27, -96);
    let radius = 16;
    assert!(dimensions.0 * dimensions.1 > BOX_SHADOW_CACHE_MASK_BYTES);
    for inset in [false, true] {
        let expected =
            dense_shadow_reference(&shape, origin, dimensions, radius, inset, None).unwrap();
        let key = BoxShadowMaskKey::new(&shape, origin, dimensions, radius, inset);
        let cached = make_box_shadow_mask(&shape, key, origin, None).unwrap();
        assert!(cached.len() < BOX_SHADOW_CACHE_MASK_BYTES);
        assert_eq!(expanded_shadow(&cached, dimensions.1), expected);
        let moved = PreparedRoundedShape::new(
            translate_rect(rect, PhysicalPoint { x: 0.0, y: -480.0 }),
            radii,
        );
        let moved_origin = (origin.0, origin.1 - 480);
        let moved_key = BoxShadowMaskKey::new(&moved, moved_origin, dimensions, radius, inset);
        assert_eq!(moved_key, key);
        let reused = make_box_shadow_mask(&moved, moved_key, moved_origin, None).unwrap();
        assert!(Arc::ptr_eq(&cached, &reused));
        assert_eq!(
            expanded_shadow(&reused, dimensions.1),
            dense_shadow_reference(&moved, moved_origin, dimensions, radius, inset, None).unwrap()
        );
    }
}

#[test]
fn full_shadow_row_matches_original_opacity_and_blend() {
    for color in [
        Color::rgba(0, 0, 0, 70),
        Color::rgba(19, 90, 201, 255),
        Color::rgba(200, 40, 82, 3),
        Color::rgba(101, 201, 90, 0),
    ] {
        let table = std::array::from_fn(|a| {
            FullCoverageAlpha::new(color.with_opacity(f32::from(u8::try_from(a).unwrap()) / 255.0))
        });
        let source = (0..4096).map(|i| (i % 256) as u8).collect::<Vec<_>>();
        let mut actual = (0..4096)
            .map(|i| {
                Color::rgba(
                    (i * 41 % 256) as u8,
                    (i * 7 % 256) as u8,
                    (i * 123 % 256) as u8,
                    if i % 3 == 0 {
                        255
                    } else {
                        (i * 29 % 256) as u8
                    },
                )
            })
            .collect::<Vec<_>>();
        let mut expected = actual.clone();
        for (pixel, &sample) in expected.iter_mut().zip(&source) {
            if sample != 0 {
                *pixel = blend(*pixel, color.with_opacity(f32::from(sample) / 255.0), 1.0);
            }
        }
        paint_full_shadow_row(&mut actual, &source, &table);
        assert_eq!(actual, expected);
    }
}

#[test]
fn wide_and_two_axis_shadow_masks_match_dense_pixels() {
    for (rect, origin, dimensions, radius) in [
        (
            PhysicalRect::new(14.25, 23.75, 1200.5, 78.25),
            (-16, -12),
            (1260, 150),
            12,
        ),
        (
            PhysicalRect::new(-115.5, 9.25, 1920.75, 1200.5),
            (11, 103),
            (1150, 713),
            31,
        ),
        (
            PhysicalRect::new(-23.3125, -17.875, 801.5, 903.75),
            (-50, -43),
            (870, 965),
            20,
        ),
        (
            PhysicalRect::new(4.5, 10.125, 55.25, 90.0),
            (0, 0),
            (80, 110),
            22,
        ),
        (
            PhysicalRect::new(-400.25, -15.5, 840.5, 125.25),
            (100, -30),
            (390, 170),
            4,
        ),
        (
            PhysicalRect::new(64_000.125, -64_000.25, 920.0, 200.75),
            (63_988, -64_010),
            (944, 225),
            3,
        ),
    ] {
        let shape = PreparedRoundedShape::new(
            rect,
            CornerRadii {
                top_left: 13.75,
                top_right: 12.5,
                bottom_left: 17.0,
                bottom_right: 1.25,
            },
        );
        let plan = ShadowMaskPlan::for_shape(&shape, origin, dimensions, radius);
        if rect.size.width > 500.0 {
            assert!(plan.columns.omitted > 0);
        }
        if rect.size.height > 600.0 {
            assert!(plan.rows.omitted > 0);
        }
        for inset in [false, true] {
            let dense =
                dense_shadow_reference(&shape, origin, dimensions, radius, inset, None).unwrap();
            let compact =
                build_box_shadow_mask(&shape, origin, dimensions, radius, inset, plan, None)
                    .unwrap();
            assert_eq!(
                expanded_shadow(&compact, dimensions.1),
                dense,
                "{rect:?} {origin:?} {inset}"
            );
        }
    }
}

#[test]
fn compact_shadow_composites_clipped_ranges_exactly() {
    let columns = ShadowAxisPlan {
        pivot: 9,
        omitted: 47,
    };
    let row: Vec<u8> = (0..24)
        .map(|x| u8::try_from((x * 39) % 256).unwrap())
        .collect();
    let full: Vec<u8> = (0..71).map(|x| row[columns.retained_index(x)]).collect();
    let color = Color::rgba(91, 32, 147, 177);
    let table = std::array::from_fn(|a| {
        FullCoverageAlpha::new(color.with_opacity(f32::from(u8::try_from(a).unwrap()) / 255.0))
    });
    let dest: Vec<Color> = (0..71)
        .map(|x| {
            let v = u8::try_from(x * 3).unwrap();
            Color::rgba(v, 255 - v, v / 2, if x % 3 == 0 { v } else { 255 })
        })
        .collect();
    for start in 0..dest.len() {
        for end in start..=dest.len() {
            let mut expected = dest[start..end].to_vec();
            let mut actual = expected.clone();
            paint_full_shadow_row(&mut expected, &full[start..end], &table);
            paint_compact_shadow_row(&mut actual, &row, start, columns, &table);
            assert_eq!(actual, expected, "{start}..{end}");
        }
    }
}

#[test]
fn zero_padded_kernel_matches_legacy_reciprocal_for_every_sum() {
    // Complete range for the common radii and several extreme kernels;
    // the mathematical bound covers the intermediate radii too.
    for radius in (1..=64).chain([128, 256, 512, 1023, 1024]) {
        let kernel = ZeroPaddedKernel::new(radius);
        let window = 2 * radius + 1;
        let reciprocal = ((1_u64 << 32) / u64::try_from(window).unwrap()) + 1;
        for sum in 0..=255 * u32::try_from(window).unwrap() {
            assert_eq!(
                kernel.average(sum),
                average_channel(u64::from(sum), window, Some(reciprocal))
            );
        }
    }
}

#[test]
fn vectorizable_zero_padded_blur_matches_original_three_separable_passes() {
    for (width, height) in [(1, 1025), (7, 3), (31, 511), (513, 67), (2360, 137)] {
        let seed: Vec<u8> = (0..width * height)
            .map(|i| u8::try_from((i * 37 + i / 7) % 256).unwrap())
            .collect();
        for radius in [1, 3, 17, 128, 1024] {
            let mut original = seed.clone();
            let mut line = vec![0; seed.len()];
            let reciprocal = ((1_u64 << 32) / u64::try_from(2 * radius + 1).unwrap()) + 1;
            for _ in 0..3 {
                for (src, dst) in original
                    .chunks_exact(width)
                    .zip(line.chunks_exact_mut(width))
                {
                    blur_alpha_row(src, dst, radius, Some(reciprocal));
                }
                assert!(blur_alpha_columns(
                    &line,
                    &mut original,
                    width,
                    height,
                    radius,
                    Some(reciprocal),
                    None
                ));
            }
            let mut actual = seed.clone();
            assert!(blur_zero_padded(&mut actual, width, height, radius, None));
            assert_eq!(actual, original, "{width}x{height} radius {radius}");
        }
    }
}
