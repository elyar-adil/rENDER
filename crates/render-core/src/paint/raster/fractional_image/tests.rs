use super::super::{
    ClipShape, CornerRadii, ceil_to_u32, composite_clip_region, intersection, paint_image,
    prune_unused_scaled_images, sample_image_bilinear,
};
use super::*;
use std::time::Instant;

/// Frozen fractional path: the actual per-pixel reference expression and
/// sampler from `paint_image`, with no derivative or precomputed axes.
fn reference(
    surface: &mut Surface,
    image: &DecodedImage,
    destination: PhysicalRect,
    source: PhysicalRect,
    clip: Option<&ClipRegion>,
) {
    let Some(visible) = intersection(Some(destination), clip.map_or(destination, |c| c.rect))
    else {
        return;
    };
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let rect_clip = clip.and_then(RectCellClip::of);
    for y in top..bottom {
        for x in left..right {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let unit_x = (u32_to_f32(x) + 0.5 - destination.origin.x) / destination.size.width;
            let unit_y = (u32_to_f32(y) + 0.5 - destination.origin.y) / destination.size.height;
            let source_x = source.origin.x + unit_x * source.size.width - 0.5;
            let source_y = source.origin.y + unit_y * source.size.height - 0.5;
            if let (Some(color), Some(index)) = (
                sample_image_bilinear(image, source_x, source_y, source),
                surface.index(x, y),
            ) {
                surface.pixels[index] = blend(surface.pixels[index], color, coverage);
            }
        }
    }
}

fn patterned_image(width: u32, height: u32, salt: u32) -> Arc<DecodedImage> {
    let pixels = (0..width * height)
        .map(|i| {
            let v = i.wrapping_mul(71).wrapping_add(salt.wrapping_mul(31));
            let alpha = match (i + salt) % 13 {
                0 => 0,
                1 => 1,
                2 => 127,
                3 => 253,
                _ => 255,
            };
            Color::rgba(
                v as u8,
                (v / 7 + i * 23) as u8,
                (v / 19 + i * 5) as u8,
                alpha,
            )
        })
        .collect();
    Arc::new(DecodedImage::from_pixels(width, height, pixels).unwrap())
}

fn backdrop(width: u32, height: u32) -> Surface {
    let mut surface = Surface::new(width, height, Color::TRANSPARENT);
    for (index, pixel) in surface.pixels.iter_mut().enumerate() {
        // Include transparent destination pixels with nonzero hidden RGB:
        // a transparent blend is not silently replaced by a skipped draw.
        *pixel = Color::rgba(
            (index * 17) as u8,
            (index * 43) as u8,
            (index / 5) as u8,
            [0, 1, 91, 201, 255][index % 5],
        );
    }
    surface
}

fn rounded_clip() -> ClipRegion {
    let rect = PhysicalRect::new(1.125, 2.375, 131.25, 83.625);
    composite_clip_region(&[
        ClipShape::Rect(PhysicalRect::new(-4.25, 0.75, 150.5, 110.3)),
        ClipShape::RoundedRect {
            rect,
            radii: CornerRadii {
                top_left: 11.25,
                top_right: 7.5,
                bottom_right: 9.75,
                bottom_left: 14.125,
            },
        },
    ])
    .unwrap()
}

