//! Regression tests for current-identity scroll presentation at the app boundary.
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
        let rgb =
            (u32::from(color.red) << 16) | (u32::from(color.green) << 8) | u32::from(color.blue);
        self.presents
            .lock()
            .expect("present log")
            .push((self.active.load(Ordering::SeqCst), rgb));
        Ok(Duration::ZERO)
    }
}

fn striped_scene(
    viewport: WindowSize<u32>,
) -> (Arc<render_core::paint::PaintScene>, Arc<CompositorCache>) {
    let size = render_core::layout::PhysicalSize {
        width: viewport.width as f32,
        height: viewport.height as f32,
    };
    let items = [
        (0.0, Color::rgb(240, 20, 30)),
        (100.0, Color::rgb(20, 230, 40)),
    ]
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
            command: DisplayCommand::SolidRect {
                rect: bounds,
                color,
            },
        }
    })
    .collect();
    let display = Arc::new(DisplayList::from_items(
        render_core::dom::DomRevision::default(),
        size,
        items,
    ));
    let scene = Arc::new(render_core::paint::PaintScene::from_shared_display_list(
        Arc::clone(&display),
    ));
    let cache = Arc::new(
        CompositorCache::from_display_list(display, Color::WHITE)
            .expect("striped scene compositable"),
    );
    (scene, cache)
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
        render_browser::compositor::start_compositor_worker(fonts, || {}).expect("worker starts"),
    );
    let layout = app.layout.as_ref().expect("layout");
    let viewport = css_content_viewport(app.frame_size, layout.chrome_height, layout.scale);
    let (scene, cache) = striped_scene(viewport);
    let page = app.pages.get_mut(&tab).expect("fixture tab");
    page.viewport = viewport;
    page.surface_size = viewport;
    page.frame = vec![0x00ab_cdef; viewport.width as usize * viewport.height as usize];
    page.raster_background = Color::WHITE;
    page.paint_scene = Some(scene);
    page.compositor = Some(Arc::clone(&cache));
    page.scroll.update_metrics(2_000.0, viewport.height as f32);
    assert!(page.scroll.scroll_by(40.0));
    Fixture {
        app,
        tab,
        viewport,
        cache,
        active,
        presents,
    }
}

fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "bounded fixture wait expired");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn inactive_scroll_never_reaches_active_presenter() {
    let Fixture {
        mut app,
        tab,
        viewport,
        cache,
        active,
        presents,
    } = fixture();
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
    assert!(log.is_empty(), "inactive tab must never present its frame");
    let stale = log.iter().filter(|(id, _)| *id != tab.as_u64()).count();
    eprintln!(
        "SCROLL_ACCEPTED_STALE_ACTIVE old={} active={} presentations={} stale={} log={log:?}",
        tab.as_u64(),
        new_tab.as_u64(),
        log.len(),
        stale
    );
}

#[test]
fn intermediate_scroll_never_replaces_latest_requested_frame() {
    let Fixture {
        mut app,
        tab,
        viewport,
        cache,
        presents,
        ..
    } = fixture();
    let presenter = Arc::clone(&app.presenter);
    let guard = presenter.lock().expect("blocked presenter");
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| cache.stats().frames >= 1);
    let first = app.pages[&tab].expected_compositor.expect("first identity");
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.0));
    app.schedule_page_render(tab, viewport, true);
    assert!(app.pages[&tab].compositor_dirty);
    let latest = app.pages[&tab].scroll.offset_y();
    let latest_existing_frame = app.pages[&tab].frame.clone();
    drop(guard);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor != Some(first)
    });
    let intermediate = app.pages[&tab].frame.first().copied();
    let next = app.pages[&tab].expected_compositor;
    assert_eq!(
        app.pages[&tab].frame, latest_existing_frame,
        "intermediate must not replace existing page pixels"
    );
    assert!(
        presents.lock().expect("log").is_empty(),
        "intermediate must never be presented"
    );
    assert_eq!(
        next.expect("latest job scheduled")
            .scroll_offset
            .y
            .to_bits(),
        latest.to_bits()
    );
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    let final_pixel = app.pages[&tab].frame.first().copied();
    let log = presents.lock().expect("log");
    assert_eq!(final_pixel, Some(0x0014_e628));
    assert_eq!(log.as_slice(), &[(tab.as_u64(), 0x0014_e628)]);
    eprintln!(
        "SCROLL_ACCEPTED_INTERMEDIATE first_y={} latest_y={latest} next_y={:?} intermediate={intermediate:?} final={final_pixel:?} log={log:?}",
        first.scroll_offset.y,
        next.map(|id| id.scroll_offset.y)
    );
    assert_eq!(
        app.pages[&tab].scroll.offset_y().to_bits(),
        latest.to_bits()
    );
}

