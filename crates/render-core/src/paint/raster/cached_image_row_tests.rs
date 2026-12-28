//! Exact cached-image row raster controls and authored document replay.
use super::*;
use crate::document::{Document, DocumentBackends, DocumentRenderOptions};
use crate::image::{ImageLimits, ImageSelectionContext, discover_images_with_context};
use crate::layout::SimpleTextMeasurer;
use crate::paint::{CompositorCache, ReferenceTextShaper};
use std::fmt::Write as _;

fn scaled_key(
    image: &Arc<DecodedImage>,
    source: PhysicalRect,
    width: u32,
    height: u32,
) -> ScaledImageKey {
    ScaledImageKey {
        image: Arc::as_ptr(image) as usize,
        source: (
            source.origin.x.to_bits(),
            source.origin.y.to_bits(),
            source.size.width.to_bits(),
            source.size.height.to_bits(),
        ),
        width,
        height,
    }
}

fn packed_cached(key: ScaledImageKey) -> bool {
    SCALED_IMAGE_CACHE.get().is_some_and(|cache| {
        cache
            .lock()
            .expect("scaled image cache")
            .entries
            .contains_key(&key)
    })
}

fn fingerprint(surface: &Surface) -> u64 {
    surface
        .pixels()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |mut hash, pixel| {
            for channel in [pixel.red, pixel.green, pixel.blue, pixel.alpha] {
                hash = (hash ^ u64::from(channel)).wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash
        })
}

fn long_image_resources(
    document: &Document,
    url: &url::Url,
    context: ImageSelectionContext,
    width: u32,
    height: u32,
) -> (ImageResources, Vec<ScaledImageKey>, Vec<Arc<DecodedImage>>) {
    let discovered =
        discover_images_with_context(document.dom(), url, ImageLimits::default(), context);
    assert_eq!(discovered.resources.len(), 8);
    let mut resources = ImageResources::default();
    let mut keys = Vec::new();
    let mut handles = Vec::new();
    for (index, request) in discovered.resources.into_iter().enumerate() {
        let red = u8::try_from(30 + index * 20).expect("bounded color");
        let id = resources
            .insert(
                request.key,
                DecodedImage::from_pixels(32, 32, vec![Color::rgb(red, 120, 210); 1024])
                    .expect("authored pixels"),
                ImageLimits::default(),
            )
            .expect("image store");
        let handle = resources.get_shared(id).expect("resource");
        let key = scaled_key(
            &handle,
            PhysicalRect::new(0.0, 0.0, 32.0, 32.0),
            width,
            height,
        );
        assert!(!packed_cached(key));
        keys.push(key);
        handles.push(handle);
    }
    (resources, keys, handles)
}

fn verify_long_image_scroll(
    cache: &CompositorCache,
    scene: &PaintScene,
    resources: &ImageResources,
    background: Color,
    keys: &[ScaledImageKey],
    initial: usize,
    dpr: f32,
) -> usize {
    let mut first_cold_count = None;
    for (index, offset) in [0.0, 180.0, 360.0, 900.0, 0.0].into_iter().enumerate() {
        let physical = PhysicalPoint {
            x: 0.0,
            y: offset * dpr,
        };
        let reference = CpuRasterizer
            .rasterize_request(
                RasterRequest::new(scene, background, &NoGlyphMasks)
                    .with_images(resources)
                    .with_viewport_origin(physical),
                &NoRasterCancellation,
            )
            .expect("full reference");
        let actual = cache.render(
            physical,
            &NoGlyphMasks,
            Some(resources),
            Some(&NoRasterCancellation),
        );
        assert_eq!(
            actual.surface, reference.surface,
            "retained scroll dpr {dpr} offset {offset}"
        );
        assert_eq!(actual.diagnostics, reference.diagnostics);
        if index == 0 {
            let cold_count = keys.iter().filter(|key| packed_cached(**key)).count();
            first_cold_count = Some(cold_count);
            eprintln!(
                "OFFSCREEN_COLD_BAND dpr={dpr} scale_entries={cold_count} newly_scaled={} new_bands={}",
                cold_count - initial,
                cache.stats().last_frame_bands
            );
        }
        eprintln!(
            "OFFSCREEN_SCROLL dpr={dpr} css_y={offset} exact_hash={:016x} bands={}",
            fingerprint(&actual.surface),
            cache.stats().last_frame_bands
        );
    }
    first_cold_count.expect("first retained frame")
}

