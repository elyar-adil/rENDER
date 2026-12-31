//! Exact physical fractional-scroll controls through the actual dedicated worker.
use super::*;
use crate::worker::{RenderIdentity, RenderOffset, RenderViewport};
use render_core::document::{
    Document, DocumentBackends, DocumentRenderDiagnostics, DocumentRenderOptions,
    DocumentRenderOutput,
};
use render_core::image::{
    DecodedImage, ImageLimits, ImageResourceKey, ImageSelectionContext, ImageSource,
};
use render_core::layout::{FragmentKind, PhysicalSize};
use render_core::paint::{DisplayCommand, NoRasterCancellation};
use std::fmt::Write as _;
use std::sync::mpsc;

const DPRS: [f32; 4] = [1.0, 1.25, 1.5, 2.0];
const OFFSETS: [f32; 12] = [
    0.0, 0.25, 0.5, 0.75, 16.25, 16.5, 16.75, 200.0, 600.0, 200.0, 16.5, 0.0,
];
const FIXTURE_WIDTH: u32 = 640;
const FIXTURE_HEIGHT: u32 = 480;
const IMAGE_URL: &str = "file:///rENDER-test-fixtures/authored-fractional.png";

fn pages() -> [(&'static str, String); 3] {
    let mut rows = String::new();
    let colors = ["#cf6b6b", "#709fc7", "#91c5a0", "#c8a071", "#829ccb"];
    for index in 0..16 {
        write!(
            rows,
            "<article class=row id=row{index} style='background:{}'>Neutral row {index}</article>",
            colors[index % colors.len()]
        )
        .expect("fixture string");
    }
    let css = "*{box-sizing:border-box}html,body{margin:0;padding:0;background:#f3f5f8;color:#20304b;font:14px sans-serif}
        main{position:relative;min-height:1550px;padding-top:100px}
        #fixed{position:fixed;top:0;left:0;width:100%;height:48px;background:rgb(18,81,156);z-index:20}
        #fixed-button{position:absolute;left:12px;top:7px;width:92px;height:32px;border:0;background:#d8e2f2}
        #sticky{position:sticky;top:48px;height:32px;background:rgb(30,163,94);z-index:5}
        #sticky-button{width:120px;height:28px;margin:2px 12px;border:0;background:#bfebcf}
        .row{height:84px;margin:8px 18px;padding:12px}
        #nest{margin:12px 40px;width:300px;height:150px;overflow-y:auto;background:#eee}
        .nested-row{height:60px;width:280px}";
    [
        (
            "fixed_sticky",
            format!(
                "<!doctype html><style>{css}</style><header id=fixed><button id=fixed-button>Fixed</button></header><main><section id=feed><div style='height:40px'></div><header id=sticky><button id=sticky-button>Sticky</button></header>{rows}</section></main>"
            ),
        ),
        (
            "nested_static",
            format!(
                "<!doctype html><style>{css}</style><main><div id=nest><div class=nested-row id=nested-red style='background:#c81919'></div><div class=nested-row style='background:#19b432'></div><div class=nested-row id=nested-blue style='background:#2341d2'></div><div class=nested-row style='background:#e6c819'></div><div class=nested-row style='background:#8c3caa'></div></div>{rows}</main>"
            ),
        ),
        (
            "gradient_image",
            format!(
                "<!doctype html><style>{css}</style><main><section id=gradient style='height:310px;margin:10px 18px;background:linear-gradient(37deg,#1a73b4,#cadff1)'><img id=authored-image src='{IMAGE_URL}' width=180 height=180 style='margin:22px 24px'></section>{rows}</main>"
            ),
        ),
    ]
}

fn image_resources(document: &Document, dpr: f32) -> ImageResources {
    let dom = document.dom();
    let mut pending = vec![dom.document()];
    let mut image = None;
    while let Some(node) = pending.pop() {
        if dom.attribute(node, "id").ok().flatten() == Some("authored-image") {
            image = Some(node);
            break;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().copied());
    }
    let mut resources = ImageResources::default();
    if let Some(owner) = image {
        let pixels = (0_u8..16)
            .flat_map(|y| (0_u8..16).map(move |x| Color::rgb(32 + x * 11, 48 + y * 9, 150)))
            .collect();
        let dpr_milli = match dpr.to_bits() {
            bits if bits == 1.0_f32.to_bits() => 1000,
            bits if bits == 1.25_f32.to_bits() => 1250,
            bits if bits == 1.5_f32.to_bits() => 1500,
            bits if bits == 2.0_f32.to_bits() => 2000,
            _ => panic!("unexpected fixture scale"),
        };
        resources
            .insert(
                ImageResourceKey {
                    owner,
                    requested_url: render_net::Url::parse(IMAGE_URL).expect("local authored URL"),
                    source_snapshot: IMAGE_URL.to_owned(),
                    source: ImageSource::Element,
                    selection_context: ImageSelectionContext {
                        viewport_width: FIXTURE_WIDTH,
                        viewport_height: FIXTURE_HEIGHT,
                        device_pixel_ratio_milli: dpr_milli,
                    },
                },
                DecodedImage::from_pixels(16, 16, pixels).expect("authored image pixels"),
                ImageLimits::default(),
            )
            .expect("install authored image without network");
    }
    resources
}

fn render_document(
    document: &Document,
    options: DocumentRenderOptions,
    fonts: &SystemFontBackend,
    images: &ImageResources,
) -> DocumentRenderOutput {
    document.render_with_images(
        options,
        DocumentBackends {
            text_measurer: fonts,
            text_shaper: fonts,
            glyph_masks: fonts,
            font_face_installer: None,
        },
        images,
    )
}

type Geometry = Vec<(String, [u32; 4])>;

fn geometry(document: &Document, output: &DocumentRenderOutput) -> Geometry {
    let mut rows = Vec::new();
    for fragment in output.layout.fragments.reachable_fragments() {
        if let (Some(node), FragmentKind::Box(geometry)) = (fragment.source, &fragment.kind)
            && let Some(id) = document.dom().attribute(node, "id").ok().flatten()
        {
            let rect = geometry.content_rect;
            rows.push((
                id.to_owned(),
                [
                    rect.origin.x.to_bits(),
                    rect.origin.y.to_bits(),
                    rect.size.width.to_bits(),
                    rect.size.height.to_bits(),
                ],
            ));
        }
    }
    rows.sort_unstable();
    rows
}

struct Case {
    document: Document,
    options: DocumentRenderOptions,
    images: ImageResources,
    scene: Arc<PaintScene>,
    cache: Arc<CompositorCache>,
    old_bands: Arc<CompositorCache>,
    geometry: Geometry,
    health: DocumentRenderDiagnostics,
}

fn build_scene(name: &str, html: &str, dpr: f32, fonts: &SystemFontBackend) -> Case {
    let document = Document::parse(html);
    let images = image_resources(&document, dpr);
    let mut options = DocumentRenderOptions::default();
    options.layout.viewport = PhysicalSize {
        width: f32::from(u16::try_from(FIXTURE_WIDTH).expect("fixture width")),
        height: f32::from(u16::try_from(FIXTURE_HEIGHT).expect("fixture height")),
    };
    options.device_scale = dpr;
    let output = render_document(&document, options, fonts, &images);
    if name == "gradient_image" {
        assert_eq!(images.len(), 1);
        assert!(
            output
                .display
                .list
                .items()
                .iter()
                .any(|item| matches!(&item.command, DisplayCommand::Image(_)))
        );
        assert!(
            output
                .display
                .list
                .items()
                .iter()
                .any(|item| matches!(&item.command, DisplayCommand::LinearGradient(_)))
        );
    }
    let geometry = geometry(&document, &output);
    assert!(!geometry.is_empty(), "actual layout geometry");
    let health = output.diagnostics;
    let display = Arc::new(output.display.list.scaled(dpr));
    let scene = Arc::new(PaintScene::from_shared_display_list(Arc::clone(&display)));
    let cache = Arc::new(
        CompositorCache::from_display_list(Arc::clone(&display), options.raster_background)
            .expect("fixture is actually band-compositable"),
    );
    let old_bands = Arc::new(
        CompositorCache::from_display_list(display, options.raster_background)
            .expect("old-band control scene"),
    );
    Case {
        document,
        options,
        images,
        scene,
        cache,
        old_bands,
        geometry,
        health,
    }
}

fn identity(scene: &Case, tab: u64, generation: u64, dpr: f32, y: f32) -> RenderIdentity {
    RenderIdentity {
        tab_id: tab,
        generation,
        document_serial: 1,
        dom_revision: scene.document.dom().revision().as_u64(),
        element_scroll_generation: 0,
        viewport: RenderViewport {
            width: FIXTURE_WIDTH,
            height: FIXTURE_HEIGHT,
        },
        scroll_offset: RenderOffset { x: 0.0, y },
        device_scale: dpr,
        external_styles_generation: 0,
        animation_time_millis: 0,
        dark_mode: false,
    }
}

fn submit(worker: &CompositorWorker, scene: &Case, expected: RenderIdentity, exact: bool) {
    worker
        .submit(RenderJob {
            identity: expected,
            source_snapshot: Arc::from("neutral fractional physical scroll"),
            payload: CompositorScroll {
                compositor: Some(Arc::clone(&scene.cache)),
                exact_scene: exact
                    .then(|| (Arc::clone(&scene.scene), scene.options.raster_background)),
                images: scene.images.clone(),
                content_height: 1800.0,
                viewport_height: 480.0,
            },
        })
        .expect("actual scroll worker accepts request");
}

fn completion(
    worker: &CompositorWorker,
    tab: u64,
    generation: u64,
) -> crate::worker::CompletedRender<CompositorFrame> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut results = worker.drain_latest();
        if let Some(result) = results.pop() {
            assert!(results.is_empty(), "unexpected extra completion");
            assert_eq!(result.identity.tab_id, tab);
            assert_eq!(result.identity.generation, generation);
            return result;
        }
        assert!(Instant::now() < deadline, "scroll completion timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn differs(a: &Surface, b: &Surface) -> usize {
    assert_eq!((a.width(), a.height()), (b.width(), b.height()));
    a.pixels()
        .iter()
        .zip(b.pixels())
        .filter(|(x, y)| x != y)
        .count()
}

fn worker_frame(
    worker: &CompositorWorker,
    scene: &Case,
    expected: RenderIdentity,
) -> CompositorFrame {
    submit(worker, scene, expected, true);
    let completed = completion(worker, expected.tab_id, expected.generation);
    assert_eq!(completed.identity, expected, "actual scroll identity/order");
    completed.result.expect("actual worker raster")
}

fn old_frame(scene: &Case, physical: PhysicalPoint, fonts: &SystemFontBackend) -> (Surface, u128) {
    let start = Instant::now();
    let result = scene.old_bands.render(
        physical,
        fonts,
        Some(&scene.images),
        Some(&NoRasterCancellation),
    );
    (result.surface, start.elapsed().as_micros())
}

struct Sample {
    fractional: bool,
    old_mismatch: usize,
}

fn sample(
    worker: &CompositorWorker,
    scene: &Case,
    fonts: &SystemFontBackend,
    expected: RenderIdentity,
    name: &str,
    index: usize,
) -> Sample {
    let physical = PhysicalPoint {
        x: 0.0,
        y: expected.scroll_offset.y * expected.device_scale,
    };
    let fractional = physical.y.fract() != 0.0;
    let before = scene.cache.stats();
    let start = Instant::now();
    let full = CpuRasterizer
        .rasterize_request(
            RasterRequest::new(&scene.scene, scene.options.raster_background, fonts)
                .with_images(&scene.images)
                .with_viewport_origin(physical),
            &NoRasterCancellation,
        )
        .expect("independent exact retained CPU raster");
    let full_us = start.elapsed().as_micros();
    let mut fresh_options = scene.options;
    fresh_options.scroll_offset.y = expected.scroll_offset.y;
    let fresh = render_document(&scene.document, fresh_options, fonts, &scene.images);
    assert_eq!(
        geometry(&scene.document, &fresh),
        scene.geometry,
        "CSS geometry invariant"
    );
    assert_eq!(fresh.diagnostics, scene.health, "document health invariant");
    assert_eq!(
        differs(&fresh.raster.surface, &full.surface),
        0,
        "fresh full document raster parity"
    );

    // Alternate measurement order so neither path is always the second call.
    let (old, old_us, frame) = if index.is_multiple_of(2) {
        let (old, old_us) = old_frame(scene, physical, fonts);
        (old, old_us, worker_frame(worker, scene, expected))
    } else {
        let frame = worker_frame(worker, scene, expected);
        let (old, old_us) = old_frame(scene, physical, fonts);
        (old, old_us, frame)
    };
    let after = scene.cache.stats();
    assert_eq!(
        after.frames - before.frames,
        u64::from(!fractional),
        "actual band path activation"
    );
    if fractional {
        assert_eq!(
            after.bands_rasterized, before.bands_rasterized,
            "exact replay must not mutate bands"
        );
    }
    let mismatch = differs(&frame.surface, &full.surface);
    let old_mismatch = differs(&old, &full.surface);
    assert_eq!(
        frame.diagnostics, full.diagnostics,
        "actual worker raster diagnostics"
    );
    assert_eq!(
        mismatch, 0,
        "candidate exact RGBA: {name} DPR {} offset {}",
        expected.device_scale, expected.scroll_offset.y
    );
    if !fractional {
        assert_eq!(old_mismatch, 0, "integer original band path parity");
    }
    let candidate_us = frame.render_time.as_micros();
    eprintln!(
        "FRACTIONAL_WORKER fixture={name} dpr={} index={index} offset_css={} physical={} fractional={fractional} old_mismatch={old_mismatch} mismatch={mismatch} bands_delta={} full_us={full_us} old_band_us={old_us} candidate_worker_us={candidate_us} geometry={} health_exact=true",
        expected.device_scale,
        expected.scroll_offset.y,
        physical.y,
        after.frames - before.frames,
        scene.geometry.len()
    );
    Sample {
        fractional,
        old_mismatch,
    }
}

fn quantiles(values: &mut [u128]) -> (u128, u128) {
    values.sort_unstable();
    (
        values[values.len() / 2],
        values[(values.len() * 95 / 100).min(values.len() - 1)],
    )
}

fn reset_bands(scene: &mut Case) {
    let display = scene.scene.shared_display_list();
    scene.cache = Arc::new(
        CompositorCache::from_display_list(Arc::clone(&display), scene.options.raster_background)
            .expect("integer control cache"),
    );
    scene.old_bands = Arc::new(
        CompositorCache::from_display_list(display, scene.options.raster_background)
            .expect("old integer control cache"),
    );
}

fn integer_control(
    worker: &CompositorWorker,
    scene: &Case,
    fonts: &SystemFontBackend,
    expected: RenderIdentity,
    name: &str,
    index: usize,
) -> (u128, u128) {
    let physical = PhysicalPoint {
        x: 0.0,
        y: expected.scroll_offset.y * expected.device_scale,
    };
    assert_eq!(physical.y.fract().abs().to_bits(), 0.0_f32.to_bits());
    let full = CpuRasterizer
        .rasterize_request(
            RasterRequest::new(&scene.scene, scene.options.raster_background, fonts)
                .with_images(&scene.images)
                .with_viewport_origin(physical),
            &NoRasterCancellation,
        )
        .expect("integer full reference");
    let (old, old_us, frame) = if index.is_multiple_of(2) {
        let (old, old_us) = old_frame(scene, physical, fonts);
        (old, old_us, worker_frame(worker, scene, expected))
    } else {
        let frame = worker_frame(worker, scene, expected);
        let (old, old_us) = old_frame(scene, physical, fonts);
        (old, old_us, frame)
    };
    assert_eq!(differs(&old, &full.surface), 0);
    assert_eq!(differs(&frame.surface, &full.surface), 0);
    assert_eq!(frame.diagnostics, full.diagnostics);
    let old_stats = scene.old_bands.stats();
    let new_stats = scene.cache.stats();
    assert_eq!(old_stats.frames, new_stats.frames);
    assert_eq!(old_stats.bands_rasterized, new_stats.bands_rasterized);
    let candidate_us = frame.render_time.as_micros();
    eprintln!(
        "FRACTIONAL_INTEGER_CONTROL fixture={name} dpr={} index={index} offset_css={} exact_pixels=true exact_band_work=true old_us={old_us} candidate_us={candidate_us}",
        expected.device_scale, expected.scroll_offset.y
    );
    (old_us, candidate_us)
}

#[test]
fn actual_fractional_worker_matrix_matches_full_raw_reference() {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts"));
    let worker = start_compositor_worker(Arc::clone(&fonts), || {}).expect("actual worker");
    let mut integer_old = Vec::new();
    let mut integer_new = Vec::new();
    let mut fractional_count = 0;
    let mut old_failures = 0;
    let mut generation = 0_u64;
    let mut control_generation = 0_u64;
    let mut matrix_integer_count = 0_usize;
    let mut tab = 37_u64;
    for (name, html) in pages() {
        let mut geometry_at_one = None;
        for dpr in DPRS {
            let mut scene = build_scene(name, &html, dpr, &fonts);
            if let Some(expected) = &geometry_at_one {
                assert_eq!(&scene.geometry, expected, "CSS geometry across DPR");
            } else {
                geometry_at_one = Some(scene.geometry.clone());
            }
            for (index, offset) in OFFSETS.into_iter().enumerate() {
                generation += 1;
                let result = sample(
                    &worker,
                    &scene,
                    &fonts,
                    identity(&scene, tab, generation, dpr, offset),
                    name,
                    index,
                );
                if result.fractional {
                    fractional_count += 1;
                    if result.old_mismatch != 0 {
                        old_failures += 1;
                    }
                } else {
                    matrix_integer_count += 1;
                }
            }
            // The incorrect historical fractional path could warm bands that
            // exact replay deliberately leaves alone. Compare integer timing
            // only from identical fresh caches and identical integer requests.
            reset_bands(&mut scene);
            for (index, offset) in [0.0, 200.0, 600.0, 200.0, 0.0, 600.0]
                .into_iter()
                .enumerate()
            {
                control_generation += 1;
                let (old, candidate) = integer_control(
                    &worker,
                    &scene,
                    &fonts,
                    identity(&scene, tab + 100, control_generation, dpr, offset),
                    name,
                    index,
                );
                integer_old.push(old);
                integer_new.push(candidate);
            }
            tab += 1;
        }
    }
    assert_eq!(generation, 144);
    assert_eq!(fractional_count + matrix_integer_count, 144);
    assert_eq!(control_generation, 72);
    assert_eq!(integer_old.len(), 72);
    assert!(
        old_failures > 0,
        "original fractional mismatch actually reproduced"
    );
    let (old_median, old_p95) = quantiles(&mut integer_old);
    let (new_median, new_p95) = quantiles(&mut integer_new);
    // Old direct band work and new worker render time exclude scheduler wait.
    // Explicit noise floors avoid claiming a change from sub-millisecond jitter.
    assert!(
        new_median <= old_median * 103 / 100 + 80,
        "integer band median regression"
    );
    assert!(
        new_p95 <= old_p95 * 110 / 100 + 250,
        "integer band p95 regression"
    );
    eprintln!(
        "FRACTIONAL_WORKER_COMPLETE samples={generation} fractional={fractional_count} integer={matrix_integer_count} original_fractional_mismatch={old_failures} exact_candidate=144 integer_same_state_controls={control_generation} integer_old_median_us={old_median} integer_new_median_us={new_median} integer_old_p95_us={old_p95} integer_new_p95_us={new_p95}"
    );
    worker.shutdown();
}

#[test]
fn dedicated_scroll_worker_replays_complex_scene_without_retained_bands() {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts"));
    let worker = start_compositor_worker(Arc::clone(&fonts), || {}).expect("actual worker");
    let (name, html) = &pages()[0];
    let scene = build_scene(name, html, 2.0, &fonts);
    for (index, offset) in [20.0, 40.0, 160.0, 160.25].into_iter().enumerate() {
        let expected = identity(&scene, 71, u64::try_from(index + 1).unwrap(), 2.0, offset);
        worker
            .submit(RenderJob {
                identity: expected,
                source_snapshot: Arc::from("scroll fallback without cached bands"),
                payload: CompositorScroll {
                    compositor: None,
                    exact_scene: Some((Arc::clone(&scene.scene), scene.options.raster_background)),
                    images: scene.images.clone(),
                    content_height: 1800.0,
                    viewport_height: 480.0,
                },
            })
            .expect("scroll worker accepts exact scene");
        let frame = completion(&worker, expected.tab_id, expected.generation)
            .result
            .expect("exact fallback completes");
        let reference = CpuRasterizer
            .rasterize_request(
                RasterRequest::new(
                    &scene.scene,
                    scene.options.raster_background,
                    fonts.as_ref(),
                )
                .with_images(&scene.images)
                .with_viewport_origin(PhysicalPoint {
                    x: 0.0,
                    y: offset * 2.0,
                }),
                &NoRasterCancellation,
            )
            .unwrap();
        assert_eq!(differs(&frame.surface, &reference.surface), 0);
        assert_eq!(frame.diagnostics, reference.diagnostics);
        assert_ne!(frame.worker_thread, std::thread::current().id());
    }
    worker.shutdown();
}

#[test]
fn invalid_physical_offsets_and_missing_exact_scene_fail_closed() {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts"));
    let worker = start_compositor_worker(Arc::clone(&fonts), || {}).expect("actual worker");
    let (name, html) = &pages()[0];
    let scene = build_scene(name, html, 1.0, &fonts);
    for (index, y) in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, f32::MAX]
        .into_iter()
        .enumerate()
    {
        let generation = u64::try_from(index + 1).expect("small fixture");
        submit(
            &worker,
            &scene,
            identity(&scene, 38, generation, 2.0, y),
            true,
        );
        assert!(matches!(
            completion(&worker, 38, generation).result,
            Err(RenderFailure::Task(_))
        ));
    }
    submit(&worker, &scene, identity(&scene, 38, 5, 1.0, 0.25), false);
    assert!(matches!(
        completion(&worker, 38, 5).result,
        Err(RenderFailure::Task(_))
    ));
    assert_eq!(scene.cache.stats().frames, 0);
    let zero = worker_frame(&worker, &scene, identity(&scene, 38, 6, 1.0, -0.0));
    let positive = worker_frame(&worker, &scene, identity(&scene, 38, 7, 1.0, 0.0));
    assert_eq!(differs(&zero.surface, &positive.surface), 0);
    assert_eq!(scene.cache.stats().frames, 2);
    eprintln!(
        "FRACTIONAL_INVALID nonfinite_and_overflow_rejected=4 missing_scene_rejected=1 signed_zero_exact=true"
    );
    worker.shutdown();
}