#[test]
fn navigation_drops_completed_old_document_without_presentation() {
    let Fixture {
        mut app,
        tab,
        viewport,
        cache,
        presents,
        ..
    } = fixture();
    let presenter = Arc::clone(&app.presenter);
    let guard = presenter.lock().expect("blocked presenter");
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| cache.stats().frames >= 1);
    let old_document = app.pages[&tab].document_serial;
    app.install_source(
        tab,
        PageSource {
            html: "<main>new document</main>".into(),
            title: "new document".to_owned(),
            target: NavigationTarget::Url(
                Url::parse("file:///rENDER-test-fixtures/new-document.html").expect("fixture URL"),
            ),
        },
        true,
    );
    let new_document = app.pages[&tab].document_serial;
    assert_ne!(old_document, new_document);
    assert!(app.pages[&tab].expected_compositor.is_none());
    let new_frame = app.pages[&tab].frame.clone();
    drop(guard);
    wait_for(|| {
        app.poll_compositor_worker();
        !app.compositor_worker
            .as_ref()
            .expect("worker")
            .is_tab_busy(tab.as_u64())
    });
    assert_eq!(app.pages[&tab].frame, new_frame);
    assert!(presents.lock().expect("log").is_empty());
    eprintln!(
        "SCROLL_ACCEPTED_NAVIGATION old_document={old_document} new_document={new_document} presentations=0"
    );
}

#[test]
fn twenty_accepted_scrolls_preserve_exact_latest_pixels_and_measure_latency() {
    let Fixture {
        mut app,
        tab,
        viewport,
        presents,
        ..
    } = fixture();
    for index in 0..20 {
        let target = if index % 2 == 0 { 140.0 } else { 40.0 };
        let page = app.pages.get_mut(&tab).expect("page");
        let delta = target - page.scroll.offset_y();
        assert!(page.scroll.scroll_by(delta));
        let started = Instant::now();
        app.schedule_page_render(tab, viewport, true);
        wait_for(|| {
            app.poll_compositor_worker();
            app.pages[&tab].expected_compositor.is_none()
        });
        let elapsed = started.elapsed();
        let expected = if index % 2 == 0 {
            0x0014_e628
        } else {
            0x00f0_141e
        };
        assert_eq!(app.pages[&tab].frame.first().copied(), Some(expected));
        assert_eq!(
            presents.lock().expect("log").last(),
            Some(&(tab.as_u64(), expected))
        );
        assert!(
            app.cpu_frame_stale,
            "accepted platform present keeps lazy chrome composition"
        );
        eprintln!(
            "SCROLL_ACCEPTED_LATENCY sample={index} offset={target} ready_us={} pixel={expected:06x}",
            elapsed.as_micros()
        );
    }
    assert_eq!(presents.lock().expect("log").len(), 20);
}