#[test]
fn long_image_document_initial_and_retained_scroll() {
    let mut html = "<!doctype html><style>html,body{margin:0}img{display:block;width:320px;height:180px}</style>".to_owned();
    for index in 0..8 {
        write!(html, "<img src='image-{index}.png'>").expect("fixture");
    }
    let document = Document::parse(&html);
    let url = url::Url::parse("https://example.test/").expect("authored fixture URL");
    let mut counts = Vec::new();
    let mut cold_band_counts = Vec::new();
    for (dpr, dpr_milli, width, height) in [
        (1.0, 1000, 320, 180),
        (1.5, 1500, 480, 270),
        (2.0, 2000, 640, 360),
    ] {
        let context = ImageSelectionContext {
            viewport_width: 320,
            viewport_height: 180,
            device_pixel_ratio_milli: dpr_milli,
        };
        let (resources, keys, handles) =
            long_image_resources(&document, &url, context, width, height);
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = PhysicalSize {
            width: 320.0,
            height: 180.0,
        };
        options.device_scale = dpr;
        let rendered = document.render_with_images(
            options,
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
            &resources,
        );
        assert_eq!(rendered.raster.surface.width(), width);
        assert_eq!(rendered.raster.surface.height(), height);
        let image_commands = rendered
            .display
            .list
            .items()
            .iter()
            .filter(|item| matches!(item.command, DisplayCommand::Image(_)))
            .count();
        assert_eq!(image_commands, 8);
        let initial = keys.iter().filter(|key| packed_cached(**key)).count();
        counts.push(initial);
        assert_eq!(
            rendered.raster.surface.pixel(width / 2, height / 2),
            Some(Color::rgb(30, 120, 210))
        );
        eprintln!(
            "OFFSCREEN_DOCUMENT dpr={dpr} image_commands={image_commands} initial_scale_entries={initial} initial_hash={:016x}",
            fingerprint(&rendered.raster.surface)
        );
        let list = Arc::new(rendered.display.list.scaled(dpr));
        let cache =
            CompositorCache::from_display_list(Arc::clone(&list), options.raster_background)
                .expect("retained image page");
        let scene = PaintScene::from_shared_display_list(list);
        cold_band_counts.push(verify_long_image_scroll(
            &cache,
            &scene,
            &resources,
            options.raster_background,
            &keys,
            initial,
            dpr,
        ));
        assert_eq!(handles.len(), 8);
    }
    assert_eq!(
        counts,
        [1, 1, 1],
        "initial render scales only the one visible image"
    );
    assert_eq!(
        cold_band_counts,
        [3, 2, 2],
        "a 512 physical-pixel band scales only intersecting image destinations"
    );
}