#[test]
fn fractional_image_cold_warm_and_direct_have_identical_pixels() {
    let image = patterned_image(79, 67, 7);
    let crops = [
        PhysicalRect::new(0., 0., 79., 67.),
        PhysicalRect::new(3.125, 5.375, 72.65, 60.2),
        PhysicalRect::new(17.75, 22.625, 0.125, 0.375),
        PhysicalRect::new(78.125, 66.125, 0.75, 0.75),
    ];
    let rect = ClipRegion::rect(PhysicalRect::new(2.125, 1.625, 181.25, 129.125));
    let rounded = rounded_clip();
    let mut checks = 0;
    for dpr in [1., 1.25, 1.5, 2., 2.625] {
        for (x, y) in [
            (0.25, 0.625),
            (-7.375, -11.125),
            (39.1, 27.3),
            (152.75, 110.5),
        ] {
            for source in crops {
                let destination = PhysicalRect::new(x * dpr, y * dpr, 55.37 * dpr, 38.65 * dpr);
                for clip in [None, Some(&rect), Some(&rounded)] {
                    let mut expected = backdrop(193, 151);
                    let mut cold = expected.clone();
                    let mut warm = expected.clone();
                    reference(&mut expected, &image, destination, source, clip);
                    assert!(paint_image(
                        &mut cold,
                        &image,
                        destination,
                        source,
                        clip,
                        None,
                    ));
                    assert!(paint_image(
                        &mut warm,
                        &image,
                        destination,
                        source,
                        clip,
                        None,
                    ));
                    assert_eq!(cold, expected, "cold: {dpr}, {destination:?}, {source:?}");
                    assert_eq!(warm, expected, "warm: {dpr}, {destination:?}, {source:?}");
                    checks += 2;
                }
            }
        }
    }
    eprintln!("FRACTIONAL_IMAGE_EXACT {checks} surfaces");
}

#[test]
fn fractional_image_cache_matches_actual_grid_and_weak_lifetime() {
    let image = patterned_image(79, 67, 32);
    let source = PhysicalRect::new(3.125, 5.375, 72.65, 60.2);
    let first = PhysicalRect::new(-7.75, -6.5, 63.75, 41.5);
    let shifted = PhysicalRect::new(10.25, 12.5, 63.75, 41.5);
    let first_key = Grid::new(first).unwrap().key(&image, first, source);
    let shifted_key = Grid::new(shifted).unwrap().key(&image, shifted, source);
    assert_eq!(first_key, shifted_key, "exact negative-to-positive grid");
    let mut surface = backdrop(120, 100);
    assert!(paint_image(&mut surface, &image, first, source, None, None));
    let cached = CACHE
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .entries
        .get(&first_key)
        .map(|e| Arc::clone(&e.surface))
        .expect("visible cold image admitted");
    let mut expected = backdrop(120, 100);
    let mut translated = expected.clone();
    reference(&mut expected, &image, shifted, source, None);
    assert!(paint_image(
        &mut translated,
        &image,
        shifted,
        source,
        None,
        None,
    ));
    assert_eq!(translated, expected);
    let cache = CACHE.get().unwrap().lock().unwrap();
    let shifted_surface = &cache.entries.get(&shifted_key).unwrap().surface;
    assert!(
        Arc::ptr_eq(&cached, shifted_surface),
        "exact signed translation reuse"
    );
    assert!(cache.words <= MAX_CACHE_WORDS);
    assert!(cache.entries.len() <= MAX_CACHE_ENTRIES);
    drop(cache);

    // Mathematically equal fractional phases are not necessarily equal
    // after the actual f32 subtraction at a shifted origin.
    let a = PhysicalRect::new(0.1, 0.3, 63.75, 41.5);
    let b = PhysicalRect::new(1000.1, 1000.3, 63.75, 41.5);
    assert_ne!(
        Grid::new(a).unwrap().key(&image, a, source),
        Grid::new(b).unwrap().key(&image, b, source),
    );
    let changed_crop = PhysicalRect::new(3.125, 5.5, 72.65, 60.2);
    assert_ne!(
        first_key,
        Grid::new(first).unwrap().key(&image, first, changed_crop)
    );
    let another_image = patterned_image(79, 67, 33);
    assert_ne!(
        first_key,
        Grid::new(first).unwrap().key(&another_image, first, source)
    );

    let weak = Arc::downgrade(&image);
    drop(image);
    assert_eq!(
        weak.strong_count(),
        0,
        "cache must not retain decoded pixels"
    );
    prune_unused_scaled_images();
    let cache = CACHE.get().unwrap().lock().unwrap();
    assert!(!cache.entries.contains_key(&first_key));
    // Caller may hold an independently usable derivative.
    assert_eq!(cached.width, 64);
}