#[test]
fn latest_fractional_scroll_is_accepted_with_exact_pixels() {
    let Fixture {
        mut app,
        tab,
        viewport,
        cache,
        presents,
        ..
    } = fixture();
    let presenter = Arc::clone(&app.presenter);
    let guard = presenter.lock().expect("blocked presenter");
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| cache.stats().frames == 1);
    let first = app.pages[&tab].expected_compositor.expect("first identity");
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.25));
    app.schedule_page_render(tab, viewport, true);
    let latest = app.pages[&tab].scroll.offset_y();
    assert_eq!(latest.to_bits(), 140.25_f32.to_bits());
    let existing = app.pages[&tab].frame.clone();
    drop(guard);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor != Some(first)
    });
    assert_eq!(app.pages[&tab].frame, existing);
    assert!(presents.lock().expect("present log").is_empty());
    assert_eq!(
        app.pages[&tab]
            .expected_compositor
            .expect("latest job")
            .scroll_offset
            .y
            .to_bits(),
        latest.to_bits()
    );
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    assert_eq!(
        cache.stats().frames,
        1,
        "fractional exact replay must not mutate bands"
    );
    let page = &app.pages[&tab];
    let full = render_core::paint::CpuRasterizer
        .rasterize_request(
            render_core::paint::RasterRequest::new(
                page.paint_scene.as_ref().expect("accepted scene"),
                page.raster_background,
                app.fonts.as_ref(),
            )
            .with_images(&page.images)
            .with_viewport_origin(PhysicalPoint { x: 0.0, y: latest }),
            &render_core::paint::NoRasterCancellation,
        )
        .expect("independent current-scene full raster");
    let expected = surface_to_softbuffer(&full.surface);
    assert_eq!(page.frame, expected);
    assert_eq!(
        presents.lock().expect("present log").as_slice(),
        &[(tab.as_u64(), expected[0])]
    );
    assert!(app.cpu_frame_stale);
    eprintln!(
        "FRACTIONAL_APP_ACCEPTED latest={latest} old_rejected=true band_frames=1 exact_pixels={} presentations=1",
        expected.len()
    );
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
        options.layout.viewport = render_core::layout::PhysicalSize {
            width: 640.0,
            height: 480.0,
        };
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
        for (name, y, expected) in [
            ("fixed", 20, Color::rgb(18, 81, 156)),
            ("sticky", sticky_y, Color::rgb(30, 163, 94)),
        ] {
            let actual = hit_test_content_regions(
                output
                    .display
                    .list
                    .items()
                    .iter()
                    .map(|item| ContentHitRegion {
                        bounds: item.bounds,
                        source: item.source,
                        coordinate_space: item.coordinate_space,
                        hit_testable: content_interaction::is_content_hit_command(&item.command),
                    }),
                Point {
                    x: 20.0,
                    y: y as f32,
                },
                0,
                PhysicalPoint { x: 0.0, y: offset },
            );
            let id = actual.and_then(|node| document.dom().attribute(node, "id").ok().flatten());
            let pixel = output.raster.surface.pixel(20, y);
            assert_eq!(pixel, Some(expected), "fixed/sticky raster color");
            if name == "fixed" {
                assert_eq!(id, Some(name), "fixed native hit");
            }
            eprintln!(
                "SCROLL_BASELINE_NATIVE_HIT offset={offset} expected_id={name} actual_id={id:?} expected_pixel={expected:?} actual_pixel={pixel:?}"
            );
        }
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the actual app identity, ownership, full fallback and drawable retry oracles remain in one state sequence"
)]
fn gpu_scroll_owns_worker_rgba_and_cpu_retry_materializes_only_current_pixels() {
    use std::sync::atomic::AtomicBool;

    struct RgbaSink {
        accepted: Arc<Mutex<Vec<(usize, usize)>>>,
        retry: Arc<AtomicBool>,
    }

    impl PlatformPresenter for RgbaSink {
        fn prefers_rgba_page(&self) -> bool {
            true
        }

        fn needs_present_retry(&self) -> bool {
            self.retry.load(Ordering::SeqCst)
        }

        fn present_full(&mut self, _: &[u32], _: u32, _: u32) -> Result<(), String> {
            Ok(())
        }

        fn present_page(&mut self, _: &Surface, _: u32, _: u32) -> Result<Duration, String> {
            Err("the current accepted page must go through the overlay-aware path".into())
        }

        fn present_packed_page_with_overlay(
            &mut self,
            page: &Surface,
            packed: &[u32],
            _: u32,
            _: u32,
            _: Option<&render_browser::compositor::PackedPageOverlay>,
        ) -> Result<Duration, String> {
            assert!(
                packed.is_empty(),
                "RGBA-capable sink must not allocate an entire packed viewport"
            );
            self.accepted.lock().unwrap().push((
                page.pixels().as_ptr() as usize,
                std::mem::size_of_val(page.pixels()),
            ));
            Ok(Duration::ZERO)
        }
    }

    let Fixture {
        mut app,
        tab,
        viewport,
        ..
    } = fixture();
    let accepted = Arc::new(Mutex::new(Vec::new()));
    let retry = Arc::new(AtomicBool::new(false));
    *app.presenter.lock().unwrap() = Some(Box::new(RgbaSink {
        accepted: Arc::clone(&accepted),
        retry: Arc::clone(&retry),
    }));
    let expected = |app: &BrowserApp| {
        let page = &app.pages[&tab];
        render_core::paint::CpuRasterizer
            .rasterize_request(
                render_core::paint::RasterRequest::new(
                    page.paint_scene.as_ref().unwrap(),
                    page.raster_background,
                    app.fonts.as_ref(),
                )
                .with_images(&page.paint_images)
                .with_viewport_origin(PhysicalPoint {
                    x: 0.0,
                    y: page.scroll.offset_y(),
                }),
                &render_core::paint::NoRasterCancellation,
            )
            .unwrap()
            .surface
    };

    app.schedule_page_render(tab, viewport, true);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    let full = expected(&app);
    let page = &app.pages[&tab];
    let surface = page.accepted_rgba.as_ref().expect("GPU-owned worker frame");
    let (accepted_ptr, accepted_bytes) = accepted.lock().unwrap()[0];
    assert_eq!(surface.pixels().as_ptr() as usize, accepted_ptr);
    assert_eq!(accepted_bytes, std::mem::size_of_val(surface.pixels()));
    assert_eq!(*surface, full);
    assert!(page.has_accepted_raster());
    assert_eq!(page.frame.capacity(), 0, "no duplicate packed allocation");
    assert!(app.cpu_frame_stale);

    // The empty packed vector must not bypass current-scroll validation of a
    // stale full frame. This is the former first-paint guard in the app.
    let stale = test_render_identity(tab, page.document_serial, 999, viewport, 0.0);
    app.commit_render(CompletedRender {
        identity: stale,
        result: Ok(empty_render_frame(viewport, 0x00aa_bbcc, 1)),
    });
    assert_eq!(
        app.pages[&tab]
            .accepted_rgba
            .as_ref()
            .unwrap()
            .pixels()
            .as_ptr() as usize,
        accepted_ptr
    );

    // A genuine full CPU composition materializes this exact accepted GPU
    // frame, not the previous raw page or the stale packed allocation.
    app.compose_frame(app.frame_size);
    assert!(app.pages[&tab].accepted_rgba.is_none());
    assert_eq!(app.pages[&tab].frame, surface_to_softbuffer(&full));
    assert!(!app.cpu_frame_stale);

    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.0));
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    let full = expected(&app);
    assert_eq!(app.pages[&tab].accepted_rgba.as_ref(), Some(&full));
    assert_eq!(app.pages[&tab].frame.capacity(), 0);

    // A genuine document-only wheel can provisionally shift its bitmap.
    // Materialize the current RGBA source exactly before that old CPU path;
    // the next exact accepted GPU frame must again drop packed storage.
    let mut shifted = surface_to_softbuffer(&full);
    let size = app.pages[&tab].surface_size;
    shift_frame_rows(
        &mut shifted,
        size.width as usize,
        size.height as usize,
        16,
        0x00ff_ffff,
    );
    let layout = app.layout.as_ref().unwrap();
    app.cursor = Point {
        x: 40.0,
        y: layout.chrome_height as f32 + 40.0,
    };
    app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
        0.0, -16.0,
    )));
    assert!(app.flush_pending_scroll());
    assert!(app.pages[&tab].accepted_rgba.is_none());
    assert_eq!(app.pages[&tab].frame, shifted);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    assert_eq!(
        app.pages[&tab].accepted_rgba.as_ref(),
        Some(&expected(&app))
    );
    assert_eq!(app.pages[&tab].frame.capacity(), 0);

    // A missing drawable must install the newly accepted frame in packed
    // form before the ordinary CPU retry path, never retain the old RGBA.
    retry.store(true, Ordering::SeqCst);
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(-100.0));
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    let full = expected(&app);
    assert!(app.pages[&tab].accepted_rgba.is_none());
    assert_eq!(app.pages[&tab].frame, surface_to_softbuffer(&full));
    assert_eq!(accepted.lock().unwrap().len(), 4);

    retry.store(false, Ordering::SeqCst);
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(40.0));
    app.schedule_page_render(tab, viewport, true);
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    assert!(app.pages[&tab].accepted_rgba.is_some());
    assert_eq!(accepted.lock().unwrap().len(), 5);
    app.install_source(
        tab,
        PageSource {
            html: "<main>new</main>".into(),
            title: "new".to_owned(),
            target: NavigationTarget::Url(Url::parse("file:///new-rgba-document.html").unwrap()),
        },
        true,
    );
    assert!(app.pages[&tab].accepted_rgba.is_none());
}