#[test]
fn rotated_partial_image_preserves_visible_pixels() {
    let document = Document::parse(
        "<!doctype html><style>html,body{margin:0}img{position:absolute;width:100px;height:80px;left:-15px;top:25px;transform:rotate(17deg);transform-origin:50% 50%}</style><img src=authored.png>",
    );
    let url = url::Url::parse("https://example.test/").expect("fixture URL");
    for (dpr, dpr_milli) in [(1.0, 1000), (1.5, 1500), (2.0, 2000)] {
        let context = ImageSelectionContext {
            viewport_width: 140,
            viewport_height: 110,
            device_pixel_ratio_milli: dpr_milli,
        };
        let key =
            discover_images_with_context(document.dom(), &url, ImageLimits::default(), context)
                .resources
                .remove(0)
                .key;
        let pixels = (0_u8..32)
            .flat_map(|y| (0_u8..32).map(move |x| Color::rgba(x * 8, y * 8, 120, 200)))
            .collect();
        let mut images = ImageResources::default();
        images
            .insert(
                key,
                DecodedImage::from_pixels(32, 32, pixels).expect("authored pixels"),
                ImageLimits::default(),
            )
            .expect("image store");
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = PhysicalSize {
            width: 140.0,
            height: 110.0,
        };
        options.device_scale = dpr;
        let rendered = document.render_with_images(
            options,
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
            &images,
        );
        assert!(
            rendered
                .display
                .list
                .items()
                .iter()
                .any(|item| matches!(item.command, DisplayCommand::PushStackingContext(_)))
        );
        let surface = &rendered.raster.surface;
        let changed = surface
            .pixels()
            .iter()
            .filter(|p| **p != options.raster_background)
            .count();
        assert!(changed > 1000, "actual transformed image visible");
        assert_eq!(rendered.raster.diagnostics, []);
        eprintln!(
            "OFFSCREEN_ROTATED dpr={dpr} changed={changed} hash={:016x}",
            fingerprint(surface)
        );
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "frozen baseline cached-image loop uses integer destination coordinates"
)]
fn reference_cached_draw(
    surface: &mut Surface,
    cached: &Surface,
    destination: PhysicalRect,
    clip: Option<&ClipRegion>,
    control: Option<&dyn RasterControl>,
) -> bool {
    let Some(visible) = intersection(Some(destination), clip.map_or(destination, |c| c.rect))
    else {
        return true;
    };
    let left = floor_to_u32(visible.origin.x);
    let top = floor_to_u32(visible.origin.y);
    let right = ceil_to_u32(visible.right().min(u32_to_f32(surface.width)));
    let bottom = ceil_to_u32(visible.bottom().min(u32_to_f32(surface.height)));
    let rect_clip = clip.and_then(RectCellClip::of);
    let ox = destination.origin.x as i64;
    let oy = destination.origin.y as i64;
    for y in top..bottom {
        if control.is_some_and(RasterControl::is_cancelled) {
            return false;
        }
        let Some(sy) = i64::from(y).checked_sub(oy) else {
            continue;
        };
        if sy < 0 || sy >= i64::from(cached.height()) {
            continue;
        }
        for x in left..right {
            let coverage = pixel_coverage(clip, rect_clip, x, y);
            if coverage <= 0.0 {
                continue;
            }
            let Some(sx) = i64::from(x).checked_sub(ox) else {
                continue;
            };
            if sx < 0 || sx >= i64::from(cached.width()) {
                continue;
            }
            if let (Some(color), Some(index)) =
                (cached.pixel(sx as u32, sy as u32), surface.index(x, y))
            {
                surface.pixels[index] = blend(surface.pixels[index], color, coverage);
            }
        }
    }
    true
}

#[test]
fn cached_image_rows_match_frozen_scalar_rgba_and_clips() {
    let destinations = [
        PhysicalRect::new(2.0, 3.0, 23.0, 17.0),
        PhysicalRect::new(-5.0, -4.0, 23.0, 17.0),
        PhysicalRect::new(23.0, 11.0, 23.0, 17.0),
        PhysicalRect::new(-23.0, 1.0, 23.0, 17.0),
    ];
    let full = ClipRegion::rect(PhysicalRect::new(0.0, 0.0, 32.0, 24.0));
    let narrow = ClipRegion::rect(PhysicalRect::new(3.0, 2.0, 18.0, 13.0));
    let fraction = ClipRegion::rect(PhysicalRect::new(2.25, 1.75, 19.5, 14.25));
    let mut rounded = ClipRegion::rect(PhysicalRect::new(1.0, 2.0, 26.0, 20.0));
    rounded.shapes[0] = ClipShape::RoundedRect {
        rect: rounded.rect,
        radii: CornerRadii {
            top_left: 5.0,
            top_right: 3.0,
            bottom_left: 4.0,
            bottom_right: 7.0,
        },
    };
    let mut combined = full;
    combined.shapes[1] = ClipShape::Rect(PhysicalRect::new(4.0, 3.0, 18.0, 12.0));
    combined.shape_count = 2;
    let source = PhysicalRect::new(0.25, 0.5, 7.5, 7.0);
    let mut comparisons = 0;
    for image_mode in 0..3 {
        let pixels = (0_u8..64)
            .map(|i| {
                Color::rgba(
                    i.wrapping_mul(11),
                    i.wrapping_mul(31),
                    i.wrapping_mul(71),
                    match image_mode {
                        0 => 255,
                        1 => 0,
                        _ => i.wrapping_mul(17),
                    },
                )
            })
            .collect();
        let image = Arc::new(DecodedImage::from_pixels(8, 8, pixels).expect("authored source"));
        let cached = scaled_image_surface(&image, source, 23, 17).expect("cached scale");
        for destination in destinations {
            for clip in [
                None,
                Some(&full),
                Some(&narrow),
                Some(&fraction),
                Some(&rounded),
                Some(&combined),
            ] {
                for background in [
                    Color::WHITE,
                    Color::rgba(90, 70, 20, 0),
                    Color::rgba(12, 210, 80, 97),
                ] {
                    let mut expected = Surface::new(32, 24, background);
                    let mut actual = expected.clone();
                    assert!(reference_cached_draw(
                        &mut expected,
                        &cached,
                        destination,
                        clip,
                        Some(&NoRasterCancellation)
                    ));
                    assert!(paint_image(
                        &mut actual,
                        &image,
                        destination,
                        source,
                        clip,
                        Some(&NoRasterCancellation)
                    ));
                    assert_eq!(
                        actual, expected,
                        "mode {image_mode} destination {destination:?} background {background:?}"
                    );
                    comparisons += 1;
                }
            }
        }
    }
    assert_eq!(comparisons, 216);
    eprintln!("CACHED_IMAGE_SCALAR exact_comparisons={comparisons}");
}

