//! Validation-only observations of actual app/worker coordination.
use super::*;
use std::sync::atomic::AtomicU64;

type PresentLog = Arc<Mutex<Vec<(u64, u32)>>>;

struct ScrollSink {
    active: Arc<AtomicU64>,
    presents: PresentLog,
}

impl PlatformPresenter for ScrollSink {
    fn present_full(&mut self, _frame: &[u32], _width: u32, _height: u32) -> Result<(), String> {
        Ok(())
    }

    fn present_page(&mut self, page: &Surface, _x: u32, _y: u32) -> Result<Duration, String> {
        let color = page.pixel(0, 0).expect("nonempty page");
        let rgb = (u32::from(color.red) << 16)
            | (u32::from(color.green) << 8)
            | u32::from(color.blue);
        self.presents
            .lock()
            .expect("present log")
            .push((self.active.load(Ordering::SeqCst), rgb));
        Ok(Duration::ZERO)
    }
}

fn striped_cache(viewport: WindowSize<u32>) -> Arc<CompositorCache> {
    let size = render_core::layout::PhysicalSize {
        width: viewport.width as f32,
        height: viewport.height as f32,
    };
    let items = [(0.0, Color::rgb(240, 20, 30)), (100.0, Color::rgb(20, 230, 40))]
        .into_iter()
        .enumerate()
        .map(|(index, (y, color))| {
            let bounds = PhysicalRect::new(0.0, y, size.width, 100.0);
            DisplayItem {
                id: DisplayItemId {
                    source: None,
                    fragment_hint: 0,
                    phase: PaintPhase::Background,
                    ordinal: u32::try_from(index).expect("small fixture"),
                },
                fragment: FragmentId::from_index(index),
                source: None,
                bounds,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::SolidRect { rect: bounds, color },
            }
        })
        .collect();
    Arc::new(
        CompositorCache::from_display_list(
            Arc::new(DisplayList::from_items(
                render_core::dom::DomRevision::default(),
                size,
                items,
            )),
            Color::WHITE,
        )
        .expect("striped scene compositable"),
    )
}

struct Fixture {
    app: BrowserApp,
    tab: TabId,
    viewport: WindowSize<u32>,
    cache: Arc<CompositorCache>,
    active: Arc<AtomicU64>,
    presents: PresentLog,
}

fn fixture() -> Fixture {
    let (mut app, tab) = headless_app_with("<main>scroll</main>");
    let fonts = Arc::clone(&app.fonts);
    let active = Arc::new(AtomicU64::new(tab.as_u64()));
    let presents = Arc::new(Mutex::new(Vec::new()));
    *app.presenter.lock().expect("presenter slot") = Some(Box::new(ScrollSink {
        active: Arc::clone(&active),
        presents: Arc::clone(&presents),
    }));
    app.compositor_worker = Some(
        render_browser::compositor::start_compositor_worker(fonts, Arc::clone(&app.presenter), || {})
            .expect("worker starts"),
    );
    let layout = app.layout.as_ref().expect("layout");
    let viewport = css_content_viewport(app.frame_size, layout.chrome_height, layout.scale);
    let cache = striped_cache(viewport);
    let page = app.pages.get_mut(&tab).expect("fixture tab");
    page.viewport = viewport;
    page.compositor = Some(Arc::clone(&cache));
    page.scroll.update_metrics(2_000.0, viewport.height as f32);
    assert!(page.scroll.scroll_by(40.0));
    Fixture { app, tab, viewport, cache, active, presents }
}

fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "bounded fixture wait expired");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn recording_presenter_observes_active_tab_switch() {
    let Fixture { mut app, tab, viewport, cache, active, presents } = fixture();
    let presenter = Arc::clone(&app.presenter);
    let guard = presenter.lock().expect("blocked presenter");
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| cache.stats().frames >= 1);
    assert!(presents.lock().unwrap().is_empty());
    app.handle_tab_intent(render_browser::model::TabIntent::New);
    let new_tab = app.tabs.active_id();
    assert_ne!(tab, new_tab);
    active.store(new_tab.as_u64(), Ordering::SeqCst);
    drop(guard);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    let log = presents.lock().expect("log");
    let stale = log.iter().filter(|(id, _)| *id != tab.as_u64()).count();
    eprintln!("SCROLL_BASELINE_STALE_ACTIVE old={} active={} presentations={} stale={} log={log:?}",
        tab.as_u64(), new_tab.as_u64(), log.len(), stale);
}

#[test]
fn recording_presenter_observes_intermediate_offset() {
    let Fixture { mut app, tab, viewport, cache, presents, .. } = fixture();
    let presenter = Arc::clone(&app.presenter);
    let guard = presenter.lock().expect("blocked presenter");
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| cache.stats().frames >= 1);
    let first = app.pages[&tab].expected_compositor.expect("first identity");
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.0));
    app.schedule_page_render(tab, viewport, true);
    assert!(app.pages[&tab].compositor_dirty);
    let latest = app.pages[&tab].scroll.offset_y();
    drop(guard);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor != Some(first)
    });
    let intermediate = app.pages[&tab].frame.first().copied();
    let next = app.pages[&tab].expected_compositor;
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    let final_pixel = app.pages[&tab].frame.first().copied();
    let log = presents.lock().expect("log");
    eprintln!("SCROLL_BASELINE_INTERMEDIATE first_y={} latest_y={latest} next_y={:?} intermediate={intermediate:?} final={final_pixel:?} log={log:?}",
        first.scroll_offset.y, next.map(|id| id.scroll_offset.y));
    assert_eq!(app.pages[&tab].scroll.offset_y().to_bits(), latest.to_bits());
}

#[test]
fn actual_display_list_native_hit_regions_at_sticky_offset() {
    let document = Document::parse(
        "<!doctype html><style>html,body{margin:0}body{height:1600px}
         #fixed{position:fixed;left:0;top:0;width:200px;height:40px;background:rgb(18,81,156);z-index:5}
         #spacer{height:140px}#sticky{position:sticky;top:40px;width:200px;height:40px;background:rgb(30,163,94)}
         #feed{height:1200px;background:rgb(190,170,70)}</style>
         <div id=fixed></div><div id=spacer></div><div id=sticky></div><div id=feed></div>",
    );
    let fonts = SystemFontBackend::load().expect("system fonts");
    for offset in [0.0_f32, 200.0, 600.0, 200.0, 0.0] {
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = render_core::layout::PhysicalSize { width: 640.0, height: 480.0 };
        options.scroll_offset = PhysicalPoint { x: 0.0, y: offset };
        let output = document.render(
            options,
            render_core::document::DocumentBackends {
                text_measurer: &fonts,
                text_shaper: &fonts,
                glyph_masks: &fonts,
                font_face_installer: None,
            },
        );
        let sticky_y = if offset == 0.0 { 150 } else { 60 };
        for (name, y, expected) in [("fixed", 20, Color::rgb(18,81,156)),
                                    ("sticky", sticky_y, Color::rgb(30,163,94))] {
            let actual = hit_test_content_regions(
                output.display.list.items().iter().map(|item| ContentHitRegion {
                    bounds: item.bounds,
                    source: item.source,
                    coordinate_space: item.coordinate_space,
                    hit_testable: content_interaction::is_content_hit_command(&item.command),
                }),
                Point { x: 20.0, y: y as f32 },
                0,
                PhysicalPoint { x: 0.0, y: offset },
            );
            let id = actual.and_then(|node| document.dom().attribute(node, "id").ok().flatten());
            let pixel = output.raster.surface.pixel(20, y);
            eprintln!("SCROLL_BASELINE_NATIVE_HIT offset={offset} expected_id={name} actual_id={id:?} expected_pixel={expected:?} actual_pixel={pixel:?}");
        }
    }
}