struct CancelAfter {
    calls: AtomicUsize,
    limit: usize,
}

impl RasterControl for CancelAfter {
    fn is_cancelled(&self) -> bool {
        self.calls.fetch_add(1, Ordering::Relaxed) >= self.limit
    }
}

#[test]
fn fractional_image_cancelled_cold_derivative_not_published() {
    let image = patterned_image(79, 67, 54);
    let source = PhysicalRect::new(0., 0., 79., 67.);
    let destination = PhysicalRect::new(1.25, 1.75, 81.5, 69.5);
    let key = Grid::new(destination)
        .unwrap()
        .key(&image, destination, source);
    let initial = backdrop(120, 100);
    let mut surface = initial.clone();
    let control = CancelAfter {
        calls: AtomicUsize::new(0),
        limit: 3,
    };
    assert!(!paint_image(
        &mut surface,
        &image,
        destination,
        source,
        None,
        Some(&control),
    ));
    assert_eq!(
        surface, initial,
        "cancelled offscreen sampling never paints"
    );
    assert!(
        !CACHE
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .entries
            .contains_key(&key),
        "partial derivative must not be retained"
    );
}

#[test]
fn fractional_image_video_stays_on_reference_path() {
    let source = PhysicalRect::new(0., 0., 8., 6.);
    let destination = PhysicalRect::new(0.375, -1.25, 37.6, 21.3);
    let pixels: Vec<u8> = (0..8 * 6 * 4).map(|i| (i * 17 + i / 7) as u8).collect();
    let packed = Arc::new(DecodedImage::from_video_rgba8(8, 6, &pixels).unwrap());
    let planar_frame = Arc::new(
        render_js::video::decoder::PlanarVideoFrame::from_planes(
            8,
            6,
            (0..48).map(|i| (i * 11) as u8).collect(),
            (0..12).map(|i| (i * 29) as u8).collect(),
            (0..12).map(|i| (i * 31) as u8).collect(),
            false,
            1,
        )
        .unwrap(),
    );
    let planar = Arc::new(DecodedImage::from_planar_video(planar_frame));
    for image in [&packed, &planar] {
        assert!(!source_is_supported(image, source));
        let mut expected = backdrop(80, 60);
        let mut actual = expected.clone();
        reference(&mut expected, image, destination, source, None);
        assert!(paint_image(
            &mut actual,
            image,
            destination,
            source,
            None,
            None
        ));
        assert_eq!(actual, expected);
    }
    assert!(
        planar.planar_video().is_some(),
        "fractional video must not materialize planes"
    );
}

fn measure_cache_peak(peak_words: &mut usize, peak_entries: &mut usize) {
    if let Some(cache) = CACHE.get() {
        let cache = cache.lock().unwrap();
        *peak_words = (*peak_words).max(cache.peak_words);
        *peak_entries = (*peak_entries).max(cache.peak_entries);
    }
}

fn digest_surface(digest: &mut u64, surface: &Surface) {
    for color in &surface.pixels {
        *digest ^= u64::from(u32::from_le_bytes([
            color.red,
            color.green,
            color.blue,
            color.alpha,
        ]));
        *digest = digest.wrapping_mul(0x100_0000_01b3);
    }
}