#[test]
fn early_native_wheel_burst_submits_one_current_worker_identity_before_redraw() {
    let Fixture {
        mut app,
        tab,
        viewport,
        presents,
        ..
    } = fixture();
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.cursor = Point {
        x: 20.0,
        y: f32::from(u16::try_from(chrome).unwrap()) + 20.0,
    };
    let before = app.pages[&tab].scroll.offset_y();
    for _ in 0..4 {
        app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, -8.0,
        )));
    }
    assert!((app.pages[&tab].scroll.offset_y() - before).abs() < f32::EPSILON);
    assert!(app.flush_pending_scroll_before_page_work());
    let identity = app.pages[&tab]
        .expected_compositor
        .expect("worker starts before redraw");
    let generation = app.pages[&tab].render_generation;
    assert!(!app.flush_pending_scroll());
    assert_eq!(app.pages[&tab].expected_compositor, Some(identity));
    assert_eq!(
        app.pages[&tab].render_generation, generation,
        "no duplicate job"
    );
    wait_for(|| {
        app.poll_compositor_worker();
        app.pages[&tab].expected_compositor.is_none()
    });
    assert_eq!(
        presents.lock().unwrap().len(),
        1,
        "one current accepted native page"
    );
    let page = &app.pages[&tab];
    assert!((page.scroll.offset_y() - before - 32.0).abs() < f32::EPSILON);
    let expected = render_core::paint::CpuRasterizer
        .rasterize_request(
            render_core::paint::RasterRequest::new(
                page.paint_scene.as_ref().unwrap(),
                page.raster_background,
                app.fonts.as_ref(),
            )
            .with_images(&page.paint_images)
            .with_viewport_origin(PhysicalPoint {
                x: 0.0,
                y: page.scroll.offset_y(),
            }),
            &render_core::paint::NoRasterCancellation,
        )
        .unwrap()
        .surface;
    assert_eq!(page.frame, surface_to_softbuffer(&expected));
    assert_eq!(page.surface_size, viewport);
}
