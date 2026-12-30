use super::*;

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
                build_box_shadow_mask(&shape, origin, dimensions, radius, inset, None).unwrap();
            let cached = make_box_shadow_mask(&shape, key, origin, None).unwrap();
            assert_eq!(cached.as_slice(), reference.as_slice());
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
                    let expected = build_box_shadow_mask(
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
        cache.insert(key, Arc::new(vec![0_u8; 256 * 1024]));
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
        Arc::new(vec![0_u8; BOX_SHADOW_CACHE_MASK_BYTES + 1]),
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
            build_box_shadow_mask(&shape, origin, dimensions, radius, inset, None).unwrap();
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
                build_box_shadow_mask(&moved, moved_origin, dimensions, radius, inset, None)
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
        build_box_shadow_mask(&shape, origin, key.dimensions, key.radius, key.inset, None).unwrap();
    let retried = make_box_shadow_mask(&shape, key, origin, None).unwrap();
    assert_eq!(retried.as_slice(), expected.as_slice());
}