const CANCEL_TAB: u64 = 0x05c0_0022;
type Gate = (mpsc::Sender<()>, mpsc::Receiver<()>);
static RASTER_GATE: Mutex<Option<Gate>> = Mutex::new(None);

const COLD_CANCEL_TAB: u64 = 0x05c0_0023;
static COLD_RASTER_GATE: Mutex<Option<(usize, Gate)>> = Mutex::new(None);

pub(super) const fn has_raster_cancel_probe(tab: u64) -> bool {
    matches!(tab, CANCEL_TAB | COLD_CANCEL_TAB)
}

pub(super) fn before_raster_cancel_check(tab: u64) {
    if tab == COLD_CANCEL_TAB {
        let mut gate = COLD_RASTER_GATE.lock().expect("cold raster gate");
        if let Some((remaining, _)) = gate.as_mut()
            && *remaining > 0
        {
            *remaining -= 1;
            return;
        }
        if let Some((_, (entered, release))) = gate.take() {
            drop(gate);
            entered.send(()).expect("cold raster cancel waiter");
            release
                .recv_timeout(Duration::from_secs(10))
                .expect("cold raster cancel release");
        }
        return;
    }
    if tab != CANCEL_TAB {
        return;
    }
    if let Some((entered, release)) = RASTER_GATE.lock().expect("raster gate").take() {
        entered.send(()).expect("cancel waiter");
        release
            .recv_timeout(Duration::from_secs(10))
            .expect("cancel release");
    }
}