struct CancelAt {
    checks: std::sync::atomic::AtomicUsize,
    limit: usize,
}
impl CancelAt {
    fn new(limit: usize) -> Self {
        Self {
            checks: std::sync::atomic::AtomicUsize::new(0),
            limit,
        }
    }
    fn count(&self) -> usize {
        self.checks.load(std::sync::atomic::Ordering::Relaxed)
    }
}
impl RasterControl for CancelAt {
    fn is_cancelled(&self) -> bool {
        self.checks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            >= self.limit
    }
}

#[test]
fn cached_image_row_cancellation_matches_scalar_stop_and_pixels() {
    let pixels = (0_u8..64)
        .map(|i| Color::rgba(100, i.wrapping_mul(5), 220, i.wrapping_mul(17)))
        .collect();
    let image = Arc::new(DecodedImage::from_pixels(8, 8, pixels).expect("authored"));
    let source = PhysicalRect::new(0.0, 0.0, 8.0, 8.0);
    let cached = scaled_image_surface(&image, source, 23, 17).expect("cached");
    let clip = ClipRegion::rect(PhysicalRect::new(2.0, 3.0, 20.0, 14.0));
    for destination in [
        PhysicalRect::new(0.0, 0.0, 23.0, 17.0),
        PhysicalRect::new(-5.0, -4.0, 23.0, 17.0),
    ] {
        for limit in 0..20 {
            let mut expected = Surface::new(32, 24, Color::rgba(20, 40, 60, 80));
            let mut actual = expected.clone();
            let old = CancelAt::new(limit);
            let candidate = CancelAt::new(limit);
            let expected_ok =
                reference_cached_draw(&mut expected, &cached, destination, Some(&clip), Some(&old));
            let actual_ok = paint_image(
                &mut actual,
                &image,
                destination,
                source,
                Some(&clip),
                Some(&candidate),
            );
            assert_eq!(actual_ok, expected_ok);
            assert_eq!(
                candidate.count(),
                old.count(),
                "same row cancellation sampling"
            );
            assert_eq!(actual, expected, "cancel at {limit}");
        }
    }
}