#[test]
#[ignore = "paired CPU performance probe; run explicitly in release"]
#[allow(
    clippy::too_many_lines,
    reason = "paired and isolated RSS modes share exactly one workload"
)]
fn fractional_image_paired_release_probe() {
    let mode =
        std::env::var("RENDER_FRACTIONAL_IMAGE_BENCH_MODE").unwrap_or_else(|_| "paired".to_owned());
    let memory_candidate = match mode.as_str() {
        "paired" => None,
        "memory-reference" => Some(false),
        "memory-candidate" => Some(true),
        _ => panic!("unexpected benchmark mode {mode}"),
    };
    let mut peak_words = 0;
    let mut peak_entries = 0;
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let source = PhysicalRect::new(3.125, 7.375, 315.75, 228.125);
    let mut cold_ref = Vec::new();
    let mut cold_candidate = Vec::new();
    let mut warm_ref = Vec::new();
    let mut warm_candidate = Vec::new();
    let clip = rounded_clip();
    for pair in 0..12 {
        let images: Vec<_> = (0..6)
            .map(|i| patterned_image(320, 240, pair * 23 + i))
            .collect();
        let dpr = [1.25, 1.5, 2., 2.625][pair as usize % 4];
        let cold_positions: Vec<_> = (0..6)
            .map(|i| {
                PhysicalRect::new(
                    (i % 3) as f32 * 173.25 - 29.375,
                    (i / 3) as f32 * 179.0 - 12.125,
                    137.31 * dpr,
                    89.41 * dpr,
                )
            })
            .collect();
        // Same exact phase when the underlying f32 arithmetic agrees;
        // other coordinates legitimately miss the cache and sample again.
        let warm_positions: Vec<_> = cold_positions
            .iter()
            .map(|rect| {
                PhysicalRect::new(
                    rect.origin.x + 11.,
                    rect.origin.y + 7.,
                    rect.size.width,
                    rect.size.height,
                )
            })
            .collect();
        let run = |positions: &[PhysicalRect], candidate: bool| {
            let mut surface = backdrop(640, 480);
            let start = Instant::now();
            for (i, (image, &destination)) in images.iter().zip(positions).enumerate() {
                // Several ordinary image draws plus one rounded/fractional
                // clip. The latter exercises coverage without all draws
                // being dominated by per-pixel clip work.
                let clipping = (i == 0).then_some(&clip);
                if candidate {
                    assert!(paint_image(
                        &mut surface,
                        image,
                        destination,
                        source,
                        clipping,
                        None
                    ));
                } else {
                    reference(&mut surface, image, destination, source, clipping);
                }
            }
            (start.elapsed().as_micros(), surface)
        };
        if let Some(candidate) = memory_candidate {
            for positions in [&cold_positions, &warm_positions] {
                let (_, surface) = run(positions, candidate);
                digest_surface(&mut digest, &surface);
                measure_cache_peak(&mut peak_words, &mut peak_entries);
            }
        } else {
            let ((base_cold, a), (new_cold, b)) = if pair % 2 == 0 {
                (run(&cold_positions, false), run(&cold_positions, true))
            } else {
                let b = run(&cold_positions, true);
                (run(&cold_positions, false), b)
            };
            assert_eq!(a, b, "pair {pair} cold pixels");
            digest_surface(&mut digest, &a);
            let ((base_warm, a), (new_warm, b)) = if pair % 2 == 0 {
                (run(&warm_positions, false), run(&warm_positions, true))
            } else {
                let b = run(&warm_positions, true);
                (run(&warm_positions, false), b)
            };
            assert_eq!(a, b, "pair {pair} warm translated pixels");
            digest_surface(&mut digest, &a);
            cold_ref.push(base_cold);
            cold_candidate.push(new_cold);
            warm_ref.push(base_warm);
            warm_candidate.push(new_warm);
            eprintln!(
                "FRACTIONAL_IMAGE_PAIR {pair} DPR={dpr} cold_ref_us={base_cold} cold_candidate_us={new_cold} warm_ref_us={base_warm} warm_candidate_us={new_warm} exact=true"
            );
            measure_cache_peak(&mut peak_words, &mut peak_entries);
        }
        drop(images);
        prune_unused_scaled_images();
    }
    if let Some(cache) = CACHE.get() {
        let cache = cache.lock().unwrap();
        assert!(cache.entries.is_empty(), "all benchmark sources disposed");
        assert_eq!(cache.words, 0);
    }
    assert_eq!(IN_FLIGHT_WORDS.load(Ordering::Relaxed), 0);
    eprintln!(
        "FRACTIONAL_IMAGE_CACHE mode={mode} peak_buffer_bytes={} peak_entries={peak_entries} post_disposal_bytes=0 digest={digest:016x}",
        peak_words * std::mem::size_of::<Color>()
    );
    if memory_candidate.is_some() {
        return;
    }
    let median = |mut timings: Vec<u128>| {
        timings.sort_unstable();
        u128::midpoint(timings[5], timings[6])
    };
    eprintln!(
        "FRACTIONAL_IMAGE_MEDIAN 12 pairs cold_ref_us={} cold_candidate_us={} warm_ref_us={} warm_candidate_us={}",
        median(cold_ref),
        median(cold_candidate),
        median(warm_ref),
        median(warm_candidate)
    );
}

