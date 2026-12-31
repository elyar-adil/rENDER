//! Regression for retained scene/cache replacement through the actual browser workers.
use super::*;
use render_browser::font_faces::DocumentFontLoader;
use render_core::paint::{CpuRasterizer, NoRasterCancellation, PaintScene, RasterRequest};

const HTML: &str = "<!doctype html><style>
*{box-sizing:border-box}html,body{margin:0;padding:0}
#feed{height:1900px;background:rgb(240,20,30);padding-top:10px}
#clipped{width:180px;height:120px;margin-left:380px;overflow:hidden;border-radius:20px;background:#eee}
#child{width:130px;height:90px;background:rgb(18,81,156)}
</style><div id=feed><div id=clipped><div id=child></div></div></div>";

const MAKE_UNSUPPORTED: &str = "document.getElementById('feed').setAttribute('style','background:rgb(20,230,40)');document.getElementById('child').setAttribute('style','transform:rotate(13deg);opacity:.7')";
const RESTORE_SUPPORTED: &str = "document.getElementById('feed').setAttribute('style','background:rgb(35,65,210)');document.getElementById('child').setAttribute('style','transform:none;opacity:1')";

#[derive(Clone, Copy, Debug)]
struct Observation {
    identity: RenderIdentity,
    full: bool,
    scene: bool,
    bands: bool,
}

type RenderObservations = Arc<Mutex<Vec<Observation>>>;

struct Fixture {
    app: BrowserApp,
    tab: TabId,
    viewport: WindowSize<u32>,
    observations: RenderObservations,
    presents: Arc<Mutex<Vec<(u32, u32)>>>,
}

fn real_fixture() -> Fixture {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts"));
    let observations = Arc::new(Mutex::new(Vec::new()));
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions::default(),
        {
            let fonts = Arc::clone(&fonts);
            let observations = Arc::clone(&observations);
            let font_loader = DocumentFontLoader::new();
            move |job: RenderJob<PageRenderPayload>, cancellation: &RenderCancellation| {
                let identity = job.identity;
                let full = matches!(&job.payload, PageRenderPayload::Full(_));
                let result = crate::render_worker::process_page_render(
                    job,
                    cancellation,
                    &fonts,
                    &font_loader,
                );
                if let Ok(frame) = &result {
                    observations
                        .lock()
                        .expect("observations")
                        .push(Observation {
                            identity,
                            full,
                            scene: frame.paint_scene.is_some(),
                            bands: frame.compositor.is_some(),
                        });
                }
                result
            }
        },
        || {},
    )
    .expect("actual page render worker");
    let (mut app, tab) = headless_app_with_render_worker(HTML, worker, Arc::clone(&fonts));
    let presents = Arc::new(Mutex::new(Vec::new()));
    install_recording_presenter(&app.presenter, Arc::clone(&presents), 800, 600);
    app.compositor_worker = Some(
        render_browser::compositor::start_compositor_worker(fonts, || {})
            .expect("actual compositor worker"),
    );
    let layout = app.layout.as_ref().expect("layout");
    let viewport = css_content_viewport(app.frame_size, layout.chrome_height, layout.scale);
    Fixture {
        app,
        tab,
        viewport,
        observations,
        presents,
    }
}

fn settle(app: &mut BrowserApp, tab: TabId) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        app.poll_render_worker();
        app.poll_compositor_worker();
        let page = &app.pages[&tab];
        if page.expected_render.is_none()
            && page.expected_compositor.is_none()
            && !app.render_worker.is_tab_busy(tab.as_u64())
            && app
                .compositor_worker
                .as_ref()
                .is_none_or(|worker| !worker.is_tab_busy(tab.as_u64()))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "real render fixture did not settle"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn committed_observation(fixture: &Fixture) -> Observation {
    let identity = fixture.app.pages[&fixture.tab]
        .committed_render
        .expect("real committed identity");
    fixture
        .observations
        .lock()
        .expect("observations")
        .iter()
        .rev()
        .find(|record| record.identity == identity)
        .copied()
        .expect("observed actual worker result for committed identity")
}