#[test]
fn actual_fractional_cpu_raster_cancellation_does_not_publish() {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts"));
    let (name, html) = &pages()[0];
    let scene = build_scene(name, html, 1.0, &fonts);
    let worker = start_compositor_worker(fonts, || {}).expect("actual worker");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    *RASTER_GATE.lock().expect("raster gate") = Some((entered_tx, release_rx));
    submit(
        &worker,
        &scene,
        identity(&scene, CANCEL_TAB, 1, 1.0, 16.25),
        true,
    );
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("actual CPU RasterControl check");
    worker.cancel_tab(CANCEL_TAB);
    release_tx.send(()).expect("release actual cancellation");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut accepted = 0;
    while worker.is_tab_busy(CANCEL_TAB) {
        accepted += worker.drain_latest().len();
        assert!(
            Instant::now() < deadline,
            "cancelled exact raster did not settle"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(accepted, 0);
    assert_eq!(scene.cache.stats().frames, 0);
    eprintln!("FRACTIONAL_CANCEL actual_raster_control=true accepted=0 band_frames=0");
    worker.shutdown();
}

#[test]
fn actual_integer_cold_band_is_cancelled_before_cache_publish() {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts"));
    let (name, html) = &pages()[2];
    let scene = build_scene(name, html, 2.0, &fonts);
    let worker = start_compositor_worker(Arc::clone(&fonts), || {}).expect("actual worker");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    *COLD_RASTER_GATE.lock().expect("cold raster gate") = Some((12, (entered_tx, release_rx)));
    submit(
        &worker,
        &scene,
        identity(&scene, COLD_CANCEL_TAB, 1, 2.0, 0.0),
        true,
    );
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("cold band RasterControl checks while rasterizing");
    let start = Instant::now();
    worker.cancel_tab(COLD_CANCEL_TAB);
    release_tx
        .send(())
        .expect("release real integer cancellation");
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker.is_tab_busy(COLD_CANCEL_TAB) {
        assert!(worker.drain_latest().is_empty());
        assert!(
            Instant::now() < deadline,
            "cancelled cold band did not settle"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let settle = start.elapsed();
    assert!(worker.drain_latest().is_empty());
    assert_eq!(scene.cache.stats().frames, 0);
    assert_eq!(scene.cache.stats().bands_rasterized, 0);
    assert_eq!(scene.cache.stats().cached_bands, 0);
    assert_eq!(scene.cache.stats().cached_bytes, 0);

    let expected = scene.old_bands.render(
        PhysicalPoint::default(),
        fonts.as_ref(),
        Some(&scene.images),
        None,
    );
    let next_identity = identity(&scene, COLD_CANCEL_TAB, 2, 2.0, 0.0);
    let frame = worker_frame(&worker, &scene, next_identity);
    assert_eq!(frame.surface, expected.surface);
    assert_eq!(frame.diagnostics, expected.diagnostics);
    assert_eq!(
        scene.cache.stats().bands_rasterized,
        scene.old_bands.stats().bands_rasterized
    );
    eprintln!(
        "INTEGER_COLD_CANCEL settle_us={} cached_partial=0 next_generation_exact=true",
        settle.as_micros()
    );
    worker.shutdown();
}