#[test]
fn cached_planar_rows_match_scalar_and_fractional_fallback() {
    let frame = Arc::new(
        render_js::video::decoder::PlanarVideoFrame::from_planes(
            64,
            36,
            vec![120; 64 * 36],
            vec![80; 64 * 36 / 4],
            vec![180; 64 * 36 / 4],
            false,
            1,
        )
        .expect("authored planar"),
    );
    let image = Arc::new(DecodedImage::from_planar_video(Arc::clone(&frame)));
    let packed = Arc::new(DecodedImage::from_rgba8(64, 36, &frame.to_rgba()).expect("packed"));
    let source = PhysicalRect::new(0.0, 0.0, 64.0, 36.0);
    let cached = scaled_image_surface(&image, source, 320, 180).expect("planar scale");
    let clip = ClipRegion::rect(PhysicalRect::new(10.0, 8.0, 140.0, 70.0));
    let integer = PhysicalRect::new(-60.0, -20.0, 320.0, 180.0);
    let mut expected = Surface::new(160, 90, Color::WHITE);
    let mut actual = expected.clone();
    assert!(reference_cached_draw(
        &mut expected,
        &cached,
        integer,
        Some(&clip),
        Some(&NoRasterCancellation)
    ));
    assert!(paint_image(
        &mut actual,
        &image,
        integer,
        source,
        Some(&clip),
        Some(&NoRasterCancellation)
    ));
    assert_eq!(actual, expected);
    for destination in [
        PhysicalRect::new(-60.25, -20.5, 320.0, 180.0),
        PhysicalRect::new(160.25, 10.0, 320.0, 180.0),
    ] {
        let mut actual = Surface::new(160, 90, Color::WHITE);
        let mut expected = actual.clone();
        assert!(paint_image(
            &mut actual,
            &image,
            destination,
            source,
            Some(&clip),
            Some(&NoRasterCancellation)
        ));
        assert!(paint_image(
            &mut expected,
            &packed,
            destination,
            source,
            Some(&clip),
            Some(&NoRasterCancellation)
        ));
        assert_eq!(actual, expected);
    }
}

#[test]
fn warmed_document_image_replay_measurement() {
    let mut html="<!doctype html><style>html,body{margin:0}img{display:block;width:320px;height:180px}</style>".to_owned();
    for index in 0..8 {
        write!(html, "<img src='warm-{index}.png'>").expect("fixture");
    }
    let document = Document::parse(&html);
    let url = url::Url::parse("https://example.test/").expect("fixture URL");
    let repetitions = if std::env::var_os("RENDER_CACHED_IMAGE_MEASURE").is_some() {
        24
    } else {
        2
    };
    for (dpr, dpr_milli) in [(1.0, 1000), (1.5, 1500), (2.0, 2000)] {
        let discovered = discover_images_with_context(
            document.dom(),
            &url,
            ImageLimits::default(),
            ImageSelectionContext {
                viewport_width: 320,
                viewport_height: 180,
                device_pixel_ratio_milli: dpr_milli,
            },
        );
        let mut resources = ImageResources::default();
        for (index, request) in discovered.resources.into_iter().enumerate() {
            let b = u8::try_from(40 + index * 20).expect("fixture");
            let pixels = (0_u8..32)
                .flat_map(|y| (0_u8..32).map(move |x| Color::rgb(x * 8, y * 8, b)))
                .collect();
            resources
                .insert(
                    request.key,
                    DecodedImage::from_pixels(32, 32, pixels).expect("authored"),
                    ImageLimits::default(),
                )
                .expect("resource");
        }
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = PhysicalSize {
            width: 320.0,
            height: 180.0,
        };
        options.device_scale = dpr;
        let rendered = document.render_with_images(
            options,
            DocumentBackends {
                text_measurer: &SimpleTextMeasurer,
                text_shaper: &ReferenceTextShaper,
                glyph_masks: &NoGlyphMasks,
                font_face_installer: None,
            },
            &resources,
        );
        let scene =
            PaintScene::from_shared_display_list(Arc::new(rendered.display.list.scaled(dpr)));
        let expected = rendered.raster.surface;
        let expected_hash = fingerprint(&expected);
        for run in 0..repetitions {
            let start = std::time::Instant::now();
            let frame = CpuRasterizer
                .rasterize_request(
                    RasterRequest::new(&scene, options.raster_background, &NoGlyphMasks)
                        .with_images(&resources),
                    &NoRasterCancellation,
                )
                .expect("warm actual page raster");
            let elapsed = start.elapsed().as_nanos();
            assert_eq!(frame.surface, expected);
            assert_eq!(frame.diagnostics, []);
            eprintln!(
                "CACHED_IMAGE_WARM dpr={dpr} run={run} ns={elapsed} hash={expected_hash:016x}"
            );
        }
    }
}