fn mutate_and_full_render(fixture: &mut Fixture, script: &str) -> Observation {
    let page = fixture.app.pages.get_mut(&fixture.tab).expect("page");
    let before = page.dom_revision;
    let serial = page.document_serial;
    page.page
        .queue_script(script)
        .expect("queue real DOM mutation");
    let (changed, _) = page.run_page_turns();
    assert!(changed, "actual DOM mutation requests a repaint");
    assert_ne!(page.dom_revision, before);
    let revision = page.dom_revision;
    fixture
        .app
        .schedule_page_render(fixture.tab, fixture.viewport, false);
    settle(&mut fixture.app, fixture.tab);
    let observation = committed_observation(fixture);
    assert!(
        observation.full && observation.scene,
        "actual full frame publishes scene"
    );
    assert_eq!(observation.identity.document_serial, serial);
    assert_eq!(observation.identity.dom_revision, revision);
    observation
}

fn scene(fixture: &Fixture) -> Arc<PaintScene> {
    Arc::clone(
        fixture.app.pages[&fixture.tab]
            .paint_scene
            .as_ref()
            .expect("actual paint scene"),
    )
}

fn reference_mismatch(fixture: &Fixture) -> (usize, u32, u32) {
    let page = &fixture.app.pages[&fixture.tab];
    let scene = page.paint_scene.as_ref().expect("actual paint scene");
    let full = CpuRasterizer
        .rasterize_request(
            RasterRequest::new(scene, page.raster_background, fixture.app.fonts.as_ref())
                .with_images(&page.images)
                .with_viewport_origin(PhysicalPoint {
                    x: 0.0,
                    y: page.scroll.offset_y(),
                }),
            &NoRasterCancellation,
        )
        .expect("independent exact current scene raster");
    let expected = surface_to_softbuffer(&full.surface);
    assert_eq!(expected.len(), page.frame.len());
    let mismatched = expected
        .iter()
        .zip(&page.frame)
        .filter(|(left, right)| left != right)
        .count();
    (mismatched, page.frame[0], expected[0])
}

fn scroll(fixture: &mut Fixture, delta: f32) {
    let page = fixture.app.pages.get_mut(&fixture.tab).expect("page");
    assert!(page.scroll.scroll_by(delta));
    fixture
        .app
        .schedule_page_render(fixture.tab, fixture.viewport, true);
    settle(&mut fixture.app, fixture.tab);
}