/// Synthetic image-only workload matching the number of fractional commands
/// in the reported profile and its 2360x1380 physical viewport. It does not
/// claim to replay that actual site or measure the native compositor.
#[test]
#[ignore = "image-only stress probe at Retina viewport dimensions"]
fn fractional_image_many_commands_release_probe() {
    const WIDTH: u32 = 2360;
    const HEIGHT: u32 = 1380;
    const COMMANDS: usize = 228;
    let bounds = PhysicalRect::new(0., 0., u32_to_f32(WIDTH), u32_to_f32(HEIGHT));
    let clip = ClipRegion::rect(bounds);
    let source = PhysicalRect::new(1.125, 1.875, 126.5, 93.75);
    let mut peak_words = 0;
    let mut peak_entries = 0;
    for (pair, scroll) in [7., 61., 247.].into_iter().enumerate() {
        let images: Vec<_> = (0..COMMANDS)
            .map(|i| patterned_image(128, 96, (pair * COMMANDS + i) as u32))
            .collect();
        let positions = |scroll: f32| {
            (0..COMMANDS)
                .map(|i| {
                    PhysicalRect::new(
                        (i % 8) as f32 * 290.25 + 0.375,
                        (i / 8) as f32 * 256.75 + 0.125 - scroll,
                        280.5 + (i % 3) as f32 * 0.125,
                        224.67 + (i % 5) as f32 * 0.125,
                    )
                })
                .collect::<Vec<_>>()
        };
        let run = |positions: &[PhysicalRect], candidate: bool| {
            let mut surface = Surface::new(WIDTH, HEIGHT, Color::WHITE);
            let start = Instant::now();
            for (image, &destination) in images.iter().zip(positions) {
                if candidate {
                    assert!(paint_image(
                        &mut surface,
                        image,
                        destination,
                        source,
                        Some(&clip),
                        None,
                    ));
                } else {
                    reference(&mut surface, image, destination, source, Some(&clip));
                }
            }
            (start.elapsed().as_micros(), surface)
        };
        for (phase, shift, positions) in [
            ("cold", 0., positions(0.)),
            ("warm", scroll, positions(scroll)),
        ] {
            let visible = positions
                .iter()
                .filter(|&&rect| intersection(Some(rect), bounds).is_some())
                .count();
            let ((base, a), (candidate, b)) = if pair % 2 == 0 {
                (run(&positions, false), run(&positions, true))
            } else {
                let b = run(&positions, true);
                (run(&positions, false), b)
            };
            assert_eq!(a, b, "stress pair {pair} phase {phase}");
            measure_cache_peak(&mut peak_words, &mut peak_entries);
            eprintln!(
                "FRACTIONAL_IMAGE_STRESS pair={pair} phase={phase} commands={COMMANDS} visible={visible} scroll={shift} ref_us={base} candidate_us={candidate} exact=true"
            );
        }
        drop(images);
        prune_unused_scaled_images();
    }
    let cache = CACHE.get().unwrap().lock().unwrap();
    assert!(cache.entries.is_empty());
    assert_eq!(cache.words, 0);
    assert_eq!(IN_FLIGHT_WORDS.load(Ordering::Relaxed), 0);
    eprintln!(
        "FRACTIONAL_IMAGE_STRESS_CACHE peak_buffer_bytes={} peak_entries={peak_entries} post_disposal_bytes=0",
        peak_words * std::mem::size_of::<Color>()
    );
}