#[test]
fn actual_full_scene_pair_replacement_is_atomic() {
    let mut fixture = real_fixture();
    fixture
        .app
        .schedule_page_render(fixture.tab, fixture.viewport, false);
    settle(&mut fixture.app, fixture.tab);
    let first = committed_observation(&fixture);
    assert!(
        first.full && first.scene && first.bands,
        "initial scene is actually compositable"
    );
    let s1 = scene(&fixture);
    let c1 = Arc::clone(
        fixture.app.pages[&fixture.tab]
            .compositor
            .as_ref()
            .expect("initial bands"),
    );
    assert_eq!(reference_mismatch(&fixture).0, 0);

    let unsupported = mutate_and_full_render(&mut fixture, MAKE_UNSUPPORTED);
    assert!(
        !unsupported.bands,
        "actual full worker refuses the complex scene"
    );
    let s2 = scene(&fixture);
    assert!(!Arc::ptr_eq(&s1, &s2), "new actual scene published");
    assert!(
        CompositorCache::from_display_list(
            s2.shared_display_list(),
            fixture.app.pages[&fixture.tab].raster_background,
        )
        .is_none(),
        "independent compositor extraction refuses exact new scene"
    );
    assert_eq!(
        reference_mismatch(&fixture).0,
        0,
        "new full frame is correct"
    );
    let old_cache_retained = fixture.app.pages[&fixture.tab]
        .compositor
        .as_ref()
        .is_some_and(|cache| Arc::ptr_eq(cache, &c1));
    assert!(
        fixture.app.pages[&fixture.tab].compositor.is_none(),
        "unsupported full scene must discard old bands"
    );
    let old_frames = c1.stats().frames;
    let present_before = fixture.presents.lock().expect("present log").len();
    let full_observations_before = fixture.observations.lock().expect("observations").len();
    let page = fixture.app.pages.get_mut(&fixture.tab).expect("page");
    assert!(page.scroll.scroll_by(140.0));
    fixture
        .app
        .schedule_page_render(fixture.tab, fixture.viewport, true);
    let submitted = fixture.app.pages[&fixture.tab]
        .expected_compositor
        .expect("complex scroll must use the independent exact worker");
    assert_eq!(submitted.dom_revision, unsupported.identity.dom_revision);
    assert_eq!(submitted.scroll_offset.y.to_bits(), 140.0_f32.to_bits());
    assert!(fixture.app.pages[&fixture.tab].expected_render.is_none());
    settle(&mut fixture.app, fixture.tab);
    let old_frames_delta = c1.stats().frames - old_frames;
    let present_delta = fixture.presents.lock().expect("present log").len() - present_before;
    let (mismatch, actual, expected) = reference_mismatch(&fixture);
    // The scroll worker presents accepted pixels without replacing the
    // accepted scene identity or submitting another full render.
    assert_eq!(
        committed_observation(&fixture).identity,
        unsupported.identity
    );
    assert_eq!(
        fixture.observations.lock().expect("observations").len(),
        full_observations_before
    );
    assert!(Arc::ptr_eq(&s2, &scene(&fixture)));
    assert!(fixture.app.pages[&fixture.tab].compositor.is_none());
    assert!(!old_cache_retained, "old bands must not remain reachable");
    assert_eq!(old_frames_delta, 0, "old bands must not be rasterized");
    assert_eq!(
        present_delta, 1,
        "only the exact accepted-scene scroll is presented"
    );
    assert_eq!(mismatch, 0, "current scene fallback pixels must be exact");
    eprintln!(
        "SCENE_PAIR_FIXED old_revision={} new_revision={} old_cache_retained={old_cache_retained} old_frames_delta={old_frames_delta} present_delta={present_delta} fallback_independent_exact=true mismatch={mismatch} actual={actual:06x} expected={expected:06x}",
        first.identity.dom_revision, unsupported.identity.dom_revision
    );

    check_restored_and_raster_only(&mut fixture, &s2, &c1);
    eprintln!("SCENE_PAIR_FIXED_CONFIRMED");
}

fn check_restored_and_raster_only(
    fixture: &mut Fixture,
    previous_scene: &Arc<PaintScene>,
    previous_cache: &Arc<CompositorCache>,
) {
    let restored = mutate_and_full_render(fixture, RESTORE_SUPPORTED);
    assert!(restored.bands, "actual full worker accepts restored scene");
    let s3 = scene(fixture);
    let c3 = Arc::clone(
        fixture.app.pages[&fixture.tab]
            .compositor
            .as_ref()
            .expect("restored bands"),
    );
    assert!(!Arc::ptr_eq(previous_scene, &s3));
    assert!(!Arc::ptr_eq(previous_cache, &c3));
    let new_frames = c3.stats().frames;
    scroll(fixture, 120.0);
    assert_eq!(c3.stats().frames, new_frames + 1);
    assert_eq!(reference_mismatch(fixture).0, 0);
    eprintln!(
        "SCENE_PAIR_RESTORED revision={} exact_pixels=true new_cache=true",
        restored.identity.dom_revision
    );

    // Simulate a window where the independent compositor is unavailable; the
    // actual retained-raster worker returns no replacement scene/cache.
    fixture
        .app
        .compositor_worker
        .take()
        .expect("actual compositor")
        .shutdown();
    scroll(fixture, 16.0);
    let raster = committed_observation(fixture);
    assert!(!raster.full && !raster.scene && !raster.bands);
    assert!(Arc::ptr_eq(&s3, &scene(fixture)));
    assert!(
        fixture.app.pages[&fixture.tab]
            .compositor
            .as_ref()
            .is_some_and(|cache| Arc::ptr_eq(cache, &c3))
    );
    assert_eq!(reference_mismatch(fixture).0, 0);
    eprintln!("SCENE_PAIR_RASTER_ONLY scene_preserved=true bands_preserved=true exact_pixels=true");
}
