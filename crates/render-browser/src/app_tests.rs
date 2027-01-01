use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use std::time::Instant;

use render_browser::compositor::PlatformPresenter;
use render_core::document::{Document, DocumentRenderOptions, ExternalStyleSheets};
use render_core::dom::Dom;
use render_core::dom::NodeId;
use render_core::dom::NodeKind;
use render_core::html::parse_document;
use render_core::js::RuntimeLimits;
use render_core::layout::{FragmentId, FragmentKind, PhysicalPoint, PhysicalRect};
use render_core::navigation::HistoryEntry;
use render_core::paint::CompositorCache;
use render_core::paint::DisplayItem;
use render_core::paint::DisplayItemId;
use render_core::paint::DisplayList;
use render_core::paint::PaintCoordinateSpace;
use render_core::paint::PaintPhase;
use render_core::paint::{ClipShape, Color, DisplayCommand, Surface, Transform2D};
use render_core::script::ScriptDiscoveryLimits;
use render_net::NetworkWorker;
use render_net::{FetchConfig, FetchRequest, HttpTransport, Url};
use winit::dpi::{PhysicalPosition, PhysicalSize as WindowSize};
use winit::event::ElementState;
use winit::event::MouseScrollDelta;
use winit::event_loop::ControlFlow;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;

use crate::app::BrowserApp;
use crate::app::HistoryMode;
use crate::app::HostPlatform;
use crate::app::RawKeyInput;
use crate::app::address_shortcut;
use crate::app::css_content_viewport;
use crate::app::primary_modifier_for;
use crate::app::shift_frame_rows;
use crate::app::wheel_document_delta_y;
use crate::content_interaction;
use crate::content_interaction::{
    ContentHitRegion, ancestor_wrapper_control, associated_form_for_node, content_text_input_value,
    content_wrapper_control, fallback_submit_form, get_content_navigation_target,
    hit_test_content_regions, submit_form_for_node, sync_submit_control_value,
};
use crate::frame::FrameDamage;
use crate::frame::FrameRect;
use crate::frame::blit_page;
use crate::frame::surface_to_softbuffer;
use crate::interaction_state::FocusSource;
use crate::page_source::PageSource;
use crate::page_source::home_source;
use crate::page_source::network_start_source;
use crate::page_source::source_from_network_response;
use crate::page_state::PageNavigation;
use crate::page_state::PageState;
use crate::render_worker::PageRenderFrame;
use crate::render_worker::PageRenderPayload;
use crate::render_worker::merge_current_style_sheets;
use render_browser::chrome::ChromeLayout;
use render_browser::chrome::HitTarget;
use render_browser::chrome::Point;
use render_browser::chrome::ToolbarButton;
use render_browser::chrome::WindowControl;
use render_browser::editor::AddressCommand;
use render_browser::editor::AddressEditor;
use render_browser::font_backend::SystemFontBackend;
use render_browser::home::HOME_TITLE;
use render_browser::model::TabId;
use render_browser::model::TabModel;
use render_browser::navigation::NavigationTarget;
use render_browser::resources::plan_external_style_sheets;
use render_browser::scripts::{
    plan_classic_scripts, plan_unstarted_classic_scripts, prepare_script_batch,
};
use render_browser::settings::CacheClearUiState;
use render_browser::worker::CompletedRender;
use render_browser::worker::RenderCancellation;
use render_browser::worker::RenderFailure;
use render_browser::worker::RenderIdentity;
use render_browser::worker::RenderJob;
use render_browser::worker::RenderOffset;
use render_browser::worker::RenderViewport;
use render_browser::worker::RenderWorkerOptions;
use render_core::js::ElementRect;

/// Clipboard the app can write without a desktop session.
#[derive(Default)]
struct TestClipboard(Option<String>);

impl render_browser::editor::Clipboard for TestClipboard {
    fn read_text(&mut self) -> Option<String> {
        self.0.clone()
    }

    fn write_text(&mut self, value: &str) -> bool {
        self.0 = Some(value.to_owned());
        true
    }
}

fn empty_render_frame(viewport: WindowSize<u32>, pixel: u32, revision: u64) -> PageRenderFrame {
    PageRenderFrame {
        retained_layout: None,
        layout_reused: false,
        style_reused_roots: None,
        retained_raster: None,
        retained_raster_tiles: None,
        frame: vec![pixel],
        viewport,
        fragments: None,
        display_list: None,
        paint_scene: None,
        paint_images: None,
        compositor: None,
        raster_background: Color::WHITE,
        content_height: 600.0,
        viewport_height: 600.0,
        applied_style_sheets: None,
        style_plan: None,
        style_diagnostics: Vec::new(),
        style_events: Vec::new(),
        font_plan: None,
        installed_fonts: Vec::new(),
        computed_styles: None,
        hover_dependencies: None,
        geometry: None,
        nested_hit_clips: None,
        geometry_metrics: None,
        geometry_projection: None,
        geometry_fonts: None,
        document_revision: revision,
        transition_state: None,
        transition_events: Vec::new(),
    }
}

fn test_render_identity(
    tab: TabId,
    document_serial: u64,
    generation: u64,
    viewport: WindowSize<u32>,
    scroll_y: f32,
) -> RenderIdentity {
    RenderIdentity {
        tab_id: tab.as_u64(),
        generation,
        document_serial,
        dom_revision: generation,
        element_scroll_generation: 0,
        viewport: RenderViewport {
            width: viewport.width,
            height: viewport.height,
        },
        scroll_offset: RenderOffset {
            x: 0.0,
            y: scroll_y,
        },
        device_scale: 1.0,
        external_styles_generation: 0,
        animation_time_millis: 0,
        dark_mode: false,
    }
}

#[test]
fn completed_frames_commit_progressively_but_never_go_backwards() {
    let (mut app, tab) = headless_app_with("<p>progress</p>");
    let viewport = WindowSize::new(800, 600);
    let document_serial = {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.requested_viewport = viewport;
        page.committed_render = None;
        page.document_serial
    };
    let first = test_render_identity(tab, document_serial, 1, viewport, 0.0);
    let second = test_render_identity(tab, document_serial, 2, viewport, 0.0);

    app.commit_render(CompletedRender {
        identity: first,
        result: Ok(empty_render_frame(viewport, 0x0000_00ff, 1)),
    });
    assert_eq!(
        app.pages[&tab].committed_render,
        Some(first),
        "the first completed frame must reach the screen"
    );
    assert_eq!(app.pages[&tab].frame, [0x0000_00ff]);

    app.commit_render(CompletedRender {
        identity: second,
        result: Ok(empty_render_frame(viewport, 0x0000_ff00, 2)),
    });
    assert_eq!(app.pages[&tab].committed_render, Some(second));
    assert_eq!(app.pages[&tab].frame, [0x0000_ff00]);

    // An out-of-order completion for the older generation must not replace
    // the newer frame already on screen.
    app.commit_render(CompletedRender {
        identity: first,
        result: Ok(empty_render_frame(viewport, 0x00ff_0000, 1)),
    });
    assert_eq!(app.pages[&tab].committed_render, Some(second));
    assert_eq!(app.pages[&tab].frame, [0x0000_ff00]);
}

#[test]
fn a_frame_from_a_replaced_document_never_commits() {
    let (mut app, tab) = headless_app_with("<p>document</p>");
    let viewport = WindowSize::new(800, 600);
    let document_serial = {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.requested_viewport = viewport;
        page.committed_render = None;
        page.document_serial
    };
    let old = test_render_identity(tab, document_serial.wrapping_sub(1), 1, viewport, 0.0);

    app.commit_render(CompletedRender {
        identity: old,
        result: Ok(empty_render_frame(viewport, 0x0000_00ff, 1)),
    });
    assert!(
        app.pages[&tab].committed_render.is_none(),
        "a frame from the previous document must not be installed"
    );
}

#[test]
fn skipped_static_first_frame_retains_damage_until_presented() {
    use crate::app::PresentationRetry;

    struct SkipsFirstFrame {
        calls: Arc<AtomicUsize>,
        pending: bool,
    }

    impl PlatformPresenter for SkipsFirstFrame {
        fn present_full(
            &mut self,
            _frame: &[u32],
            _width: u32,
            _height: u32,
        ) -> Result<(), String> {
            self.pending = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            Ok(())
        }

        fn needs_present_retry(&self) -> bool {
            self.pending
        }

        fn present_page(&mut self, _page: &Surface, _x: u32, _y: u32) -> Result<Duration, String> {
            Ok(Duration::ZERO)
        }
    }

    let (mut app, _) = headless_app_with("<!doctype html><body>first frame</body>");
    app.frame_size = WindowSize::new(2, 2);
    app.frame = vec![0x00ff_ffff; 4];
    app.frame_damage.mark_full();
    let calls = Arc::new(AtomicUsize::new(0));
    *app.presenter.lock().expect("presenter") = Some(Box::new(SkipsFirstFrame {
        calls: Arc::clone(&calls),
        pending: false,
    }));

    app.present()
        .expect("drawable unavailable is not a fatal error");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        app.frame_damage.full,
        "a skipped upload is not a visible frame"
    );
    let deadline = app
        .presentation_retry
        .deadline
        .expect("retry a static page");
    assert!(
        !app.presentation_retry.take_due(
            deadline
                .checked_sub(Duration::from_millis(1))
                .expect("deadline")
        )
    );
    assert!(app.presentation_retry.take_due(deadline));
    app.present().expect("the next drawable is available");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(!app.frame_damage.full);
    assert_eq!(app.frame_damage.rects, []);
    assert_eq!(app.presentation_retry.deadline, None);

    // Do not spin when the OS hides a window (or a screenshot deliberately
    // creates one offscreen). On restoration the event requests a full paint.
    let mut retry = PresentationRetry::default();
    retry.set_occluded(true);
    retry.defer(deadline, false);
    assert_eq!(retry.deadline, None);
    retry.set_occluded(false);
    retry.defer(deadline, true);
    assert_eq!(retry.deadline, None);
    retry.defer(deadline, false);
    assert_eq!(retry.deadline, Some(deadline + Duration::from_millis(50)));
}

#[test]
fn screenshot_deadline_wakes_a_settled_event_loop() {
    let now = Instant::now();
    let deadline = now + Duration::from_millis(1_500);
    assert_eq!(
        crate::app::next_control_flow(now, false, None, Some(deadline)),
        ControlFlow::WaitUntil(deadline)
    );
}

#[test]
fn screenshot_deadline_precedes_page_timers_and_frame_polling() {
    let now = Instant::now();
    let deadline = now + Duration::from_millis(5);
    assert_eq!(
        crate::app::next_control_flow(
            now,
            false,
            Some(now + Duration::from_secs(10)),
            Some(deadline)
        ),
        ControlFlow::WaitUntil(deadline)
    );
    assert_eq!(
        crate::app::next_control_flow(now, true, None, Some(deadline)),
        ControlFlow::WaitUntil(deadline)
    );
    assert_eq!(
        crate::app::next_control_flow(now, true, None, None),
        ControlFlow::WaitUntil(now + Duration::from_millis(16))
    );
    assert_eq!(
        crate::app::next_control_flow(now, false, None, None),
        ControlFlow::Wait
    );
}

#[test]
fn pending_pipeline_does_not_delay_earlier_page_or_display_deadline() {
    let now = Instant::now();
    let display = now + Duration::from_nanos(8_333_333);
    let timer = now + Duration::from_millis(2);
    let later = now + Duration::from_millis(50);
    assert_eq!(
        crate::app::next_control_flow(now, true, Some(display), None),
        ControlFlow::WaitUntil(display)
    );
    assert_eq!(
        crate::app::next_control_flow(now, true, Some(timer), Some(later)),
        ControlFlow::WaitUntil(timer)
    );
    assert_eq!(
        crate::app::next_control_flow(now, true, Some(later), None),
        ControlFlow::WaitUntil(now + Duration::from_millis(16))
    );
}

#[test]
fn converts_core_surface_to_softbuffer_rgb_words() {
    let surface = Surface::new(1, 1, Color::rgb(0x12, 0x34, 0x56));
    assert_eq!(surface_to_softbuffer(&surface), [0x0012_3456]);
}

#[test]
fn frame_damage_clips_and_merges_touching_regions() {
    let mut damage = FrameDamage::default();
    damage.mark_rect(
        FrameRect {
            x: 8,
            y: 8,
            width: 10,
            height: 10,
        },
        100,
        100,
    );
    damage.mark_rect(
        FrameRect {
            x: 18,
            y: 8,
            width: 10,
            height: 10,
        },
        100,
        100,
    );
    assert_eq!(
        damage.rects,
        [FrameRect {
            x: 8,
            y: 8,
            width: 20,
            height: 10,
        }]
    );
    damage.mark_rect(
        FrameRect {
            x: 95,
            y: 95,
            width: 20,
            height: 20,
        },
        100,
        100,
    );
    assert!(damage.rects.contains(&FrameRect {
        x: 95,
        y: 95,
        width: 5,
        height: 5,
    }));
}

#[test]
fn frame_damage_switches_to_full_for_large_updates() {
    let mut damage = FrameDamage::default();
    damage.mark_rect(
        FrameRect {
            x: 0,
            y: 0,
            width: 80,
            height: 100,
        },
        100,
        100,
    );
    assert!(damage.full);
    assert_eq!(damage.rects, []);
}

#[test]
fn network_start_source_preserves_the_requested_url() {
    let url = Url::parse("https://www.baidu.com/").expect("valid URL");
    let source = network_start_source(url.clone());

    assert_eq!(
        source.target,
        render_browser::navigation::NavigationTarget::Url(url)
    );
    assert!(source.html.is_empty());
}

#[test]
fn data_document_response_becomes_a_renderable_html_page() {
    let url = Url::parse("data:text/html,%3Ctitle%3EData%3C%2Ftitle%3E%3Ch1%3EHello%3C%2Fh1%3E")
        .expect("valid data URL");
    let response = HttpTransport::new(FetchConfig::default())
        .fetch(
            &FetchRequest::get(url.clone()),
            &render_net::CancelToken::default(),
        )
        .expect("data response");
    let source = source_from_network_response(&response).expect("renderable data document");

    assert_eq!(source.target, NavigationTarget::Url(url));
    assert!(source.html.contains("<h1>Hello</h1>"));
}

#[test]
fn address_control_shortcuts_map_to_shared_edit_commands() {
    assert_eq!(
        address_shortcut(&Key::Character("z".into()), false),
        Some(AddressCommand::Undo)
    );
    assert_eq!(
        address_shortcut(&Key::Character("Z".into()), true),
        Some(AddressCommand::Redo)
    );
    for (key, command) in [
        ("c", AddressCommand::Copy),
        ("x", AddressCommand::Cut),
        ("v", AddressCommand::Paste),
        ("a", AddressCommand::SelectAll),
    ] {
        assert_eq!(
            address_shortcut(&Key::Character(key.into()), false),
            Some(command)
        );
    }
}

#[test]
fn primary_modifier_matches_macos_and_windows_conventions() {
    assert!(primary_modifier_for(HostPlatform::MacOs, false, true));
    assert!(!primary_modifier_for(HostPlatform::MacOs, true, false));
    assert!(primary_modifier_for(HostPlatform::Other, true, false));
    assert!(!primary_modifier_for(HostPlatform::Other, false, true));
}

#[test]
fn page_blit_starts_below_chrome_and_clips() {
    let mut destination = vec![0; 4 * 4];
    let source = vec![7; 4 * 4];
    blit_page(
        &mut destination,
        WindowSize::new(4, 4),
        &source,
        WindowSize::new(4, 4),
        2,
    );
    assert_eq!(&destination[..8], &[0; 8]);
    assert_eq!(&destination[8..], &[7; 8]);
}

#[test]
fn content_hit_test_accounts_for_chrome_scroll_and_paint_order() {
    let mut dom = render_core::dom::Dom::new();
    let document_source = dom.create_element("div");
    let top_source = dom.create_element("button");
    let regions = [
        ContentHitRegion {
            bounds: PhysicalRect::new(10.0, 140.0, 100.0, 30.0),
            source: Some(document_source),
            coordinate_space: PaintCoordinateSpace::Document,
            hit_testable: true,
        },
        ContentHitRegion {
            bounds: PhysicalRect::new(10.0, 140.0, 100.0, 30.0),
            source: Some(top_source),
            coordinate_space: PaintCoordinateSpace::Document,
            hit_testable: true,
        },
    ];

    assert_eq!(
        content_interaction::hit_test_content_regions(
            regions.into_iter(),
            Point { x: 20.0, y: 90.0 },
            60,
            PhysicalPoint { x: 0.0, y: 120.0 },
        ),
        Some(top_source)
    );
    assert_eq!(
        hit_test_content_regions(
            regions.into_iter(),
            Point { x: 20.0, y: 59.0 },
            60,
            PhysicalPoint { x: 0.0, y: 120.0 },
        ),
        None
    );
}

#[test]
fn a_two_x_window_submits_a_css_viewport_and_device_scale() {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let (worker, _started, _log, _gate) = gated_render_worker();
    let (mut app, tab) = headless_app_with_render_worker("<main>2x</main>", worker, fonts);
    let tabs = app.tabs.tabs();
    app.layout = Some(ChromeLayout::new(2_360, 1_560, 2.0, tabs));
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    let viewport = css_content_viewport(WindowSize::new(2_360, 1_560), chrome_height, 2.0);
    assert_eq!(viewport.width, 1_180);
    app.schedule_page_render(tab, viewport, false);
    let identity = app
        .pages
        .get(&tab)
        .and_then(|page| page.expected_render)
        .expect("the frame is submitted");
    assert_eq!(
        (identity.viewport.width, identity.viewport.height),
        (viewport.width, viewport.height),
        "RenderIdentity carries the CSS viewport"
    );
    assert!((identity.device_scale - 2.0).abs() < f32::EPSILON);
    assert_eq!(app.pages[&tab].requested_viewport, viewport);
}

#[test]
fn content_hit_testing_converts_physical_pointer_to_page_css_pixels() {
    let (mut app, tab) = headless_app_with("<!doctype html><div id=target></div>");
    let node = {
        let page = app.pages.get(&tab).expect("page");
        find_id(page.page.document().dom(), "target")
    };
    let tabs = app.tabs.tabs();
    app.layout = Some(ChromeLayout::new(2_360, 1_560, 2.0, tabs));
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    {
        let page = app.pages.get_mut(&tab).expect("page");
        page.viewport = WindowSize::new(1_180, 684);
        let bounds = PhysicalRect::new(10.0, 10.0, 100.0, 50.0);
        let display = DisplayList::from_items(
            render_core::dom::DomRevision::default(),
            render_core::layout::PhysicalSize {
                width: 1_180.0,
                height: 684.0,
            },
            vec![DisplayItem {
                id: DisplayItemId {
                    source: Some(node),
                    fragment_hint: 0,
                    phase: PaintPhase::Background,
                    ordinal: 0,
                },
                fragment: FragmentId::from_index(0),
                source: Some(node),
                bounds,
                coordinate_space: PaintCoordinateSpace::Document,
                command: DisplayCommand::SolidRect {
                    rect: bounds,
                    color: Color::BLACK,
                },
            }],
        );
        page.display_list = Some(Arc::new(display));
    }
    // Physical (40, chrome+40) on a 2x window is CSS (20,20) in the page.
    app.cursor = Point {
        x: 40.0,
        y: chrome_height as f32 + 40.0,
    };
    assert_eq!(app.content_cursor(), Some(Point { x: 20.0, y: 20.0 }));
    assert_eq!(app.content_node_at_cursor(), Some(node));
    // The same physical point read as CSS would miss the 10..110 box.
    app.cursor.x = 400.0;
    assert_eq!(app.content_cursor(), Some(Point { x: 200.0, y: 20.0 }));
    assert_eq!(app.content_node_at_cursor(), None);
}

#[test]
fn structural_paint_commands_do_not_participate_in_content_hits() {
    let bounds = PhysicalRect::new(0.0, 0.0, 100.0, 50.0);
    assert!(content_interaction::is_content_hit_command(
        &DisplayCommand::SolidRect {
            rect: bounds,
            color: Color::rgb(0xff, 0xff, 0xff),
        }
    ));
    assert!(!content_interaction::is_content_hit_command(
        &DisplayCommand::PushClip(ClipShape::Rect(bounds))
    ));
    assert!(!content_interaction::is_content_hit_command(
        &DisplayCommand::PopClip
    ));
    assert!(!content_interaction::is_content_hit_command(
        &DisplayCommand::PushTransform(Transform2D::default())
    ));
    assert!(!content_interaction::is_content_hit_command(
        &DisplayCommand::PopTransform
    ));
    assert!(!content_interaction::is_content_hit_command(
        &DisplayCommand::PopStackingContext
    ));
}

#[test]
fn clip_items_do_not_shadow_painted_content_during_hit_testing() {
    let mut dom = render_core::dom::Dom::new();
    let root = dom.create_element("div");
    let link = dom.create_element("a");
    // A root-sized clip pair surrounds every content item in paint order;
    // the reverse scan must land on the link content, not on the clips.
    let regions = [
        ContentHitRegion {
            bounds: PhysicalRect::new(0.0, 0.0, 1_770.0, 1_026.0),
            source: Some(root),
            coordinate_space: PaintCoordinateSpace::Document,
            hit_testable: false,
        },
        ContentHitRegion {
            bounds: PhysicalRect::new(36.0, 30.0, 24.0, 20.0),
            source: Some(link),
            coordinate_space: PaintCoordinateSpace::Document,
            hit_testable: true,
        },
        ContentHitRegion {
            bounds: PhysicalRect::new(0.0, 0.0, 1_770.0, 1_026.0),
            source: Some(root),
            coordinate_space: PaintCoordinateSpace::Document,
            hit_testable: false,
        },
    ];
    assert_eq!(
        hit_test_content_regions(
            regions.into_iter(),
            Point { x: 48.0, y: 100.0 },
            60,
            PhysicalPoint { x: 0.0, y: 0.0 },
        ),
        Some(link)
    );
}

#[test]
fn text_input_value_defaults_missing_and_empty_type_to_text() {
    let document = parse_document(
        "<input id='kw' name='wd' value=''><input id='blank' type='' value='x'>\
             <input id='hidden' type='hidden' value='h'><input id='search' type='SEARCH' value='s'>\
             <textarea id='ta'>hi</textarea><div id='plain'>text</div>",
    );
    let dom = &document.dom;
    let find = |id: &str| {
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if dom.attribute(node, "id").ok().flatten() == Some(id) {
                return node;
            }
            pending.extend(dom.children(node).unwrap_or_default().iter().copied());
        }
        panic!("element {id} should exist");
    };
    assert_eq!(
        content_text_input_value(dom, find("kw")),
        Some(String::new())
    );
    assert_eq!(
        content_text_input_value(dom, find("blank")),
        Some("x".to_owned())
    );
    assert_eq!(content_text_input_value(dom, find("hidden")), None);
    assert_eq!(
        content_text_input_value(dom, find("search")),
        Some("s".to_owned())
    );
    assert_eq!(
        content_text_input_value(dom, find("ta")),
        Some("hi".to_owned())
    );
    assert_eq!(content_text_input_value(dom, find("plain")), None);
}

#[test]
fn wrapper_click_routes_to_dominant_embedded_text_control() {
    let document =
        parse_document("<div id='wrap'><textarea id='ta'></textarea><button>go</button></div>");
    let dom = &document.dom;
    let find = |id: &str| {
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if dom.attribute(node, "id").ok().flatten() == Some(id) {
                return node;
            }
            pending.extend(dom.children(node).unwrap_or_default().iter().copied());
        }
        panic!("element {id} should exist");
    };
    let wrap = find("wrap");
    let ta = find("ta");
    let mut geometry = BTreeMap::new();
    geometry.insert(
        wrap.as_u64(),
        ElementRect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        },
    );
    geometry.insert(
        ta.as_u64(),
        ElementRect {
            x: 5.0,
            y: 5.0,
            width: 90.0,
            height: 28.0,
        },
    );
    assert_eq!(content_wrapper_control(dom, &geometry, wrap), Some(ta));

    // A control covering only a sliver of the wrapper does not capture it.
    geometry.insert(
        ta.as_u64(),
        ElementRect {
            x: 5.0,
            y: 5.0,
            width: 10.0,
            height: 10.0,
        },
    );
    assert_eq!(content_wrapper_control(dom, &geometry, wrap), None);
}

#[test]
fn wrapper_without_geometry_or_control_stays_unrouted() {
    let document = parse_document(
        "<div id='bare'><p>nothing interactive</p></div><div id='hidden-wrap'><textarea id='ta'></textarea></div>",
    );
    let dom = &document.dom;
    let find = |id: &str| {
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if dom.attribute(node, "id").ok().flatten() == Some(id) {
                return node;
            }
            pending.extend(dom.children(node).unwrap_or_default().iter().copied());
        }
        panic!("element {id} should exist");
    };
    let bare = find("bare");
    let hidden_wrap = find("hidden-wrap");
    let mut geometry = BTreeMap::new();
    geometry.insert(
        bare.as_u64(),
        ElementRect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 0.0,
        },
    );
    assert_eq!(content_wrapper_control(dom, &geometry, bare), None);
    // No geometry entry for the wrapper at all.
    assert_eq!(content_wrapper_control(dom, &geometry, hidden_wrap), None);
}

#[test]
fn submit_descendant_builds_get_navigation_target() {
    let document = parse_document(
        "<form action='/s'><input name='wd' value='small browser'><button id='go' name='from' value='render'><span>Search</span></button></form>",
    );
    let dom = &document.dom;
    let mut pending = vec![dom.document()];
    let hit_node = loop {
        let node = pending.pop().expect("submit text exists");
        if matches!(dom.node(node).map(render_core::dom::Node::kind), Some(NodeKind::Text(text)) if text == "Search")
        {
            break node;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev());
    };
    let rendered = |_node: NodeId| false;
    let target = get_content_navigation_target(
        dom,
        hit_node,
        &Url::parse("https://www.baidu.com/").expect("valid base URL"),
        &rendered,
    )
    .expect("GET submit navigation");

    assert_eq!(
        target.as_str(),
        "https://www.baidu.com/s?wd=small+browser&from=render"
    );
}

#[test]
fn submit_and_text_controls_resolve_their_associated_form() {
    let document = parse_document(
        "<form id='search'><input id='query' name='wd'><button id='go'><span>Go</span></button></form>",
    );
    let dom = &document.dom;
    let mut pending = vec![dom.document()];
    let mut query = None;
    let mut text = None;
    while let Some(node) = pending.pop() {
        if dom.attribute(node, "id").ok().flatten() == Some("query") {
            query = Some(node);
        }
        if matches!(
            dom.node(node).map(render_core::dom::Node::kind),
            Some(NodeKind::Text(value)) if value == "Go"
        ) {
            text = Some(node);
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev().copied());
    }
    let mut forms = vec![dom.document()];
    let form = loop {
        let node = forms.pop().expect("form");
        if dom.attribute(node, "id").ok().flatten() == Some("search") {
            break node;
        }
        forms.extend(dom.children(node).unwrap_or_default().iter().rev().copied());
    };
    assert_eq!(
        associated_form_for_node(dom, query.expect("query")),
        Some(form)
    );
    assert_eq!(
        submit_form_for_node(dom, text.expect("button text")),
        Some(form)
    );
}

#[test]
fn get_submission_reads_the_live_text_input_value() {
    let mut document = parse_document(
        "<form action='/s'><input id=query type=search name=wd value=old><button id=go>Search</button></form>",
    );
    let mut pending = vec![document.dom.document()];
    let mut query = None;
    let mut submit = None;
    while let Some(node) = pending.pop() {
        if document.dom.attribute(node, "id").ok().flatten() == Some("query") {
            query = Some(node);
        }
        if document.dom.attribute(node, "id").ok().flatten() == Some("go") {
            submit = Some(node);
        }
        pending.extend(document.dom.children(node).unwrap_or_default().iter().rev());
    }
    document
        .dom
        .set_attribute(query.expect("query input"), "value", "实时 搜索")
        .expect("live value mutation");

    let rendered = |_node: NodeId| false;
    let target = get_content_navigation_target(
        &document.dom,
        submit.expect("submit button"),
        &Url::parse("https://www.baidu.com/").expect("valid base URL"),
        &rendered,
    )
    .expect("GET submit navigation");

    assert_eq!(
        target.as_str(),
        "https://www.baidu.com/s?wd=%E5%AE%9E%E6%97%B6+%E6%90%9C%E7%B4%A2"
    );
}

#[test]
fn link_descendant_resolves_against_document_url() {
    let document = parse_document("<a href='/video/next'><span>Next</span></a>");
    let dom = &document.dom;
    let mut pending = vec![dom.document()];
    let hit_node = loop {
        let node = pending.pop().expect("link text exists");
        if matches!(dom.node(node).map(render_core::dom::Node::kind), Some(NodeKind::Text(text)) if text == "Next")
        {
            break node;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev());
    };

    let rendered = |_node: NodeId| false;
    let target = get_content_navigation_target(
        dom,
        hit_node,
        &Url::parse("https://example.test/current/page").expect("valid base URL"),
        &rendered,
    )
    .expect("link navigation");

    assert_eq!(target.as_str(), "https://example.test/video/next");
}

#[test]
fn page_states_own_independent_session_histories() {
    let mut first = PageState::new(home_source());
    let second = PageState::new(home_source());
    first
        .history
        .push(HistoryEntry::new(
            Url::parse("https://example.test/").expect("valid test URL"),
        ))
        .expect("history push");

    assert_eq!(first.history.len(), 2);
    assert_eq!(second.history.len(), 1);
    assert_eq!(
        first.history.current().url.as_str(),
        "https://example.test/"
    );
    assert_eq!(second.history.current().url.as_str(), "render://home");
}

#[test]
fn wheel_deltas_map_to_document_scroll_direction() {
    assert!(
        (wheel_document_delta_y(MouseScrollDelta::LineDelta(0.0, -2.0), 1.0) - 80.0).abs()
            < f32::EPSILON
    );
    assert!(
        (wheel_document_delta_y(
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 12.5)),
            1.0,
        ) + 12.5)
            .abs()
            < f32::EPSILON
    );
    assert!(
        (wheel_document_delta_y(
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 25.0)),
            2.0,
        ) + 12.5)
            .abs()
            < f32::EPSILON,
        "a physical pixel delta scrolls CSS pixels"
    );
}

#[test]
fn scrolling_shifts_the_retained_surface_and_fills_the_exposed_strip() {
    let background = 0x0012_3456;
    let mut frame: Vec<u32> = (0..12).collect();
    shift_frame_rows(&mut frame, 3, 4, 1, background);
    assert_eq!(
        frame,
        [
            3, 4, 5, 6, 7, 8, 9, 10, 11, background, background, background
        ]
    );

    let mut frame: Vec<u32> = (0..12).collect();
    shift_frame_rows(&mut frame, 3, 4, -1, background);
    assert_eq!(
        frame,
        [
            background, background, background, 0, 1, 2, 3, 4, 5, 6, 7, 8
        ]
    );

    // A wheel delta larger than the viewport exposes everything.
    let mut frame: Vec<u32> = (0..12).collect();
    shift_frame_rows(&mut frame, 3, 4, 9, background);
    assert_eq!(frame, [background; 12]);
}

/// Exercise actual worker acceptance, native wheel routing and the provisional
/// framebuffer before a newer completion is polled. Then verify that the
/// exact latest-scrolled frame is committed, not the superseded one.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "full worker/interim/final verification across both device scales"
)]
fn provisional_scroll_does_not_drag_fixed_or_sticky_navigation_pixels() {
    use render_core::layout::PhysicalSize;

    for (position, keep_scene, anchored) in [
        ("fixed", true, true),
        ("sticky", true, true),
        ("relative", true, false),
        ("relative", false, true),
    ] {
        for (device_scale, physical_scale) in [(1.0_f32, 1_u32), (2.0, 2)] {
            let html = format!(
                "<!doctype html><style>html{{margin:0}}body{{margin:0;background:#fff}}header{{position:{position};top:0;left:0;width:100%;height:20px;background:#e12132;z-index:2}}main{{height:500px;background:linear-gradient(#2364ab,#5bba82)}}</style><header></header><main></main>"
            );
            let fonts = Arc::new(SystemFontBackend::load().expect("fonts"));
            let worker_fonts = Arc::clone(&fonts);
            let loader = render_browser::font_faces::DocumentFontLoader::new();
            let worker = crate::render_worker::PageRenderWorker::start(
                RenderWorkerOptions::default(),
                move |job, cancellation| {
                    crate::render_worker::process_page_render(
                        job,
                        cancellation,
                        &worker_fonts,
                        &loader,
                    )
                },
                || {},
            )
            .expect("worker");
            let (mut app, tab) = headless_app_with_render_worker(&html, worker, fonts);
            let viewport = WindowSize::new(80, 60);
            let surface_size = WindowSize::new(
                viewport.width * physical_scale,
                viewport.height * physical_scale,
            );
            app.layout = Some(ChromeLayout::new(800, 600, device_scale, app.tabs.tabs()));
            let chrome_height = app.layout.as_ref().expect("layout").chrome_height;
            app.frame_size =
                WindowSize::new(surface_size.width, surface_size.height + chrome_height);
            app.cursor = Point {
                x: 20.0,
                y: f32::from(u16::try_from(chrome_height).expect("chrome height is small")) + 20.0,
            };
            let wait = |app: &mut BrowserApp, scroll: f32| {
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    app.poll_render_worker();
                    app.recover_unresolved_render_requests();
                    let page = &app.pages[&tab];
                    if page.committed_render.is_some_and(|identity| {
                        identity.scroll_offset.y.to_bits() == scroll.to_bits()
                    }) && page.expected_render.is_none()
                        && !page.render_dirty
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "exact worker frame did not commit"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
            };
            app.schedule_page_render(tab, viewport, false);
            wait(&mut app, 0.0);
            let (original, background) = {
                let page = app.pages.get_mut(&tab).expect("accepted page");
                assert_eq!(page.surface_size, surface_size);
                let scene = page.paint_scene.as_ref().expect("accepted scene");
                assert_eq!(
                    !scene.permits_provisional_bitmap_scroll(),
                    position != "relative"
                );
                let bg = scene
                    .provisional_bitmap_scroll_background(page.raster_background)
                    .unwrap_or(page.raster_background);
                if !keep_scene {
                    page.paint_scene = None;
                }
                (
                    page.frame.clone(),
                    (u32::from(bg.red) << 16) | (u32::from(bg.green) << 8) | u32::from(bg.blue),
                )
            };
            let mut shifted = original.clone();
            // Supersede the first request without polling any worker results.
            for expected_scroll in [16.0_f32, 32.0] {
                app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                    0.0,
                    -16.0 * f64::from(device_scale),
                )));
                assert!(app.flush_pending_scroll());
                let page = &app.pages[&tab];
                assert_eq!(page.scroll.offset_y().to_bits(), expected_scroll.to_bits());
                if anchored {
                    assert_eq!(
                        page.frame, original,
                        "fixed/sticky/unknown must remain stationary"
                    );
                } else {
                    shift_frame_rows(
                        &mut shifted,
                        usize::try_from(surface_size.width).expect("small surface"),
                        usize::try_from(surface_size.height).expect("small surface"),
                        i64::from(16 * physical_scale),
                        background,
                    );
                    assert_eq!(page.frame, shifted, "document-only immediate feedback");
                }
            }
            wait(&mut app, 32.0);
            let document = Document::parse(&html);
            let options = DocumentRenderOptions {
                device_scale,
                layout: render_core::layout::LayoutOptions {
                    viewport: PhysicalSize {
                        width: 80.0,
                        height: 60.0,
                    },
                    ..Default::default()
                },
                scroll_offset: PhysicalPoint { x: 0.0, y: 32.0 },
                ..Default::default()
            };
            let exact = document.render_reference(options);
            assert_eq!(
                app.pages[&tab].frame,
                surface_to_softbuffer(&exact.raster.surface),
                "latest worker frame must match a complete independent raster for {position} at DPR {device_scale}"
            );
        }
    }
}

#[test]
fn committed_navigation_resets_only_that_tabs_scroll_state() {
    let mut first = PageState::new(home_source());
    let mut second = PageState::new(home_source());
    first.scroll.update_metrics(1_000.0, 300.0);
    second.scroll.update_metrics(1_000.0, 300.0);
    assert!(first.scroll.scroll_by(240.0));
    assert!(second.scroll.scroll_by(120.0));

    first.set_source(PageSource {
        html: "<!doctype html><title>Next</title>".into(),
        title: "Next".into(),
        target: render_browser::navigation::NavigationTarget::Home,
    });

    assert!(first.scroll.offset_y().abs() < f32::EPSILON);
    assert!((second.scroll.offset_y() - 120.0).abs() < f32::EPSILON);
}

#[test]
fn network_commit_takes_the_title_from_the_parsed_head_title() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><html><head><meta charset=utf-8>\
                   <title>百度一下，你就知道</title></head><body></body></html>"
            .into(),
        title: "www.baidu.com".into(),
        target: NavigationTarget::Url(Url::parse("https://www.baidu.com/").expect("page URL")),
    });
    assert_eq!(page.navigation.committed().title, "www.baidu.com");

    assert!(page.sync_committed_title());

    assert_eq!(page.navigation.committed().title, "百度一下，你就知道");
}

#[test]
fn a_document_restores_its_origins_local_storage_and_reports_changes_back() {
    use crate::profile::ProfileStorage;

    let origin = "https://storage.example.test";
    let mut store = ProfileStorage::open(None);
    store.apply_changes(origin, &[], &[("theme".to_owned(), "dark".to_owned())]);

    let mut page = PageState::new(PageSource {
        html: "<!doctype html><p>stored</p>".into(),
        title: "stored".into(),
        target: NavigationTarget::Url(Url::parse(&format!("{origin}/")).expect("page URL")),
    });
    page.restore_local_storage(&store);
    assert_eq!(
        page.page.runtime().local_storage_entries(),
        vec![("theme".to_owned(), "dark".to_owned())]
    );

    // The document changes its own copy, then the browser syncs it. Only the
    // keys that differ from the restored copy reach the store.
    page.page.runtime_mut().seed_local_storage(&[
        ("theme".to_owned(), "light".to_owned()),
        ("lang".to_owned(), "zh".to_owned()),
    ]);
    page.sync_local_storage(&mut store);
    assert_eq!(
        store.area(origin),
        vec![
            ("lang".to_owned(), "zh".to_owned()),
            ("theme".to_owned(), "light".to_owned()),
        ]
    );
}

#[test]
fn a_document_without_a_persistent_origin_keeps_its_storage_to_itself() {
    use crate::profile::ProfileStorage;

    let mut store = ProfileStorage::open(None);
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><p>local file</p>".into(),
        title: "local".into(),
        target: NavigationTarget::Url(Url::parse("file:///tmp/page.html").expect("page URL")),
    });
    assert_eq!(page.local_storage_origin(), None);
    page.page
        .runtime_mut()
        .seed_local_storage(&[("k".to_owned(), "v".to_owned())]);
    page.sync_local_storage(&mut store);
    assert_eq!(store.area("file://"), []);
}

#[test]
fn title_less_page_keeps_the_url_fallback_title() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><html><body><p>plain</p></body></html>".into(),
        title: "www.baidu.com".into(),
        target: NavigationTarget::Url(Url::parse("https://www.baidu.com/").expect("page URL")),
    });

    assert!(!page.sync_committed_title());
    assert_eq!(page.navigation.committed().title, "www.baidu.com");
}

#[test]
fn script_assigned_document_title_propagates_to_the_committed_title() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><html><head><title>Static</title></head>\
                   <body><script>document.title = 'Script Title';</script></body></html>"
            .into(),
        title: "www.baidu.com".into(),
        target: NavigationTarget::Url(Url::parse("https://www.baidu.com/").expect("page URL")),
    });
    page.page
        .queue_script("document.title = 'Script Title';")
        .expect("title script should queue");

    let (changed, _) = page.run_page_turns();

    assert!(changed);
    assert!(page.sync_committed_title());
    assert_eq!(page.navigation.committed().title, "Script Title");
}

#[test]
fn modulepreload_links_release_lazy_importers_with_a_load_event() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><html><body><p>lazy</p></body></html>".into(),
        title: "modulepreload".into(),
        target: NavigationTarget::Url(Url::parse("https://example.test/").expect("page URL")),
    });
    page.page
        .queue_script(
            "var link = document.createElement('link');\
             link.rel = 'modulepreload';\
             link.href = '/chunk.js';\
             link.addEventListener('load', function () {\
               document.title = 'preload released';\
             });\
             document.head.appendChild(link);",
        )
        .expect("modulepreload script should queue");

    // The first pass inserts the link and queues its load event; the second
    // pass runs the listener that releases a loader waiting on the preload.
    let _ = page.run_page_turns();
    let _ = page.run_page_turns();

    assert!(page.sync_committed_title());
    assert_eq!(page.navigation.committed().title, "preload released");
}

#[test]
fn dom_content_loaded_fires_once_on_an_interactive_document_and_load_follows_when_settled() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         document.addEventListener('DOMContentLoaded', function (event) {\
           document.title = 'dcl:' + document.readyState + ':' + event.bubbles;\
         });\
         window.addEventListener('load', function () {\
           document.title = document.title + ' load:' + document.readyState;\
         });\
         </script>",
    );
    // Inline scripts wait for the document's stylesheets, as in a browser; with
    // none pending, they run at once.
    app.pages.get_mut(&tab).expect("page").styles_resolved = true;
    app.start_classic_scripts(tab);
    let page = app.pages.get_mut(&tab).expect("page");
    let _ = page.run_page_turns();
    assert!(page.sync_committed_title());
    assert_eq!(page.navigation.committed().title, "dcl:interactive:true");

    // The event fires once: a second pass over the same document is a no-op.
    assert_eq!(page.fire_dom_content_loaded(), None);

    // The title change above marked the scripts for a rescan, which the shell
    // runs on its next pass. `load` waits until that rescan has settled.
    app.start_classic_scripts(tab);
    let page = app.pages.get_mut(&tab).expect("page");
    page.styles_resolved = true;
    page.pending_images = None;
    assert!(page.fire_load_when_settled().is_some());
    let _ = page.run_page_turns();
    assert!(page.sync_committed_title());
    assert_eq!(
        page.navigation.committed().title,
        "dcl:interactive:true load:complete"
    );
    assert_eq!(page.fire_load_when_settled(), None, "load fires once");
}

#[test]
fn a_dom_change_in_a_turn_is_kept_for_the_event_loop_even_when_the_caller_ignores_it() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><p id=message>before</p>".into(),
        title: "page".into(),
        target: NavigationTarget::Url(Url::parse("https://example.test/").expect("page URL")),
    });
    page.page
        .queue_script("document.getElementById('message').textContent = 'after';")
        .expect("script queues");

    // A caller that discards the flag, as the click and Enter paths do.
    let _ = page.run_page_turns();

    assert!(
        page.dom_changed_in_turn,
        "the event loop must still see that the page changed"
    );
}

#[test]
fn a_canvas_draw_in_a_turn_is_kept_as_a_repaint_reason() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><canvas id=qr width=4 height=4 style='display:block'></canvas>"
            .into(),
        title: "canvas".into(),
        target: NavigationTarget::Url(Url::parse("https://example.test/").expect("page URL")),
    });
    let draw = "var ctx = document.getElementById('qr').getContext('2d');\
                ctx.fillStyle = '#0f8'; ctx.fillRect(0, 0, 4, 4);";
    page.page.queue_script(draw).expect("script queues");
    let _ = page.run_page_turns();
    // The first script also creates the canvas context. Start a fresh turn
    // with no outstanding mutation so only the pixels can be the reason.
    page.dom_changed_in_turn = false;
    page.page.queue_script(draw).expect("second script queues");

    // The browser renders through a worker, so the page never runs its own
    // `render_update`. The turn must still publish the bitmap and report the
    // repaint reason, or the canvas the script just drew never reaches a
    // submitted frame.
    let before = page.page.document().dom().revision();
    let (changed, _) = page.run_page_turns();
    let after = page.page.document().dom().revision();
    assert_eq!(
        after, before,
        "drawing again does not change the DOM revision"
    );
    assert!(changed, "the canvas draw is reported as a repaint reason");
    assert!(
        page.dom_changed_in_turn,
        "the canvas draw is a repaint reason for the coordinator"
    );

    let dom = page.page.document().dom();
    let mut pending = vec![dom.document()];
    let mut canvas = None;
    while let Some(node) = pending.pop() {
        if dom.attribute(node, "id").ok().flatten() == Some("qr") {
            canvas = Some(node);
            break;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().copied());
    }
    let canvas = canvas.expect("canvas node");
    let (_, images) = page.page.publish_render_resources();
    assert!(
        images.get_for_node(canvas).is_some(),
        "the drawn canvas bitmap is in the page's render image store"
    );
}

#[test]
fn timer_deferred_document_title_propagates_on_a_later_turn() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><html><body></body></html>".into(),
        title: "www.baidu.com".into(),
        target: NavigationTarget::Url(Url::parse("https://www.baidu.com/").expect("page URL")),
    });
    page.page
        .queue_script("setTimeout(function () { document.title = 'Async Title'; }, 10);")
        .expect("timer script should queue");

    // The timer has not fired yet, so the title stays at the URL fallback.
    page.page
        .pump_at_most_without_render(std::time::Duration::ZERO, 4)
        .expect("idle pump succeeds");
    assert!(!page.sync_committed_title());
    assert_eq!(page.navigation.committed().title, "www.baidu.com");

    page.page
        .pump_at_most_without_render(std::time::Duration::from_millis(20), 4)
        .expect("timer pump succeeds");
    assert!(page.sync_committed_title());
    assert_eq!(page.navigation.committed().title, "Async Title");
}

#[test]
fn large_script_compiles_off_thread_and_is_discarded_on_navigation() {
    for cancel in [false, true] {
        let (mut app, tab) =
            headless_app_with("<title>Old</title><script src='bundle.js'></script>");
        app.pages.get_mut(&tab).unwrap().styles_resolved = true;
        app.start_classic_scripts(tab);
        let pending = app.pages[&tab].pending_scripts.as_ref().unwrap();
        let body = format!("/*{}*/ document.title = 'Compiled';", "x".repeat(75_000));
        let response = script_response(&pending.plan, &body);
        app.finish_classic_scripts(tab, vec![Ok(response)]);
        assert!(app.pages[&tab].compiling_scripts.is_some());
        assert!(app.has_pending_network());
        assert_eq!(app.pages[&tab].navigation.committed().title, "Old");
        app.start_classic_scripts(tab);
        assert!(!app.pages[&tab].scripts_resolved);
        let page = app.pages.get_mut(&tab).unwrap();
        if cancel {
            page.cancel_scripts();
        } else {
            page.page
                .queue_script("document.body.setAttribute('data-changed', 'yes')")
                .unwrap();
            let _ = page.run_page_turns();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.pages[&tab].compiling_scripts.is_some() {
            assert!(Instant::now() < deadline);
            app.poll_compiler();
            std::thread::yield_now();
        }
        app.poll_compiler();
        assert_eq!(
            app.pages[&tab].navigation.committed().title,
            if cancel { "Old" } else { "Compiled" }
        );
    }
}

#[test]
fn actual_large_script_compilation_wakes_after_publication() {
    let (mut app, tab) = headless_app_with("<title>Old</title><script src='bundle.js'></script>");
    let (event, events) = std::sync::mpsc::channel();
    let wake = render_net::CompletionWake::new(move || {
        let _ = event.send(());
    });
    app.compiler = crate::app::compiler::ScriptCompiler::with_wake(wake.clone());
    app.pages.get_mut(&tab).unwrap().styles_resolved = true;
    app.start_classic_scripts(tab);
    let pending = app.pages[&tab].pending_scripts.as_ref().unwrap();
    let body = format!("/*{}*/ document.title = 'Awakened';", "x".repeat(75_000));
    let response = script_response(&pending.plan, &body);
    app.finish_classic_scripts(tab, vec![Ok(response)]);
    assert!(app.pages[&tab].compiling_scripts.is_some());
    events.recv_timeout(Duration::from_secs(10)).unwrap();
    wake.begin_drain();
    assert_eq!(app.pages[&tab].navigation.committed().title, "Old");
    // This single drain must see the already-published compiled batch. There
    // is no sleep, polling loop or test-only direct script execution.
    app.poll_compiler();
    assert!(app.pages[&tab].compiling_scripts.is_none());
    assert_eq!(app.pages[&tab].navigation.committed().title, "Awakened");
    assert_eq!(events.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
    eprintln!("PIPELINE_READY_CANONICAL_SCRIPT exact_compiled_batch_before_event=true");
}

#[test]
fn held_large_inline_compiler_does_not_block_address_input_or_script_order() {
    let html = format!(
        "<title>Held</title><script>/*{}*/ window.initOrder='A'; document.write('<span id=written>A</span>');</script><script>document.title=window.initOrder+(document.getElementById('written')?'B':'missing');</script>",
        "x".repeat(75_000)
    );
    for cancel in [false, true] {
        let (mut app, tab) = headless_app_with(&html);
        let (entered, did_enter) = std::sync::mpsc::channel();
        let (release, do_release) = std::sync::mpsc::channel();
        let (event, events) = std::sync::mpsc::channel();
        let wake = render_net::CompletionWake::new(move || {
            let _ = event.send(());
        });
        app.compiler =
            crate::app::compiler::ScriptCompiler::with_test_gate(wake.clone(), entered, do_release);
        app.pages.get_mut(&tab).unwrap().styles_resolved = false;
        app.start_classic_scripts(tab);
        did_enter.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(app.pages[&tab].compiling_scripts.is_some());
        assert!(app.has_pending_network());
        // Real browser shortcut/IME handlers remain available while the
        // actual compiler is held, with no synthetic timing threshold.
        app.modifiers = browser_primary();
        app.handle_keyboard(&pressed_character("l"));
        app.modifiers = ModifiersState::empty();
        app.handle_address_ime_commit("inline-probe");
        assert_eq!(app.editor.text(), "inline-probe");
        assert_eq!(app.pages[&tab].navigation.committed().title, "Held");
        app.start_classic_scripts(tab);
        assert!(!app.pages[&tab].scripts_resolved);
        if cancel {
            app.pages.get_mut(&tab).unwrap().cancel_scripts();
        }
        release.send(()).unwrap();
        events.recv_timeout(Duration::from_secs(10)).unwrap();
        wake.begin_drain();
        app.poll_compiler();
        assert!(app.pages[&tab].compiling_scripts.is_none());
        assert_eq!(app.pages[&tab].navigation.committed().title, "Held");
        if cancel {
            assert!(app.pages[&tab].held_scripts.is_none());
        } else {
            let page = app.pages.get_mut(&tab).unwrap();
            assert!(
                page.held_scripts.is_some(),
                "CSS still blocks script effects"
            );
            page.styles_resolved = true;
            app.start_classic_scripts(tab);
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.pages[&tab].navigation.committed().title != "AB" {
                assert!(
                    Instant::now() < deadline,
                    "ordered inline scripts did not settle"
                );
                let _ = app.pages.get_mut(&tab).unwrap().run_page_turns();
                app.start_classic_scripts(tab);
            }
        }
    }
}

#[test]
fn script_fetches_run_before_stylesheets_and_execution_waits_for_them() {
    let html = "<!doctype html><html><head><title>Static</title>\
                   <link rel=\"stylesheet\" href=\"sheet.css\">\
                   </head><body><script src=\"app.js\"></script></body></html>";
    let (mut app, tab) = headless_app_with(html);

    // The stylesheet batch is still in flight (`styles_resolved` is false),
    // yet script discovery and fetching must already proceed.
    app.start_classic_scripts(tab);
    let plan = {
        let page = app.pages.get(&tab).expect("page state exists");
        assert!(
            page.pending_scripts.is_some(),
            "script fetch must start while stylesheets are pending"
        );
        assert!(page.held_scripts.is_none());
        assert!(!page.styles_resolved);
        page.pending_scripts
            .as_ref()
            .expect("pending scripts checked above")
            .plan
            .clone()
    };

    // The script body arrives before the stylesheet does: the batch is held
    // instead of executed, so no script side effects are visible yet.
    let response = script_response(&plan, "document.title = 'Fetched Title';");
    app.finish_classic_scripts(tab, vec![Ok(response)]);
    {
        let page = app.pages.get_mut(&tab).expect("page state exists");
        assert!(
            page.held_scripts.is_some(),
            "script execution must wait for the stylesheets"
        );
        assert!(!page.sync_committed_title());
        assert_eq!(page.navigation.committed().title, "Static");
    }

    // Once the stylesheets resolve, the held batch executes in order.
    {
        let page = app.pages.get_mut(&tab).expect("page state exists");
        page.cancel_style_sheets();
        page.styles_resolved = true;
    }
    app.start_classic_scripts(tab);
    {
        let page = app.pages.get_mut(&tab).expect("page state exists");
        assert!(page.held_scripts.is_none());
        // `start_classic_scripts` already synced the title while flushing,
        // so a further sync reports no change.
        assert!(!page.sync_committed_title());
        assert_eq!(page.navigation.committed().title, "Fetched Title");
    }
}

#[test]
fn script_inserted_stylesheet_is_discovered_after_initial_styles_resolve() {
    let (mut app, tab) = headless_app_with("<link rel=stylesheet href=a.css>");
    let (fresh, revision) = {
        let page = app.pages.get_mut(&tab).expect("page state");
        let base = page.navigation.committed().target.history_url();
        let first = plan_external_style_sheets(
            page.page.document(),
            &base,
            render_core::document::DocumentLimits::default(),
        );
        page.started_style_sheets
            .insert(first.resources[0].key.clone());
        page.styles_resolved = true;

        let dom = page.page.document_mut().dom_mut();
        let head = dom
            .parent(first.resources[0].key.owner)
            .expect("link parent");
        let added = dom.create_element("link");
        dom.set_attribute(added, "rel", "stylesheet").expect("rel");
        dom.set_attribute(added, "href", "b.css").expect("href");
        dom.append_child(head, added).expect("append link");
        page.dom_revision = dom.revision().as_u64();
        (
            plan_external_style_sheets(
                page.page.document(),
                &base,
                render_core::document::DocumentLimits::default(),
            ),
            page.dom_revision,
        )
    };
    assert_eq!(fresh.resources.len(), 2);

    app.schedule_page_render(tab, WindowSize::new(800, 600), false);
    let identity = app.pages.get(&tab).unwrap().expected_render.unwrap();
    app.commit_render(CompletedRender {
        identity,
        result: Ok(PageRenderFrame {
            retained_layout: None,
            layout_reused: false,
            style_reused_roots: None,
            retained_raster: None,
            retained_raster_tiles: None,
            frame: Vec::new(),
            viewport: WindowSize::new(800, 600),
            fragments: None,
            display_list: None,
            paint_scene: None,
            paint_images: None,
            compositor: None,
            raster_background: Color::rgb(255, 255, 255),
            content_height: 0.0,
            viewport_height: 600.0,
            applied_style_sheets: None,
            style_plan: Some(fresh),
            style_diagnostics: Vec::new(),
            style_events: Vec::new(),
            font_plan: None,
            installed_fonts: Vec::new(),
            computed_styles: None,
            hover_dependencies: None,
            geometry: None,
            nested_hit_clips: None,
            geometry_metrics: None,
            geometry_projection: None,
            geometry_fonts: None,
            document_revision: revision,
            transition_state: None,
            transition_events: Vec::new(),
        }),
    });

    let page = app.pages.get(&tab).expect("page state");
    let pending = page
        .pending_style_sheets
        .as_ref()
        .expect("new stylesheet requested");
    assert_eq!(pending.plan.resources.len(), 1);
    assert!(
        pending.plan.resources[0]
            .request
            .url
            .as_str()
            .ends_with("/b.css")
    );
    assert_eq!(page.started_style_sheets.len(), 2);
}

#[test]
fn first_paint_waits_for_blocking_stylesheets() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><html><head><link rel=stylesheet href=a.css></head><body>x</body></html>",
    );
    let (plan, revision) = {
        let page = app.pages.get(&tab).expect("page");
        (
            plan_external_style_sheets(
                page.page.document(),
                &page.navigation.committed().target.history_url(),
                render_core::document::DocumentLimits::default(),
            ),
            page.dom_revision,
        )
    };
    app.schedule_page_render(tab, WindowSize::new(800, 600), false);
    let identity = app.pages.get(&tab).unwrap().expected_render.unwrap();
    app.commit_render(CompletedRender {
        identity,
        result: Ok(PageRenderFrame {
            retained_layout: None,
            layout_reused: false,
            style_reused_roots: None,
            retained_raster: None,
            retained_raster_tiles: None,
            frame: Vec::new(),
            viewport: WindowSize::new(800, 600),
            fragments: None,
            display_list: None,
            paint_scene: None,
            paint_images: None,
            compositor: None,
            raster_background: Color::rgb(255, 255, 255),
            content_height: 0.0,
            viewport_height: 600.0,
            applied_style_sheets: None,
            style_plan: Some(plan),
            style_diagnostics: Vec::new(),
            style_events: Vec::new(),
            font_plan: None,
            installed_fonts: Vec::new(),
            computed_styles: None,
            hover_dependencies: None,
            geometry: None,
            nested_hit_clips: None,
            geometry_metrics: None,
            geometry_projection: None,
            geometry_fonts: None,
            document_revision: revision,
            transition_state: None,
            transition_events: Vec::new(),
        }),
    });

    let page = app.pages.get(&tab).expect("page");
    assert!(
        page.committed_render.is_none(),
        "the pre-stylesheet frame must not be installed"
    );
    assert_eq!(page.frame.len(), 0);
    assert!(
        page.pending_style_sheets.is_some(),
        "the blocking sheet is started while the page waits"
    );
}

#[test]
fn committed_stylesheet_batch_fires_load_and_error_at_its_link() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><html><head>\
         <link id='good' rel='stylesheet' href='good.css'>\
         <link id='bad' rel='stylesheet' href='bad.css'>\
         </head><body id='body'></body></html>",
    );
    let (good, bad, revision) = {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.page
            .queue_script(
                "document.getElementById('good').onload = function () { \
                   document.body.setAttribute('data-good', '1'); }; \
                 document.getElementById('bad').onerror = function () { \
                   document.body.setAttribute('data-bad', '1'); };",
            )
            .expect("listener script queues");
        page.run_page_turns();
        let dom = page.page.document().dom();
        (find_id(dom, "good"), find_id(dom, "bad"), page.dom_revision)
    };

    app.schedule_page_render(tab, WindowSize::new(800, 600), false);
    let identity = app.pages.get(&tab).unwrap().expected_render.unwrap();
    let mut frame = empty_render_frame(WindowSize::new(800, 600), 0, revision);
    frame.applied_style_sheets = Some(render_core::document::ExternalStyleSheets::default());
    frame.style_events = vec![
        crate::render_worker::StylesheetLoadEvent {
            owner: good,
            loaded: true,
        },
        crate::render_worker::StylesheetLoadEvent {
            owner: bad,
            loaded: false,
        },
    ];
    app.commit_render(CompletedRender {
        identity,
        result: Ok(frame),
    });

    app.pages
        .get_mut(&tab)
        .expect("page state")
        .run_page_turns();
    let page = app.pages.get(&tab).expect("page state");
    let dom = page.page.document().dom();
    assert_eq!(
        dom.attribute(find_id(dom, "body"), "data-good")
            .ok()
            .flatten(),
        Some("1")
    );
    assert_eq!(
        dom.attribute(find_id(dom, "body"), "data-bad")
            .ok()
            .flatten(),
        Some("1")
    );
}

#[test]
fn timer_inserted_script_runs_after_initial_script_scan_completed() {
    let (mut app, tab) = headless_app_with("<main id=host></main>");
    {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.styles_resolved = true;
        page.scripts_resolved = true;
        page.initial_script_scan_completed = true;
        page.page
            .queue_script(
                r#"setTimeout(function () {
                    var s = document.createElement('script');
                    s.textContent = "document.title = 'Dynamic'";
                    document.getElementById('host').appendChild(s);
                }, 1);"#,
            )
            .expect("queue timer setup");
        page.run_page_turns();
        page.created_at -= Duration::from_millis(50);
        let (changed, _) = page.run_page_turns();
        assert!(changed, "timer inserts a script element");
        assert!(
            !page.scripts_resolved,
            "DOM change reopens script discovery"
        );
    }

    app.start_classic_scripts(tab);
    assert_eq!(
        app.pages.get(&tab).unwrap().navigation.committed().title,
        "Dynamic"
    );
}

#[test]
fn a_failed_script_fires_error_at_its_element_so_page_fallbacks_run() {
    let (mut app, tab) = headless_app_with("<main id=host></main>");
    {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.styles_resolved = true;
        page.scripts_resolved = true;
        page.initial_script_scan_completed = true;
        page.page
            .queue_script(
                r"var s = document.createElement('script');
                  s.textContent = 'this is not javascript (';
                  s.addEventListener('error', function () { document.title = 'Fallback'; });
                  document.getElementById('host').appendChild(s);",
            )
            .expect("the setup script fits the page limits");
        let (changed, _) = page.run_page_turns();
        assert!(changed, "the setup script inserts the failing element");
        assert!(
            !page.scripts_resolved,
            "a new script element reopens discovery"
        );
    }

    // The element's source cannot compile, so it never runs; the page's own
    // fallback is the only thing that can react, and HTML gives it the
    // element's `error` event.
    app.start_classic_scripts(tab);
    assert_eq!(
        app.pages.get(&tab).unwrap().navigation.committed().title,
        "Fallback"
    );
}

#[test]
fn broken_image_does_not_refetch_on_every_render_but_new_source_does() {
    let (mut app, tab) = headless_app_with("<img id=photo src=https://example.test/a.png>");
    app.start_images(tab);
    {
        let page = app.pages.get_mut(&tab).expect("page state");
        let first = page.pending_images.as_ref().expect("first image request");
        assert!(
            first.plan.resources[0]
                .request
                .url
                .as_str()
                .ends_with("/a.png")
        );
        page.cancel_images();
    }

    app.start_images(tab);
    assert!(
        app.pages.get(&tab).unwrap().pending_images.is_none(),
        "the same failed source should not be requested each frame"
    );

    {
        let page = app.pages.get_mut(&tab).expect("page state");
        let dom = page.page.document_mut().dom_mut();
        let image = find_id(dom, "photo");
        dom.set_attribute(image, "src", "https://example.test/b.png")
            .expect("new source");
    }
    app.start_images(tab);
    let page = app.pages.get(&tab).expect("page state");
    let second = page.pending_images.as_ref().expect("new image request");
    assert!(
        second.plan.resources[0]
            .request
            .url
            .as_str()
            .ends_with("/b.png")
    );
}

#[test]
fn a_planned_image_is_pending_until_its_batch_settles_and_broken_when_it_fails() {
    let (mut app, tab) = headless_app_with("<img id=photo src=https://example.test/a.png>");
    let photo = {
        let page = app.pages.get(&tab).expect("page");
        find_id(page.page.document().dom(), "photo")
    };

    app.start_images(tab);
    {
        let page = app.pages.get(&tab).expect("page");
        assert_eq!(
            page.page.document().dom().image_state(photo),
            render_core::dom::ImageLoadState::Pending,
            "a planned image is loading, so complete reads false"
        );
    }

    // A batch that returns no result at all reports a missing result for the
    // resource; the element ends broken rather than staying pending forever.
    app.finish_images(tab, Vec::new());
    let page = app.pages.get(&tab).expect("page");
    assert_eq!(
        page.page.document().dom().image_state(photo),
        render_core::dom::ImageLoadState::Broken
    );
}

#[test]
fn a_settled_image_applies_before_the_rest_of_its_batch() {
    let (mut app, tab) = headless_app_with(
        "<img id=first src=https://example.test/first.png>\
         <img id=second src=https://example.test/second.png>",
    );
    let (first, second) = {
        let page = app.pages.get(&tab).expect("page");
        let dom = page.page.document().dom();
        (find_id(dom, "first"), find_id(dom, "second"))
    };
    app.start_images(tab);
    {
        let page = app.pages.get(&tab).expect("page");
        assert_eq!(
            page.page.document().dom().image_state(first),
            render_core::dom::ImageLoadState::Pending
        );
        assert_eq!(
            page.page.document().dom().image_state(second),
            render_core::dom::ImageLoadState::Pending
        );
        assert_eq!(
            page.pending_images
                .as_ref()
                .expect("image batch")
                .plan
                .resources
                .len(),
            2
        );
    }

    // The first request fails while the second is still in flight. The
    // failure must apply now, without inventing a missing result for the
    // image that has not answered yet.
    app.finish_image_results(tab, vec![(0, Err(render_net::FetchError::Timeout))], false);
    {
        let page = app.pages.get(&tab).expect("page");
        assert_eq!(
            page.page.document().dom().image_state(first),
            render_core::dom::ImageLoadState::Broken,
            "a settled result applies immediately"
        );
        assert_eq!(
            page.page.document().dom().image_state(second),
            render_core::dom::ImageLoadState::Pending,
            "an in-flight image is not reported missing"
        );
        assert!(
            page.pending_images.is_some(),
            "the batch stays open for its remaining member"
        );
        assert!(
            page.expected_render.is_some(),
            "the applied result requests a repaint"
        );
    }

    app.finish_image_results(tab, vec![(1, Err(render_net::FetchError::Timeout))], true);
    let page = app.pages.get(&tab).expect("page");
    assert_eq!(
        page.page.document().dom().image_state(second),
        render_core::dom::ImageLoadState::Broken
    );
    assert!(
        page.pending_images.is_none(),
        "the completed batch is released"
    );
}

#[test]
fn held_canonical_image_decode_keeps_input_responsive_and_rechecks_source_after_decode() {
    // Independently generated red 2x2 and green 3x3 PNGs.
    const RED: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR4nGPcwqXBwMDAxMDAwMDAAAALfgDqOflJPQAAAABJRU5ErkJggg==";
    const GREEN: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAMAAAADCAIAAADZSiLoAAAAF0lEQVR4nGPkWqXBwMDAwMDAxAADCBYAGGoA4sjU4A0AAAAASUVORK5CYII=";
    let html = format!("<title>Held</title><img id=photo src='{RED}'>");
    let (mut app, tab) = headless_app_with(&html);
    let (entered, did_enter) = std::sync::mpsc::channel();
    let (release, do_release) = std::sync::mpsc::channel();
    let (event, events) = std::sync::mpsc::channel();
    let wake = render_net::CompletionWake::new(move || {
        let _ = event.send(());
    });
    app.image_decoder =
        crate::app::image_decoder::ImageDecoder::with_test_gate(wake.clone(), entered, do_release);
    app.pages.get_mut(&tab).unwrap().styles_resolved = true;
    app.start_classic_scripts(tab);
    app.start_images(tab);
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        app.poll_network();
        if did_enter.try_recv().is_ok() {
            break;
        }
        assert!(Instant::now() < end, "canonical decoder never started");
        std::thread::sleep(Duration::from_millis(1));
    }
    let photo = find_id(app.pages[&tab].page.document().dom(), "photo");
    assert_eq!(
        app.pages[&tab].page.document().dom().image_state(photo),
        render_core::dom::ImageLoadState::Pending
    );
    assert!(
        app.pages
            .get_mut(&tab)
            .unwrap()
            .fire_load_when_settled()
            .is_none()
    );
    // Drive the actual shell address shortcut/IME handler while the decoder
    // is held; the window thread cannot have performed the held CPU job.
    app.modifiers = browser_primary();
    app.handle_keyboard(&pressed_character("l"));
    app.modifiers = ModifiersState::empty();
    app.handle_address_ime_commit("image-probe");
    assert_eq!(app.editor.text(), "image-probe");
    app.pages
        .get_mut(&tab)
        .unwrap()
        .page
        .document_mut()
        .dom_mut()
        .set_attribute(photo, "src", GREEN)
        .unwrap();
    release.send(()).unwrap();
    events.recv_timeout(Duration::from_secs(10)).unwrap();
    wake.begin_drain();
    app.poll_network();
    // Old pixels cannot be installed or reported as a broken new source.
    assert!(app.pages[&tab].images.is_empty());
    assert_eq!(app.pages[&tab].image_errors, 0);
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        app.poll_network();
        let page = &app.pages[&tab];
        if page.pending_images.is_none() {
            assert_eq!(
                page.page.document().dom().image_state(photo),
                render_core::dom::ImageLoadState::Loaded {
                    width: 3,
                    height: 3
                }
            );
            assert_eq!(page.images.len(), 1);
            assert_eq!(page.image_errors, 0);
            let image = &page
                .images
                .get_for_node(photo)
                .expect("replacement pixels")
                .image;
            assert_eq!(image.pixel(0, 0), Some(Color::rgb(10, 170, 40)));
            assert_eq!(image.intrinsic_size(), (3, 3));
            break;
        }
        assert!(Instant::now() < end, "replacement image did not settle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn an_image_whose_load_fails_fires_error_at_its_element() {
    let (mut app, tab) = headless_app_with("<img id=photo src=https://example.test/a.png>");
    {
        let page = app.pages.get_mut(&tab).expect("page");
        page.page
            .queue_script(
                "document.getElementById('photo').onerror = function () { document.title = 'ImageFailed'; };",
            )
            .expect("handler script fits");
        page.run_page_turns();
    }
    app.start_images(tab);
    // An empty batch reports a missing result for the planned image.
    app.finish_images(tab, Vec::new());
    let page = app.pages.get_mut(&tab).expect("page");
    page.run_page_turns();
    page.sync_committed_title();
    assert_eq!(page.navigation.committed().title, "ImageFailed");
}

#[test]
fn image_source_changed_during_fetch_starts_replacement_immediately() {
    let (mut app, tab) = headless_app_with("<img id=photo src=https://example.test/old.png>");
    app.start_images(tab);
    let old_url = app.pages[&tab]
        .pending_images
        .as_ref()
        .expect("old request")
        .plan
        .resources[0]
        .request
        .url
        .clone();
    {
        let page = app.pages.get_mut(&tab).expect("page state");
        let dom = page.page.document_mut().dom_mut();
        let image = find_id(dom, "photo");
        dom.set_attribute(image, "src", "https://example.test/new.png")
            .expect("new source");
    }
    app.finish_images(
        tab,
        vec![Ok(render_net::FetchResponse {
            requested_url: old_url.clone(),
            final_url: old_url.clone(),
            redirect_chain: vec![old_url],
            redirects: Vec::new(),
            status: render_net::HttpStatus::from_u16(200),
            headers: Vec::new(),
            content_type: None,
            body: Vec::new(),
        })],
    );
    let replacement = app.pages[&tab]
        .pending_images
        .as_ref()
        .expect("replacement request");
    assert!(
        replacement.plan.resources[0]
            .request
            .url
            .as_str()
            .ends_with("/new.png")
    );
}

const RENDER_TEST_VIEWPORT: WindowSize<u32> = WindowSize::new(800, 560);

/// What one submitted render job carried, so a test can assert the pipeline did
/// not lose a stylesheet batch between submits.
#[derive(Clone, Debug)]
struct SubmittedRender {
    generation: u64,
    carried_style_batch: bool,
    /// Interaction state the frame's cascade saw, when the job was a full frame.
    interaction: Option<render_core::css::selector::InteractionState>,
    /// Whether the job observed that its work was superseded before it
    /// returned.
    cancelled: bool,
}

type RenderLog = Arc<Mutex<Vec<SubmittedRender>>>;
type RenderGate = Arc<(Mutex<bool>, Condvar)>;

/// A render worker whose first job blocks until the test releases it. Render
/// ordering therefore no longer depends on timing, which is what makes the
/// supersession and coalescing contracts testable at all.
fn gated_render_worker() -> (
    crate::render_worker::PageRenderWorker,
    Arc<AtomicUsize>,
    RenderLog,
    RenderGate,
) {
    let started = Arc::new(AtomicUsize::new(0));
    let log: RenderLog = Arc::new(Mutex::new(Vec::new()));
    let gate: RenderGate = Arc::new((Mutex::new(false), Condvar::new()));
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions {
            queue_capacity: 8,
            worker_count: 1,
        },
        {
            let started = Arc::clone(&started);
            let log = Arc::clone(&log);
            let gate = Arc::clone(&gate);
            move |job: RenderJob<PageRenderPayload>, cancellation: &RenderCancellation| {
                let carried_style_batch = match &job.payload {
                    PageRenderPayload::Full(full) => full.style_batch.is_some(),
                    PageRenderPayload::RetainedRaster { .. }
                    | PageRenderPayload::Provisional(_) => false,
                };
                let interaction = match &job.payload {
                    PageRenderPayload::Full(full) => Some(full.interaction.clone()),
                    PageRenderPayload::RetainedRaster { .. }
                    | PageRenderPayload::Provisional(_) => None,
                };
                // Only the first job is gated: the resubmission under test must
                // be free to run so the test can observe the outcome.
                if job.identity.generation == 1 {
                    started.fetch_add(1, Ordering::SeqCst);
                    let (lock, condvar) = &*gate;
                    let mut released = lock.lock().expect("gate lock");
                    while !*released {
                        released = condvar.wait(released).expect("gate wait is not poisoned");
                    }
                } else {
                    started.fetch_add(1, Ordering::SeqCst);
                }
                log.lock().expect("render log lock").push(SubmittedRender {
                    generation: job.identity.generation,
                    carried_style_batch,
                    interaction,
                    cancelled: cancellation.is_cancelled(),
                });
                let width = job.identity.viewport.width;
                let height = job.identity.viewport.height;
                let height_css = height as f32;
                Ok(PageRenderFrame {
                    retained_layout: None,
                    layout_reused: false,
                    style_reused_roots: None,
                    retained_raster: None,
                    retained_raster_tiles: None,
                    frame: vec![0x00ff_ffff; (width * height) as usize],
                    viewport: WindowSize::new(width, height),
                    fragments: None,
                    display_list: None,
                    paint_scene: None,
                    paint_images: None,
                    compositor: None,
                    raster_background: Color::rgb(0xff, 0xff, 0xff),
                    content_height: height_css,
                    viewport_height: height_css,
                    applied_style_sheets: None,
                    style_plan: None,
                    style_diagnostics: Vec::new(),
                    style_events: Vec::new(),
                    font_plan: None,
                    installed_fonts: Vec::new(),
                    computed_styles: None,
                    hover_dependencies: None,
                    geometry: None,
                    nested_hit_clips: None,
                    geometry_metrics: None,
                    geometry_projection: None,
                    geometry_fonts: None,
                    document_revision: job.identity.dom_revision,
                    transition_state: None,
                    transition_events: Vec::new(),
                })
            }
        },
        || {},
    )
    .expect("render worker starts");
    (worker, started, log, gate)
}

fn release_first_render(gate: &RenderGate) {
    let (lock, condvar) = &**gate;
    let mut released = lock.lock().expect("gate lock");
    *released = true;
    condvar.notify_all();
}

fn wait_for_renders(started: &AtomicUsize, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while started.load(Ordering::SeqCst) < count {
        assert!(
            Instant::now() < deadline,
            "expected {count} render(s), saw {}",
            started.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn submitted_renders(log: &RenderLog) -> Vec<SubmittedRender> {
    log.lock().expect("render log lock").clone()
}

/// Polls committed frames until `count` render jobs have returned.
fn commit_until_logged(app: &mut BrowserApp, log: &RenderLog, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.poll_render_worker();
        if submitted_renders(log).len() >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "only {} render(s) returned, want {count}",
            submitted_renders(log).len()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Polls committed frames until `count` jobs have run to completion.
///
/// A released job finishes on the render worker, so a single poll can observe
/// nothing; the loop is bounded and fails loudly instead of hanging.
fn commit_until_renders(app: &mut BrowserApp, started: &AtomicUsize, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.poll_render_worker();
        if started.load(Ordering::SeqCst) >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "a discarded frame never released the coalesced repaint: {} render(s), want {count}",
            started.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A 200 `text/css` response for one stylesheet slot.
fn stylesheet_response(
    resource: &render_browser::resources::StylesheetFetch,
    body: &str,
) -> render_net::FetchResponse {
    render_net::FetchResponse {
        requested_url: resource.key.requested_url.clone(),
        final_url: resource.key.requested_url.clone(),
        redirect_chain: vec![resource.key.requested_url.clone()],
        redirects: Vec::new(),
        status: render_net::HttpStatus::from_u16(200),
        headers: Vec::new(),
        content_type: Some(render_net::ContentType {
            media_type: "text/css".to_owned(),
            charset: Some("utf-8".to_owned()),
        }),
        body: body.as_bytes().to_vec(),
    }
}

/// Attaches a fetched stylesheet batch the way the network coordinator does, so
/// the next render carries it.
fn attach_stylesheet_batch(app: &mut BrowserApp, tab: TabId, css: &str) {
    let page = app.pages.get_mut(&tab).expect("page state");
    let base = page.navigation.committed().target.history_url();
    let plan = plan_external_style_sheets(
        page.page.document(),
        &base,
        render_core::document::DocumentLimits::default(),
    );
    let results = plan
        .resources
        .iter()
        .map(|resource| Ok(stylesheet_response(resource, css)))
        .collect::<Vec<render_net::FetchResult>>();
    page.style_batch = Some((
        plan,
        results,
        render_browser::pipeline::PreparedResources::default(),
    ));
    page.external_styles_generation = page.external_styles_generation.saturating_add(1);
}

fn second_document_source() -> PageSource {
    PageSource {
        html: "<main id=host>second</main>".into(),
        title: "second".to_owned(),
        target: NavigationTarget::Url(Url::parse("https://example.test/second.html").expect("URL")),
    }
}

/// A platform sink used to prove the app accepts and presents scroll frames
/// while the independent full render worker is blocked.
struct RecordingPresenter {
    base: Vec<u32>,
    width: u32,
    height: u32,
    presents: Arc<Mutex<Vec<(u32, u32)>>>,
}

impl render_browser::compositor::PlatformPresenter for RecordingPresenter {
    fn present_full(&mut self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
        self.base = frame.to_vec();
        self.width = width;
        self.height = height;
        Ok(())
    }

    fn present_page(
        &mut self,
        page: &Surface,
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String> {
        let started = Instant::now();
        if self.width == 0 || self.height == 0 {
            return Err("no full window frame has been presented yet".to_owned());
        }
        for row in 0..page.height() {
            for column in 0..page.width() {
                let x = origin_x + column;
                let y = origin_y + row;
                if x >= self.width || y >= self.height {
                    continue;
                }
                let color = page.pixel(column, row).unwrap_or(Color::TRANSPARENT);
                let index = (y * self.width + x) as usize;
                self.base[index] = (u32::from(color.red) << 16)
                    | (u32::from(color.green) << 8)
                    | u32::from(color.blue);
            }
        }
        self.presents
            .lock()
            .expect("present log lock")
            .push((origin_x, origin_y));
        Ok(started.elapsed())
    }
}

fn install_recording_presenter(
    presenter: &render_browser::compositor::SharedPresenter,
    presents: Arc<Mutex<Vec<(u32, u32)>>>,
    width: u32,
    height: u32,
) {
    let mut slot = presenter.lock().expect("presenter slot");
    let mut sink = RecordingPresenter {
        base: vec![0x00ff_ffff; (width * height) as usize],
        width,
        height,
        presents,
    };
    let base = sink.base.clone();
    sink.present_full(&base, width, height)
        .expect("the test base frame is presentable");
    *slot = Some(Box::new(sink));
}

/// A scroll frame is composed on the dedicated worker, not on the render
/// worker's queue. The render worker is deliberately blocked on a full frame
/// for the whole test; the scroll still commits and reaches the platform sink,
/// which is the scheduling property a browser compositor exists to provide.
#[test]
fn a_scroll_frame_composites_while_the_render_worker_is_blocked() {
    let (worker, started, log, gate) = gated_render_worker();
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let (mut app, tab) =
        headless_app_with_render_worker("<main>scroll</main>", worker, Arc::clone(&fonts));
    let presenter = render_browser::compositor::shared_presenter();
    let presents = Arc::new(Mutex::new(Vec::new()));
    install_recording_presenter(&presenter, Arc::clone(&presents), 800, 600);
    app.presenter = Arc::clone(&presenter);
    app.compositor_worker = Some(
        render_browser::compositor::start_compositor_worker(Arc::clone(&fonts), || {})
            .expect("compositor worker starts"),
    );
    {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.viewport = RENDER_TEST_VIEWPORT;
        page.compositor = Some(simple_compositor());
        page.scroll.update_metrics(2_000.0, 600.0);
    }

    let chrome_height = app.layout.as_ref().expect("layout").chrome_height;
    app.frame_size = WindowSize::new(
        RENDER_TEST_VIEWPORT.width,
        RENDER_TEST_VIEWPORT.height + chrome_height,
    );

    // Hold the render worker inside a full frame.
    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);
    wait_for_renders(&started, 1);
    assert!(
        app.render_worker.is_tab_busy(tab.as_u64()),
        "the full render must still be running"
    );

    let scroll_started = Instant::now();
    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, true);
    let pixels = RENDER_TEST_VIEWPORT.width as usize * RENDER_TEST_VIEWPORT.height as usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.pages[&tab].frame.len() != pixels {
        app.poll_compositor_worker();
        assert!(
            Instant::now() < deadline,
            "the scroll frame never reached the page"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let latency = scroll_started.elapsed();
    assert!(
        latency < Duration::from_secs(5),
        "a scroll frame took {latency:?} while the render worker was blocked"
    );
    assert_eq!(app.pages[&tab].frame[0], 0x00ff_ffff);
    assert!(
        submitted_renders(&log).is_empty(),
        "the blocked render worker must not have received a scroll job"
    );
    assert!(
        app.pages[&tab].expected_compositor.is_none(),
        "the committed compositor frame clears its expected identity"
    );
    let presents = presents.lock().expect("present log");
    assert_eq!(
        presents.len(),
        1,
        "the app presented exactly one accepted page"
    );
    assert_eq!(
        presents[0],
        (0, app.layout.as_ref().expect("layout").chrome_height),
        "the page is presented below the browser chrome"
    );
    drop(presents);

    // Let the held full frame finish so its worker thread is clean.
    release_first_render(&gate);
    commit_until_logged(&mut app, &log, 1);
}

/// An in-flight style frame observes the previous offset. A later wheel
/// event can leave hover state unchanged while still making its old raster
/// uncommittable. Preserve that semantic repaint behind the compositor.
#[test]
fn newer_compositor_offset_does_not_lose_an_inflight_style_frame() {
    let (worker, started, log, gate) = gated_render_worker();
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let (mut app, tab) = headless_app_with_render_worker(
        "<main style='height:2000px'>scroll</main>",
        worker,
        Arc::clone(&fonts),
    );
    app.compositor_worker =
        Some(render_browser::compositor::start_compositor_worker(fonts, || {}).unwrap());
    let viewport = RENDER_TEST_VIEWPORT;
    let chrome_height = app.layout.as_ref().expect("layout").chrome_height;
    app.frame_size = WindowSize::new(viewport.width, viewport.height + chrome_height);
    {
        let page = app.pages.get_mut(&tab).unwrap();
        page.viewport = viewport;
        page.frame = vec![0x00ff_ffff; viewport.width as usize * viewport.height as usize];
        page.compositor = Some(simple_compositor());
        page.scroll.update_metrics(2_000.0, viewport.height as f32);
    }
    app.schedule_page_render(tab, viewport, false);
    wait_for_renders(&started, 1);
    let page = app.pages.get_mut(&tab).unwrap();
    assert!(page.scroll.scroll_by(100.0));
    app.schedule_page_render(tab, viewport, true);
    assert!(app.pages[&tab].render_dirty);
    assert_eq!(app.pages[&tab].render_dirty_viewport, Some(viewport));
    assert!(app.pages[&tab].expected_compositor.is_some());

    release_first_render(&gate);
    commit_until_logged(&mut app, &log, 2);
    assert_eq!(started.load(Ordering::SeqCst), 2);
    let renders = submitted_renders(&log);
    assert!(
        renders[1].interaction.is_some(),
        "a full semantic render must be resubmitted"
    );
    assert!(!app.pages[&tab].render_dirty);
}

fn simple_scroll_list() -> DisplayList {
    let viewport = render_core::layout::PhysicalSize {
        width: RENDER_TEST_VIEWPORT.width as f32,
        height: RENDER_TEST_VIEWPORT.height as f32,
    };
    let bounds = PhysicalRect::new(0.0, 0.0, viewport.width, viewport.height);
    let item = DisplayItem {
        id: DisplayItemId {
            source: None,
            fragment_hint: 0,
            phase: PaintPhase::Background,
            ordinal: 0,
        },
        fragment: FragmentId::from_index(0),
        source: None,
        bounds,
        coordinate_space: PaintCoordinateSpace::Document,
        command: DisplayCommand::SolidRect {
            rect: bounds,
            color: Color::WHITE,
        },
    };
    DisplayList::from_items(
        render_core::dom::DomRevision::default(),
        viewport,
        vec![item],
    )
}

fn simple_compositor() -> Arc<CompositorCache> {
    Arc::new(
        CompositorCache::from_display_list(Arc::new(simple_scroll_list()), Color::WHITE)
            .expect("the simple scene is compositable"),
    )
}

/// A navigation that commits while a render is running hands the tab to the
/// new document. The running frame is then discarded, and the repaint request
/// coalesced behind it must still be honoured: consuming that request only
/// after a successful commit left the tab frozen on the document it replaced.
#[test]
fn superseded_render_still_repaint_the_coalesced_request() {
    let (worker, started, log, gate) = gated_render_worker();
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let (mut app, tab) =
        headless_app_with_render_worker("<main id=host>first</main>", worker, Arc::clone(&fonts));

    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);
    wait_for_renders(&started, 1);

    app.pages
        .get_mut(&tab)
        .expect("page state")
        .set_source(second_document_source());
    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);
    {
        let page = app.pages.get(&tab).expect("page state");
        assert!(page.render_dirty);
        assert_eq!(page.render_dirty_viewport, Some(RENDER_TEST_VIEWPORT));
    }

    release_first_render(&gate);
    commit_until_renders(&mut app, &started, 2);

    assert_eq!(started.load(Ordering::SeqCst), 2);
    let page = app.pages.get(&tab).expect("page state");
    assert!(!page.render_dirty);
    assert_eq!(page.render_dirty_viewport, None);
    let renders = submitted_renders(&log);
    assert_eq!(renders.len(), 2);
    assert_eq!(renders[1].generation, 2);
}

/// The stylesheet batch a superseded render was carrying must survive the
/// discard. When it did not, a page whose stylesheet landed during a render
/// converged on the unstyled document it started with and never repainted.
#[test]
fn superseded_render_keeps_the_pending_stylesheet_batch() {
    let (worker, started, log, gate) = gated_render_worker();
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let (mut app, tab) = headless_app_with_render_worker(
        "<link rel=stylesheet href=a.css>",
        worker,
        Arc::clone(&fonts),
    );

    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);
    wait_for_renders(&started, 1);

    {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.set_source(PageSource {
            html: "<link rel=stylesheet href=a.css>".into(),
            title: "styled".to_owned(),
            target: NavigationTarget::Url(
                Url::parse("https://example.test/styled.html").expect("styled URL"),
            ),
        });
    }
    attach_stylesheet_batch(&mut app, tab, "h1 { color: red }");
    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);

    release_first_render(&gate);
    commit_until_renders(&mut app, &started, 2);

    assert_eq!(started.load(Ordering::SeqCst), 2);
    let renders = submitted_renders(&log);
    assert!(
        !renders[0].carried_style_batch,
        "the first job ran before the batch arrived"
    );
    assert!(
        renders[1].carried_style_batch,
        "the repaint after the discarded frame lost the stylesheet batch"
    );
    assert!(app.pages[&tab].style_batch.is_some());
}

/// A committed navigation must supersede the frames of the document it
/// replaces rather than leave them registered with the render worker, and the
/// repaint the new document needs must still happen even though the cancelled
/// render never reports a completion.
#[test]
fn navigation_while_rendering_supersedes_the_old_frame_and_still_repaints() {
    let (worker, started, log, gate) = gated_render_worker();
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let (mut app, tab) =
        headless_app_with_render_worker("<main id=host>first</main>", worker, Arc::clone(&fonts));

    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);
    wait_for_renders(&started, 1);

    app.install_source(tab, second_document_source(), true);
    // The new document's repaint is coalesced behind the render the navigation
    // just cancelled.
    app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);
    {
        let page = app.pages.get(&tab).expect("page state");
        assert!(page.render_dirty);
        assert_eq!(page.render_dirty_viewport, Some(RENDER_TEST_VIEWPORT));
    }

    release_first_render(&gate);
    commit_until_logged(&mut app, &log, 1);
    assert!(
        app.pages[&tab].expected_render.is_none(),
        "the superseded frame must not be installable on the new document"
    );

    // A cancelled render reports nothing, so only the coordinator's recovery can
    // release the repaint it left behind. The event loop repeats this on every
    // tick until the worker frees the tab.
    let deadline = Instant::now() + Duration::from_secs(10);
    while started.load(Ordering::SeqCst) < 2 {
        app.poll_render_worker();
        app.recover_unresolved_render_requests();
        assert!(
            Instant::now() < deadline,
            "the repaint left behind by the cancelled render never ran"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(started.load(Ordering::SeqCst), 2);
    let renders = submitted_renders(&log);
    assert_eq!(renders.len(), 2);
    assert!(
        renders[0].cancelled,
        "the navigation did not cancel the old frame"
    );
    assert!(!renders[1].cancelled);
    let page = app.pages.get(&tab).expect("page state");
    assert!(!page.render_dirty);
    assert_eq!(page.render_dirty_viewport, None);
}

/// Every completed image batch marks the page dirty, including one that decoded
/// nothing: skipping those left a page whose images all fail permanently frozen
/// on its last commit.
#[test]
fn completed_image_batch_marks_the_page_dirty_even_when_nothing_decoded() {
    let (mut app, tab) = headless_app_with("<img id=photo src=https://example.test/a.png>");
    app.start_images(tab);
    let url = {
        let page = app.pages.get(&tab).expect("page state");
        page.pending_images
            .as_ref()
            .expect("image request started")
            .plan
            .resources[0]
            .request
            .url
            .clone()
    };

    app.finish_images(
        tab,
        vec![Ok(render_net::FetchResponse {
            requested_url: url.clone(),
            final_url: url.clone(),
            redirect_chain: vec![url],
            redirects: Vec::new(),
            status: render_net::HttpStatus::from_u16(200),
            headers: Vec::new(),
            content_type: Some(render_net::ContentType {
                media_type: "image/png".to_owned(),
                charset: None,
            }),
            // Not a decodable image: the batch completes with nothing loaded.
            body: b"not a png".to_vec(),
        })],
    );

    let page = app.pages.get(&tab).expect("page state");
    assert!(
        page.expected_render.is_some(),
        "a completed image batch must request a repaint even when it decoded nothing"
    );
    assert!(page.pending_images.is_none());
}

/// A stylesheet blocks script *execution*, not discovery, parsing, or
/// fetching: an inline body is prepared while the sheet is still in flight and
/// only its execution waits for the cascade.
#[test]
fn inline_script_body_is_prepared_before_stylesheets_and_runs_after() {
    let html = "<!doctype html><html><head><title>Static</title>\
                <link rel=\"stylesheet\" href=\"sheet.css\">\
                </head><body><script>document.title = 'Ran';</script></body></html>";
    let (mut app, tab) = headless_app_with(html);

    app.start_classic_scripts(tab);
    {
        let page = app.pages.get_mut(&tab).expect("page state");
        assert!(!page.styles_resolved, "the stylesheet is still pending");
        assert!(
            page.held_scripts.is_some(),
            "the inline body must be prepared while the stylesheet loads"
        );
        assert!(!page.sync_committed_title());
    }
    {
        let page = app.pages.get_mut(&tab).expect("page state");
        page.cancel_style_sheets();
        page.styles_resolved = true;
    }
    app.start_classic_scripts(tab);
    assert!(app.pages[&tab].held_scripts.is_none());
    assert_eq!(app.pages[&tab].navigation.committed().title, "Ran");
}

#[test]
fn dynamic_stylesheet_merge_keeps_previous_css_and_drops_retargeted_links() {
    let base = Url::parse("https://example.test/page.html").expect("base URL");
    let mut document =
        Document::parse("<link rel=stylesheet href=a.css><link rel=stylesheet href=old.css>");
    let original = plan_external_style_sheets(
        &document,
        &base,
        render_core::document::DocumentLimits::default(),
    );
    let mut existing = ExternalStyleSheets::default();
    existing.insert_css(original.resources[0].key.clone(), "h1 { color: red }");
    existing.insert_css(original.resources[1].key.clone(), "h1 { color: blue }");

    document
        .dom_mut()
        .set_attribute(original.resources[1].key.owner, "href", "b.css")
        .expect("retarget link");
    let current = plan_external_style_sheets(
        &document,
        &base,
        render_core::document::DocumentLimits::default(),
    );
    let mut incoming = ExternalStyleSheets::default();
    incoming.insert_css(current.resources[1].key.clone(), "h1 { color: green }");
    let merged = merge_current_style_sheets(&document, &base, &existing, &incoming);

    assert_eq!(merged.len(), 2);
    assert!(merged.get(&original.resources[0].key).is_some());
    assert!(merged.get(&original.resources[1].key).is_none());
    assert!(merged.get(&current.resources[1].key).is_some());
}

#[test]
fn dynamic_stylesheet_merge_rekeys_a_replaced_link_by_url() {
    let base = Url::parse("https://example.test/page.html").expect("base URL");
    let mut document = Document::parse("<link rel=stylesheet href=a.css>");
    let original = plan_external_style_sheets(
        &document,
        &base,
        render_core::document::DocumentLimits::default(),
    );
    let mut existing = ExternalStyleSheets::default();
    existing.insert_css(original.resources[0].key.clone(), "h1 { color: red }");

    let old = original.resources[0].key.owner;
    let parent = document.dom().parent(old).expect("link has a parent");
    document
        .dom_mut()
        .remove_child(parent, old)
        .expect("old link detaches");
    let replacement = document.dom_mut().create_element("link");
    document
        .dom_mut()
        .set_attribute(replacement, "rel", "stylesheet")
        .expect("rel attribute");
    document
        .dom_mut()
        .set_attribute(replacement, "href", "a.css")
        .expect("href attribute");
    document
        .dom_mut()
        .append_child(parent, replacement)
        .expect("replacement link attaches");

    let current = plan_external_style_sheets(
        &document,
        &base,
        render_core::document::DocumentLimits::default(),
    );
    assert_ne!(current.resources[0].key.owner, old);
    let merged =
        merge_current_style_sheets(&document, &base, &existing, &ExternalStyleSheets::default());
    assert_eq!(merged.len(), 1);
    assert!(merged.get(&current.resources[0].key).is_some());
}

#[test]
fn saving_the_settings_proxy_validates_applies_and_persists() {
    let directory = std::env::temp_dir().join(format!(
        "render-browser-proxy-settings-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    let (mut app, tab) = headless_app_with("<p>placeholder</p>");
    app.proxy = crate::profile::ProfileProxy::open(Some(directory.clone()));
    app.proxy_ui = render_browser::settings::ProxyUiState::new(None);
    app.navigate_target(tab, NavigationTarget::Settings, HistoryMode::Current);
    let save_button = find_id(
        app.pages[&tab].page.document().dom(),
        render_browser::settings::SAVE_HTTP_PROXY_BUTTON_ID,
    );
    assert!(
        app.settings_action(tab, Some(save_button)).is_some(),
        "the trusted settings document exposes the save action"
    );

    let set_input = |app: &mut BrowserApp, value: &str| {
        let node = find_id(
            app.pages[&tab].page.document().dom(),
            render_browser::settings::HTTP_PROXY_INPUT_ID,
        );
        app.pages
            .get_mut(&tab)
            .expect("settings page")
            .page
            .document_mut()
            .dom_mut()
            .set_attribute(node, "value", value)
            .expect("proxy field accepts a value");
    };

    set_input(&mut app, "127.0.0.1:8899");
    app.save_http_proxy_setting(tab);
    assert_eq!(
        app.proxy_ui.address.as_deref(),
        Some("http://127.0.0.1:8899")
    );
    assert_eq!(
        app.proxy.setting(),
        Some(&crate::profile::ProxySetting::Address(
            "http://127.0.0.1:8899".to_owned()
        ))
    );
    assert!(
        directory.join("proxy.txt").is_file(),
        "the choice is persisted for the next launch"
    );

    // The saved value reaches the live transport: a request submitted after
    // the save must go through the proxy. The counting listener drops the
    // connection, so the fetch itself is expected to fail.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test proxy");
    let proxy_address = listener.local_addr().expect("proxy address");
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&proxy_hits);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    set_input(&mut app, &proxy_address.to_string());
    app.save_http_proxy_setting(tab);
    let request = FetchRequest::get(
        Url::parse("http://example.test/proxy-check").expect("proxied request URL"),
    );
    let _ = app
        .network
        .submit(request)
        .recv_timeout(Duration::from_secs(10));
    assert!(
        proxy_hits.load(Ordering::SeqCst) >= 1,
        "a request submitted after saving the setting goes through the proxy"
    );

    // A rejected save keeps the draft, shows an error, and leaves the previous
    // proxy in effect.
    set_input(&mut app, "socks5://127.0.0.1:1080");
    app.save_http_proxy_setting(tab);
    assert_eq!(app.proxy_ui.input, "socks5://127.0.0.1:1080");
    assert_eq!(
        app.proxy_ui.feedback.as_ref().map(|feedback| feedback.kind),
        Some(render_browser::settings::ProxyFeedbackKind::Error)
    );
    assert_eq!(
        app.proxy_ui.address.as_deref(),
        Some(format!("http://{proxy_address}").as_str())
    );

    // Empty input is the explicit direct mode, which must survive a restart
    // instead of silently inheriting an environment proxy.
    set_input(&mut app, "");
    app.save_http_proxy_setting(tab);
    assert_eq!(app.proxy_ui.address, None);
    assert!(app.proxy_ui.direct);
    assert_eq!(
        app.proxy.setting(),
        Some(&crate::profile::ProxySetting::Direct)
    );
    let reopened = crate::profile::ProfileProxy::open(Some(directory.clone()));
    assert_eq!(
        reopened.setting(),
        Some(&crate::profile::ProxySetting::Direct)
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_remote_document_cannot_copy_a_settings_action() {
    let (app, tab) = headless_app_with(
        "<button id=save-http-proxy data-render-action=save-http-proxy>save</button>",
    );
    let button = find_id(app.pages[&tab].page.document().dom(), "save-http-proxy");
    assert!(
        app.settings_action(tab, Some(button)).is_none(),
        "the action marker is inert outside the built-in settings target"
    );
}

/// A 200 `text/javascript` response for the plan's single external script.
fn script_response(
    plan: &render_browser::scripts::ScriptFetchPlan,
    body: &str,
) -> render_net::FetchResponse {
    let url = plan.resources[0].request.url.clone();
    render_net::FetchResponse {
        requested_url: url.clone(),
        final_url: url.clone(),
        redirect_chain: vec![url],
        redirects: Vec::new(),
        status: render_net::HttpStatus::from_u16(200),
        headers: Vec::new(),
        content_type: Some(render_net::ContentType {
            media_type: "text/javascript".to_owned(),
            charset: Some("utf-8".to_owned()),
        }),
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn prepared_scripts_mutate_the_persistent_page_document() {
    let mut page = PageState::new(PageSource {
            html: "<p id=message>before</p><script>var prefix = 'after';</script><script>document.getElementById('message').textContent = prefix;</script>".into(),
            title: "Scripts".into(),
            target: render_browser::navigation::NavigationTarget::Home,
        });
    let base_url = page.navigation.committed().target.history_url();
    let plan = plan_classic_scripts(
        page.page.document(),
        &base_url,
        ScriptDiscoveryLimits::default(),
    );
    let preparation = prepare_script_batch(
        page.page.document(),
        &plan,
        Vec::new(),
        &RuntimeLimits::default(),
    );

    let mut cookies = crate::profile::ProfileCookies::open(None);
    let mut changed = page.execute_script_batch(preparation, &mut cookies);
    // The batch's wall-clock budget may yield before every queued script has
    // run under load; the page pump finishes the remaining immediate work.
    while page.has_pending_script_work() {
        let (turn_changed, _) = page.run_page_turns();
        changed |= turn_changed;
    }
    assert!(changed);
    let dom = page.page.document().dom();
    let mut pending = vec![dom.document()];
    let message = loop {
        let node = pending.pop().expect("message element exists");
        if matches!(
            dom.node(node).map(render_core::dom::Node::kind),
            Some(NodeKind::Element(_))
        ) && dom.attribute(node, "id").expect("element lookup succeeds") == Some("message")
        {
            break node;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev());
    };
    let text = page
        .page
        .document()
        .dom()
        .children(message)
        .expect("children")[0];
    assert!(matches!(
        page.page
            .document()
            .dom()
            .node(text)
            .map(render_core::dom::Node::kind),
        Some(NodeKind::Text(value)) if value == "after"
    ));
}

#[test]
fn committed_page_target_is_visible_as_script_location() {
    let mut page = PageState::new(PageSource {
        html: "<!doctype html><p></p>".into(),
        title: "Location".into(),
        target: render_browser::navigation::NavigationTarget::Url(
            Url::parse("https://example.test/app/index.html?q=1#view").expect("page URL"),
        ),
    });
    page.page
        .queue_script("location.href;")
        .expect("script should queue");
    let turn = page
        .page
        .run_one_turn_reference()
        .expect("turn should run")
        .expect("script turn");
    assert_eq!(
        turn.executions[0]
            .result
            .as_ref()
            .expect("script should execute")
            .value,
        render_core::js::JsValue::String("https://example.test/app/index.html?q=1#view".into())
    );
}

#[test]
fn executed_bootstrap_script_exposes_inserted_external_script_to_follow_up_scan() {
    let mut page = PageState::new(PageSource {
            html: "<main id=host></main><script>const chunk = document.createElement('script'); chunk.setAttribute('src', 'assets/chunk.js'); document.getElementById('host').appendChild(chunk);</script>".into(),
            title: "Dynamic scripts".into(),
            target: render_browser::navigation::NavigationTarget::Url(
                Url::parse("https://example.test/app/index.html").expect("page URL"),
            ),
        });
    let base_url = page.navigation.committed().target.history_url();
    let initial = plan_classic_scripts(
        page.page.document(),
        &base_url,
        ScriptDiscoveryLimits::default(),
    );
    let started = initial.owners().collect::<HashSet<_>>();
    let preparation = prepare_script_batch(
        page.page.document(),
        &initial,
        Vec::new(),
        &RuntimeLimits::default(),
    );

    let mut cookies = crate::profile::ProfileCookies::open(None);
    assert!(page.execute_script_batch(preparation, &mut cookies));
    let follow_up = plan_unstarted_classic_scripts(
        page.page.document(),
        &base_url,
        ScriptDiscoveryLimits::default(),
        &started,
        true,
    );

    assert_eq!(follow_up.resources.len(), 1);
    assert_eq!(
        follow_up.resources[0].request.url.as_str(),
        "https://example.test/app/assets/chunk.js"
    );
}

#[test]
fn pending_navigation_keeps_committed_page_until_commit() {
    let mut navigation = PageNavigation::<()>::new(home_source());
    let pending_url = Url::parse("https://example.test/pending").expect("valid URL");
    navigation.begin(pending_url.clone(), ());

    assert_eq!(navigation.committed().title, HOME_TITLE);
    assert_eq!(
        navigation.committed().target,
        render_browser::navigation::NavigationTarget::Home
    );
    assert_eq!(navigation.pending_url(), Some(&pending_url));

    let committed_url = Url::parse("https://example.test/committed").expect("valid URL");
    navigation.commit(PageSource {
        html: "<title>Committed</title>".into(),
        title: "Committed".into(),
        target: render_browser::navigation::NavigationTarget::Url(committed_url.clone()),
    });

    assert_eq!(navigation.pending_url(), None);
    assert_eq!(navigation.committed().title, "Committed");
    assert_eq!(
        navigation.committed().target,
        render_browser::navigation::NavigationTarget::Url(committed_url)
    );
}

/// Minimal baidu-like search page: a form whose action is a document-relative
/// path, a named text input, hidden fields, and a submit button.
const SEARCH_PAGE_HTML: &str = "<!doctype html><html><body>\
     <form id='form' action='/s'>\
       <input type='hidden' name='ie' value='utf-8'>\
       <span id='wrap'><input id='kw' name='wd' value='' maxlength='255'></span>\
       <input type='submit' id='su' value='submit'>\
     </form></body></html>";

/// Baidu-like page whose visible search box is a script-driven replacement:
/// a wrapper with a textarea and a submit button outside any form, plus the
/// classic (unrendered) form as the page's hidden submission channel.
const CHAT_PAGE_HTML: &str = "<!doctype html><html><body>\
     <div id='chat'>\
       <textarea id='chat-textarea' rows='1'></textarea>\
       <button id='chat-submit'>search</button>\
     </div>\
     <form id='form' action='/s'>\
       <input type='hidden' name='ie' value='utf-8'>\
       <input id='kw' name='wd' value=''>\
       <input type='submit' id='su' value='submit'>\
     </form></body></html>";

fn find_id(dom: &Dom, id: &str) -> NodeId {
    let mut pending = vec![dom.document()];
    while let Some(node) = pending.pop() {
        if dom.attribute(node, "id").ok().flatten() == Some(id) {
            return node;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().copied());
    }
    panic!("element {id} should exist");
}

/// Builds a headless `BrowserApp` (no window, no render side effects) showing
/// `html` at a `file:` document URL so any submit navigation stays offline.
pub(super) fn headless_app_with(html: &str) -> (BrowserApp, TabId) {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let render_worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions::default(),
        |_job: RenderJob<PageRenderPayload>,
         _cancellation: &RenderCancellation|
         -> Result<PageRenderFrame, RenderFailure> { Err(RenderFailure::Cancelled) },
        || {},
    )
    .expect("render worker starts");
    headless_app_with_render_worker(html, render_worker, fonts)
}

/// Builds a headless `BrowserApp` driving `render_worker`, so a test can
/// observe the real submit/commit ordering without a window.
fn headless_app_with_render_worker(
    html: &str,
    render_worker: crate::render_worker::PageRenderWorker,
    fonts: Arc<SystemFontBackend>,
) -> (BrowserApp, TabId) {
    let network = NetworkWorker::start(HttpTransport::new(FetchConfig::default()))
        .expect("network worker starts");
    headless_app_with_render_worker_and_network(html, render_worker, fonts, network)
}

fn headless_app_with_render_worker_and_network(
    html: &str,
    render_worker: crate::render_worker::PageRenderWorker,
    fonts: Arc<SystemFontBackend>,
    network: NetworkWorker,
) -> (BrowserApp, TabId) {
    let url = Url::parse("file:///rENDER-test-fixtures/page.html").expect("test document URL");
    let source = PageSource {
        html: html.into(),
        title: "search".to_owned(),
        target: NavigationTarget::Url(url),
    };
    let tabs = TabModel::new(source.title.clone(), source.target.display_address());
    let active = tabs.active_id();
    let page = PageState::new(source);

    let mut app = BrowserApp {
        activity: render_browser::home::HomeActivity::default(),
        popup: None,
        tabs,
        closed_tabs: std::collections::VecDeque::new(),
        pages: HashMap::new(),
        page_turn_scheduler: crate::app::page_turn_scheduler::PageTurnScheduler::default(),
        fonts,
        render_worker,
        compositor_worker: None,
        network,
        http_cache: render_browser::cache::HttpCache::default(),
        cookies: crate::profile::ProfileCookies::open(None),
        storage: crate::profile::ProfileStorage::open(None),
        pending_fetches: Vec::new(),
        compiler: crate::app::compiler::ScriptCompiler::default(),
        image_decoder: crate::app::image_decoder::ImageDecoder::new(
            render_net::CompletionWake::default(),
        ),
        favicon_decoder: crate::app::favicon_worker::FaviconDecoder::new(
            render_net::CompletionWake::default(),
        ),
        last_image_decode_tab: None,
        disk_cache: None,
        pending_disk_clear: None,
        cache_clear_state: CacheClearUiState::Ready,
        proxy: crate::profile::ProfileProxy::open(None),
        proxy_ui: render_browser::settings::ProxyUiState::new(None),
        editor: AddressEditor::new("file:///rENDER-test-fixtures/page.html"),
        content_editor: None,
        clipboard: Box::new(TestClipboard::default()),
        window: None,
        context: None,
        presenter: render_browser::compositor::shared_presenter(),
        layout: None,
        frame: Vec::new(),
        cpu_frame_stale: false,
        pending_scroll_delta: 0.0,
        frame_size: WindowSize::new(800, 600),
        frame_damage: FrameDamage::default(),
        presentation_retry: crate::app::PresentationRetry::default(),
        theme: render_browser::chrome::ChromeTheme::Light,
        cursor: Point { x: 0.0, y: 0.0 },
        hot: HitTarget::Chrome,
        pressed: None,
        cursor_icon: winit::window::CursorIcon::Default,
        drag: None,
        tab_drag_paint: None,
        scrollbar_drag: None,
        scrollbar_hot: false,
        address_selecting: false,
        content_selecting: false,
        page_gesture: None,
        content_clicks: render_browser::chrome::AddressClickTracker::default(),
        address_menu: None,
        modifiers: winit::keyboard::ModifiersState::default(),
        title_bar_clicks: render_browser::chrome::TitleBarClickTracker::default(),
        address_clicks: render_browser::chrome::AddressClickTracker::default(),
        left_pointer_down: false,
        primary_press_on_content: false,
        other_pointer_buttons: 0,
        suppress_compat_mouse: false,
        native_mouse_document: None,
        native_primary_press: None,
        native_input: crate::app::native_input::NativeInput::default(),
        screenshot: None,
        stylesheet_errors: 0,
        stylesheet_warnings: 0,
        started_at: Instant::now(),
    };
    app.layout = Some(ChromeLayout::new(800, 600, 1.0, app.tabs.tabs()));
    app.pages.insert(active, page);
    (app, active)
}

fn headless_search_app() -> (BrowserApp, TabId, NodeId) {
    let (mut app, active) = headless_app_with(SEARCH_PAGE_HTML);
    let kw = {
        let page = app.pages.get(&active).expect("page");
        let dom = page.page.document().dom();
        find_id(dom, "kw")
    };
    let page = app.pages.get_mut(&active).expect("page");
    page.geometry.insert(
        kw.as_u64(),
        ElementRect {
            x: 200.0,
            y: 150.0,
            width: 400.0,
            height: 34.0,
        },
    );
    (app, active, kw)
}

/// Chat-shaped page with the wrapper, textarea, and submit button rendered;
/// the classic form deliberately has no geometry (it is unrendered).
fn headless_chat_app() -> (BrowserApp, TabId, NodeId, NodeId) {
    headless_chat_app_with_geometry(false)
}

/// `form_rendered` controls whether the classic form gets a geometry entry.
fn headless_chat_app_with_geometry(form_rendered: bool) -> (BrowserApp, TabId, NodeId, NodeId) {
    let (mut app, active) = headless_app_with(CHAT_PAGE_HTML);
    let (chat, textarea, button, form) = {
        let page = app.pages.get(&active).expect("page");
        let dom = page.page.document().dom();
        (
            find_id(dom, "chat"),
            find_id(dom, "chat-textarea"),
            find_id(dom, "chat-submit"),
            find_id(dom, "form"),
        )
    };
    let page = app.pages.get_mut(&active).expect("page");
    let geometry = &mut page.geometry;
    let mut insert = |node: NodeId, x: f32, y: f32, width: f32, height: f32| {
        geometry.insert(
            node.as_u64(),
            ElementRect {
                x,
                y,
                width,
                height,
            },
        );
    };
    insert(chat, 0.0, 0.0, 800.0, 100.0);
    insert(textarea, 10.0, 10.0, 700.0, 40.0);
    insert(button, 740.0, 30.0, 50.0, 40.0);
    if form_rendered {
        insert(form, 0.0, 200.0, 800.0, 50.0);
    }
    (app, active, textarea, button)
}

fn pressed_character(character: &str) -> RawKeyInput {
    crate::app::RawKeyInput {
        state: ElementState::Pressed,
        logical_key: Key::Character(character.into()),
        text: Some(character.to_owned()),
    }
}

fn pressed_named(key: NamedKey) -> RawKeyInput {
    crate::app::RawKeyInput {
        state: ElementState::Pressed,
        logical_key: Key::Named(key),
        text: None,
    }
}

fn browser_primary() -> ModifiersState {
    if cfg!(target_os = "macos") {
        ModifiersState::SUPER
    } else {
        ModifiersState::CONTROL
    }
}

#[test]
fn browser_shortcuts_focus_the_address_and_accept_ime_after_page_editing() {
    let (mut app, first, field) = headless_search_app();
    click_search_box(&mut app);
    app.handle_keyboard(&pressed_character("a"));
    app.modifiers = browser_primary();
    app.handle_keyboard(&pressed_character("l"));
    assert!(app.content_editor.is_none());
    assert!(app.editor.is_focused());
    app.modifiers = ModifiersState::empty();
    app.handle_keyboard(&pressed_character("b"));
    assert_eq!(app.editor.text(), "b");
    assert_eq!(committed_value(&app, first, field), "a");

    app.modifiers = browser_primary();
    app.handle_keyboard(&pressed_character("t"));
    assert_ne!(app.tabs.active_id(), first);
    assert!(app.editor.is_focused());
    assert_eq!(
        app.editor.selected_text(),
        Some(app.tabs.active().address.as_str())
    );
    app.modifiers = ModifiersState::empty();
    app.handle_address_ime_commit("搜索");
    assert_eq!(app.editor.text(), "搜索");
    app.modifiers = browser_primary();
    app.handle_keyboard(&pressed_character("w"));
    assert_eq!(app.tabs.active_id(), first);
    assert_eq!(app.editor.text(), PAGE_URL);
}

#[test]
fn reopen_tab_shortcut_uses_fresh_documents_and_original_positions() {
    use render_browser::model::TabIntent;
    let (mut app, first, _) = headless_search_app();
    click_search_box(&mut app);
    app.handle_keyboard(&pressed_character("s"));
    app.handle_tab_intent(TabIntent::New);
    let middle = app.tabs.active_id();
    app.navigate_target(middle, NavigationTarget::Settings, HistoryMode::Push);
    app.handle_tab_intent(TabIntent::New);
    let last = app.tabs.active_id();
    app.handle_tab_intent(TabIntent::Close(middle));
    app.handle_tab_intent(TabIntent::Close(first));
    assert_eq!(app.tabs.active_id(), last);

    app.modifiers = browser_primary() | ModifiersState::SHIFT | ModifiersState::ALT;
    app.handle_keyboard(&pressed_character("T"));
    assert_eq!(app.tabs.tabs().len(), 1);
    app.modifiers = browser_primary() | ModifiersState::SHIFT;
    app.handle_keyboard(&pressed_character("T"));
    let restored = app.tabs.active_id();
    assert_ne!(restored, first);
    assert_eq!(app.editor.text(), PAGE_URL);
    assert!(app.content_editor.is_none());
    assert_eq!(app.pages[&restored].history.len(), 1);
    assert_ne!(
        app.pages[&restored].navigation.committed().html.as_ref(),
        SEARCH_PAGE_HTML
    );

    app.handle_keyboard(&pressed_character("t"));
    let settings = app.tabs.active_id();
    assert_ne!(settings, middle);
    assert_eq!(app.editor.text(), "render://settings");
    assert_eq!(app.pages[&settings].history.len(), 1);
    assert_eq!(
        app.tabs.tabs().iter().map(|tab| tab.id).collect::<Vec<_>>(),
        [restored, settings, last]
    );
    app.handle_keyboard(&pressed_character("t"));
    assert_eq!(app.tabs.active_id(), settings);
    assert_eq!(app.tabs.tabs().len(), 3);
}

#[test]
fn reopen_tab_menu_skips_empty_history_and_restores_the_last_tab() {
    let (mut app, tab) = headless_app_with("<p>one");
    install_pointer_fixture(&mut app, tab, 1.0);
    let serial = app.pages[&tab].document_serial;
    for empty in [true, false] {
        app.modifiers = ModifiersState::ALT;
        app.handle_keyboard(&pressed_character("f"));
        app.modifiers = ModifiersState::empty();
        for _ in 0..3 {
            app.handle_keyboard(&pressed_named(NamedKey::ArrowDown));
        }
        app.handle_keyboard(&pressed_named(NamedKey::Enter));
        if empty {
            // With no closed tabs and no history the third enabled row reloads.
            assert_ne!(app.pages[&tab].document_serial, serial);
            app.modifiers = browser_primary();
            app.handle_keyboard(&pressed_character("w"));
        }
    }
    assert!(app.popup.is_none());
    assert!(app.closed_tabs.is_empty());
    assert_ne!(app.tabs.active_id(), tab);
    assert_eq!(app.editor.text(), PAGE_URL);
}

#[test]
fn reopen_tab_keeps_bounded_routes_and_skips_credentials_or_inline_data() {
    use render_browser::model::TabIntent;
    let (mut app, _) = headless_app_with("<p>start");
    let mut close = |address: &str| {
        let tab = app.tabs.active_id();
        app.pages.get_mut(&tab).unwrap().navigation.committed.target =
            NavigationTarget::Url(Url::parse(address).unwrap());
        app.handle_tab_intent(TabIntent::Close(tab));
    };
    for i in 0..18 {
        close(&format!("https://example.test/app?q={i}#route"));
    }
    close("https://user:password@example.test/private");
    close("data:text/plain,secret");
    assert_eq!(app.closed_tabs.len(), 16);
    assert_eq!(
        app.closed_tabs.front().unwrap().1.display_address(),
        "https://example.test/app?q=2#route"
    );
    assert_eq!(
        app.closed_tabs.back().unwrap().1.display_address(),
        "https://example.test/app?q=17#route"
    );
}

#[test]
fn browser_shortcuts_cycle_wrap_and_select_by_display_position() {
    let (mut app, first) = headless_app_with("<p>first");
    app.modifiers = browser_primary();
    app.handle_keyboard(&pressed_character("t"));
    let second = app.tabs.active_id();
    app.handle_keyboard(&pressed_character("t"));
    let last = app.tabs.active_id();
    app.modifiers = ModifiersState::CONTROL;
    app.handle_keyboard(&pressed_named(NamedKey::Tab));
    assert_eq!(app.tabs.active_id(), first);
    app.modifiers |= ModifiersState::SHIFT;
    app.handle_keyboard(&pressed_named(NamedKey::Tab));
    assert_eq!(app.tabs.active_id(), last);
    app.modifiers = browser_primary();
    for (key, expected) in [("1", first), ("2", second), ("8", second), ("9", last)] {
        app.handle_keyboard(&pressed_character(key));
        assert_eq!(app.tabs.active_id(), expected);
        assert_eq!(app.editor.text(), app.tabs.active().address);
    }
}

#[test]
fn browser_shortcuts_use_the_same_history_and_reload_as_the_toolbar() {
    let (mut app, tab) =
        headless_app_with("<script>history.pushState(null, '', '/app/next');</script>");
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);
    let serial = app.pages[&tab].document_serial;
    app.modifiers = ModifiersState::ALT;
    app.handle_keyboard(&pressed_named(NamedKey::ArrowLeft));
    assert_eq!(app.editor.text(), PAGE_URL);
    app.handle_keyboard(&pressed_named(NamedKey::ArrowRight));
    assert_eq!(app.editor.text(), "file:///app/next");
    assert_eq!(app.pages[&tab].document_serial, serial);

    app.navigate_target(tab, NavigationTarget::Home, HistoryMode::Push);
    let len = app.pages[&tab].history.len();
    for (modifiers, key) in [
        (browser_primary(), pressed_character("r")),
        (ModifiersState::empty(), pressed_named(NamedKey::F5)),
    ] {
        let serial = app.pages[&tab].document_serial;
        app.modifiers = modifiers;
        app.handle_keyboard(&key);
        assert_ne!(app.pages[&tab].document_serial, serial);
        assert_eq!(app.pages[&tab].history.len(), len);
        assert_eq!(
            app.pages[&tab].navigation.committed().target,
            NavigationTarget::Home
        );
    }
}

#[test]
fn browser_shortcuts_preempt_deferred_page_input_but_ignore_altgr_and_release() {
    let (mut app, first) = native_button_fixture();
    app.modifiers = browser_primary() | ModifiersState::ALT;
    app.handle_keyboard(&pressed_character("t"));
    app.modifiers = browser_primary();
    let mut release = pressed_character("t");
    release.state = ElementState::Released;
    app.handle_keyboard(&release);
    assert_eq!(app.tabs.tabs().len(), 1);
    app.handle_keyboard(&pressed_character("t"));
    let second = app.tabs.active_id();
    app.handle_keyboard(&pressed_character("1"));
    assert_eq!(app.tabs.active_id(), first);
    for _ in 0..40 {
        app.pages
            .get_mut(&first)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    app.handle_pointer_release();
    assert!(app.native_input.pending());
    app.modifiers = ModifiersState::CONTROL;
    app.handle_keyboard(&pressed_named(NamedKey::Tab));
    assert_eq!(app.tabs.active_id(), second);
    assert!(!app.native_input.pending());
    assert!(app.pages[&first].native_input_task.is_none());
}

fn committed_value(app: &BrowserApp, tab: TabId, node: NodeId) -> String {
    app.content_text_input_value(tab, node).unwrap_or_default()
}

fn click_content_at(app: &mut BrowserApp, x: f32, document_y: f32) {
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    app.cursor = Point {
        x,
        y: chrome_height as f32 + document_y,
    };
    app.handle_content_press();
}

fn click_search_box(app: &mut BrowserApp) {
    click_content_at(app, 400.0, 167.0);
}

/// Render the tab's current DOM through the reference layout path and install
/// its fragment tree, so page selection has a layout snapshot without a
/// window or a completed worker frame.
fn install_page_fragments(app: &mut BrowserApp, tab: TabId) {
    install_page_fragments_at_scale(app, tab, 1.0);
}

#[allow(clippy::cast_precision_loss)]
fn install_page_fragments_at_scale(app: &mut BrowserApp, tab: TabId, scale: f32) {
    let size = WindowSize::new(800, 600);
    let layout = ChromeLayout::new(size.width, size.height, scale, app.tabs.tabs());
    let chrome_height = layout.chrome_height;
    app.layout = Some(layout);
    let viewport = css_content_viewport(size, chrome_height, scale);
    let css_viewport = render_core::layout::PhysicalSize {
        width: viewport.width as f32,
        height: viewport.height as f32,
    };
    let output = {
        let page = app.pages.get(&tab).expect("page");
        page.page
            .document()
            .clone()
            .render_reference(DocumentRenderOptions {
                layout: render_core::layout::LayoutOptions {
                    viewport: css_viewport,
                    ..render_core::layout::LayoutOptions::default()
                },
                ..DocumentRenderOptions::default()
            })
    };
    let content_height = output.layout.fragments.scrollable_content_size.height;
    let viewport_height = output.layout.fragments.viewport.height;
    let revision = output.revision.as_u64();
    let geometry = crate::frame::geometry_from_layout(&output.layout.fragments);
    let page = app.pages.get_mut(&tab).expect("page");
    page.fragments = Some(Arc::new(output.layout.fragments));
    page.geometry = geometry;
    page.dom_revision = revision;
    page.scroll.update_metrics(content_height, viewport_height);
}

fn text_fragment_rect(app: &BrowserApp, tab: TabId, id: &str) -> PhysicalRect {
    let page = app.pages.get(&tab).expect("page");
    let dom = page.page.document().dom();
    let root = find_id(dom, id);
    let mut pending = vec![root];
    let mut text = None;
    while let Some(node) = pending.pop() {
        if matches!(
            dom.node(node).map(render_core::dom::Node::kind),
            Some(NodeKind::Text(_))
        ) {
            text = Some(node);
            break;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().copied());
    }
    let text = text.unwrap_or_else(|| panic!("#{id} should contain a text node"));
    page.fragments
        .as_ref()
        .expect("fragments installed")
        .iter()
        .find_map(|fragment| {
            (fragment.source == Some(text) && matches!(fragment.kind, FragmentKind::Text(_)))
                .then_some(fragment.rect)
        })
        .unwrap_or_else(|| panic!("text fragment for #{id} should exist"))
}

fn press_page_at(app: &mut BrowserApp, x: f32, document_y: f32) {
    click_content_at(app, x, document_y);
    app.left_pointer_down = true;
}

fn move_page_to(app: &mut BrowserApp, x: f32, document_y: f32) {
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(
        f64::from(x),
        f64::from(chrome_height) + f64::from(document_y),
    ));
}

fn drag_page_between(app: &mut BrowserApp, from: (f32, f32), to: (f32, f32)) {
    press_page_at(app, from.0, from.1);
    move_page_to(app, to.0, to.1);
    app.handle_pointer_release();
}

const SELECTION_PAGE_HTML: &str = "<!doctype html><style>html,body{margin:0;padding:0}\
    p{margin:0;padding:0}</style><body><div style='height:120px'></div>\
    <p id=one>alpha beta</p><p id=two>gamma delta</p><div style='height:800px'></div>\
    </body></html>";

#[test]
fn clicking_the_search_box_focuses_it_and_typing_renders_the_value() {
    let (mut app, tab, kw) = headless_search_app();
    assert!(app.content_editor.is_none());
    click_search_box(&mut app);

    let content = app.content_editor.as_ref().expect("box gains focus");
    assert_eq!(content.tab, tab);
    assert_eq!(content.node, kw);

    // A keystroke must both commit the value and schedule a page render; the
    // committed mutation happens before the page-turn revision baseline, so
    // the render has to be scheduled unconditionally.
    app.handle_keyboard(&pressed_character("a"));
    assert_eq!(committed_value(&app, tab, kw), "a");
    let page = app.pages.get(&tab).expect("page stays open");
    assert!(
        page.expected_render.is_some(),
        "typing must schedule a page render"
    );

    // Backspace removes the character and fires the same pipeline.
    app.handle_keyboard(&pressed_named(NamedKey::Backspace));
    assert_eq!(committed_value(&app, tab, kw), "");

    // Enter on the empty box submits the form through the GET pipeline.
    let history_before = app.pages.get(&tab).expect("page").history.len();
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    let page = app.pages.get(&tab).expect("page stays open");
    assert!(
        page.history.len() > history_before,
        "Enter must push a history entry for the form submission"
    );
    assert!(app.content_editor.is_none());
}

fn install_pointer_fixture(app: &mut BrowserApp, tab: TabId, scale: f32) {
    let size = WindowSize::new(800, 600);
    let layout = ChromeLayout::new(size.width, size.height, scale, app.tabs.tabs());
    let viewport = css_content_viewport(size, layout.chrome_height, scale);
    app.layout = Some(layout);
    let page = app.pages.get_mut(&tab).unwrap();
    let output = page
        .page
        .document()
        .render_reference(DocumentRenderOptions {
            layout: render_core::layout::LayoutOptions {
                viewport: render_core::layout::PhysicalSize {
                    width: viewport.width as f32,
                    height: viewport.height as f32,
                },
                ..Default::default()
            },
            ..Default::default()
        });
    page.geometry = crate::frame::geometry_from_layout(&output.layout.fragments);
    page.scroll.update_metrics(
        output.layout.fragments.scrollable_content_size.height,
        output.layout.fragments.viewport.height,
    );
    page.fragments = Some(Arc::new(output.layout.fragments));
    page.display_list = Some(Arc::new(output.display.list));
    page.computed_styles = output.styles;
}

fn drain_native_test(app: &mut BrowserApp) {
    for _ in 0..128 {
        if !app.native_input.pending() {
            return;
        }
        app.pump_native_input(2);
    }
    assert!(
        !app.native_input.pending(),
        "native task continuation did not settle"
    );
}

fn pointer_log(app: &mut BrowserApp, tab: TabId, clear: bool) -> String {
    drain_native_test(app);
    let page = app.pages.get_mut(&tab).unwrap();
    let _ = page.run_page_turns();
    let dom = page.page.document().dom();
    let root = find_id(dom, "log");
    let value = dom
        .attribute(root, "data-events")
        .unwrap_or_default()
        .unwrap_or("")
        .to_owned();
    if clear {
        page.page
            .queue_script(
                "events=[]; document.getElementById('log').setAttribute('data-events','')",
            )
            .unwrap();
        let _ = page.run_page_turns();
    }
    value
}

#[test]
fn native_mouse_motion_queues_typed_pairs_with_scaled_and_scrolled_coordinates() {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}#space{height:120px}#outer{width:200px;height:200px;background:#eee}#child{width:100px;height:100px;background:#abc}#tail{height:800px}</style><div id=space></div><div id=outer><div id=child></div></div><div id=tail></div>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 2.0);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script(r"
        var events=[];
        function record(e) {
            events.push([e.type,e.target.id,e.currentTarget.id,e instanceof MouseEvent,e instanceof PointerEvent,e.isTrusted,e.bubbles,e.composed,e.cancelable,e.clientX,e.clientY,e.pageX,e.pageY,e.x,e.y,e.offsetX,e.offsetY,e.button,e.buttons,e.shiftKey,e.pointerType||'-',e.pressure===undefined?'-':e.pressure,e.view===window].join(':'));
            document.getElementById('log').setAttribute('data-events',events.join('|'));
        }
        document.getElementById('outer').addEventListener('pointermove',record);
        document.getElementById('outer').addEventListener('mousemove',record);
    ").unwrap();
    let _ = page.run_page_turns();
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.modifiers = ModifiersState::SHIFT;
    app.handle_cursor_move(PhysicalPosition::new(40.0, f64::from(chrome) + 280.0));
    let events = pointer_log(&mut app, tab, true);
    assert_eq!(
        events,
        "pointermove:child:outer:true:true:true:true:true:true:20:140:20:140:20:140:20:20:-1:0:true:mouse:0:true|mousemove:child:outer:true:false:true:true:true:true:20:140:20:140:20:140:20:20:0:0:true:-:-:true"
    );

    // The same document point after scrolling is a different client point.
    // A real held secondary button is reflected in both events; PointerEvent
    // move has button=-1 even while MouseEvent reports the right button.
    let page = app.pages.get_mut(&tab).unwrap();
    assert!(page.scroll.scroll_by(100.0));
    app.update_other_pointer_button(winit::event::MouseButton::Right, ElementState::Pressed);
    app.dispatch_native_button_transition(2, 0);
    app.handle_cursor_move(PhysicalPosition::new(40.0, f64::from(chrome) + 80.0));
    let events = pointer_log(&mut app, tab, true);
    assert_eq!(
        events,
        "pointermove:child:outer:true:true:true:true:true:true:20:40:20:140:20:40:20:20:-1:2:true:mouse:0.5:true|mousemove:child:outer:true:false:true:true:true:true:20:40:20:140:20:40:20:20:2:2:true:-:-:true"
    );
    app.update_other_pointer_button(winit::event::MouseButton::Right, ElementState::Released);
    app.dispatch_native_button_transition(2, 2);

    // Browser chrome and a chrome-originated drag never leak mouse events to
    // the page, even while crossing its visible rectangle.
    app.handle_cursor_move(PhysicalPosition::new(5.0, 5.0));
    assert_eq!(pointer_log(&mut app, tab, true), "");
    app.left_pointer_down = true;
    app.primary_press_on_content = false;
    app.handle_cursor_move(PhysicalPosition::new(40.0, f64::from(chrome) + 80.0));
    assert_eq!(pointer_log(&mut app, tab, false), "");
}

fn native_button_fixture() -> (BrowserApp, TabId) {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}#space{height:120px}#outer{width:200px;height:200px;background:#eee}#child{display:block;width:100px;height:100px;background:#abc}#tail{height:800px}</style><div id=space></div><div id=outer><button id=child></button></div><div id=tail></div>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 2.0);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script(r"
        var events=[], cancelPointer=false, cancelMouse=false, cancelClick=false;
        function record(e) {
            events.push([e.type,e.target.id,e.currentTarget.id,e instanceof MouseEvent,e instanceof PointerEvent,e.isTrusted,e.bubbles,e.composed,e.cancelable,e.clientX,e.clientY,e.pageX,e.pageY,e.button,e.buttons,e.shiftKey,e.pointerType||'-',e.pressure===undefined?'-':e.pressure,e.view===window].join(':'));
            document.getElementById('log').setAttribute('data-events',events.join('|'));
            if ((e.type==='pointerdown'&&cancelPointer)||(e.type==='mousedown'&&cancelMouse)||(e.type==='click'&&cancelClick)) e.preventDefault();
        }
        var types=['pointerdown','mousedown','pointermove','mousemove','pointerup','mouseup','click'];
        for(var i=0;i<types.length;i++) document.getElementById('outer').addEventListener(types[i],record);
    ").unwrap();
    let _ = page.run_page_turns();
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.modifiers = ModifiersState::SHIFT;
    app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.0);
    app.handle_cursor_move(PhysicalPosition::new(40.0, f64::from(chrome) + 80.0));
    pointer_log(&mut app, tab, true);
    (app, tab)
}

fn native_primary_press(app: &mut BrowserApp) {
    let before = app.native_buttons();
    app.left_pointer_down = true;
    app.begin_native_content_press(before);
}

#[test]
fn native_mouse_button_press_releases_before_typed_click() {
    let (mut app, tab) = native_button_fixture();
    native_primary_press(&mut app);
    let down = pointer_log(&mut app, tab, true);
    assert_eq!(
        down,
        "pointerdown:child:outer:true:true:true:true:true:true:20:40:20:140:0:1:true:mouse:0.5:true|mousedown:child:outer:true:false:true:true:true:true:20:40:20:140:0:1:true:-:-:true"
    );
    app.handle_pointer_release();
    let up = pointer_log(&mut app, tab, false);
    assert_eq!(
        up,
        "pointerup:child:outer:true:true:true:true:true:true:20:40:20:140:0:0:true:mouse:0:true|mouseup:child:outer:true:false:true:true:true:true:20:40:20:140:0:0:true:-:-:true|click:child:outer:true:true:true:true:true:true:20:40:20:140:0:0:true:mouse:0:true"
    );
}

fn native_click_count_fixture() -> (BrowserApp, TabId) {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}button{display:block;width:200px;height:42px}p{width:400px}input{width:24px;height:24px}a{display:block;width:180px;height:42px}</style><button id=button>Increment action</button><p id=plain>alpha beta gamma delta</p><input id=check type=checkbox><a id=link href='/next'>Link reference</a>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 1.0);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script(r"
        var events=[];
        function record(e) {
            events.push([e.type,e.target.id,e.detail===undefined?'-':e.detail,e.isTrusted,e instanceof MouseEvent,e instanceof PointerEvent,e.shiftKey===true].join(':'));
            if(e.type==='click'&&e.target.id==='link') e.preventDefault();
        }
        for (const type of ['pointerdown','mousedown','pointerup','mouseup','click','dblclick','input','change']) document.addEventListener(type,record);
    ").unwrap();
    let _ = page.run_page_turns();
    (app, tab)
}

fn native_click_count_log(app: &mut BrowserApp, tab: TabId, clear: bool) -> String {
    drain_native_test(app);
    let page = app.pages.get_mut(&tab).unwrap();
    // The event listener only records an array. Read it after the gesture:
    // mutating a diagnostic attribute during input would invalidate this
    // static unit fixture's layout snapshot before the next selection hit.
    page.page
        .queue_script("document.getElementById('log').setAttribute('data-events',events.join('|'))")
        .unwrap();
    let _ = page.run_page_turns();
    let result = pointer_log(app, tab, clear);
    install_pointer_fixture(app, tab, 1.0);
    result
}

fn native_click_at(app: &mut BrowserApp, at_ms: u64, x: f32, y: f32) {
    move_page_to(app, x, y);
    // A controlled monotonic press timestamp makes the unit event sequence
    // deterministic under CI contention; independent native input tests use
    // actual host time instead.
    app.started_at = Instant::now()
        .checked_sub(Duration::from_millis(at_ms))
        .expect("test clock");
    native_primary_press(app);
    app.handle_pointer_release();
    drain_native_test(app);
}

#[test]
fn native_double_click_on_selectable_button_text_keeps_both_clicks_and_dblclick() {
    let (mut app, tab) = native_click_count_fixture();
    let rect = text_fragment_rect(&app, tab, "button");
    let x = rect.origin.x + rect.size.width / 2.0;
    let y = rect.origin.y + rect.size.height / 2.0;
    native_click_at(&mut app, 10, x, y);
    native_click_at(&mut app, 120, x, y);
    assert_eq!(
        native_click_count_log(&mut app, tab, true),
        "pointerdown:button:0:true:true:true:false|mousedown:button:1:true:true:false:false|pointerup:button:0:true:true:true:false|mouseup:button:1:true:true:false:false|click:button:1:true:true:true:false|pointerdown:button:0:true:true:true:false|mousedown:button:2:true:true:false:false|pointerup:button:0:true:true:true:false|mouseup:button:2:true:true:false:false|click:button:2:true:true:true:false|dblclick:button:2:true:true:false:false"
    );
    native_click_at(&mut app, 220, x, y);
    let third = native_click_count_log(&mut app, tab, true);
    assert!(
        third.contains("click:button:3:true:true:true:false"),
        "{third}"
    );
    assert!(!third.contains("dblclick"), "{third}");
    native_click_at(&mut app, 800, x, y);
    assert!(native_click_count_log(&mut app, tab, true).contains("click:button:1:"));
    native_click_at(&mut app, 900, x + 10.0, y);
    assert!(native_click_count_log(&mut app, tab, false).contains("click:button:1:"));
}

#[test]
fn native_word_selection_and_shift_extension_do_not_suppress_dom_clicks() {
    let (mut app, tab) = native_click_count_fixture();
    let rect = text_fragment_rect(&app, tab, "plain");
    let y = rect.origin.y + rect.size.height / 2.0;
    // First locate the actual beta word using the existing reference selection
    // hit test. A fractional text-fragment coordinate can land on whitespace.
    let x = (0..=20_u16)
        .map(|step| rect.origin.x + rect.size.width * f32::from(step) / 20.0)
        .find(|&x| {
            app.content_clicks.reset();
            click_content_at(&mut app, x, y);
            app.handle_pointer_release();
            click_content_at(&mut app, x, y);
            app.handle_pointer_release();
            app.pages.get(&tab).unwrap().page_selection_text() == "beta"
        })
        .expect("reference selection locates beta");
    app.content_clicks.reset();
    let _ = native_click_count_log(&mut app, tab, true);
    native_click_at(&mut app, 10, x, y);
    native_click_at(&mut app, 120, x, y);
    assert_eq!(app.pages.get(&tab).unwrap().page_selection_text(), "beta");
    let log = native_click_count_log(&mut app, tab, true);
    assert!(
        log.contains("click:plain:1:")
            && log.contains("click:plain:2:")
            && log.contains("dblclick:plain:2:"),
        "{log}"
    );
    native_click_at(&mut app, 800, rect.origin.x + 2.0, y);
    app.modifiers = ModifiersState::SHIFT;
    native_click_at(&mut app, 900, rect.right() - 2.0, y);
    assert_ne!(app.pages.get(&tab).unwrap().page_selection_text(), "");
    let log = native_click_count_log(&mut app, tab, true);
    assert!(log.contains("click:plain:1:true:true:true:true"), "{log}");
    app.modifiers = ModifiersState::empty();
    move_page_to(&mut app, rect.origin.x + 2.0, y);
    app.started_at = Instant::now()
        .checked_sub(Duration::from_millis(1600))
        .expect("test clock");
    native_primary_press(&mut app);
    move_page_to(&mut app, rect.right() - 2.0, y);
    app.handle_pointer_release();
    let log = native_click_count_log(&mut app, tab, true);
    assert!(
        !log.contains("|click:") && !log.contains("dblclick"),
        "drag policy changed: {log}"
    );
    native_click_at(&mut app, 1700, rect.right() - 2.0, y);
    assert!(native_click_count_log(&mut app, tab, false).contains("click:plain:1:"));
}

#[test]
fn native_double_click_checkbox_events_and_canceled_link_are_not_duplicated() {
    let (mut app, tab) = native_click_count_fixture();
    let check = find_id(app.pages.get(&tab).unwrap().page.document().dom(), "check");
    let rect = app
        .pages
        .get(&tab)
        .unwrap()
        .geometry
        .get(&check.as_u64())
        .expect("checkbox geometry");
    let x = rect.x + rect.width / 2.0;
    let y = rect.y + rect.height / 2.0;
    native_click_at(&mut app, 10, x, y);
    native_click_at(&mut app, 120, x, y);
    let log = native_click_count_log(&mut app, tab, true);
    assert!(
        log.contains("click:check:1:")
            && log.contains("click:check:2:")
            && log.contains("dblclick:check:2:"),
        "{log}"
    );
    // Checkbox checkedness/activation is a separate unimplemented HTML
    // behavior on the current baseline (no input/change events or toggle).
    // This test is only for the generic physical event sequence.
    assert_eq!(
        log.split('|')
            .filter(|event| event.starts_with("click:check:"))
            .count(),
        2,
        "{log}"
    );
    assert_eq!(
        log.split('|')
            .filter(|event| event.starts_with("dblclick:check:"))
            .count(),
        1,
        "{log}"
    );
    let rect = text_fragment_rect(&app, tab, "link");
    let x = rect.origin.x + rect.size.width / 2.0;
    let y = rect.origin.y + rect.size.height / 2.0;
    // Changing target resets click count even within time window.
    native_click_at(&mut app, 220, x, y);
    native_click_at(&mut app, 320, x, y);
    let log = native_click_count_log(&mut app, tab, false);
    assert!(
        log.contains("click:link:1:")
            && log.contains("click:link:2:")
            && log.contains("dblclick:link:2:"),
        "{log}"
    );
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
}

#[test]
fn native_canceled_pointerdown_suppresses_compatibility_mouse_but_not_click() {
    let (mut app, tab) = native_button_fixture();
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("cancelPointer=true").unwrap();
    let _ = page.run_page_turns();
    native_primary_press(&mut app);
    assert!(app.suppress_compat_mouse);
    assert!(app.pages.get(&tab).unwrap().interaction.focused.is_none());
    app.handle_cursor_move(PhysicalPosition::new(
        42.0,
        f64::from(app.layout.as_ref().unwrap().chrome_height) + 80.0,
    ));
    app.handle_pointer_release();
    assert!(!app.suppress_compat_mouse);
    let log = pointer_log(&mut app, tab, true);
    let names: Vec<_> = log
        .split('|')
        .map(|e| e.split(':').next().unwrap())
        .collect();
    assert_eq!(names, ["pointerdown", "pointermove", "pointerup", "click"]);
    // Canceling mousedown prevents the native focus action, but does not
    // suppress subsequent mouseup/click and does not alter pointer state.
    let page = app.pages.get_mut(&tab).unwrap();
    page.page
        .queue_script("cancelPointer=false;cancelMouse=true")
        .unwrap();
    let _ = page.run_page_turns();
    native_primary_press(&mut app);
    assert!(!app.suppress_compat_mouse);
    assert!(app.pages.get(&tab).unwrap().interaction.focused.is_none());
    app.handle_pointer_release();
    let log = pointer_log(&mut app, tab, false);
    let names: Vec<_> = log
        .split('|')
        .map(|e| e.split(':').next().unwrap())
        .collect();
    assert_eq!(
        names,
        ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]
    );
}

#[test]
fn native_chord_changes_are_pointer_moves_and_mouse_button_transitions() {
    let (mut app, tab) = native_button_fixture();
    native_primary_press(&mut app);
    app.update_other_pointer_button(winit::event::MouseButton::Right, ElementState::Pressed);
    app.dispatch_native_button_transition(2, 1);
    app.update_other_pointer_button(winit::event::MouseButton::Right, ElementState::Released);
    app.dispatch_native_button_transition(2, 3);
    app.handle_pointer_release();
    let log = pointer_log(&mut app, tab, false);
    let states: Vec<_> = log
        .split('|')
        .map(|e| {
            let parts: Vec<_> = e.split(':').collect();
            (parts[0], parts[13], parts[14])
        })
        .collect();
    assert_eq!(
        states,
        [
            ("pointerdown", "0", "1"),
            ("mousedown", "0", "1"),
            ("pointermove", "2", "3"),
            ("mousedown", "2", "3"),
            ("pointermove", "2", "1"),
            ("mouseup", "2", "1"),
            ("pointerup", "0", "0"),
            ("mouseup", "0", "0"),
            ("click", "0", "0")
        ]
    );
}

#[test]
fn native_menu_copy_and_contextmenu_cancellation() {
    use winit::event::MouseButton;
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_pointer_fixture(&mut app, tab, 1.0);
    let first = text_fragment_rect(&app, tab, "one");
    let second = text_fragment_rect(&app, tab, "two");
    drag_page_between(
        &mut app,
        (
            first.origin.x + 2.0,
            first.origin.y + first.size.height / 2.0,
        ),
        (
            second.origin.x + second.size.width - 2.0,
            second.origin.y + second.size.height / 2.0,
        ),
    );
    let selected = app.pages[&tab].page_selection_text();
    assert!(selected.contains("beta"));
    let right_click = |app: &mut BrowserApp| {
        app.hot = HitTarget::Content;
        app.handle_other_pointer_button(MouseButton::Right, ElementState::Pressed);
        app.handle_other_pointer_button(MouseButton::Right, ElementState::Released);
        drain_native_test(app);
    };
    right_click(&mut app);
    assert!(app.popup.is_some());
    app.handle_keyboard(&pressed_named(NamedKey::ArrowDown));
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    assert!(app.popup.is_none());
    assert_eq!(
        app.clipboard.read_text().as_deref(),
        Some(selected.as_str())
    );
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("document.addEventListener('contextmenu', function(e){if(e.isTrusted && e.button === 2 && e instanceof PointerEvent)e.preventDefault()})").unwrap();
    let _ = page.run_page_turns();
    right_click(&mut app);
    assert!(app.popup.is_none());
}

#[test]
fn native_menu_keyboard_opens_settings_and_escape_dismisses() {
    let (mut app, tab) = headless_app_with("<p>hello</p>");
    install_pointer_fixture(&mut app, tab, 1.0);
    app.modifiers = ModifiersState::ALT;
    app.handle_keyboard(&pressed_character("f"));
    app.modifiers = ModifiersState::empty();
    assert!(app.popup.is_some());
    app.handle_keyboard(&pressed_named(NamedKey::Escape));
    assert!(app.popup.is_none());
    app.modifiers = ModifiersState::ALT;
    app.handle_keyboard(&pressed_character("f"));
    app.modifiers = ModifiersState::empty();
    app.handle_keyboard(&pressed_named(NamedKey::ArrowUp));
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    assert_eq!(
        app.pages[&tab].navigation.committed().target,
        NavigationTarget::Settings
    );
}

#[test]
fn native_transparent_link_card_receives_click_unless_a_painted_overlay_covers_it() {
    for covered in [false, true] {
        let overlay = if covered {
            "<div style='position:absolute;left:0;top:0;width:120px;height:80px;background:red;z-index:2'></div>"
        } else {
            ""
        };
        let html = format!(
            "<!doctype html><style>body{{margin:0}}main{{background:#eee;width:120px;height:80px}}a{{display:block;width:100px;height:80px}}</style><main><a href='https://127.0.0.1:1/item' target='_blank'>Title</a></main>{overlay}"
        );
        let (mut app, tab) = headless_app_with(&html);
        install_pointer_fixture(&mut app, tab, 1.0);
        let chrome = app.layout.as_ref().unwrap().chrome_height;
        app.handle_cursor_move(PhysicalPosition::new(60.0, f64::from(chrome) + 60.0));
        native_primary_press(&mut app);
        app.handle_pointer_release();
        drain_native_test(&mut app);
        assert_eq!(app.tabs.tabs().len(), if covered { 1 } else { 2 });
    }
}

#[test]
fn pointer_bands_match_full_scan_for_negative_tall_and_boundary_boxes() {
    let (mut app, tab) = headless_app_with("<p>test</p>");
    let page = app.pages.get_mut(&tab).unwrap();
    for n in 0..500_u16 {
        page.geometry.insert(
            u64::from(n),
            render_core::js::ElementRect {
                x: 0.0,
                y: f32::from(n) * 16.0 - 512.0,
                width: 32.0,
                height: if n % 31 == 0 { 5000.0 } else { 128.0 },
            },
        );
    }
    for y in [-512.0, -127.0, 0.0, 127.9, 128.0, 5000.0, 20000.0] {
        let mut hits: Vec<_> = page
            .boxes_at(render_core::layout::PhysicalPoint { x: 1.0, y })
            .map(|(id, _)| id)
            .collect();
        hits.sort_unstable();
        let expected: Vec<_> = page
            .geometry
            .iter()
            .filter_map(|(&id, rect)| (y >= rect.y && y < rect.y + rect.height).then_some(id))
            .collect();
        assert_eq!(hits, expected);
    }
}

#[test]
fn native_article_links_open_in_a_separate_tab_only_on_activation() {
    for script in [false, true] {
        let html = "<!doctype html><base href='http://127.0.0.1:1/posts/'><style>html,body{margin:0}a{display:block;width:160px;height:80px;background:#abc}</style><a target=_BLANK href=article><strong>Read article</strong></a>";
        let (mut app, tab) = headless_app_with(html);
        install_pointer_fixture(&mut app, tab, 1.0);
        if script {
            let page = app.pages.get_mut(&tab).unwrap();
            page.page.queue_script("window.open('auto'); document.addEventListener('click', function(e){e.preventDefault(); window.open('via-script', '_blank'); window.open('duplicate')})").unwrap();
            let _ = page.run_page_turns();
            app.drain_script_navigations(tab);
            assert_eq!(app.tabs.tabs().len(), 1);
        }
        let chrome = app.layout.as_ref().unwrap().chrome_height;
        app.handle_cursor_move(PhysicalPosition::new(10.0, f64::from(chrome) + 8.0));
        native_primary_press(&mut app);
        app.handle_pointer_release();
        drain_native_test(&mut app);
        assert_eq!(app.tabs.tabs().len(), 2);
        let new_tab = app.tabs.active_id();
        assert_ne!(tab, new_tab);
        assert_eq!(app.pages[&tab].history.len(), 1);
        assert_eq!(app.pages[&new_tab].history.len(), 1);
        let expected = if script { "via-script" } else { "article" };
        assert_eq!(
            app.tabs.active().address,
            format!("http://127.0.0.1:1/posts/{expected}")
        );
    }
}

#[test]
fn native_click_cancellation_prevents_link_navigation_and_release_outside_does_not_click() {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}a{display:block;width:100px;height:100px;background:#abc}</style><a id=link href='/next'>Next</a>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 1.0);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("var events=[]; document.getElementById('link').addEventListener('click', function(e){events.push('click'); document.getElementById('log').setAttribute('data-events',events.join('|'));e.preventDefault()});").unwrap();
    let _ = page.run_page_turns();
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(20.0, f64::from(chrome) + 60.0));
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    assert!(app.native_input.pending());
    app.handle_pointer_release();
    assert_eq!(pointer_log(&mut app, tab, true), "click");
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
    native_primary_press(&mut app);
    app.handle_cursor_move(PhysicalPosition::new(5.0, 5.0));
    app.handle_pointer_release();
    assert_eq!(pointer_log(&mut app, tab, false), "");
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
    // An auxiliary button originating in native chrome never delivers a
    // chord move or unmatched pointerup into the page.
    app.update_other_pointer_button(winit::event::MouseButton::Right, ElementState::Pressed);
    app.dispatch_native_button_transition(2, 0);
    app.handle_cursor_move(PhysicalPosition::new(20.0, f64::from(chrome) + 60.0));
    app.update_other_pointer_button(winit::event::MouseButton::Right, ElementState::Released);
    assert!(!app.dispatch_native_button_transition(2, 2));
}

#[test]
fn native_form_submit_follows_click_and_can_be_canceled() {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}button{display:block;width:100px;height:100px;background:#abc}</style><form id=form action='/next'><button id=button type=submit></button></form>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 1.0);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("var events=[]; function record(e){events.push(e.type);document.getElementById('log').setAttribute('data-events',events.join('|'));if(e.type==='submit')e.preventDefault()}; document.getElementById('button').addEventListener('click',record);document.getElementById('form').addEventListener('submit',record);").unwrap();
    let _ = page.run_page_turns();
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(20.0, f64::from(chrome) + 60.0));
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    assert!(app.native_input.pending());
    app.handle_pointer_release();
    assert_eq!(pointer_log(&mut app, tab, false), "click|submit");
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
}

#[test]
fn native_text_link_activates_on_release_but_drag_still_selects() {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}</style><p><a id=link href='data:text/html,%3Ctitle%3ENext%3C/title%3E'>alpha beta gamma</a></p>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 1.0);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("var events=[]; document.getElementById('link').addEventListener('click',function(){events.push('click');document.getElementById('log').setAttribute('data-events',events.join('|'))});").unwrap();
    let _ = page.run_page_turns();
    let rect = text_fragment_rect(&app, tab, "link");
    let y = rect.origin.y + rect.size.height / 2.0;
    move_page_to(&mut app, rect.origin.x + 2.0, y);
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
    move_page_to(&mut app, rect.right() - 2.0, y);
    app.handle_pointer_release();
    drain_native_test(&mut app);
    assert!(app.pages.get(&tab).unwrap().has_page_selection());
    assert_eq!(pointer_log(&mut app, tab, false), "");
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
    app.content_clicks.reset();
    move_page_to(&mut app, rect.origin.x + 4.0, y);
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
    app.handle_pointer_release();
    drain_native_test(&mut app);
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 2);
    assert!(
        app.pages
            .get(&tab)
            .unwrap()
            .history
            .current()
            .url
            .as_str()
            .starts_with("data:text/html,")
    );
}

#[test]
fn native_busy_fifo_retains_press_focus_and_release_click_in_order() {
    let (mut app, tab) = native_button_fixture();
    let page = app.pages.get_mut(&tab).unwrap();
    for _ in 0..40 {
        page.page.queue_script("0").unwrap();
    }
    native_primary_press(&mut app);
    assert!(app.native_input.pending());
    assert!(app.pages.get(&tab).unwrap().interaction.focused.is_none());
    app.handle_pointer_release();
    assert!(app.native_input.pending());
    drain_native_test(&mut app);
    let log = pointer_log(&mut app, tab, false);
    let names: Vec<_> = log
        .split('|')
        .map(|s| s.split(':').next().unwrap())
        .collect();
    assert_eq!(
        names,
        ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]
    );
    let page = app.pages.get(&tab).unwrap();
    assert_eq!(
        page.interaction.focused,
        Some(find_id(page.page.document().dom(), "child"))
    );
}

#[test]
fn native_busy_fifo_obeys_actual_pointer_cancellation_after_release() {
    let (mut app, tab) = native_button_fixture();
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("cancelPointer=true").unwrap();
    let _ = page.run_page_turns();
    for _ in 0..40 {
        page.page.queue_script("0").unwrap();
    }
    native_primary_press(&mut app);
    assert!(app.native_input.pending());
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(42.0, f64::from(chrome) + 80.0));
    app.handle_pointer_release();
    drain_native_test(&mut app);
    let log = pointer_log(&mut app, tab, false);
    let names: Vec<_> = log
        .split('|')
        .map(|s| s.split(':').next().unwrap())
        .collect();
    assert_eq!(names, ["pointerdown", "pointermove", "pointerup", "click"]);
    assert!(!app.suppress_compat_mouse);
    assert!(app.pages.get(&tab).unwrap().interaction.focused.is_none());
}

#[test]
fn native_busy_click_and_following_key_preserve_input_focus_and_typing() {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}input{display:block;width:180px;height:80px}</style><input id=field value=''>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 1.0);
    let field = find_id(app.pages.get(&tab).unwrap().page.document().dom(), "field");
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(30.0, f64::from(chrome) + 30.0));
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    app.handle_pointer_release();
    app.handle_keyboard(&pressed_character("x"));
    assert_eq!(committed_value(&app, tab, field), "");
    drain_native_test(&mut app);
    assert_eq!(committed_value(&app, tab, field), "x");
    assert_eq!(
        app.pages.get(&tab).unwrap().interaction.focused,
        Some(field)
    );
}

#[test]
fn native_stale_queued_default_cannot_activate_in_replaced_document() {
    let (mut app, tab) = native_button_fixture();
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    app.handle_pointer_release();
    assert!(app.native_input.pending());
    let old = app.pages.get(&tab).unwrap().document_serial;
    app.navigate_target(tab, NavigationTarget::Home, crate::app::HistoryMode::Push);
    drain_native_test(&mut app);
    let page = app.pages.get(&tab).unwrap();
    assert_ne!(page.document_serial, old);
    assert!(page.native_input_task.is_none());
    assert_eq!(page.navigation.committed().target, NavigationTarget::Home);
    assert_eq!(page.history.len(), 2);
    assert!(page.interaction.focused.is_none());
}

#[test]
fn native_deferred_default_keeps_press_target_and_current_scroll() {
    let (mut app, tab) = native_button_fixture();
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    native_primary_press(&mut app);
    assert!(app.native_input.pending());
    app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.0);
    app.handle_pointer_release();
    drain_native_test(&mut app);
    let log = pointer_log(&mut app, tab, false);
    assert!(log.starts_with("pointerdown:child:outer:"));
    assert!(!log.contains("|click:"));
    let page = app.pages.get(&tab).unwrap();
    assert_eq!(page.scroll.offset_y().to_bits(), 200.0_f32.to_bits());
    assert_eq!(
        page.interaction.focused,
        Some(find_id(page.page.document().dom(), "child"))
    );
}

#[test]
fn native_duplicate_release_does_not_run_deferred_text_link_legacy_path() {
    let html = "<!doctype html><style>html,body{margin:0;padding:0}</style><a id=link href='data:text/html,%3Ctitle%3ENext%3C/title%3E'>alpha beta gamma</a>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 1.0);
    let rect = text_fragment_rect(&app, tab, "link");
    move_page_to(
        &mut app,
        rect.origin.x + 2.0,
        rect.origin.y + rect.size.height / 2.0,
    );
    native_primary_press(&mut app);
    drain_native_test(&mut app);
    assert!(app.page_gesture.is_some());
    for _ in 0..40 {
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .queue_script("0")
            .unwrap();
    }
    app.handle_pointer_release();
    assert!(app.native_input.pending());
    app.handle_pointer_release(); // same physical release on the second native stream
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 1);
    drain_native_test(&mut app);
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 2);
    drain_native_test(&mut app);
    assert_eq!(app.pages.get(&tab).unwrap().history.len(), 2);
}

#[test]
fn native_pointer_movement_does_not_target_an_outer_iframe_image() {
    let html = "<!doctype html><html id=log><style>html,body{margin:0;padding:0}iframe{width:150px;height:100px;display:block;background:#abc}</style><iframe srcdoc='<p>inner</p>'></iframe>";
    let (mut app, tab) = headless_app_with(html);
    install_pointer_fixture(&mut app, tab, 1.0);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("var events=[]; document.addEventListener('pointermove',function(){document.getElementById('log').setAttribute('data-events','wrong')});document.addEventListener('mousemove',function(){document.getElementById('log').setAttribute('data-events','wrong')});").unwrap();
    let _ = page.run_page_turns();
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(30.0, f64::from(chrome) + 40.0));
    assert_eq!(pointer_log(&mut app, tab, false), "");
}

#[test]
fn pointer_movement_and_press_update_the_pages_dynamic_state() {
    let (mut app, tab, kw) = headless_search_app();
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(
        400.0,
        f64::from(chrome_height) + 167.0,
    ));

    {
        let page = app.pages.get(&tab).expect("page");
        assert!(
            page.interaction.hovered.contains(&kw),
            "the pointer is over the search box"
        );
        assert!(
            page.interaction
                .hovered
                .contains(&page.page.document().dom().document()),
            "the hover chain reaches the document"
        );
        assert!(page.interaction.active.is_empty());
        assert!(page.interaction.focused.is_none());
        assert!(page.page.document().dom().focused_element().is_none());
    }

    click_search_box(&mut app);
    {
        let page = app.pages.get(&tab).expect("page");
        assert!(
            page.interaction.active.contains(&kw),
            "the press installs the active chain"
        );
        assert_eq!(page.interaction.focused, Some(kw));
        assert_eq!(
            page.page.document().dom().focused_element(),
            Some(kw),
            "click focus must also be visible to document.activeElement"
        );
        assert!(app.content_editor.is_some());
    }

    app.handle_pointer_release();
    {
        let page = app.pages.get(&tab).expect("page");
        assert!(
            page.interaction.active.is_empty(),
            "release ends the active chain"
        );
        assert_eq!(
            page.interaction.focused,
            Some(kw),
            "focus outlives the press"
        );
    }

    app.close_content_editor();
    {
        let page = app.pages.get(&tab).expect("page");
        assert_eq!(page.interaction.focused, None);
        assert_eq!(page.page.document().dom().focused_element(), None);
    }

    app.handle_cursor_move(PhysicalPosition::new(5.0, 5.0));
    assert!(
        app.pages
            .get(&tab)
            .expect("page")
            .interaction
            .hovered
            .is_empty(),
        "leaving the page clears the hover chain"
    );
}

#[test]
fn a_push_state_fragment_updates_the_target_pseudo_class() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><div id='part'></div><div id='other'></div><script>\
         history.pushState(null, '', '#part');\
         </script>",
    );
    let (part, other) = {
        let page = app.pages.get(&tab).expect("page");
        let dom = page.page.document().dom();
        (find_id(dom, "part"), find_id(dom, "other"))
    };
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);
    assert_eq!(
        app.pages.get(&tab).expect("page").interaction.target,
        Some(part)
    );

    let page = app.pages.get_mut(&tab).expect("page");
    page.page
        .queue_script("history.replaceState(null, '', '#other');")
        .expect("script should queue");
    let _ = page.run_page_turns();
    app.drain_history_requests(tab);
    assert_eq!(
        app.pages.get(&tab).expect("page").interaction.target,
        Some(other)
    );

    let page = app.pages.get_mut(&tab).expect("page");
    page.page
        .queue_script("history.replaceState(null, '', '#missing');")
        .expect("script should queue");
    let _ = page.run_page_turns();
    app.drain_history_requests(tab);
    assert_eq!(app.pages.get(&tab).expect("page").interaction.target, None);
}

#[test]
fn hover_invalidation_keeps_actual_state_and_rejects_stale_rule_summary() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><style>a:hover span { color: green }</style><p id=other>text</p><a id=link><span id=one>one</span><span id=two>two</span></a>",
    );
    let page = app.pages.get_mut(&tab).unwrap();
    let dom = page.page.document().dom();
    let (other, link, one, two) = (
        find_id(dom, "other"),
        find_id(dom, "link"),
        find_id(dom, "one"),
        find_id(dom, "two"),
    );
    let viewport = WindowSize::new(800, 600);
    let mut identity = test_render_identity(tab, page.document_serial, 1, viewport, 0.0);
    identity.dom_revision = dom.revision().as_u64();
    identity.external_styles_generation = page.external_styles_generation;
    page.requested_viewport = viewport;
    page.committed_render = Some(identity);
    let output = page
        .page
        .document()
        .render_reference(DocumentRenderOptions::default());
    page.hover_dependencies = Some((identity, output.hover_dependencies));

    // Hovering an unrelated element does not need a cascade, but the actual
    // state is still updated. Entering/leaving the link does. Switching two
    // children under the same hovered link cannot alter a:hover.
    assert!(!page.set_hovered(Some(other)));
    assert!(page.interaction.hovered.contains(&other));
    assert!(page.set_hovered(Some(one)));
    assert!(page.interaction.hovered.contains(&link));
    assert!(!page.set_hovered(Some(two)));
    assert!(page.interaction.hovered.contains(&two));
    assert!(page.set_hovered(Some(other)));

    // An external resource change is conservatively dirty until a full frame.
    page.external_styles_generation += 1;
    assert!(page.set_hovered(None));
    page.external_styles_generation = identity.external_styles_generation;
    // A CSSOM edit changes the DOM revision. Old rule metadata must not
    // suppress the newly introduced hover selector's invalidation.
    page.page
        .queue_script(
            "document.querySelector('style').sheet.insertRule('p:hover { color: red }', 0)",
        )
        .unwrap();
    let _ = page.run_page_turns();
    assert_ne!(
        page.page.document().dom().revision().as_u64(),
        identity.dom_revision
    );
    assert!(page.set_hovered(Some(other)));
}

#[test]
fn active_invalidation_updates_chain_and_fails_closed_for_stale_or_dynamic_rules() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><style id=sheet>div:hover {color:red}</style><div id=parent><div id=child>text</div></div>",
    );
    let page = app.pages.get_mut(&tab).unwrap();
    let (parent, child) = {
        let dom = page.page.document().dom();
        (find_id(dom, "parent"), find_id(dom, "child"))
    };
    let viewport = WindowSize::new(800, 600);
    let mut identity = test_render_identity(tab, page.document_serial, 1, viewport, 0.0);
    identity.dom_revision = page.page.document().dom().revision().as_u64();
    identity.external_styles_generation = page.external_styles_generation;
    page.requested_viewport = viewport;
    page.committed_render = Some(identity);
    page.styles_resolved = true;
    let output = page
        .page
        .document()
        .render_reference(DocumentRenderOptions::default());
    assert!(!output.hover_dependencies.active_may_affect());
    page.hover_dependencies = Some((identity, output.hover_dependencies));

    // No parsed stylesheet can observe active, not an excuse to omit actual
    // state. Hover retains its original separate dependency behavior.
    assert!(!page.set_active(Some(child)));
    assert!(page.interaction.active.contains(&child));
    assert!(page.interaction.active.contains(&parent));
    assert!(page.set_hovered(Some(child)));
    assert!(!page.set_active(None));
    assert!(page.interaction.active.is_empty());

    page.render_dirty = true;
    assert!(page.set_active(Some(child)));
    page.render_dirty = false;
    page.expected_render = Some(identity);
    assert!(page.set_active(None));
    page.expected_render = None;
    page.expected_compositor = Some(identity);
    assert!(page.set_active(Some(child)));
    page.expected_compositor = None;
    page.styles_resolved = false;
    assert!(page.set_active(None));
    page.styles_resolved = true;
    page.external_styles_generation += 1;
    assert!(page.set_active(Some(child)));
    page.external_styles_generation = identity.external_styles_generation;
    page.requested_viewport = WindowSize::new(801, 600);
    assert!(page.set_active(None));
    page.requested_viewport = viewport;

    // Active state survives the optimized press while a script inserts an
    // active rule. The DOM revision invalidates the old absence proof.
    assert!(!page.set_active(Some(child)));
    page.page
        .queue_script(
            "document.getElementById('sheet').sheet.insertRule('div:active { color: blue }', 0)",
        )
        .unwrap();
    assert!(page.run_page_turns().0);
    assert!(page.interaction.active.contains(&child));
    assert_ne!(
        page.page.document().dom().revision().as_u64(),
        identity.dom_revision
    );
    assert!(page.set_active(None));
    identity.dom_revision = page.page.document().dom().revision().as_u64();
    page.committed_render = Some(identity);
    let output = page
        .page
        .document()
        .render_reference(DocumentRenderOptions::default());
    assert!(output.hover_dependencies.active_may_affect());
    page.hover_dependencies = Some((identity, output.hover_dependencies));
    assert!(page.set_active(Some(child)));
    assert!(page.set_active(None));

    // Removing the rule only unlocks the fast path after a fresh summary.
    page.page
        .queue_script("document.getElementById('sheet').sheet.deleteRule(0)")
        .unwrap();
    assert!(page.run_page_turns().0);
    assert!(page.set_active(Some(child)));
    identity.dom_revision = page.page.document().dom().revision().as_u64();
    page.committed_render = Some(identity);
    let output = page
        .page
        .document()
        .render_reference(DocumentRenderOptions::default());
    assert!(!output.hover_dependencies.active_may_affect());
    page.hover_dependencies = Some((identity, output.hover_dependencies));
    assert!(!page.set_active(None));
    assert!(page.interaction.active.is_empty());
}

#[test]
fn a_full_frame_payload_carries_all_host_interaction_state() {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let (render_worker, started, log, gate) = gated_render_worker();
    let (mut app, tab) = headless_app_with_render_worker(
        "<!doctype html><div id='part'><input id='field'></div>",
        render_worker,
        fonts,
    );
    let (part, field) = {
        let page = app.pages.get(&tab).expect("page");
        let dom = page.page.document().dom();
        (find_id(dom, "part"), find_id(dom, "field"))
    };
    let target = Url::parse("file:///rENDER-test-fixtures/page.html#part").expect("target URL");
    {
        let page = app.pages.get_mut(&tab).expect("page");
        page.navigation.committed.target = NavigationTarget::Url(target);
        assert!(page.set_hovered(Some(field)));
        assert!(page.set_active(Some(field)));
        assert!(
            page.focus(Some(field), FocusSource::Pointer)
                .expect("focus listeners do not throw")
        );
    }
    app.schedule_page_render_for_tab(tab);
    wait_for_renders(&started, 1);
    release_first_render(&gate);
    commit_until_logged(&mut app, &log, 1);

    let renders = submitted_renders(&log);
    assert_eq!(renders.len(), 1);
    let interaction = renders[0]
        .interaction
        .as_ref()
        .expect("the first frame is a full render");
    assert_eq!(interaction.focused, Some(field));
    // A pointer press on a text field still shows the focus ring.
    assert_eq!(interaction.focus_visible, Some(field));
    assert_eq!(interaction.target, Some(part));
    assert!(interaction.hovered.contains(&field));
    assert!(interaction.active.contains(&field));
}

#[test]
fn focused_page_input_exposes_a_caret_that_tracks_the_editor_cursor() {
    let (mut app, _tab, _kw) = headless_search_app();
    click_search_box(&mut app);

    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    let empty = app
        .content_caret_geometry(chrome_height)
        .expect("focused input has a caret");
    assert!((empty.clip.x - 200.0).abs() < f32::EPSILON);
    assert!((empty.clip.y - (chrome_height as f32 + 150.0)).abs() < f32::EPSILON);
    let empty_x = empty.rect.x;

    app.handle_keyboard(&pressed_character("a"));
    let typed = app
        .content_caret_geometry(chrome_height)
        .expect("caret remains visible after typing");
    assert!(
        typed.rect.x > empty_x,
        "typing must advance the visible caret"
    );

    app.handle_keyboard(&pressed_named(NamedKey::ArrowLeft));
    let moved = app
        .content_caret_geometry(chrome_height)
        .expect("caret remains visible after moving");
    assert!((moved.rect.x - empty_x).abs() < f32::EPSILON);

    app.close_content_editor();
    assert!(
        app.content_caret_geometry(chrome_height).is_none(),
        "blurring the control must remove its caret"
    );
}

#[test]
fn tab_walks_the_sequential_focus_order_and_shows_the_ring() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><button id=one>one</button>\
         <a id=link href=/next>link</a><input id=field value=typed>",
    );
    let (one, link, field) = {
        let page = app.pages.get(&tab).expect("page");
        let dom = page.page.document().dom();
        (
            find_id(dom, "one"),
            find_id(dom, "link"),
            find_id(dom, "field"),
        )
    };

    app.handle_keyboard(&pressed_named(NamedKey::Tab));
    {
        let page = app.pages.get(&tab).expect("page");
        assert_eq!(page.interaction.focused, Some(one));
        // Sequential keyboard navigation always shows the focus ring.
        assert_eq!(page.interaction.focus_visible, Some(one));
    }
    assert!(app.content_editor.is_none());

    app.handle_keyboard(&pressed_named(NamedKey::Tab));
    app.handle_keyboard(&pressed_named(NamedKey::Tab));
    {
        let page = app.pages.get(&tab).expect("page");
        assert_eq!(page.interaction.focused, Some(field));
        assert_eq!(page.interaction.focus_visible, Some(field));
    }
    // Tabbing into a text control hands typing to the native editor.
    assert_eq!(
        app.content_editor.as_ref().map(|content| content.node),
        Some(field)
    );

    app.modifiers = winit::keyboard::ModifiersState::SHIFT;
    app.handle_keyboard(&pressed_named(NamedKey::Tab));
    app.modifiers = winit::keyboard::ModifiersState::empty();
    {
        let page = app.pages.get(&tab).expect("page");
        assert_eq!(page.interaction.focused, Some(link));
        assert_eq!(page.interaction.focus_visible, Some(link));
    }
    assert!(app.content_editor.is_none());
}

#[test]
fn pointer_focus_shows_the_ring_only_on_text_entry() {
    let (mut app, tab) =
        headless_app_with("<!doctype html><button id=one>one</button><input id=field>");
    let (one, field) = {
        let page = app.pages.get(&tab).expect("page");
        let dom = page.page.document().dom();
        (find_id(dom, "one"), find_id(dom, "field"))
    };

    let page = app.pages.get_mut(&tab).expect("page");
    assert!(
        page.focus(Some(one), FocusSource::Pointer)
            .expect("focus listeners do not throw")
    );
    assert_eq!(page.interaction.focused, Some(one));
    // A pointer press does not draw a ring on a button.
    assert_eq!(page.interaction.focus_visible, None);

    assert!(
        page.focus(Some(field), FocusSource::Pointer)
            .expect("focus listeners do not throw")
    );
    assert_eq!(page.interaction.focused, Some(field));
    // Text entry keeps the ring, where it doubles as the caret cue.
    assert_eq!(page.interaction.focus_visible, Some(field));
}

#[test]
fn named_space_key_is_inserted_into_a_focused_page_input() {
    let (mut app, tab, kw) = headless_search_app();
    click_search_box(&mut app);
    app.handle_keyboard(&pressed_character("hello"));
    app.handle_keyboard(&pressed_named(NamedKey::Space));
    app.handle_keyboard(&pressed_character("world"));
    assert_eq!(committed_value(&app, tab, kw), "hello world");
}

#[test]
fn dragging_in_a_page_input_creates_a_selection_that_replaces_on_type() {
    let (mut app, tab, kw) = headless_search_app();
    content_interaction::set_content_text_value(
        app.pages
            .get_mut(&tab)
            .expect("page")
            .page
            .document_mut()
            .dom_mut(),
        kw,
        "hello world",
    )
    .expect("set input value");

    // The first click starts a pointer gesture.  Move while the button is
    // held, then release; this follows the same path as native Winit events.
    click_content_at(&mut app, 205.0, 167.0);
    app.left_pointer_down = true;
    // The end of "hello" depends on the face the text is measured with, so the
    // drag target is the first pixel the input maps to the boundary after it.
    let end_x = (205..=400)
        .map(|x| x as f32)
        .find(|&x| app.content_index_at_x(tab, kw, x) == "hello".len())
        .expect("the input maps a pixel to the boundary after hello");
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    app.handle_cursor_move(PhysicalPosition::new(
        f64::from(end_x),
        f64::from(chrome_height) + 167.0,
    ));
    app.handle_pointer_release();
    let selected = app
        .content_editor
        .as_ref()
        .and_then(|content| content.editor.selected_text())
        .expect("dragging through a focused input must leave a non-empty selection")
        .to_owned();
    assert_eq!(selected, "hello");

    app.handle_keyboard(&pressed_character("X"));
    assert_eq!(committed_value(&app, tab, kw), "X world");
}

#[test]
fn clicking_inside_existing_page_input_text_places_the_caret_near_the_click() {
    let (mut app, tab, kw) = headless_search_app();
    content_interaction::set_content_text_value(
        app.pages
            .get_mut(&tab)
            .expect("page")
            .page
            .document_mut()
            .dom_mut(),
        kw,
        "abcd",
    )
    .expect("set input value");

    // The fallback text origin is x=205 in this headless fixture. A click a
    // few pixels into the first glyph should place the caret before the end.
    click_content_at(&mut app, 208.0, 167.0);
    let content = app.content_editor.as_ref().expect("input gains focus");
    assert!(
        content.editor.cursor() < content.editor.text().len(),
        "clicking within existing text must not always move the caret to the end"
    );
}

#[test]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn dragging_across_two_text_fragments_paints_two_selection_rects() {
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_page_fragments(&mut app, tab);
    let first = text_fragment_rect(&app, tab, "one");
    let second = text_fragment_rect(&app, tab, "two");
    drag_page_between(
        &mut app,
        (
            first.origin.x + first.size.width * 0.2,
            first.origin.y + first.size.height / 2.0,
        ),
        (
            second.origin.x + second.size.width * 0.8,
            second.origin.y + second.size.height / 2.0,
        ),
    );

    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    let rects = app.page_selection_geometry(chrome_height);
    assert_eq!(rects.len(), 2, "each selected text fragment paints a rect");
    assert!(
        rects[0].rect.y < rects[1].rect.y,
        "the highlight follows document order"
    );
    assert!(app.pages.get(&tab).expect("page").has_page_selection());

    // The highlight is a native overlay: an empty page raster plus selection
    // must produce non-background pixels at both rects.
    app.compose_frame(WindowSize::new(800, 600));
    for selection in &rects {
        let x = (selection.rect.x + selection.rect.width / 2.0) as usize;
        let y = (selection.rect.y + selection.rect.height / 2.0) as usize;
        let pixel = app.frame[y * 800 + x];
        assert_ne!(pixel, 0x00ff_ffff, "the selection rect must be painted");
    }

    // A press on blank page content clears the selection instead of moving
    // the caret to the nearest text.
    click_content_at(&mut app, 10.0, 500.0);
    assert!(
        !app.pages.get(&tab).expect("page").has_page_selection(),
        "clicking blank content clears the highlight"
    );
}

#[test]
fn double_click_selects_a_word() {
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_page_fragments(&mut app, tab);
    let rect = text_fragment_rect(&app, tab, "one");
    let y = rect.origin.y + rect.size.height / 2.0;

    let mut selected = None;
    for step in 0..=20_u16 {
        let x = rect.origin.x + rect.size.width * f32::from(step) / 20.0;
        app.content_clicks.reset();
        click_content_at(&mut app, x, y);
        app.handle_pointer_release();
        click_content_at(&mut app, x, y);
        app.handle_pointer_release();
        let text = app.pages.get(&tab).expect("page").page_selection_text();
        if text == "beta" {
            selected = Some(x);
            break;
        }
    }
    assert!(
        selected.is_some(),
        "double-clicking inside a word must select exactly that word"
    );
}

#[test]
fn command_c_copies_the_page_selection() {
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_page_fragments(&mut app, tab);
    let first = text_fragment_rect(&app, tab, "one");
    let second = text_fragment_rect(&app, tab, "two");
    drag_page_between(
        &mut app,
        (
            first.origin.x + first.size.width * 0.2,
            first.origin.y + first.size.height / 2.0,
        ),
        (
            second.origin.x + second.size.width * 0.8,
            second.origin.y + second.size.height / 2.0,
        ),
    );

    app.modifiers = if cfg!(target_os = "macos") {
        ModifiersState::SUPER
    } else {
        ModifiersState::CONTROL
    };
    app.handle_keyboard(&pressed_character("c"));
    let copied = app
        .clipboard
        .read_text()
        .expect("copy writes the clipboard");
    assert!(copied.contains("beta"), "copied text: {copied:?}");
    assert!(copied.contains("gamma"), "copied text: {copied:?}");
}

#[test]
fn clicking_a_link_without_dragging_still_navigates() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><style>html,body{margin:0;padding:0}</style>\
         <body><p id=before>intro</p><a id=link href='/next'>next page</a></body>",
    );
    install_page_fragments(&mut app, tab);
    let rect = text_fragment_rect(&app, tab, "link");
    let x = rect.origin.x + rect.size.width / 2.0;
    let y = rect.origin.y + rect.size.height / 2.0;
    press_page_at(&mut app, x, y);
    app.handle_pointer_release();

    let page = app.pages.get(&tab).expect("page");
    assert_eq!(
        page.history.len(),
        2,
        "an un-dragged click on link text must still push its navigation"
    );
    assert_eq!(
        page.history.current().url.as_str(),
        "file:///next",
        "the link's href is followed on release"
    );
}

#[test]
fn navigation_clears_the_page_selection() {
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_page_fragments(&mut app, tab);
    let first = text_fragment_rect(&app, tab, "one");
    drag_page_between(
        &mut app,
        (
            first.origin.x + 1.0,
            first.origin.y + first.size.height / 2.0,
        ),
        (
            first.right() - 1.0,
            first.origin.y + first.size.height / 2.0,
        ),
    );
    assert!(app.pages.get(&tab).expect("page").has_page_selection());

    app.navigate_target(tab, NavigationTarget::Home, HistoryMode::Push);
    let page = app.pages.get(&tab).expect("page");
    assert!(
        !page.has_page_selection(),
        "a new document cannot keep ranges into the old DOM"
    );
    assert!(page.fragments.is_none());
}

#[test]
fn scrolling_moves_the_page_selection_highlight() {
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_page_fragments(&mut app, tab);
    let first = text_fragment_rect(&app, tab, "one");
    drag_page_between(
        &mut app,
        (
            first.origin.x + 1.0,
            first.origin.y + first.size.height / 2.0,
        ),
        (
            first.right() - 1.0,
            first.origin.y + first.size.height / 2.0,
        ),
    );
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    let before = app.page_selection_geometry(chrome_height)[0].rect.y;

    {
        let page = app.pages.get_mut(&tab).expect("page");
        page.scroll.update_metrics(2_000.0, 600.0);
        assert!(page.scroll.scroll_by(50.0));
    }
    let after = app.page_selection_geometry(chrome_height)[0].rect.y;
    assert!(
        (after - (before - 50.0)).abs() < f32::EPSILON,
        "the overlay follows the same scroll offset as the retained raster"
    );
}

#[test]
#[allow(clippy::cast_precision_loss)]
fn a_high_dpi_selection_overlay_uses_physical_coordinates() {
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_page_fragments_at_scale(&mut app, tab, 2.0);
    let first = text_fragment_rect(&app, tab, "one");
    let y = first.origin.y + first.size.height / 2.0;
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    app.cursor = Point {
        x: (first.origin.x + 1.0) * 2.0,
        y: chrome_height as f32 + y * 2.0,
    };
    app.handle_content_press();
    app.left_pointer_down = true;
    app.handle_cursor_move(PhysicalPosition::new(
        f64::from(first.right() - 1.0) * 2.0,
        f64::from(chrome_height) + f64::from(y) * 2.0,
    ));
    app.handle_pointer_release();

    let rects = app.page_selection_geometry(chrome_height);
    assert_eq!(rects.len(), 1);
    let expected_top = chrome_height as f32 + first.origin.y * 2.0;
    assert!(
        (rects[0].rect.y - expected_top).abs() < 0.01,
        "chrome offset and DPR are applied to the selection y"
    );
    assert!(
        (rects[0].rect.height - first.size.height * 2.0).abs() < 0.01,
        "the highlight height is a physical size"
    );
    assert!(
        rects[0].rect.x >= first.origin.x * 2.0 && rects[0].rect.x <= first.right() * 2.0 + 0.01,
        "the highlight x is in physical pixels"
    );
}

#[test]
fn a_dom_edit_clamps_the_page_selection_offsets() {
    let (mut app, tab) = headless_app_with(SELECTION_PAGE_HTML);
    install_page_fragments(&mut app, tab);
    let first = text_fragment_rect(&app, tab, "one");
    drag_page_between(
        &mut app,
        (
            first.origin.x + 1.0,
            first.origin.y + first.size.height / 2.0,
        ),
        (
            first.right() - 1.0,
            first.origin.y + first.size.height / 2.0,
        ),
    );

    let page = app.pages.get_mut(&tab).expect("page");
    let paragraph = find_id(page.page.document().dom(), "one");
    let text = page
        .page
        .document()
        .dom()
        .children(paragraph)
        .expect("paragraph children")
        .iter()
        .copied()
        .find(|node| {
            matches!(
                page.page
                    .document()
                    .dom()
                    .node(*node)
                    .map(render_core::dom::Node::kind),
                Some(NodeKind::Text(_))
            )
        })
        .expect("paragraph text");
    page.page
        .document_mut()
        .dom_mut()
        .set_character_data(text, "al")
        .expect("shorten text");
    assert!(page.repair_page_selection());
    let anchor = page
        .page_selection
        .selection()
        .anchor()
        .expect("selection survives a shortening edit");
    assert!(
        anchor.offset <= 2,
        "a character-data edit clamps the offset to the new length"
    );
}

#[test]
fn ime_preedit_previews_and_commit_lands_in_the_input_value() {
    let (mut app, tab, kw) = headless_search_app();
    click_search_box(&mut app);

    app.handle_keyboard(&pressed_character("a"));

    // Live composition text is mirrored into the control so the user can see
    // it before committing.
    app.handle_content_preedit("拼");
    assert_eq!(committed_value(&app, tab, kw), "a拼");

    // Clearing the composition without committing restores the typed value.
    app.handle_content_preedit("");
    assert_eq!(committed_value(&app, tab, kw), "a");

    app.handle_content_preedit("拼音");
    assert_eq!(committed_value(&app, tab, kw), "a拼音");

    // The commit replaces the composition with the final text and fires the
    // input pipeline.
    app.handle_content_ime_commit("搜索单词");
    assert_eq!(committed_value(&app, tab, kw), "a搜索单词");
    let content = app.content_editor.as_ref().expect("editor stays focused");
    assert_eq!(content.editor.text(), "a搜索单词");
    assert_eq!(content.editor.preedit(), "");
    let page = app.pages.get(&tab).expect("page stays open");
    assert!(
        page.expected_render.is_some(),
        "committing composition text must schedule a page render"
    );
}

#[test]
fn enter_confirming_an_ime_composition_does_not_submit_the_form() {
    let (mut app, tab, _kw) = headless_search_app();
    click_search_box(&mut app);
    app.handle_content_preedit("输入");
    app.handle_content_ime_commit("输入");
    let history_before = app.pages.get(&tab).expect("page").history.len();

    // The Enter keydown that confirms the composition is latched away.
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    assert!(
        app.content_editor.is_some(),
        "composition Enter must keep the editor focused"
    );
    assert_eq!(
        app.pages.get(&tab).expect("page").history.len(),
        history_before
    );

    // A second Enter is a real submission.
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    let page = app.pages.get(&tab).expect("page stays open");
    assert!(page.history.len() > history_before);
    assert!(app.content_editor.is_none());
}

#[test]
fn raw_keystrokes_are_dropped_while_a_composition_is_live() {
    let (mut app, _tab, _kw) = headless_search_app();
    click_search_box(&mut app);
    app.handle_content_preedit("p");
    // Platforms that deliver text events during composition must not
    // double-insert; the commit carries the final text.
    app.handle_keyboard(&pressed_character("p"));
    let content = app.content_editor.as_ref().expect("editor stays focused");
    assert_eq!(content.editor.text(), "");
    assert_eq!(content.editor.preedit(), "p");
}

#[test]
fn enter_in_a_textarea_inserts_a_line_break_and_does_not_submit() {
    let (mut app, tab, textarea, _button) = headless_chat_app();
    click_content_at(&mut app, 100.0, 30.0);
    let content = app.content_editor.as_ref().expect("box gains focus");
    assert_eq!(content.tab, tab);
    assert_eq!(content.node, textarea);

    app.handle_keyboard(&pressed_character("a"));
    app.handle_content_ime_commit("旅行");
    assert_eq!(committed_value(&app, tab, textarea), "a旅行");

    let history_before = app.pages.get(&tab).expect("page").history.len();
    // The Enter confirming a composition is latched away from submission.
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    assert!(
        app.content_editor.is_some(),
        "composition Enter stays inert"
    );
    assert_eq!(
        app.pages.get(&tab).expect("page").history.len(),
        history_before
    );

    // In a textarea the default action of Enter is a line break (HTML 4.10.11),
    // so the second Enter adds a newline and the form stays unsubmitted. Only a
    // page script that cancels the keydown could change that.
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    assert!(app.content_editor.is_some(), "the textarea stays open");
    assert_eq!(committed_value(&app, tab, textarea), "a旅行\n");
    let page = app.pages.get(&tab).expect("page stays open");
    assert_eq!(
        page.history.len(),
        history_before,
        "Enter in a textarea must not submit the form"
    );
}

#[test]
fn password_and_email_fields_take_typed_text() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><form><input id=pw type=password name=pw value=''>\
         <input id=mail type=email name=mail value=''></form>",
    );
    let (password, email) = {
        let dom = app.pages.get(&tab).expect("page").page.document().dom();
        (find_id(dom, "pw"), find_id(dom, "mail"))
    };
    for (node, top) in [(password, 150.0), (email, 200.0)] {
        app.pages.get_mut(&tab).expect("page").geometry.insert(
            node.as_u64(),
            ElementRect {
                x: 200.0,
                y: top,
                width: 400.0,
                height: 34.0,
            },
        );
    }

    click_content_at(&mut app, 205.0, 167.0);
    assert_eq!(
        app.content_editor.as_ref().expect("password focus").node,
        password
    );
    app.handle_keyboard(&pressed_character("s"));
    app.handle_keyboard(&pressed_character("3"));
    assert_eq!(committed_value(&app, tab, password), "s3");

    click_content_at(&mut app, 205.0, 217.0);
    assert_eq!(
        app.content_editor.as_ref().expect("email focus").node,
        email
    );
    app.handle_keyboard(&pressed_character("a"));
    assert_eq!(committed_value(&app, tab, email), "a");
}

#[test]
fn a_javascript_link_does_not_navigate_and_an_ordinary_link_does() {
    let parsed = parse_document(
        "<!doctype html><a id=script href='javascript:void(0)'>x</a>\
         <a id=plain href='/next'>y</a>",
    );
    let base = Url::parse("https://example.test/index.html").expect("base URL");
    let rendered = |_: NodeId| true;
    assert_eq!(
        crate::content_interaction::content_navigation(
            &parsed.dom,
            find_id(&parsed.dom, "script"),
            &base,
            &rendered,
        ),
        None
    );
    assert_eq!(
        crate::content_interaction::content_navigation(
            &parsed.dom,
            find_id(&parsed.dom, "plain"),
            &base,
            &rendered,
        ),
        Some(crate::content_interaction::ContentNavigation::Get(
            Url::parse("https://example.test/next").expect("target URL")
        ))
    );
}

#[test]
fn an_error_status_still_renders_the_html_the_server_sent() {
    let url = Url::parse(
        "data:text/html,%3Ctitle%3EMissing%3C%2Ftitle%3E%3Cp%3Eno%20such%20page%3C%2Fp%3E",
    )
    .expect("valid data URL");
    let mut response = HttpTransport::new(FetchConfig::default())
        .fetch(&FetchRequest::get(url), &render_net::CancelToken::default())
        .expect("data response");
    response.status = render_net::HttpStatus::from_u16(404);
    let source = source_from_network_response(&response).expect("an HTML error page renders");
    assert!(source.html.contains("no such page"));

    response.body.clear();
    let error = source_from_network_response(&response).expect_err("an empty error body");
    assert!(error.contains("HTTP status 404"), "{error}");
}

#[test]
fn formless_submit_button_click_carries_the_typed_text() {
    let (mut app, tab, _textarea, _button) = headless_chat_app();
    click_content_at(&mut app, 100.0, 30.0);
    let focused = app.content_editor.as_ref().expect("box gains focus").node;
    app.handle_content_ime_commit("搜索");
    assert_eq!(committed_value(&app, tab, focused), "搜索");

    // Click the submit button inside the same wrapper.
    click_content_at(&mut app, 765.0, 50.0);
    let page = app.pages.get(&tab).expect("page stays open");
    assert_eq!(
        page.history.current().url.as_str(),
        "file:///s?ie=utf-8&wd=%E6%90%9C%E7%B4%A2",
        "the wrapper's typed text must ride along when the button submits"
    );
}

#[test]
fn formless_submit_without_a_unique_hidden_form_stays_inert() {
    let ambiguous = "<!doctype html><html><body>\
         <div id='chat'><textarea id='chat-textarea' rows='1'></textarea>\
         <button id='chat-submit'>search</button></div>\
         <form id='one' action='/a'><input id='a' name='q' value=''></form>\
         <form id='two' action='/b'><input id='b' name='q' value=''></form>\
         </body></html>";
    let (mut app, tab, textarea, _button) = {
        let (mut app, active) = headless_app_with(ambiguous);
        let (chat, textarea, button) = {
            let page = app.pages.get(&active).expect("page");
            let dom = page.page.document().dom();
            (
                find_id(dom, "chat"),
                find_id(dom, "chat-textarea"),
                find_id(dom, "chat-submit"),
            )
        };
        let page = app.pages.get_mut(&active).expect("page");
        let mut insert = |node: NodeId, x: f32, y: f32, width: f32, height: f32| {
            page.geometry.insert(
                node.as_u64(),
                ElementRect {
                    x,
                    y,
                    width,
                    height,
                },
            );
        };
        insert(chat, 0.0, 0.0, 800.0, 100.0);
        insert(textarea, 10.0, 10.0, 700.0, 40.0);
        insert(button, 740.0, 30.0, 50.0, 40.0);
        (app, active, textarea, button)
    };
    click_content_at(&mut app, 100.0, 30.0);
    assert!(app.content_editor.is_some());
    app.handle_content_ime_commit("词");
    let history_before = app.pages.get(&tab).expect("page").history.len();
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    let page = app.pages.get(&tab).expect("page stays open");
    assert_eq!(
        page.history.len(),
        history_before,
        "two candidate forms make the fallback ambiguous, so Enter stays inert"
    );
    let _ = textarea;
}

#[test]
fn formless_submit_does_not_hijack_a_visible_form() {
    // The only form on the page is rendered, so it is not a hidden
    // submission channel and must not be submitted by a form-less control.
    let (mut app, tab, _textarea, _button) = headless_chat_app_with_geometry(true);
    click_content_at(&mut app, 100.0, 30.0);
    app.handle_content_ime_commit("词");
    let history_before = app.pages.get(&tab).expect("page").history.len();
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    let page = app.pages.get(&tab).expect("page stays open");
    assert_eq!(page.history.len(), history_before);
}

#[test]
fn formless_fallback_resolves_form_syncs_value_and_routes_the_button() {
    let mut document = parse_document(CHAT_PAGE_HTML);
    let dom = &mut document.dom;
    let chat = find_id(dom, "chat");
    let textarea = find_id(dom, "chat-textarea");
    let button = find_id(dom, "chat-submit");
    let form = find_id(dom, "form");
    let kw = find_id(dom, "kw");
    let mut geometry = BTreeMap::new();
    let mut insert = |node: NodeId, x: f32, y: f32, width: f32, height: f32| {
        geometry.insert(
            node.as_u64(),
            ElementRect {
                x,
                y,
                width,
                height,
            },
        );
    };
    insert(chat, 0.0, 0.0, 800.0, 100.0);
    insert(textarea, 10.0, 10.0, 700.0, 40.0);
    insert(button, 740.0, 30.0, 50.0, 40.0);
    let rendered = |node: NodeId| geometry.contains_key(&node.as_u64());

    assert_eq!(
        fallback_submit_form(dom, button, &rendered),
        Some(form),
        "the unique unrendered form is the fallback channel"
    );
    assert_eq!(
        fallback_submit_form(dom, button, &|node: NodeId| {
            let _ = node;
            true
        }),
        None,
        "a rendered form is not a hidden channel"
    );

    assert!(dom.append_text(textarea, "中文").is_ok());
    assert!(sync_submit_control_value(dom, textarea, form));
    assert_eq!(
        dom.attribute(kw, "value").ok().flatten(),
        Some("中文"),
        "the typed text must land in the hidden form's query field"
    );

    let base = Url::parse("file:///rENDER-test-fixtures/page.html").expect("base");
    let target = get_content_navigation_target(dom, button, &base, &rendered)
        .expect("button resolves through the fallback form");
    assert_eq!(target.as_str(), "file:///s?ie=utf-8&wd=%E4%B8%AD%E6%96%87");

    assert_eq!(
        ancestor_wrapper_control(dom, &geometry, button),
        Some(textarea),
        "the button's nearest wrapper routes to the dominant text control"
    );
}

/// One HTTP/1.1 request as a test origin received it.
struct ReceivedRequest {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ReceivedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Reads one HTTP/1.1 request from `stream`: its request line, every header,
/// and the body of its `Content-Length`.
fn read_http_request(stream: &mut std::net::TcpStream) -> ReceivedRequest {
    use std::io::Read;

    let mut buffer = Vec::new();
    let header_end = loop {
        let mut chunk = [0_u8; 1024];
        let read = stream.read(&mut chunk).expect("read request");
        assert!(read > 0, "the client closed before sending its headers");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8(buffer[..header_end].to_vec()).expect("ASCII headers");
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, value)| {
            value.parse::<usize>().expect("numeric length")
        });
    let mut body = buffer[header_end..].to_vec();
    while body.len() < length {
        let mut chunk = [0_u8; 1024];
        let read = stream.read(&mut chunk).expect("read body");
        assert!(read > 0, "the client closed before sending its body");
        body.extend_from_slice(&chunk[..read]);
    }
    ReceivedRequest {
        request_line,
        headers,
        body,
    }
}

impl ReceivedRequest {
    fn method(&self) -> &str {
        self.request_line.split(' ').next().unwrap_or_default()
    }
}

/// Serves connections until the requests stop: once one has arrived, the server
/// returns after `idle` with none. Before the first arrival it waits for up to
/// ten seconds, so the test may build its shell after starting the server. It
/// answers each request with `respond` and returns the requests in arrival order.
fn serve_requests(
    listener: &std::net::TcpListener,
    expected: usize,
    respond: impl Fn(&ReceivedRequest) -> String,
) -> Vec<ReceivedRequest> {
    use std::io::Write;

    listener
        .set_nonblocking(true)
        .expect("non-blocking listener");
    let started = Instant::now();
    let mut served = Vec::new();
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).expect("blocking stream");
                let received = read_http_request(&mut stream);
                stream
                    .write_all(respond(&received).as_bytes())
                    .expect("send response");
                served.push(received);
                if served.len() >= expected {
                    return served;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                // A missing request is a test failure, but the listener must
                // eventually return so the assertion can report it instead of
                // hanging the harness.
                if started.elapsed() > Duration::from_secs(20) {
                    return served;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return served,
        }
    }
}

fn favicon_fixture_png(color: Color) -> Vec<u8> {
    use image_codec::ImageEncoder as _;
    let pixel = [color.red, color.green, color.blue, color.alpha];
    let mut png = Vec::new();
    image_codec::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            &pixel.repeat(4),
            2,
            2,
            image_codec::ExtendedColorType::Rgba8,
        )
        .expect("encode fixture png");
    png
}

fn favicon_fixture_ico(png: &[u8]) -> Vec<u8> {
    // One real PNG-backed 2x2 ICO directory entry.
    let mut ico = vec![0, 0, 1, 0, 1, 0, 2, 2, 0, 0, 1, 0, 32, 0];
    ico.extend(u32::try_from(png.len()).unwrap().to_le_bytes());
    ico.extend(22_u32.to_le_bytes());
    ico.extend(png);
    ico
}

struct FaviconPeerResponse {
    path: &'static str,
    status: &'static str,
    mime: &'static str,
    body: Vec<u8>,
    gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}

fn favicon_peer(responses: Vec<FaviconPeerResponse>) -> (Url, std::thread::JoinHandle<()>) {
    use std::io::Write as _;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let peer = std::thread::spawn(move || {
        for response in responses {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "favicon peer request missing: {}",
                            response.path
                        );
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("favicon fixture accept: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let request = read_http_request(&mut stream);
            assert!(
                request
                    .request_line
                    .starts_with(&format!("GET {} ", response.path)),
                "{:?}",
                request.request_line
            );
            if let Some((arrived, release)) = response.gate {
                arrived.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(20)).unwrap();
                // A superseded favicon can legitimately close its socket.
                let _ = write!(
                    stream,
                    "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.status,
                    response.mime,
                    response.body.len()
                );
                let _ = stream.write_all(&response.body);
            } else {
                write!(stream, "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.status, response.mime, response.body.len()).unwrap();
                stream.write_all(&response.body).unwrap();
            }
        }
    });
    (base, peer)
}

fn favicon_response(
    path: &'static str,
    mime: &'static str,
    body: impl Into<Vec<u8>>,
) -> FaviconPeerResponse {
    FaviconPeerResponse {
        path,
        status: "200 OK",
        mime,
        body: body.into(),
        gate: None,
    }
}

fn drive_favicon_test(app: &mut BrowserApp, tab: TabId) {
    app.poll_network();
    if app.pages[&tab].navigation.pending.is_none()
        && app.pages[&tab].committed_render.is_none()
        && app.pages[&tab].expected_render.is_none()
    {
        app.schedule_page_render_for_tab(tab);
    }
    app.poll_render_worker();
    app.recover_unresolved_render_requests();
    app.start_images(tab);
}

fn wait_for_tab_favicon(app: &mut BrowserApp, tab: TabId, color: Color) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        drive_favicon_test(app, tab);
        if let Some(icon) = app
            .tabs
            .tabs()
            .iter()
            .find(|entry| entry.id == tab)
            .and_then(|entry| entry.favicon.as_ref())
            && icon.pixels().first() == Some(&color)
        {
            assert!(icon.pixels().iter().all(|pixel| *pixel == color));
            return;
        }
        assert!(
            Instant::now() < deadline,
            "favicon did not install for tab {tab:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn favicon_real_png_and_ico_fallback_keep_independent_tab_pixels() {
    let red = Color::rgb(230, 20, 30);
    let green = Color::rgb(10, 200, 70);
    let (base, peer) = favicon_peer(vec![
        favicon_response("/a", "text/html", b"<!doctype html><title>A</title><link rel='shortcut ICON' href='/a.png' sizes='32x32'>".to_vec()),
        favicon_response("/a.png", "image/png", favicon_fixture_png(red)),
        favicon_response("/b", "text/html", b"<!doctype html><title>B</title>".to_vec()),
        favicon_response("/favicon.ico", "image/x-icon", favicon_fixture_ico(&favicon_fixture_png(green))),
    ]);
    let (mut app, first, _render_started) = first_paint_app();
    app.navigate_target(
        first,
        NavigationTarget::Url(base.join("a").unwrap()),
        HistoryMode::Push,
    );
    wait_for_tab_favicon(&mut app, first, red);
    app.handle_tab_intent(render_browser::model::TabIntent::New);
    let second = app.tabs.active_id();
    app.navigate_target(
        second,
        NavigationTarget::Url(base.join("b").unwrap()),
        HistoryMode::Push,
    );
    wait_for_tab_favicon(&mut app, second, green);
    assert_eq!(
        app.tabs
            .tabs()
            .iter()
            .find(|entry| entry.id == first)
            .unwrap()
            .favicon
            .as_ref()
            .unwrap()
            .pixels()[0],
        red
    );
    peer.join().unwrap();
}

#[test]
fn favicon_stale_navigation_response_cannot_replace_current_icon() {
    let red = Color::rgb(220, 10, 10);
    let blue = Color::rgb(20, 30, 230);
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (old_base, old_peer) = favicon_peer(vec![
        favicon_response(
            "/old",
            "text/html",
            b"<!doctype html><title>Old</title><link rel='icon' href='/slow.png'>".to_vec(),
        ),
        FaviconPeerResponse {
            path: "/slow.png",
            status: "200 OK",
            mime: "image/png",
            body: favicon_fixture_png(red),
            gate: Some((arrived_tx, release_rx)),
        },
    ]);
    let (new_base, new_peer) = favicon_peer(vec![
        favicon_response(
            "/new",
            "text/html",
            b"<!doctype html><title>New</title><link rel='icon' href='/new.png'>".to_vec(),
        ),
        favicon_response("/new.png", "image/png", favicon_fixture_png(blue)),
    ]);
    let (mut app, tab, _render_started) = first_paint_app();
    app.navigate_target(
        tab,
        NavigationTarget::Url(old_base.join("old").unwrap()),
        HistoryMode::Push,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while arrived_rx.try_recv().is_err() {
        app.poll_network();
        assert!(
            Instant::now() < deadline,
            "slow favicon request never arrived"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    app.navigate_target(
        tab,
        NavigationTarget::Url(new_base.join("new").unwrap()),
        HistoryMode::Push,
    );
    wait_for_tab_favicon(&mut app, tab, blue);
    release_tx.send(()).unwrap();
    old_peer.join().unwrap();
    new_peer.join().unwrap();
    for _ in 0..20 {
        app.poll_network();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        app.tabs.active().favicon.as_ref().unwrap().pixels()[0],
        blue
    );
}

#[test]
fn favicon_missing_or_non_image_response_leaves_placeholder() {
    let (base, peer) = favicon_peer(vec![
        favicon_response(
            "/missing",
            "text/html",
            b"<!doctype html><title>Missing</title><link rel='icon' href='/bad.png'>".to_vec(),
        ),
        favicon_response("/bad.png", "text/html", b"<p>not an image</p>".to_vec()),
        FaviconPeerResponse {
            path: "/favicon.ico",
            status: "404 Not Found",
            mime: "text/html",
            body: b"missing".to_vec(),
            gate: None,
        },
    ]);
    let (mut app, tab, _render_started) = first_paint_app();
    app.navigate_target(
        tab,
        NavigationTarget::Url(base.join("missing").unwrap()),
        HistoryMode::Push,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        drive_favicon_test(&mut app, tab);
        if app.pages[&tab].navigation.pending.is_none() && !app.pages[&tab].favicon.pending() {
            break;
        }
        assert!(Instant::now() < deadline, "missing favicon did not settle");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(app.tabs.active().favicon.is_none());
    peer.join().unwrap();
}

/// Runs the shell until no page transfer is in flight, or fails at the deadline.
fn drain_page_fetches(app: &mut BrowserApp) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !app.pending_fetches.is_empty() {
        app.poll_network();
        assert!(Instant::now() < deadline, "a page transfer never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn polling_a_response_leaves_javascript_to_the_page_pump() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let peer = std::thread::spawn(move || {
        serve_requests(&listener, 1, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
        })
    });
    let (mut app, tab) = headless_app_with("<p>page</p>");
    let page = app.pages.get_mut(&tab).unwrap();
    page.set_source(PageSource {
        html: "<title>before</title>".into(),
        title: "before".into(),
        target: NavigationTarget::Url(url),
    });
    page.page
        .queue_script(
            "fetch('/api').then(function(r){return r.text()}).then(function(s){document.title=s})",
        )
        .unwrap();
    page.page.run_one_turn_without_render().unwrap().unwrap();
    app.poll_network();
    drain_page_fetches(&mut app);
    peer.join().unwrap();
    let page = app.pages.get_mut(&tab).unwrap();
    assert_eq!(page.page.document_title().as_deref(), Some("before"));
    assert!(page.page.has_pending_immediate_work());
    page.page
        .pump_until_idle_without_render(Duration::from_secs(1))
        .unwrap();
    assert_eq!(page.page.document_title().as_deref(), Some("ok"));
}

#[test]
fn a_full_page_queue_defers_rejections_without_losing_them() {
    use render_core::page::{Page, PageOptions};

    let (mut app, tab) = headless_app_with("<p>page</p>");
    let page = app.pages.get_mut(&tab).unwrap();
    let url = Url::parse("https://example.test/").unwrap();
    let mut options = PageOptions::default();
    options.event_loop_limits.max_pending_tasks = 1;
    page.page = Page::with_options_and_url("<title>1</title>", options, &url);
    page.page
        .queue_script(
            "fetch('/a', {method: 'UNSUPPORTED'}).catch(e => document.title += 'A' + e.name);
         fetch('/b', {method: 'UNSUPPORTED'}).catch(e => document.title += 'B' + e.name);",
        )
        .unwrap();
    page.page.run_one_turn_without_render().unwrap().unwrap();
    page.page.queue_script("document.title += '2'").unwrap();
    for (remaining, expected) in [
        (2, "12"),
        (1, "12ATypeError"),
        (0, "12ATypeErrorBTypeError"),
    ] {
        app.poll_network();
        assert_eq!(app.pending_fetches.len(), remaining);
        let page = app.pages.get_mut(&tab).unwrap();
        page.page.run_one_turn_without_render().unwrap().unwrap();
        assert_eq!(page.page.document_title().as_deref(), Some(expected));
    }
}

#[test]
fn navigation_discards_a_ready_response_from_the_previous_document() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let peer = std::thread::spawn(move || {
        serve_requests(&listener, 1, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
        })
    });
    let (mut app, tab) = headless_app_with("<p>page</p>");
    let page = app.pages.get_mut(&tab).unwrap();
    let source = PageSource {
        html: "<title>initial</title>".into(),
        title: "initial".into(),
        target: NavigationTarget::Url(url),
    };
    page.set_source(source.clone());
    page.page.queue_script("fetch('/previous')").unwrap();
    page.page.run_one_turn_without_render().unwrap().unwrap();
    let request = page.page.take_pending_fetch_requests().pop().unwrap();
    app.submit_page_fetch(tab, &request);
    peer.join().unwrap();
    let page = app.pages.get_mut(&tab).unwrap();
    page.set_source(source);
    page.page
        .queue_script("fetch('/new').then(function(){document.title='stale'})")
        .unwrap();
    page.page.run_one_turn_without_render().unwrap().unwrap();
    let new_request = page.page.take_pending_fetch_requests().pop().unwrap();
    assert_eq!(request.id, new_request.id);
    drain_page_fetches(&mut app);
    let page = app.pages.get_mut(&tab).unwrap();
    page.page
        .pump_until_idle_without_render(Duration::from_secs(1))
        .unwrap();
    assert_eq!(page.page.document_title().as_deref(), Some("initial"));
}

#[test]
fn a_same_origin_fetch_stores_the_cookies_its_response_sets() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind page origin");
    let port = listener.local_addr().expect("local address").port();
    let page_origin = std::thread::spawn(move || {
        serve_requests(&listener, 1, |_| {
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Set-Cookie: session=xyz; Path=/; Max-Age=600\r\n\
             Content-Length: 2\r\nConnection: close\r\n\r\n{}"
                .to_owned()
        })
    });

    // The page itself is served from the same origin as the request it makes.
    let (mut app, tab) = headless_app_with("<!doctype html><p>page</p>");
    app.pages.insert(
        tab,
        PageState::new(PageSource {
            html: "<!doctype html><p>page</p>".into(),
            title: "page".into(),
            target: NavigationTarget::Url(
                Url::parse(&format!("http://127.0.0.1:{port}/")).expect("page URL"),
            ),
        }),
    );
    app.submit_page_fetch(
        tab,
        &render_core::js::PendingFetch {
            id: 4,
            url: format!("http://127.0.0.1:{port}/api/login"),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: None,
            credentials: render_core::js::FetchCredentials::SameOrigin,
        },
    );
    drain_page_fetches(&mut app);
    let _ = page_origin.join().expect("page origin thread");

    let later =
        FetchRequest::get(Url::parse(&format!("http://127.0.0.1:{port}/account")).expect("URL"));
    assert_eq!(
        app.cookies.decorate_request(later).cookie.as_deref(),
        Some("session=xyz"),
        "the cookie a same-origin fetch response sets is kept for later requests"
    );
}

#[test]
fn a_cross_origin_put_is_sent_only_after_its_preflight_allows_it() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind other origin");
    let port = listener.local_addr().expect("local address").port();
    let other_origin = std::thread::spawn(move || {
        serve_requests(&listener, 2, |request| {
            if request.method() == "OPTIONS" {
                "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: null\r\n\
                 Access-Control-Allow-Methods: PUT\r\nAccess-Control-Allow-Headers: x-token\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            } else {
                "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: null\r\n\
                 Content-Length: 2\r\nConnection: close\r\n\r\nok"
                    .to_owned()
            }
        })
    });

    let (mut app, tab) = headless_app_with("<!doctype html><p>page</p>");
    app.submit_page_fetch(
        tab,
        &render_core::js::PendingFetch {
            id: 2,
            url: format!("http://127.0.0.1:{port}/items/1"),
            method: "PUT".to_owned(),
            headers: vec![("X-Token".to_owned(), "t".to_owned())],
            body: Some("{}".to_owned()),
            credentials: render_core::js::FetchCredentials::SameOrigin,
        },
    );
    drain_page_fetches(&mut app);
    let served = other_origin.join().expect("other origin thread");

    let methods: Vec<&str> = served.iter().map(ReceivedRequest::method).collect();
    assert_eq!(methods, ["OPTIONS", "PUT"], "the PUT follows its preflight");
    assert_eq!(served[0].header("origin"), Some("null"));
    assert_eq!(
        served[0].header("access-control-request-method"),
        Some("PUT")
    );
    assert_eq!(
        served[0].header("access-control-request-headers"),
        Some("x-token")
    );
    assert_eq!(served[1].header("origin"), Some("null"));
    assert_eq!(served[1].header("x-token"), Some("t"));
    assert_eq!(served[1].body, b"{}".to_vec());
}

#[test]
fn a_refused_preflight_keeps_the_request_from_being_sent() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind other origin");
    let port = listener.local_addr().expect("local address").port();
    let other_origin = std::thread::spawn(move || {
        serve_requests(&listener, 1, |_| {
            // No Access-Control-Allow-Origin: the preflight is refused.
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        })
    });

    let (mut app, tab) = headless_app_with("<!doctype html><p>page</p>");
    app.submit_page_fetch(
        tab,
        &render_core::js::PendingFetch {
            id: 3,
            url: format!("http://127.0.0.1:{port}/items/1"),
            method: "DELETE".to_owned(),
            headers: Vec::new(),
            body: None,
            credentials: render_core::js::FetchCredentials::SameOrigin,
        },
    );
    drain_page_fetches(&mut app);
    let served = other_origin.join().expect("other origin thread");

    let methods: Vec<&str> = served.iter().map(ReceivedRequest::method).collect();
    assert_eq!(methods, ["OPTIONS"], "the DELETE is never sent");
}

#[test]
fn a_cross_origin_page_fetch_carries_no_cookies() {
    use std::io::Write;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind other origin");
    let port = listener.local_addr().expect("local address").port();
    let other_origin = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept the page's fetch");
        let received = read_http_request(&mut stream);
        let response = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 6\r\n\
                        Connection: close\r\n\r\nsecret";
        stream
            .write_all(response.as_bytes())
            .expect("send response");
        received
    });

    // A cookie the browser already holds for that host, from the profile store.
    let directory =
        std::env::temp_dir().join(format!("render-cors-cookies-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("scratch directory");
    std::fs::write(
        directory.join("cookies.txt"),
        "# rENDER cookie store v1\nsession\tabc\t127.0.0.1\t/\t1\t0\t0\t-\t4102444800\n",
    )
    .expect("cookie store");
    let (mut app, tab) = headless_app_with("<!doctype html><p>page</p>");
    app.cookies = crate::profile::ProfileCookies::open(Some(directory.clone()));

    app.submit_page_fetch(
        tab,
        &render_core::js::PendingFetch {
            id: 1,
            url: format!("http://127.0.0.1:{port}/data"),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: None,
            credentials: render_core::js::FetchCredentials::SameOrigin,
        },
    );
    let received = other_origin.join().expect("other origin thread");
    let _ = std::fs::remove_dir_all(&directory);

    assert_eq!(
        received.header("cookie"),
        None,
        "a cross-origin fetch must not send the browser's cookies"
    );
}

#[test]
fn a_post_form_sends_its_urlencoded_body_and_commits_the_response() {
    use std::io::Write;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local origin");
    let port = listener.local_addr().expect("local address").port();
    let origin = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept the form submission");
        let received = read_http_request(&mut stream);
        let echoed = String::from_utf8_lossy(&received.body).into_owned();
        let page = format!("<!doctype html><title>signed in</title><p id=echo>{echoed}</p>");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("send response");
        received
    });

    let action = format!("http://127.0.0.1:{port}/login?next=/home");
    let (mut app, tab) = headless_app_with(&format!(
        "<!doctype html><form action='{action}' method=post>\
         <input name=user value='a b&c'><button id=submit>Sign in</button></form>"
    ));
    let submit = {
        let dom = app.pages.get(&tab).expect("page").page.document().dom();
        find_id(dom, "submit")
    };
    let document_url = app
        .pages
        .get(&tab)
        .expect("page")
        .navigation
        .committed()
        .target
        .history_url();
    let navigation = {
        let page = app.pages.get(&tab).expect("page");
        crate::content_interaction::content_navigation(
            page.page.document().dom(),
            submit,
            &document_url,
            &|_| true,
        )
    };
    let Some(crate::content_interaction::ContentNavigation::Post { url, body }) = navigation else {
        panic!("a POST form must yield a POST navigation");
    };
    app.submit_form_navigation(tab, url, body);

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        app.poll_network();
        let committed = app
            .pages
            .get(&tab)
            .expect("page")
            .navigation
            .committed()
            .html
            .clone();
        if committed.contains("id=echo") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the POST response never committed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let received = origin.join().expect("origin thread");
    assert_eq!(received.request_line, "POST /login?next=/home HTTP/1.1");
    assert_eq!(received.header("sec-fetch-mode"), Some("navigate"));
    assert_eq!(received.header("sec-fetch-dest"), Some("document"));
    assert_eq!(received.header("sec-fetch-site"), None);
    assert_eq!(
        received.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(received.body, b"user=a+b%26c".to_vec());
    let committed = app
        .pages
        .get(&tab)
        .expect("page")
        .navigation
        .committed()
        .html
        .clone();
    assert!(
        committed.contains("user=a+b%26c"),
        "the committed document is the server's response to the POST"
    );
}

/// Runs a page's inline scripts the way the shell does on its first pass.
fn run_page_scripts(app: &mut BrowserApp, tab: TabId) {
    app.pages.get_mut(&tab).expect("page").styles_resolved = true;
    app.start_classic_scripts(tab);
    let page = app.pages.get_mut(&tab).expect("page");
    let _ = page.run_page_turns();
}

fn tab_address(app: &BrowserApp, tab: TabId) -> String {
    app.tabs
        .tabs()
        .iter()
        .find(|candidate| candidate.id == tab)
        .expect("tab exists")
        .address
        .clone()
}

const PAGE_URL: &str = "file:///rENDER-test-fixtures/page.html";

#[test]
fn a_timer_script_navigation_reaches_the_browser_navigation_drain() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><script>\
         setTimeout(function(){ location.replace('https://127.0.0.1:9/next'); }, 0);\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    let _ = app.pages.get_mut(&tab).expect("page").run_page_turns();
    app.drain_all_script_navigations();
    let page = app.pages.get(&tab).expect("page");
    assert_eq!(
        page.navigation.pending_url().map(Url::as_str),
        Some("https://127.0.0.1:9/next"),
        "a timer navigation must survive the pump that observes it"
    );
}

#[test]
fn a_timer_cookie_write_reaches_the_http_jar() {
    let html = "<!doctype html><script>\
                setTimeout(function(){ document.cookie = 'probe=1; max-age=3600; path=/'; }, 0);\
                </script>";
    let (mut app, tab) = headless_app_with(html);
    let url = Url::parse("https://example.test/page").expect("test URL");
    app.pages
        .get_mut(&tab)
        .expect("page")
        .navigation
        .commit(PageSource {
            html: html.into(),
            title: "probe".to_owned(),
            target: NavigationTarget::Url(url.clone()),
        });
    run_page_scripts(&mut app, tab);
    let BrowserApp { pages, cookies, .. } = &mut app;
    let page = pages.get_mut(&tab).expect("page");
    page.sync_js_cookies(cookies);
    let header = cookies.cookie_header(&url);
    assert!(header.contains("probe=1"), "{header}");
}

#[test]
fn a_push_state_moves_the_address_and_history_without_loading_anything() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         history.pushState({ step: 1 }, '', '/app/next?x=1');\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);

    let page = app.pages.get(&tab).expect("page");
    assert_eq!(page.history.len(), 2);
    assert_eq!(page.history.current().url.as_str(), "file:///app/next?x=1");
    assert_eq!(
        page.navigation.committed().target.display_address(),
        "file:///app/next?x=1"
    );
    assert_eq!(tab_address(&app, tab), "file:///app/next?x=1");
}

#[test]
fn a_replace_state_rewrites_the_current_entry_without_growing_history() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         history.replaceState(null, '', '/app/here');\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);

    let page = app.pages.get(&tab).expect("page");
    assert_eq!(page.history.len(), 1);
    assert_eq!(page.history.current().url.as_str(), "file:///app/here");
    assert_eq!(tab_address(&app, tab), "file:///app/here");
}

#[test]
fn a_cross_origin_push_state_is_refused_and_leaves_the_history_alone() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         try { history.pushState(null, '', 'https://other.test/'); document.title = 'pushed'; }\
         catch (error) { document.title = 'refused'; }\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);

    let page = app.pages.get_mut(&tab).expect("page");
    page.sync_committed_title();
    assert_eq!(page.navigation.committed().title, "refused");
    assert_eq!(page.history.len(), 1);
    assert_eq!(tab_address(&app, tab), PAGE_URL);
}

#[test]
fn history_back_after_a_push_state_returns_to_the_entry_before_it() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         history.pushState(null, '', '/app/next');\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);
    assert_eq!(tab_address(&app, tab), "file:///app/next");

    let page = app.pages.get_mut(&tab).expect("page");
    page.page
        .queue_script("history.back();")
        .expect("script should queue");
    let _ = page.run_page_turns();
    app.drain_history_requests(tab);

    let page = app.pages.get(&tab).expect("page");
    assert!(!page.history.can_go_back(), "the original entry is first");
    assert!(
        page.history.can_go_forward(),
        "the pushed entry stays ahead"
    );
    assert_eq!(page.history.current().url.as_str(), PAGE_URL);
    assert_eq!(tab_address(&app, tab), PAGE_URL);
}

#[test]
fn a_back_after_push_state_stays_in_the_document_and_fires_popstate() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         window.kept = 'yes';\
         window.addEventListener('popstate', function (event) {\
           document.title = 'pop:' + (event.state && event.state.step) + ':' + kept;\
         });\
         history.pushState({ step: 1 }, '', '/app/one');\
         history.pushState({ step: 2 }, '', '/app/two');\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);
    assert_eq!(tab_address(&app, tab), "file:///app/two");

    let page = app.pages.get_mut(&tab).expect("page");
    page.page
        .queue_script("history.back();")
        .expect("script should queue");
    let _ = page.run_page_turns();
    app.drain_history_requests(tab);

    // The traversal stayed in the document: its script global survived and the
    // popstate handler ran with the state of the entry reached.
    let page = app.pages.get_mut(&tab).expect("page");
    page.sync_committed_title();
    assert_eq!(page.navigation.committed().title, "pop:1:yes");
    assert_eq!(page.history.current().url.as_str(), "file:///app/one");
    assert_eq!(tab_address(&app, tab), "file:///app/one");
}

#[test]
fn history_length_counts_the_session_entries_at_the_start_of_each_turn() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         history.pushState(null, '', '/app/one');\
         history.pushState(null, '', '/app/two');\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);

    let page = app.pages.get_mut(&tab).expect("page");
    page.page
        .queue_script("document.title = 'len:' + history.length;")
        .expect("script should queue");
    let _ = page.run_page_turns();
    page.sync_committed_title();
    assert_eq!(page.navigation.committed().title, "len:3");
}

#[test]
fn a_back_out_of_a_replaced_document_loads_the_entry_it_reaches() {
    let (mut app, tab) = headless_app_with(
        "<!doctype html><title>start</title><script>\
         window.addEventListener('popstate', function () { document.title = 'popped'; });\
         history.pushState({ step: 1 }, '', '/app/one');\
         </script>",
    );
    run_page_scripts(&mut app, tab);
    app.drain_history_requests(tab);

    // A link to another document pushes an entry and replaces the document.
    let other = Url::parse("file:///rENDER-test-fixtures/other.html").expect("test URL");
    app.navigate_target(tab, NavigationTarget::Url(other), HistoryMode::Push);
    assert_eq!(app.pages.get(&tab).expect("page").history.len(), 3);

    // The entry made in the replaced document is loaded rather than given a
    // popstate: that document is gone, so the new one must read the entry.
    app.navigate_target(
        tab,
        NavigationTarget::Url(Url::parse(PAGE_URL).expect("test URL")),
        HistoryMode::Current,
    );
    let page = app.pages.get_mut(&tab).expect("page");
    page.page
        .queue_script("history.back();")
        .expect("script should queue");
    let _ = page.run_page_turns();
    app.drain_history_requests(tab);

    let page = app.pages.get(&tab).expect("page");
    assert_eq!(page.history.current().url.as_str(), "file:///app/one");
    assert_eq!(tab_address(&app, tab), "file:///app/one");
}

#[test]
fn primary_button_release_is_recognised_for_the_left_button_only() {
    use winit::event::{DeviceEvent, ElementState};
    assert!(crate::app::is_primary_button_release(
        &DeviceEvent::Button {
            button: 0,
            state: ElementState::Released,
        }
    ));
    assert!(!crate::app::is_primary_button_release(
        &DeviceEvent::Button {
            button: 0,
            state: ElementState::Pressed,
        }
    ));
    assert!(!crate::app::is_primary_button_release(
        &DeviceEvent::Button {
            button: 1,
            state: ElementState::Released,
        }
    ));
}

#[test]
fn zoom_shortcuts_menu_and_wheel_are_bounded_and_tab_local() {
    use render_browser::chrome::popup::Command;
    use render_browser::model::TabIntent;
    let (mut app, tab) = headless_app_with("<main>first</main>");
    let top = app.layout.as_ref().unwrap().chrome_height;
    app.cursor = Point {
        x: 110.0,
        y: top as f32 + 110.0,
    };
    app.modifiers = browser_primary() | ModifiersState::SHIFT;
    app.handle_keyboard(&pressed_character("+"));
    assert_eq!(app.pages[&tab].zoom.percent(), 110);
    assert_eq!(app.pages[&tab].requested_viewport.width, 727);
    let client = app.content_cursor().unwrap();
    assert!((client.x - 100.0).abs() < 0.001 && (client.y - 100.0).abs() < 0.001);
    app.modifiers = ModifiersState::CONTROL;
    app.handle_mouse_wheel(MouseScrollDelta::LineDelta(0.0, 1.0));
    assert_eq!(app.pages[&tab].zoom.percent(), 125);
    assert!(!app.flush_pending_scroll());
    app.modifiers = ModifiersState::ALT;
    app.handle_keyboard(&pressed_character("f"));
    app.modifiers = ModifiersState::empty();
    for _ in 0..4 {
        app.handle_keyboard(&pressed_named(NamedKey::ArrowUp));
    }
    assert_eq!(
        app.popup.as_ref().unwrap().list.selected(),
        Some(Command::ZoomReset(125))
    );
    app.handle_keyboard(&pressed_named(NamedKey::Enter));
    assert_eq!(app.pages[&tab].zoom.percent(), 100);
    app.modifiers = browser_primary();
    for _ in 0..16 {
        app.handle_keyboard(&pressed_character("-"));
    }
    assert_eq!(app.pages[&tab].zoom.percent(), 50);
    app.handle_tab_intent(TabIntent::New);
    assert_eq!(app.pages[&app.tabs.active_id()].zoom.percent(), 100);
    app.handle_tab_intent(TabIntent::Activate(tab));
    assert_eq!(app.pages[&tab].zoom.percent(), 50);
    for _ in 0..16 {
        app.handle_keyboard(&pressed_character("="));
    }
    assert_eq!(app.pages[&tab].zoom.percent(), 300);
    app.handle_keyboard(&pressed_character("0"));
    assert_eq!(app.pages[&tab].zoom.percent(), 100);
    app.modifiers = ModifiersState::ALT | ModifiersState::CONTROL;
    app.handle_keyboard(&pressed_character("="));
    assert_eq!(app.pages[&tab].zoom.percent(), 100);
}

#[test]
fn zoom_reflows_real_css_and_shares_the_source_across_scroll_frames() {
    let fonts = Arc::new(SystemFontBackend::load().unwrap());
    let worker_fonts = Arc::clone(&fonts);
    let loader = render_browser::font_faces::DocumentFontLoader::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions::default(),
        move |job: RenderJob<PageRenderPayload>, cancellation: &RenderCancellation| {
            tx.send(Arc::clone(&job.source_snapshot)).unwrap();
            crate::render_worker::process_page_render(job, cancellation, &worker_fonts, &loader)
        },
        || {},
    )
    .unwrap();
    let (mut app, tab) = headless_app_with_render_worker(
        "<!doctype html><style>body{margin:0;height:4000px}#box{width:100px;height:40px;background:red}
         @media(max-width: 350px){#box{width:200px;background:lime}}</style><div id=box></div>",
        worker, fonts);
    app.layout = Some(ChromeLayout::new(800, 600, 2.0, app.tabs.tabs()));
    let top = app.layout.as_ref().unwrap().chrome_height;
    let source = Arc::clone(&app.pages[&tab].navigation.committed().html);
    let node = find_id(app.pages[&tab].page.document().dom(), "box");
    let wait = |app: &mut BrowserApp, width: u32| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            app.poll_render_worker();
            app.recover_unresolved_render_requests();
            let page = &app.pages[&tab];
            if page.viewport.width == width && page.expected_render.is_none() && !page.render_dirty
            {
                break;
            }
            assert!(Instant::now() < deadline, "waiting for CSS width {width}");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    app.schedule_page_render_for_tab(tab);
    wait(&mut app, 400);
    assert_eq!(app.pages[&tab].frame[10], 0x00ff_0000);
    app.modifiers = browser_primary();
    app.handle_keyboard(&pressed_character("="));
    app.handle_keyboard(&pressed_character("="));
    wait(&mut app, 320);
    let page = &app.pages[&tab];
    assert_eq!(app.layout.as_ref().unwrap().chrome_height, top);
    assert_eq!(page.surface_size.width, 800);
    assert!((page.geometry[&node.as_u64()].width - 200.0).abs() < 0.01);
    assert_eq!(page.frame[490], 0x0000_ff00);
    app.cursor = Point {
        x: 490.0,
        y: top as f32 + 40.0,
    };
    assert_eq!(app.content_node_at_cursor(), Some(node));
    let page = &mut app.pages.get_mut(&tab).unwrap().page;
    page.queue_script(
        "[innerWidth,devicePixelRatio,document.getElementById('box').offsetWidth].join(',')",
    )
    .unwrap();
    let turn = page.run_one_turn_reference().unwrap().unwrap();
    assert_eq!(
        turn.executions[0].result.as_ref().unwrap().value,
        render_core::js::JsValue::String("320,2.5,200".into())
    );
    app.modifiers = ModifiersState::empty();
    app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
        0.0, -100.0,
    )));
    assert!(app.flush_pending_scroll());
    assert!((app.pages[&tab].scroll.offset_y() - 40.0).abs() < 0.01);
    wait(&mut app, 320);
    let snapshots: Vec<_> = rx.try_iter().collect();
    assert!(snapshots.len() >= 3);
    assert!(snapshots.iter().all(|s| Arc::ptr_eq(s, &source)));
}

/// A real wheel scroll must reach the document and Window.
#[test]
fn root_wheel_scroll_notifies_document_and_window() {
    let (mut app, tab) = headless_app_with(
        r"<main style='height:4000px'>scroll</main><script>
          var log = [];
          function record(e) {
              log.push((this === window ? 'W' : 'D') + ':' + scrollY + ':' +
                  (e.target === document) + ':' + e.bubbles + ':' + e.cancelable);
          }
          document.addEventListener('scroll', record);
          window.addEventListener('scroll', record);
          </script>",
    );
    run_page_scripts(&mut app, tab);
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.cursor = Point {
        x: 200.0,
        y: f32::from(u16::try_from(chrome).expect("small chrome height")) + 20.0,
    };
    app.pages
        .get_mut(&tab)
        .unwrap()
        .scroll
        .update_metrics(4000.0, 560.0);
    app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
        0.0, -120.0,
    )));
    assert!(app.flush_pending_scroll());
    let page = app.pages.get_mut(&tab).unwrap();
    let _ = page.run_page_turns();
    page.page.queue_script("log.join('|')").unwrap();
    let turn = page.page.run_one_turn_reference().unwrap().unwrap();
    assert_eq!(
        turn.executions[0].result.as_ref().unwrap().value,
        render_core::js::JsValue::String("D:120:true:true:false|W:120:true:true:false".into())
    );
}

#[test]
fn wheel_events_coalesce_until_the_next_redraw() {
    let (mut app, tab) = headless_app_with("<main style='height:4000px'>scroll</main>");
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    app.cursor = Point {
        x: 200.0,
        y: f32::from(u16::try_from(chrome_height).expect("chrome height is small")) + 20.0,
    };
    {
        let page = app.pages.get_mut(&tab).expect("page");
        page.scroll.update_metrics(4_000.0, 560.0);
    }
    for _ in 0..8 {
        app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, -16.0,
        )));
    }
    assert!(
        app.pages[&tab].scroll.offset_y().abs() < f32::EPSILON,
        "a wheel event must only accumulate; the redraw applies the frame"
    );
    assert!(app.flush_pending_scroll());
    assert!(
        (app.pages[&tab].scroll.offset_y() - 128.0).abs() < f32::EPSILON,
        "one redraw applies the sum of every event since the previous frame"
    );
    assert!(
        !app.flush_pending_scroll(),
        "a second flush with no new wheel input must not scroll again"
    );
}

#[test]
fn native_wheel_burst_submits_before_page_work_and_redraw_cannot_repeat_it() {
    let (mut app, tab) = headless_app_with(
        r"<main style='height:4000px'>scroll</main><script>
        var phases=[];
        document.addEventListener('scroll',()=>phases.push('document:'+scrollY));
        window.addEventListener('scroll',()=>phases.push('window:'+scrollY));
        </script>",
    );
    run_page_scripts(&mut app, tab);
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.cursor = Point {
        x: 200.0,
        y: f32::from(u16::try_from(chrome).unwrap()) + 20.0,
    };
    app.pages
        .get_mut(&tab)
        .unwrap()
        .scroll
        .update_metrics(4000.0, 560.0);
    app.pages
        .get_mut(&tab)
        .unwrap()
        .page
        .queue_script("phases.push('work:'+scrollY)")
        .unwrap();
    for _ in 0..8 {
        app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, -16.0,
        )));
    }
    assert!(app.pages[&tab].scroll.offset_y().abs() < f32::EPSILON);
    assert!(app.flush_pending_scroll_before_page_work());
    assert!((app.pages[&tab].scroll.offset_y() - 128.0).abs() < f32::EPSILON);
    assert!(
        !app.flush_pending_scroll(),
        "platform redraw must not resubmit the same burst"
    );
    let page = app.pages.get_mut(&tab).unwrap();
    let _ = page.run_page_turns();
    page.page.queue_script("phases.filter(x=>x!=='work:128').join('|')+';'+phases.filter(x=>x==='work:128').length").unwrap();
    let turn = page.page.run_one_turn_reference().unwrap().unwrap();
    assert_eq!(
        turn.executions[0].result.as_ref().unwrap().value,
        render_core::js::JsValue::String("document:128|window:128;1".into())
    );
    // An old focus/document stream must not scroll a new interaction.
    app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
        0.0, -40.0,
    )));
    app.invalidate_native_input();
    assert!(!app.flush_pending_scroll_before_page_work());
    assert!(!app.flush_pending_scroll());
    assert!((app.pages[&tab].scroll.offset_y() - 128.0).abs() < f32::EPSILON);
}

#[test]
fn wheel_waits_for_prior_tracked_dom_action_and_preserves_every_bounded_batch() {
    let (mut app, tab) = headless_app_with(
        r"<main id='a' style='height:4000px'><span id='b'>scroll</span></main><script>
        var prior=[];
        document.addEventListener('beforewheel',()=>prior.push('prior:'+scrollY));
        </script>",
    );
    run_page_scripts(&mut app, tab);
    let chrome = app.layout.as_ref().unwrap().chrome_height;
    app.cursor = Point {
        x: 200.0,
        y: f32::from(u16::try_from(chrome).unwrap()) + 20.0,
    };
    app.pages
        .get_mut(&tab)
        .unwrap()
        .scroll
        .update_metrics(4000.0, 560.0);
    let dom = app.pages[&tab].page.document().dom();
    let document = dom.document();
    let a = find_id(dom, "a");
    let b = find_id(dom, "b");
    let origin = app.native_origin().unwrap();
    app.enqueue_native_work(
        Work {
            origin,
            phase: Phase::Direct,
            event: Some(PageDomEvent::new(document, "beforewheel")),
            mouse: None,
            completion: Completion::None,
        },
        0,
    );
    assert!(
        app.native_input.pending(),
        "prior tracked DOM action is unresolved"
    );
    app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
        0.0, -32.0,
    )));
    assert!(!app.flush_pending_scroll_before_page_work());
    assert!(
        !app.flush_pending_scroll(),
        "redraw cannot jump ahead of older tracked action"
    );
    assert!(app.pages[&tab].scroll.offset_y().abs() < f32::EPSILON);
    // A pathological sequence exceeding the native queue's fixed limit must
    // backpressure older work, not discard any distinct-target wheel batch.
    for i in 0..140 {
        app.enqueue_native_wheel_target(
            origin,
            app.cursor,
            Some(if i % 2 == 0 { a } else { b }),
            1.0,
        );
        assert!(app.native_input.queued_len() <= 128, "bounded wheel FIFO");
    }
    drain_native_test(&mut app);
    assert!(
        (app.pages[&tab].scroll.offset_y() - 172.0).abs() < f32::EPSILON,
        "every queued wheel delta preserved"
    );
    let page = app.pages.get_mut(&tab).unwrap();
    for _ in 0..256 {
        if page.page.run_one_turn_reference().unwrap().is_none() {
            break;
        }
    }
    page.page.queue_script("prior.join('|')").unwrap();
    let turn = page.page.run_one_turn_reference().unwrap().unwrap();
    assert_eq!(
        turn.executions[0].result.as_ref().unwrap().value,
        render_core::js::JsValue::String("prior:0".into())
    );
}

/// A hover change under a stationary pointer needs a new style pass, but it
/// must not replace the retained scroll frame. The user keeps scrolling while
/// the styled frame builds in the background.
#[test]
fn a_hover_change_during_scroll_keeps_the_composited_frame() {
    hover_change_during_scroll_uses_independent_worker(true);
}

#[test]
fn a_hover_change_during_scroll_without_bands_replays_the_exact_accepted_scene() {
    hover_change_during_scroll_uses_independent_worker(false);
}

fn hover_change_during_scroll_uses_independent_worker(with_bands: bool) {
    let fonts = Arc::new(SystemFontBackend::load().expect("system fonts load"));
    let submissions = Arc::new(AtomicUsize::new(0));
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions {
            queue_capacity: 4,
            worker_count: 1,
        },
        {
            let submissions = Arc::clone(&submissions);
            move |_job: RenderJob<PageRenderPayload>,
                  _cancellation: &RenderCancellation|
                  -> Result<PageRenderFrame, RenderFailure> {
                submissions.fetch_add(1, Ordering::SeqCst);
                Err(RenderFailure::Cancelled)
            }
        },
        || {},
    )
    .expect("render worker starts");
    let (mut app, tab) =
        headless_app_with_render_worker("<main>scroll</main>", worker, Arc::clone(&fonts));
    app.compositor_worker = Some(
        render_browser::compositor::start_compositor_worker(fonts, || {})
            .expect("compositor worker starts"),
    );
    let chrome_height = app.layout.as_ref().expect("chrome layout").chrome_height;
    app.cursor = Point {
        x: 200.0,
        y: f32::from(u16::try_from(chrome_height).expect("chrome height is small")) + 20.0,
    };
    // The headless fixture's compositor is authored for RENDER_TEST_VIEWPORT,
    // so make the window's content area match it exactly.
    app.frame_size = WindowSize::new(
        RENDER_TEST_VIEWPORT.width,
        RENDER_TEST_VIEWPORT.height + chrome_height,
    );
    let viewport = RENDER_TEST_VIEWPORT;
    {
        let page = app.pages.get_mut(&tab).expect("page");
        page.viewport = viewport;
        page.compositor = with_bands.then(simple_compositor);
        page.paint_scene = Some(Arc::new(render_core::paint::PaintScene::from_display_list(
            simple_scroll_list(),
        )));
        page.raster_background = Color::WHITE;
        page.scroll.update_metrics(4_000.0, viewport.height as f32);
        // A non-empty chain that the pointer no longer hits: the first scroll
        // reports a hover change, which used to force a full render instead of
        // a composited scroll frame.
        page.interaction.hovered = HashSet::from([page.page.document().dom().document()]);
    }
    app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
        0.0, -16.0,
    )));
    assert!(app.flush_pending_scroll());
    assert!(
        app.pages[&tab].expected_render.is_some(),
        "the hover change still starts a styled frame"
    );
    assert!(
        app.pages[&tab].expected_compositor.is_some(),
        "the exact scroll frame is independent, not displaced by the restyle"
    );
    wait_for_renders(&submissions, 1);

    let deadline = Instant::now() + Duration::from_secs(5);
    while app.pages[&tab].expected_compositor.is_some() {
        app.poll_compositor_worker();
        assert!(
            Instant::now() < deadline,
            "the composited scroll frame never committed"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        app.pages[&tab].frame.len(),
        viewport.width as usize * viewport.height as usize
    );
}

#[test]
fn chrome_buttons_use_the_arrow_cursor_while_the_address_field_uses_text() {
    let (mut app, _tab) = headless_app_with("<main>cursor</main>");
    app.hot = HitTarget::Toolbar(ToolbarButton::Reload);
    assert_eq!(app.hover_cursor_icon(), winit::window::CursorIcon::Default);
    app.hot = HitTarget::NewTab;
    assert_eq!(app.hover_cursor_icon(), winit::window::CursorIcon::Default);
    app.hot = HitTarget::WindowControl(WindowControl::Close);
    assert_eq!(app.hover_cursor_icon(), winit::window::CursorIcon::Default);
    app.hot = HitTarget::AddressBar;
    assert_eq!(app.hover_cursor_icon(), winit::window::CursorIcon::Text);
}

#[test]
fn switching_appearance_invalidates_the_retained_page_raster() {
    let (mut app, tab) = headless_app_with("<main>theme</main>");
    assert_eq!(app.theme, render_browser::chrome::ChromeTheme::Light);
    app.pages.get_mut(&tab).expect("page").compositor = Some(simple_compositor());
    app.apply_chrome_theme(render_browser::chrome::ChromeTheme::Dark);
    assert_eq!(app.theme, render_browser::chrome::ChromeTheme::Dark);
    assert!(
        app.pages[&tab].compositor.is_none(),
        "the old raster was painted with the previous palette"
    );
}

#[path = "scroll_accepted_app_tests.rs"]
mod scroll_accepted_app_tests;

#[path = "stale_scene_pair_tests.rs"]
mod stale_scene_pair_tests;

/// Exercise the actual shell's wheel and hit-routing logic with a rendered
/// fragment tree, including scale conversion; a nested clip must not create a
/// root range, while visible overflow still scrolls. No physical display is
/// required for this application-level regression.
#[test]
#[allow(
    clippy::float_cmp,
    reason = "integer wheel deltas and bounds must be exact"
)]
fn root_wheel_does_not_scroll_unreachable_nested_overflow() {
    for scale in [1.0_f32, 1.5, 2.0] {
        for mode in ["auto", "hidden", "clip", "visible"] {
            let html = format!(
                "<!doctype html><style>html,body{{margin:0;padding:0}} #outer{{width:200px;height:140px;overflow:{mode}}} #child{{width:160px;height:1820px;background:#e02020}} #marker{{width:160px;height:20px;display:block;margin:0;padding:0;background:#20e020}}</style><div id='outer'><div id='child'></div></div><button id='marker'>marker</button>"
            );
            let (mut app, tab) = headless_app_with(&html);
            install_pointer_fixture(&mut app, tab, scale);
            let top = app.layout.as_ref().unwrap().chrome_height as f32;
            app.cursor = Point {
                x: 25.0 * scale,
                y: top + 150.0 * scale,
            };
            app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                0.0,
                -80.0 * f64::from(scale),
            )));
            let changed = app.flush_pending_scroll();
            let page = &app.pages[&tab];
            if mode == "visible" {
                assert!(changed, "visible at DPR {scale}");
                assert_eq!(page.scroll.offset_y(), 80.0);
            } else {
                assert!(!changed, "{mode} at DPR {scale}");
                assert_eq!(page.scroll.max_offset_y(), 0.0);
                assert_eq!(page.scroll.offset_y(), 0.0);
                let marker = find_id(page.page.document().dom(), "marker");
                assert_eq!(
                    app.content_node_at_cursor(),
                    Some(marker),
                    "{mode} at DPR {scale}"
                );
            }
        }
    }
}

#[test]
fn nested_wheel_consumes_inner_then_outer_then_root_with_real_worker() {
    check_native_nested_wheel(false);
}

/// Native classic metrics reserve the horizontal scrollbar that is induced
/// by the inner vertical gutter. Chrome's real wheel input first reaches
/// scrollTop100, then115, then chains outward on the next discrete event.
/// macOS's default is overlay; the no-gutter case above is portable.
#[cfg(not(target_os = "macos"))]
#[test]
fn classic_nested_wheel_consumes_remaining_inner_gutter_then_outer_then_root() {
    check_native_nested_wheel(true);
}

#[allow(
    clippy::float_cmp,
    clippy::too_many_lines,
    reason = "one actual native worker oracle follows exact nested wheel deltas, hit targets and accepted pixels"
)]
fn check_native_nested_wheel(classic: bool) {
    check_native_nested_wheel_phase(classic, false, false);
}

#[test]
fn early_native_wheel_preserves_nested_target_and_exact_accepted_frames() {
    check_native_nested_wheel_phase(false, true, false);
}

#[test]
fn distinct_native_wheel_targets_keep_fifo_nested_scroll_offsets() {
    check_native_nested_wheel_phase(false, true, true);
}

#[allow(
    clippy::float_cmp,
    clippy::too_many_lines,
    reason = "same actual nested pixel and scroll oracle with early event-turn route"
)]
fn check_native_nested_wheel_phase(classic: bool, early: bool, distinct: bool) {
    let fonts = Arc::new(SystemFontBackend::load().unwrap());
    let worker_fonts = Arc::clone(&fonts);
    let loader = render_browser::font_faces::DocumentFontLoader::new();
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions::default(),
        move |job, cancellation| {
            crate::render_worker::process_page_render(job, cancellation, &worker_fonts, &loader)
        },
        || {},
    )
    .unwrap();
    let scrollbar = if classic {
        "#inner,#outer{scrollbar-width:auto}"
    } else {
        "#inner,#outer{scrollbar-width:none}"
    };
    // Make the original no-gutter fixture explicit on every platform;
    // the separate classic case uses the platform's actual 15px gutter.
    let html = "<!doctype html><style>html,body{margin:0;padding:0} #outer{width:180px;height:150px;overflow:auto} #inner{width:160px;height:100px;overflow:auto} #red,#green{width:160px;height:100px} #red{background:#e02020} #green{background:#20e020} #outertail{height:150px;background:#2040e0} #roottail{height:1000px;background:white}</style><div id=outer><div id=inner><div id=red></div><div id=green></div></div><div id=outertail></div></div><div id=roottail></div>"
        .replace("</style>", &format!("{scrollbar}</style>"));
    let (mut app, tab) = headless_app_with_render_worker(&html, worker, fonts);
    let scale = 1.5;
    app.layout = Some(ChromeLayout::new(800, 600, scale, app.tabs.tabs()));
    let top = app.layout.as_ref().unwrap().chrome_height as f32;
    app.cursor = Point {
        x: 20.0 * scale,
        y: top + 20.0 * scale,
    };
    let wait = |app: &mut BrowserApp| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            app.poll_render_worker();
            app.recover_unresolved_render_requests();
            let page = &app.pages[&tab];
            if page.committed_render.is_some_and(|identity| {
                identity.element_scroll_generation
                    == page.page.runtime().element_scroll_generation()
                    && identity.scroll_offset.y.to_bits() == page.scroll.offset_y().to_bits()
            }) && page.expected_render.is_none()
                && !page.render_dirty
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "real nested frame did not commit"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    app.schedule_page_render_for_tab(tab);
    wait(&mut app);
    let red = find_id(app.pages[&tab].page.document().dom(), "red");
    let green = find_id(app.pages[&tab].page.document().dom(), "green");
    let inner = find_id(app.pages[&tab].page.document().dom(), "inner");
    let outer = find_id(app.pages[&tab].page.document().dom(), "outer");
    assert_eq!(app.content_node_at_cursor(), Some(red));
    if distinct {
        app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0,
            -60.0 * f64::from(scale),
        )));
        app.cursor.y = top + 130.0 * scale;
        app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0,
            -30.0 * f64::from(scale),
        )));
        assert!(app.flush_pending_scroll_before_page_work());
        assert!(!app.flush_pending_scroll());
        wait(&mut app);
        let page = &app.pages[&tab];
        let offsets = page.page.runtime().element_scroll_offsets();
        assert_eq!(offsets.get(&inner), Some(&(0.0, 60.0)));
        assert_eq!(offsets.get(&outer), Some(&(0.0, 30.0)));
        assert_eq!(page.scroll.offset_y(), 0.0);
        return;
    }
    let wheel = |app: &mut BrowserApp, delta: f64| {
        app.handle_mouse_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0,
            -delta * f64::from(scale),
        )));
        if early {
            // The native wheel happened over the inner scroller. A later
            // pointer position before the event-turn flush cannot redirect it.
            let cursor = app.cursor;
            app.cursor.x = 500.0;
            assert!(app.flush_pending_scroll_before_page_work());
            app.cursor = cursor;
            assert!(!app.flush_pending_scroll());
        } else {
            assert!(app.flush_pending_scroll());
        }
        wait(app);
    };
    wheel(&mut app, 100.0);
    let page = &app.pages[&tab];
    assert_eq!(
        page.page.runtime().element_scroll_offsets().get(&inner),
        Some(&(0.0, 100.0))
    );
    assert_eq!(page.scroll.offset_y(), 0.0);
    assert_eq!(app.content_node_at_cursor(), Some(green));
    let pixel = 30_usize; // 20 CSS px at the fixture's exact 1.5 DPR.
    assert_eq!(
        page.frame[pixel * page.surface_size.width as usize + pixel],
        0x0020_e020
    );
    if classic {
        // Classic vertical gutter induces a 15px high horizontal bar.
        // Independent Chrome native wheel oracle: this second wheel
        // consumes the remaining 15px in the inner scroller, not outer.
        wheel(&mut app, 130.0);
        let page = &app.pages[&tab];
        let offsets = page.page.runtime().element_scroll_offsets();
        assert_eq!(offsets.get(&inner), Some(&(0.0, 115.0)));
        assert_eq!(offsets.get(&outer).copied().unwrap_or_default(), (0.0, 0.0));
        assert_eq!(page.scroll.offset_y(), 0.0);
        assert_eq!(app.content_node_at_cursor(), Some(green));
        assert_eq!(
            page.frame[pixel * page.surface_size.width as usize + pixel],
            0x0020_e020
        );
    }
    wheel(&mut app, 130.0);
    let page = &app.pages[&tab];
    assert_eq!(
        page.page.runtime().element_scroll_offsets().get(&outer),
        Some(&(0.0, 100.0))
    );
    assert_eq!(page.scroll.offset_y(), 0.0);
    let tail = find_id(page.page.document().dom(), "outertail");
    assert_eq!(app.content_node_at_cursor(), Some(tail));
    wheel(&mut app, 30.0);
    assert_eq!(app.pages[&tab].scroll.offset_y(), 30.0);
}

/// A real localhost response whose body is held until the test releases it.
/// Arrival is sent after reading the HTTP request, never inferred from a
/// queued handle. Cancellation may close the socket before the write.
struct FirstPaintPeer {
    url: Url,
    arrived: std::sync::mpsc::Receiver<Instant>,
    release: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<(ReceivedRequest, std::io::Result<()>)>,
}

impl FirstPaintPeer {
    fn new(path: &str, status: &'static str, mime: &'static str, body: &'static str) -> Self {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!(
            "http://{}{}",
            listener.local_addr().unwrap(),
            path
        ))
        .unwrap();
        let (arrived_tx, arrived) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "no HTTP request reached the peer"
                        );
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("accept request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let request = read_http_request(&mut stream);
            arrived_tx.send(Instant::now()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(20)).unwrap();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let written = stream.write_all(response.as_bytes());
            (request, written)
        });
        Self {
            url,
            arrived,
            release,
            thread,
        }
    }

    fn wait_started(&self) -> Instant {
        self.arrived
            .recv_timeout(Duration::from_secs(20))
            .expect("actual request arrived")
    }

    fn finish(self) -> (ReceivedRequest, std::io::Result<()>) {
        self.release.send(()).unwrap();
        self.thread.join().unwrap()
    }
}

/// Use the actual native worker and report whether each render starts with an
/// already fetched stylesheet batch. Two transfer threads make the network
/// control deterministic even on a single-CPU test runner.
fn first_paint_app() -> (
    BrowserApp,
    TabId,
    std::sync::mpsc::Receiver<(Instant, bool)>,
) {
    let fonts = Arc::new(SystemFontBackend::load().unwrap());
    let worker_fonts = Arc::clone(&fonts);
    let loader = render_browser::font_faces::DocumentFontLoader::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions::default(),
        move |job: RenderJob<PageRenderPayload>, cancellation: &RenderCancellation| {
            let styled =
                matches!(&job.payload, PageRenderPayload::Full(full) if full.style_batch.is_some());
            tx.send((Instant::now(), styled)).unwrap();
            crate::render_worker::process_page_render(job, cancellation, &worker_fonts, &loader)
        },
        || {},
    )
    .unwrap();
    let network = NetworkWorker::start_with_config(
        HttpTransport::new(FetchConfig::default()),
        render_net::NetworkWorkerConfig {
            worker_count: 2,
            ..render_net::NetworkWorkerConfig::default()
        },
    )
    .unwrap();
    let (app, tab) = headless_app_with_render_worker_and_network("", worker, fonts, network);
    (app, tab, rx)
}

fn install_first_paint_document(app: &mut BrowserApp, tab: TabId, base: Url, html: String) {
    app.install_source(
        tab,
        PageSource {
            html: html.into(),
            title: "Static".into(),
            target: NavigationTarget::Url(base),
        },
        true,
    );
    // The real window calls this from relayout_and_render. The test has no
    // window but owns a ChromeLayout and the same page render coordinator.
    app.schedule_page_render_for_tab(tab);
}

fn wait_first_paint(app: &mut BrowserApp, tab: TabId, title: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.poll_network();
        app.poll_render_worker();
        app.recover_unresolved_render_requests();
        // A native event-loop iteration also pumps page/script turns. The
        // stylesheet load event can precede a script and exhaust the bounded
        // turn budget, so polling only transfers and frames would strand it.
        if app.pages[&tab].committed_render.is_some() {
            let changed = app.pages.get_mut(&tab).unwrap().run_page_turns().0;
            if changed {
                app.schedule_page_render_for_tab(tab);
            }
            app.sync_page_title(tab);
            app.start_classic_scripts(tab);
        }
        let page = &app.pages[&tab];
        if page.styles_resolved
            && page.scripts_resolved
            && page.navigation.committed().title == title
            && page.committed_render.is_some()
            && page.expected_render.is_none()
            && !page.render_dirty
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "first styled paint did not settle: title={}",
            page.navigation.committed().title
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn assert_initial_discovery_path(
    app: &mut BrowserApp,
    tab: TabId,
    render_started: &std::sync::mpsc::Receiver<(Instant, bool)>,
    css: &FirstPaintPeer,
    script: &FirstPaintPeer,
    early: bool,
) {
    if !early {
        // With the eager path disabled, exercise the original render-discovery
        // fallback. Neither request has reached a peer at the start of the
        // discarded unstyled render; committing its plan starts them.
        let (_, styled) = render_started
            .recv_timeout(Duration::from_secs(20))
            .unwrap();
        assert!(!styled);
        assert!(css.arrived.try_recv().is_err());
        assert!(script.arrived.try_recv().is_err());
        assert!(app.pages[&tab].pending_style_sheets.is_none());
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.pages[&tab].pending_style_sheets.is_none() {
            app.poll_render_worker();
            assert!(
                Instant::now() < deadline,
                "fallback render did not dispatch stylesheet batch"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(app.pages[&tab].pending_style_sheets.is_some());
    assert!(app.pages[&tab].pending_scripts.is_some());
    assert!(app.pages[&tab].expected_render.is_none());
    assert!(app.pages[&tab].committed_render.is_none());
}

fn first_paint_overlap_frame(early: bool) -> Vec<u32> {
    let css = FirstPaintPeer::new(
        "/sheet.css",
        "200 OK",
        "text/css",
        "html,body{margin:0}#box{width:140px;height:60px;background:rgb(32,224,32)}",
    );
    let script = FirstPaintPeer::new(
        "/app.js",
        "200 OK",
        "text/javascript",
        "document.title='Ran:'+document.getElementById('box').offsetWidth;",
    );
    assert_ne!(
        render_net::Origin::from_url(&css.url),
        render_net::Origin::from_url(&script.url)
    );
    let (mut app, tab, render_started) = first_paint_app();
    let base = css.url.join("/page.html").unwrap();
    app.cookies
        .set_cookie(&base, "fixture=yes; Path=/")
        .unwrap();
    // loading=false is the unchanged render-discovery fallback, not a
    // second binary or a timing result. The document and responses match.
    app.install_source(tab, PageSource {
        html: format!("<!doctype html><title>Static</title><link rel=stylesheet href='{}'><div id=box></div><script src='{}'></script>", css.url, script.url).into(),
        title: "Static".into(),
        target: NavigationTarget::Url(base),
    }, early);
    app.schedule_page_render_for_tab(tab);
    assert_initial_discovery_path(&mut app, tab, &render_started, &css, &script, early);
    let css_started = css.wait_started();
    let script_started = script.wait_started();
    let (script_request, script_write) = script.finish();
    script_write.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.pages[&tab].held_scripts.is_none() {
        app.poll_network();
        assert!(
            Instant::now() < deadline,
            "script was not prepared during CSS transfer"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(app.pages[&tab].pending_style_sheets.is_some());
    assert!(!app.pages[&tab].styles_resolved);
    assert_eq!(app.pages[&tab].navigation.committed().title, "Static");
    assert!(
        render_started.try_recv().is_err(),
        "no native render before both requests start and CSS settles"
    );
    let release_time = Instant::now();
    let (css_request, css_write) = css.finish();
    css_write.unwrap();
    wait_first_paint(&mut app, tab, "Ran:140");
    let (first_render, styled) = render_started.try_recv().unwrap();
    assert!(styled, "the first native render carries fetched CSS");
    assert!(
        css_started <= release_time
            && script_started <= release_time
            && release_time <= first_render
    );
    assert_eq!(css_request.request_line, "GET /sheet.css HTTP/1.1");
    assert_eq!(script_request.request_line, "GET /app.js HTTP/1.1");
    assert_eq!(css_request.header("Cookie"), Some("fixture=yes"));
    assert_eq!(script_request.header("Cookie"), Some("fixture=yes"));
    let page = &app.pages[&tab];
    assert_eq!(page.style_sheets.len(), 1);
    assert_eq!(
        page.frame[10], 0x0020_e020,
        "first cascade paints its green box"
    );
    let box_node = find_id(page.page.document().dom(), "box");
    assert!((page.geometry[&box_node.as_u64()].width - 140.0).abs() < 0.01);
    assert_eq!(page.script_load_errors, 0);
    assert_eq!(page.script_runtime_errors, 0);
    assert_eq!(app.stylesheet_errors, 0);
    eprintln!(
        "FIRST_PAINT_OVERLAP early={early} discarded_unstyled_jobs={} css_received_before_release=true script_received_before_release=true first_styled_render_after_release=true",
        usize::from(!early)
    );
    page.frame.clone()
}

#[test]
fn streaming_prepares_css_script_and_image_before_document_eof() {
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    use std::io::Write;
    use std::net::TcpListener;
    let (mut app, tab, render_started) = first_paint_app();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/index", server.local_addr().unwrap())).unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut doc, _) = server.accept().unwrap();
        assert!(read_http_request(&mut doc).request_line.contains("/index"));
        let head = "<!doctype html><title>Started</title><link rel=stylesheet href=/style><script defer src=/code></script><body><img loading=lazy src=/lazy><img src=/pic>";
        let tail = "<p id=tail>End</p>";
        write!(doc, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}", head.len()+tail.len()).unwrap();
        server.set_nonblocking(true).unwrap();
        let mut seen = Vec::new();
        let start = Instant::now();
        while seen.len() < 3 {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "received {seen:?}"
            );
            let Ok((mut socket, _)) = server.accept() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            socket.set_nonblocking(false).unwrap();
            let request = read_http_request(&mut socket);
            let path = request.request_line.split_whitespace().nth(1).unwrap();
            assert!(!seen.iter().any(|item| item == path));
            seen.push(path.to_owned());
            let (mime, body): (_, &[u8]) = match path {
                "/style" => ("text/css", b"p{color:red}"),
                "/code" => (
                    "text/javascript",
                    b"if(document.getElementById('tail'))document.title='Ran';",
                ),
                "/pic" => ("image/png", PNG),
                _ => panic!("unexpected request {path}"),
            };
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
            socket.write_all(body).unwrap();
        }
        wait.recv_timeout(Duration::from_secs(15)).unwrap();
        doc.write_all(tail.as_bytes()).unwrap();
        seen
    });
    app.start_network_navigation(tab, url);
    let pending = app.pages[&tab].navigation.pending.as_ref().unwrap();
    let prepared = pending.stream.as_ref().unwrap().prepared();
    let start = Instant::now();
    while prepared.ready_counts() != (1, 1, 1) {
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "ready {:?}",
            prepared.ready_counts()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(render_started.try_recv().is_err());
    assert_ne!(app.pages[&tab].navigation.committed().title, "Ran");
    eprintln!(
        "before HTML EOF: CSS parsed, JS compiled, image decoded in {:?}",
        start.elapsed()
    );
    release.send(()).unwrap();
    assert_eq!(peer.join().unwrap().len(), 3);
    wait_first_paint(&mut app, tab, "Ran");
    assert_eq!(
        prepared.ready_counts(),
        (0, 0, 0),
        "all products must be reused"
    );
    assert_eq!(app.stylesheet_errors, 0);
}

fn static_stream_peer(
    server: std::net::TcpListener,
    css_ready: std::sync::mpsc::Sender<()>,
    css_gate: std::sync::mpsc::Receiver<()>,
    tail_gate: std::sync::mpsc::Receiver<()>,
) -> std::thread::JoinHandle<()> {
    use std::io::Write;
    std::thread::spawn(move || {
        let (mut doc, _) = server.accept().unwrap();
        assert!(read_http_request(&mut doc).request_line.contains("/index"));
        let head = "<!doctype html><title>Stream</title><link rel=stylesheet href=/style><body><p id=hero>Visible</p>";
        let tail = "<script>if(document.getElementById('hero'))document.title='Finished';document.close();</script>";
        write!(doc, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}", head.len()+tail.len()).unwrap();
        let (mut css, _) = server.accept().unwrap();
        assert!(read_http_request(&mut css).request_line.contains("/style"));
        css_ready.send(()).unwrap();
        css_gate.recv_timeout(Duration::from_secs(20)).unwrap();
        let sheet =
            "body{margin:0} #hero{margin:0;width:100px;height:100px;background:#008000;color:#fff}";
        write!(css, "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sheet}", sheet.len()).unwrap();
        drop(css);
        tail_gate.recv_timeout(Duration::from_secs(20)).unwrap();
        doc.write_all(tail.as_bytes()).unwrap();
        // Keep the listener available: any unintended duplicate CSS request
        // can be detected rather than looking like a transient network failure.
        server.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        let mut seen_favicon = false;
        while Instant::now() < until {
            if let Ok((mut socket, _)) = server.accept() {
                socket.set_nonblocking(false).unwrap();
                let request = read_http_request(&mut socket).request_line;
                // This is a newly supported browser-chrome request, not a
                // duplicate stylesheet/script/image transfer.
                assert_eq!(
                    request.split_whitespace().nth(1),
                    Some("/favicon.ico"),
                    "unexpected duplicate content request {request:?}"
                );
                assert!(!seen_favicon, "duplicate favicon request");
                seen_favicon = true;
                write!(
                    socket,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

#[test]
fn static_stream_presents_styled_pixels_before_eof_without_committing_dom() {
    use std::net::TcpListener;
    let (mut app, tab, render_started) = first_paint_app();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/index", server.local_addr().unwrap())).unwrap();
    let (css_ready, wait_css) = std::sync::mpsc::channel();
    let (release_css, css_gate) = std::sync::mpsc::channel();
    let (release_tail, tail_gate) = std::sync::mpsc::channel();
    let peer = static_stream_peer(server, css_ready, css_gate, tail_gate);
    let started = Instant::now();
    app.start_network_navigation(tab, url);
    wait_css.recv_timeout(Duration::from_secs(10)).unwrap();
    let guard = Instant::now() + Duration::from_millis(150);
    while Instant::now() < guard {
        app.poll_network();
        app.poll_render_worker();
        assert!(
            render_started.try_recv().is_err(),
            "must wait for blocking CSS"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    release_css.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        app.poll_network();
        app.poll_render_worker();
        if app.pages[&tab]
            .navigation
            .pending
            .as_ref()
            .unwrap()
            .preview_pixels
            .is_some()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no styled native pixels before EOF"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let finished_preview_at = started.elapsed();
    let page = &app.pages[&tab];
    let (_, _) = render_started.try_recv().unwrap();
    assert!(page.committed_render.is_none());
    assert_ne!(page.navigation.committed().title, "Finished");
    assert!(page.geometry.is_empty());
    let (preview, dimensions) = page
        .navigation
        .pending
        .as_ref()
        .unwrap()
        .preview_pixels
        .as_ref()
        .unwrap();
    assert_eq!(preview[50 * dimensions.width as usize + 50], 0x0000_8000);
    let preview = preview.clone();
    // The commit itself must compose the native buffer, without a test-only repaint.
    let chrome = app.layout.as_ref().unwrap().chrome_height as usize;
    assert_eq!(app.frame[(chrome + 50) * 800 + 50], 0x0000_8000);
    assert!(app.content_cursor().is_none());
    release_tail.send(()).unwrap();
    wait_first_paint(&mut app, tab, "Finished");
    let page = &app.pages[&tab];
    assert!(page.navigation.pending.is_none());
    assert_eq!(
        page.frame, preview,
        "canonical frame must match the stable prefix pixels"
    );
    assert_eq!(page.script_runtime_errors, 0);
    assert_eq!(app.stylesheet_errors, 0);
    peer.join().unwrap();
    eprintln!(
        "STREAM_NATIVE_PRE_EOF first_pixels_ms={} css_gated=true composed=true canonical_pixels_exact={} final_dom_after_eof=true duplicate_css_requests=0",
        finished_preview_at.as_millis(),
        preview.len()
    );
}

#[test]
fn native_distant_mutations_raster_only_two_sparse_tiles() {
    let (mut app, tab, _render_started) = first_paint_app();
    install_first_paint_document(&mut app,tab,Url::parse("file:///sparse.html").unwrap(),
        "<!doctype html><title>Sparse</title><style>body{margin:0;background:#eee} div{position:absolute;width:40px;height:40px;background:red} #first{left:8px;top:8px} #last{left:680px;top:400px;background:green} #middle{left:320px;top:190px;width:200px;height:100px;background:#123456}</style><div id=first></div><div id=middle></div><div id=last></div>".to_owned());
    wait_first_paint(&mut app, tab, "Sparse");
    let before = app.pages[&tab].frame.clone();
    let page = app.pages.get_mut(&tab).unwrap();
    assert!(page.retained_raster.is_some());
    page.page.queue_script("document.getElementById('first').style.backgroundColor='blue';document.getElementById('last').style.backgroundColor='orange';document.title='Changed';").unwrap();
    assert!(page.run_page_turns().0);
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Changed");
    let page = &app.pages[&tab];
    assert_eq!(page.retained_raster_tiles, Some(2));
    let partial = page.frame.clone();
    let changed = before.iter().zip(&partial).filter(|(a, b)| a != b).count();
    assert_eq!(changed, 3200);
    let width = page.surface_size.width as usize;
    assert_eq!(partial[200 * width + 350], before[200 * width + 350]);
    app.pages.get_mut(&tab).unwrap().retained_raster = None;
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Changed");
    assert_eq!(app.pages[&tab].frame, partial);
    eprintln!(
        "NATIVE_SPARSE_DAMAGE dirty_tiles=2 old_union_tiles=24 changed_pixels={changed} complete_pixels={} middle_untouched=true",
        partial.len()
    );
}

#[test]
fn native_retina_damage_keeps_two_sparse_tiles_and_exact_full_pixels() {
    let (mut app, tab, _render_started) = first_paint_app();
    let layout = ChromeLayout::new(2360, 1560, 2.0, app.tabs.tabs());
    app.frame_size = WindowSize::new(2360, 1380 + layout.chrome_height);
    app.layout = Some(ChromeLayout::new(
        app.frame_size.width,
        app.frame_size.height,
        2.0,
        app.tabs.tabs(),
    ));
    install_first_paint_document(&mut app,tab,Url::parse("file:///retina-damage.html").unwrap(),
        "<!doctype html><title>Retina</title><style>body{margin:0;background:#eee} div{position:absolute;width:40px;height:40px;background:red} #first{left:8px;top:8px} #last{left:1030px;top:580px;background:green} #middle{left:550px;top:300px;width:200px;height:100px;background:#123456}</style><div id=first></div><div id=middle></div><div id=last></div>".to_owned());
    wait_first_paint(&mut app, tab, "Retina");
    let before = app.pages[&tab].frame.clone();
    assert_eq!(app.pages[&tab].surface_size, WindowSize::new(2360, 1380));
    assert!(app.pages[&tab].retained_raster.is_some());
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("document.getElementById('first').style.backgroundColor='blue';document.getElementById('last').style.backgroundColor='orange';document.title='Changed';").unwrap();
    assert!(page.run_page_turns().0);
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Changed");
    let page = &app.pages[&tab];
    assert_eq!(page.retained_raster_tiles, Some(2));
    let partial = page.frame.clone();
    let changed = before.iter().zip(&partial).filter(|(a, b)| a != b).count();
    assert_eq!(changed, 2 * 80 * 80);
    assert_eq!(partial[650 * 2360 + 1200], before[650 * 2360 + 1200]);
    app.pages.get_mut(&tab).unwrap().retained_raster = None;
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Changed");
    assert_eq!(app.pages[&tab].frame, partial);
    eprintln!(
        "NATIVE_RETINA_DAMAGE_EXACT dirty_tiles=2 changed_pixels={changed} complete_pixels={}",
        partial.len()
    );
}

#[test]
fn native_retina_changing_shadow_repaints_only_damage_and_matches_full() {
    let (mut app, tab, _render_started) = first_paint_app();
    let layout = ChromeLayout::new(2360, 1560, 2.0, app.tabs.tabs());
    app.frame_size = WindowSize::new(2360, 1380 + layout.chrome_height);
    app.layout = Some(ChromeLayout::new(
        app.frame_size.width,
        app.frame_size.height,
        2.0,
        app.tabs.tabs(),
    ));
    install_first_paint_document(
        &mut app, tab, Url::parse("file:///retina-dynamic-shadow.html").unwrap(),
        "<!doctype html><title>Shadow</title><style>body{margin:0;background:#eee;min-height:1400px}#target{position:absolute;left:72px;top:170px;width:40px;height:32px;background:#6c3;box-shadow: 1px 2px 5px 1px rgba(0,0,0,.4)}#other{position:absolute;left:800px;top:500px;width:200px;height:100px;background:#456}</style><div id=target></div><div id=other></div>".to_owned(),
    );
    wait_first_paint(&mut app, tab, "Shadow");
    assert_eq!(app.pages[&tab].surface_size, WindowSize::new(2360, 1380));
    assert!(
        app.pages[&tab].retained_raster.is_some(),
        "bounded shadow scene is retainable"
    );
    // A scroll change may invalidate the previous retained frame. The next
    // accepted full frame seeds damage for this unchanged nonzero origin.
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.25));
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Shadow");
    assert_eq!(
        app.pages[&tab]
            .retained_raster
            .as_ref()
            .unwrap()
            .viewport_origin()
            .y,
        200.5
    );
    for (index, css) in [
        "0 8px 11px 2px rgba(0,0,0,.65)",
        "-3px 2px 20px 0 rgba(0,40,80,.45)",
        "inset 2px 4px 9px 1px rgba(0,0,0,.2)",
        "1.25px -3.5px 6.5px -1.25px rgba(80,0,0,.7)",
    ]
    .into_iter()
    .enumerate()
    {
        let before = app.pages[&tab].frame.clone();
        let title = format!("Shadow {index}");
        let script = format!(
            "document.getElementById('target').style.setProperty('box-shadow','{css}');document.title='{title}';"
        );
        let page = app.pages.get_mut(&tab).unwrap();
        page.page.queue_script(&script).unwrap();
        assert!(page.run_page_turns().0);
        let partial_start = Instant::now();
        app.schedule_page_render_for_tab(tab);
        wait_first_paint(&mut app, tab, &title);
        let partial_elapsed = partial_start.elapsed();
        let page = &app.pages[&tab];
        let tiles = page
            .retained_raster_tiles
            .expect("animated shadow used retained damage");
        assert!(
            (1..=9).contains(&tiles),
            "shadow update touched {tiles} tiles"
        );
        let partial = page.frame.clone();
        assert_ne!(before, partial);
        assert_eq!(partial[900 * 2360 + 1800], before[900 * 2360 + 1800]);
        // Force the same state through a canonical whole-frame render.
        app.pages.get_mut(&tab).unwrap().retained_raster = None;
        let full_start = Instant::now();
        app.schedule_page_render_for_tab(tab);
        wait_first_paint(&mut app, tab, &title);
        let full_elapsed = full_start.elapsed();
        assert_eq!(
            app.pages[&tab].frame, partial,
            "shadow frame {index} pixel parity"
        );
        assert!(app.pages[&tab].retained_raster_tiles.is_none());
        eprintln!(
            "NATIVE_SHADOW_DAMAGE frame={index} tiles={tiles} partial_us={} complete_us={} exact_pixels={}",
            partial_elapsed.as_micros(),
            full_elapsed.as_micros(),
            partial.len()
        );
    }
}

#[test]
fn native_retina_text_feed_shadow_damage_matches_complete_frame() {
    // Existing moving-shadow damage oracle with a title/DOM mutation.
    check_native_retina_text_feed_shadow_damage(false);
}

#[test]
fn native_retina_text_feed_shadow_style_only_reuses_layout() {
    check_native_retina_text_feed_shadow_damage(true);
}

#[allow(
    clippy::too_many_lines,
    reason = "one paired native oracle verifies all six changing shadows, pixel and geometry equality"
)]
fn check_native_retina_text_feed_shadow_damage(style_only: bool) {
    use std::fmt::Write as _;
    let arm = std::env::var("RENDER_DAMAGE_FEED_ARM").unwrap_or_default();
    let (mut app, tab, _render_started) = first_paint_app();
    let layout = ChromeLayout::new(2360, 1560, 2.0, app.tabs.tabs());
    app.frame_size = WindowSize::new(2360, 1380 + layout.chrome_height);
    app.layout = Some(ChromeLayout::new(
        app.frame_size.width,
        app.frame_size.height,
        2.0,
        app.tabs.tabs(),
    ));
    let mut html = "<!doctype html><meta charset=utf-8><title>Feed</title><style>body{margin:0;background:#e9edf3;min-height:1400px}.card{position:absolute;width:260px;height:122px;background:#fff;border-radius:12px;overflow:hidden;font:16px sans-serif;color:#29384d;box-shadow:1px 3px 12px rgba(0,0,0,.16)}.card h2{margin:9px 14px;font-size:18px}.card p{margin:7px 14px;line-height:23px}</style>".to_owned();
    for n in 0..32 {
        let x = 18 + (n % 4) * 292;
        let y = 18 + (n / 4) * 156;
        write!(html, "<article class=card id=card{n} style='left:{x}px;top:{y}px'><h2>News item {n}</h2><p>真实网页卡片 · repeated text<br>Overflow and shadow coverage</p></article>").unwrap();
    }
    install_first_paint_document(
        &mut app,
        tab,
        Url::parse("file:///retina-text-feed.html").unwrap(),
        html,
    );
    wait_first_paint(&mut app, tab, "Feed");
    // The first document font publication can conservatively reject capture.
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Feed");
    assert_eq!(app.pages[&tab].surface_size, WindowSize::new(2360, 1380));
    assert!(
        app.pages[&tab].retained_raster.is_some(),
        "stable clipped text and bounded shadows should be retainable; scene={:?}",
        app.pages[&tab].paint_scene.as_ref().map(|s| s
            .display_list()
            .items()
            .iter()
            .map(|i| std::mem::discriminant(&i.command))
            .collect::<std::collections::HashSet<_>>())
    );
    for (n, css) in [
        "0 4px 8px 1px rgba(0,20,40,.24)",
        "2px 7px 16px -1px rgba(20,40,80,.35)",
        "-1px 4px 19px 1px rgba(0,0,0,.45)",
        "inset 1px 2px 9px rgba(0,40,60,.2)",
        "2.25px 4.75px 7.5px 0 rgba(60,20,0,.4)",
        "0 2px 5px 2px rgba(0,0,0,.2)",
    ]
    .into_iter()
    .enumerate()
    {
        let before = app.pages[&tab].frame.clone();
        let title = if style_only {
            "Feed".to_owned()
        } else {
            format!("Feed {n}")
        };
        let page = app.pages.get_mut(&tab).unwrap();
        let mut script =
            format!("document.getElementById('card5').style.setProperty('box-shadow','{css}');");
        if !style_only {
            write!(script, "document.title='{title}';").unwrap();
        }
        page.page.queue_script(script).unwrap();
        assert!(page.run_page_turns().0);
        if arm == "full" {
            page.retained_raster = None;
        }
        if arm == "layout-full" {
            page.retained_layout = None;
        }
        let started = Instant::now();
        app.schedule_page_render_for_tab(tab);
        wait_first_paint(&mut app, tab, &title);
        let elapsed = started.elapsed();
        let page = &app.pages[&tab];
        if style_only {
            assert_eq!(
                page.layout_reused,
                arm != "layout-full",
                "shadow changes alone must not invalidate layout"
            );
        }
        if arm == "full" {
            assert!(page.retained_raster_tiles.is_none());
        } else {
            let tiles = page
                .retained_raster_tiles
                .expect("stable clipped feed damage");
            assert!((1..=45).contains(&tiles), "feed touched {tiles} tiles");
        }
        let partial = page.frame.clone();
        assert_ne!(before, partial);
        assert_eq!(before[900 * 2360 + 1800], partial[900 * 2360 + 1800]);
        let hash = partial
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &pixel| {
                (hash ^ u64::from(pixel)).wrapping_mul(0x100_0000_01b3)
            });
        eprintln!(
            "NATIVE_TEXT_FEED_DAMAGE arm={arm} frame={n} tiles={:?} elapsed_us={} pixels={} hash={hash:016x}",
            page.retained_raster_tiles,
            elapsed.as_micros(),
            partial.len()
        );
        if arm.is_empty() {
            let page = app.pages.get_mut(&tab).unwrap();
            let geometry = page.geometry.clone();
            page.retained_raster = None;
            page.retained_layout = None;
            app.schedule_page_render_for_tab(tab);
            wait_first_paint(&mut app, tab, &title);
            assert_eq!(app.pages[&tab].frame, partial, "feed frame {n} raw pixels");
            assert_eq!(
                app.pages[&tab].geometry, geometry,
                "feed frame {n} geometry"
            );
        }
    }
}

#[test]
fn native_dynamic_direct_damage_matches_full_raster_and_rejects_stale_pixels() {
    let (mut app, tab, _render_started) = first_paint_app();
    install_first_paint_document(
        &mut app, tab, Url::parse("file:///damage.html").unwrap(),
        "<!doctype html><title>Damage</title><style>body{margin:0} div{width:40px;height:40px;background:red} #fixed{position:absolute;left:480px;top:300px;background:green}</style><div id=cell></div><div id=fixed></div>".to_owned(),
    );
    wait_first_paint(&mut app, tab, "Damage");
    let first = &app.pages[&tab];
    let first_identity = first.committed_render.unwrap();
    let first_retained = first
        .retained_raster
        .clone()
        .expect("unscrolled direct scene");
    let first_pixels = first.frame.clone();
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script("document.getElementById('cell').style.backgroundColor='blue';document.title='Mutated';").unwrap();
    assert!(page.run_page_turns().0);
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Mutated");
    let page = &app.pages[&tab];
    let dirty_tiles = page.retained_raster_tiles.expect("actual damage path");
    assert!(dirty_tiles > 0 && dirty_tiles <= 2, "{dirty_tiles} tiles");
    let changed = page.frame.clone();
    let viewport = page.surface_size;
    assert_ne!(first_pixels, changed);
    let changed_pixels = first_pixels
        .iter()
        .zip(&changed)
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(changed_pixels, 40 * 40);
    // Inject an older generation with an old retained surface. It cannot
    // replace current pixels or the accepted damage lineage.
    let mut stale = empty_render_frame(viewport, 0x00ff_0000, first_identity.dom_revision);
    stale.retained_raster = Some(first_retained);
    app.commit_render(CompletedRender {
        identity: first_identity,
        result: Ok(stale),
    });
    assert_eq!(app.pages[&tab].frame, changed);
    app.pages.get_mut(&tab).unwrap().retained_raster = None;
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Mutated");
    let complete = &app.pages[&tab];
    assert!(complete.retained_raster_tiles.is_none());
    assert_eq!(complete.frame, changed);
    assert_eq!(complete.script_runtime_errors, 0);
    eprintln!(
        "NATIVE_DAMAGE_EXACT {} pixels changed={} dirty_tiles={} full_pixels={} stale_rejected=true",
        complete.frame.len(),
        changed_pixels,
        dirty_tiles,
        complete.frame.len()
    );
}

fn native_layout_script(app: &mut BrowserApp, tab: TabId, script: &str) {
    let page = app.pages.get_mut(&tab).unwrap();
    page.page.queue_script(script).unwrap();
    assert!(page.run_page_turns().0);
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(app, tab, "Layout");
}

#[test]
fn native_paint_color_burst_reuses_layout_but_size_and_selector_dependencies_fallback() {
    let (mut app, tab, _render_started) = first_paint_app();
    install_first_paint_document(
        &mut app, tab, Url::parse("file:///layout.html").unwrap(),
        "<!doctype html><title>Layout</title><style>body{margin:0}#cell,#sibling{width:80px;height:40px;background:red}#cell[style]+#sibling{width:100px}</style><div id=cell>Visible text</div><div id=sibling>Sibling</div>".to_owned(),
    );
    wait_first_paint(&mut app, tab, "Layout");
    assert!(app.pages[&tab].retained_layout.is_some());
    let sibling = find_id(app.pages[&tab].page.document().dom(), "sibling");
    let cell = find_id(app.pages[&tab].page.document().dom(), "cell");
    assert_eq!(app.pages[&tab].geometry[&sibling.as_u64()].width, 80.0);
    // A paint-property mutation also changes selector matching and geometry.
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('cell').style.backgroundColor='blue';",
    );
    assert!(!app.pages[&tab].layout_reused);
    assert!(app.pages[&tab].style_reused_roots.is_none());
    assert_eq!(app.pages[&tab].geometry[&sibling.as_u64()].width, 100.0);
    let geometry = app.pages[&tab].geometry.clone();
    let mut count = 0;
    for color in [
        "#0010ff", "#123456", "#217a35", "#654321", "#701abc", "#aca012", "#abbacd", "#07edce",
    ] {
        let script = format!("document.getElementById('cell').style.backgroundColor='{color}';");
        native_layout_script(&mut app, tab, &script);
        let page = &app.pages[&tab];
        assert!(
            page.layout_reused,
            "paint-only update {color} unnecessarily laid out"
        );
        assert_eq!(page.geometry, geometry);
        count += 1;
    }
    let pixels = app.pages[&tab].frame.clone();
    app.pages.get_mut(&tab).unwrap().retained_layout = None;
    app.pages.get_mut(&tab).unwrap().retained_raster = None;
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Layout");
    let page = &app.pages[&tab];
    assert!(!page.layout_reused);
    assert_eq!(page.frame, pixels);
    assert_eq!(page.geometry, geometry);
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('cell').style.width='120px';",
    );
    let page = &app.pages[&tab];
    assert!(!page.layout_reused);
    assert_eq!(page.geometry[&cell.as_u64()].width, 120.0);
    assert_eq!(page.script_runtime_errors, 0);
    eprintln!(
        "NATIVE_LAYOUT_BURST no_layout_updates={count} ordinary_text_pixels_exact={} selector_dependency_fallback=true width_fallback=true current_geometry_exact=true",
        pixels.len()
    );
}

#[test]
fn native_generated_content_dependency_forces_layout_after_style_attribute_change() {
    let (mut app, tab, _render_started) = first_paint_app();
    install_first_paint_document(
        &mut app, tab, Url::parse("file:///generated.html").unwrap(),
        "<!doctype html><title>Layout</title><style>#cell{width:100px;height:40px}#cell::before{content:attr(style)}</style><div id=cell style='background-color:red'>Visible</div>".to_owned(),
    );
    wait_first_paint(&mut app, tab, "Layout");
    assert!(
        app.pages[&tab].retained_layout.is_none(),
        "authored generated content requires a conservative full layout path"
    );
    let before = app.pages[&tab].frame.clone();
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('cell').style.backgroundColor='blue';",
    );
    let page = &app.pages[&tab];
    assert!(
        !page.layout_reused,
        "generated text depends on the style attribute"
    );
    assert_ne!(page.frame, before);
    let pixels = page.frame.clone();
    let geometry = page.geometry.clone();
    app.pages.get_mut(&tab).unwrap().retained_layout = None;
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Layout");
    assert_eq!(app.pages[&tab].frame, pixels);
    assert_eq!(app.pages[&tab].geometry, geometry);
}

#[test]
fn native_class_mutations_recompute_subtrees_for_framework_style_updates() {
    use std::fmt::Write as _;
    let (mut app, tab, _render_started) = first_paint_app();
    let mut html="<!doctype html><title>Layout</title><style>body{margin:0;font:12px sans-serif}.item{height:20px;width:200px}.item.hot{background-color:#0865d0;color:white}.item.wide{width:130px}.parent{height:32px;width:200px}.parent.on > span{color:blue}</style><div class=parent id=parent><span id=child>Inherited text</span></div>".to_owned();
    for i in 0..300 {
        write!(html, "<div class=item id=item{i}>Ordinary row {i}</div>").unwrap();
    }
    install_first_paint_document(
        &mut app,
        tab,
        Url::parse("file:///class-delta.html").unwrap(),
        html,
    );
    wait_first_paint(&mut app, tab, "Layout");
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('parent').setAttribute('class','parent on');document.getElementById('item12').setAttribute('class','item hot');",
    );
    let page = &app.pages[&tab];
    assert_eq!(page.style_reused_roots, Some(2));
    assert!(page.layout_reused);
    let child = find_id(page.page.document().dom(), "child");
    let color = page.computed_styles[&child]
        .get("color")
        .unwrap()
        .css_text()
        .to_owned();
    let pixels = page.frame.clone();
    let styles = page.computed_styles.clone();
    let geometry = page.geometry.clone();
    let page = app.pages.get_mut(&tab).unwrap();
    page.retained_layout = None;
    page.retained_raster = None;
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Layout");
    let page = &app.pages[&tab];
    assert_eq!(page.frame, pixels);
    assert_eq!(page.computed_styles, styles);
    assert_eq!(page.geometry, geometry);
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('item12').setAttribute('class','item wide');",
    );
    let page = &app.pages[&tab];
    assert_eq!(page.style_reused_roots, Some(1));
    assert!(!page.layout_reused);
    let id = find_id(page.page.document().dom(), "item12");
    assert_eq!(page.geometry[&id.as_u64()].width, 130.0);
    eprintln!(
        "NATIVE_CLASS_DELTA roots=2 styles_exact={} full_pixels={} inherited_child_color={color} width_change_full_layout=true",
        styles.len(),
        pixels.len()
    );
}

#[test]
fn native_class_sibling_dependency_falls_back_to_full_cascade() {
    let (mut app, tab, _render_started) = first_paint_app();
    install_first_paint_document(&mut app,tab,Url::parse("file:///class-sibling.html").unwrap(),"<!doctype html><title>Layout</title><style>body{margin:0}.active + #target{width:120px}#target{width:200px;height:40px;background:red}</style><div id=trigger></div><div id=target></div>".to_owned());
    wait_first_paint(&mut app, tab, "Layout");
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('trigger').setAttribute('class','active');",
    );
    let page = &app.pages[&tab];
    assert!(page.style_reused_roots.is_none());
    assert!(!page.layout_reused);
    let id = find_id(page.page.document().dom(), "target");
    assert_eq!(page.geometry[&id.as_u64()].width, 120.0);
}

#[test]
fn native_mutation_root_cascade_reuses_unaffected_styles_with_exact_pixels_and_cssom() {
    use std::fmt::Write as _;
    let (mut app, tab, _render_started) = first_paint_app();
    let mut html = "<!doctype html><title>Layout</title><style>body{margin:0;font:12px sans-serif}.item{height:20px;width:200px}#parent{height:32px;width:200px;color:red}</style><div id=parent><span id=child>Inherited text</span></div>".to_owned();
    for i in 0..300 {
        write!(html, "<div class=item id=item{i}>Ordinary row {i}</div>").unwrap();
    }
    install_first_paint_document(
        &mut app,
        tab,
        Url::parse("file:///cascade.html").unwrap(),
        html,
    );
    wait_first_paint(&mut app, tab, "Layout");
    assert!(app.pages[&tab].retained_layout.is_some());
    assert!(app.pages[&tab].computed_styles.len() > 300);
    let child = find_id(app.pages[&tab].page.document().dom(), "child");
    let first_child_color = app.pages[&tab].computed_styles[&child]
        .get("color")
        .unwrap()
        .css_text()
        .to_owned();
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('parent').style.color='blue';",
    );
    let page = &app.pages[&tab];
    assert_eq!(page.style_reused_roots, Some(1));
    assert!(page.layout_reused);
    assert_ne!(
        page.computed_styles[&child]
            .get("color")
            .unwrap()
            .css_text(),
        first_child_color
    );
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('parent').style.color='green';document.getElementById('item12').style.backgroundColor='blue';",
    );
    let page = &app.pages[&tab];
    assert_eq!(page.style_reused_roots, Some(2));
    assert!(page.layout_reused);
    let pixels = page.frame.clone();
    let geometry = page.geometry.clone();
    let styles = page.computed_styles.clone();
    let page = app.pages.get_mut(&tab).unwrap();
    page.retained_layout = None;
    page.retained_raster = None;
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Layout");
    let full = &app.pages[&tab];
    assert!(full.style_reused_roots.is_none());
    assert!(!full.layout_reused);
    assert_eq!(full.frame, pixels);
    assert_eq!(full.geometry, geometry);
    assert_eq!(full.computed_styles, styles);
    native_layout_script(
        &mut app,
        tab,
        "document.getElementById('item12').style.width='120px';",
    );
    let page = &app.pages[&tab];
    assert_eq!(page.style_reused_roots, Some(1));
    assert!(!page.layout_reused);
    let changed = find_id(page.page.document().dom(), "item12");
    assert_eq!(page.geometry[&changed.as_u64()].width, 120.0);
    assert_eq!(page.script_runtime_errors, 0);
    eprintln!(
        "NATIVE_CASCADE_DELTA same_document_styles={} roots_first=1 roots_second=2 roots_width=1 cssom_exact=true geometry_exact=true pixels_exact={} width_fallback=true",
        styles.len(),
        pixels.len()
    );
}

fn compressed_stream_peer(
    server: std::net::TcpListener,
    coding: &'static str,
    head: &'static [u8],
    tail: &'static [u8],
    corrupt: bool,
    gate: std::sync::mpsc::Receiver<()>,
) -> std::thread::JoinHandle<()> {
    use std::io::Write;
    std::thread::spawn(move || {
        let (mut doc, _) = server.accept().unwrap();
        assert!(
            read_http_request(&mut doc)
                .request_line
                .contains("/compressed")
        );
        let mut tail = tail.to_vec();
        if corrupt && coding == "gzip" {
            let i = tail.len() - 8;
            tail[i] ^= 1;
        }
        if corrupt && coding == "br" {
            tail.pop();
        }
        write!(doc,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Encoding: {coding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",head.len()+tail.len()).unwrap();
        doc.write_all(head).unwrap();
        gate.recv_timeout(Duration::from_secs(20)).unwrap();
        doc.write_all(&tail).unwrap();
    })
}

#[test]
fn compressed_stream_previews_decoded_pixels_before_eof_and_validates_final_coding() {
    // Original fixture, split on an encoder FLUSH boundary. The second piece
    // contains the script and the true gzip/Brotli stream end.
    const GZIP_HEAD: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 0, 3, 44, 200, 65, 14, 194, 32, 16, 0, 192, 175, 96, 125, 64,
        215, 155, 1, 202, 197, 63, 120, 47, 176, 129, 141, 208, 37, 176, 166, 242, 123, 15, 122,
        156, 177, 151, 200, 65, 102, 67, 149, 165, 22, 103, 133, 164, 160, 123, 112, 109, 29, 199,
        192, 104, 215, 223, 88, 207, 113, 58, 219, 20, 197, 45, 99, 103, 53, 100, 22, 220, 150,
        186, 247, 68, 135, 6, 115, 82, 148, 172, 111, 0, 237, 99, 50, 82, 202, 242, 135, 223, 195,
        43, 117, 126, 31, 81, 95, 1, 238, 0, 96, 2, 23, 238, 250, 204, 36, 184, 184, 39, 13, 242,
        5, 237, 218, 220, 23, 0, 0, 255, 255,
    ];
    const GZIP_TAIL: &[u8] = &[
        179, 41, 78, 46, 202, 44, 40, 177, 203, 76, 211, 0, 186, 170, 52, 55, 53, 175, 68, 47, 61,
        181, 196, 53, 39, 21, 196, 116, 170, 244, 76, 209, 80, 2, 89, 174, 164, 169, 9, 151, 7, 59,
        207, 86, 201, 45, 51, 47, 179, 56, 35, 53, 69, 201, 218, 70, 31, 106, 138, 141, 62, 216,
        205, 0, 95, 50, 110, 174, 226, 0, 0, 0,
    ];
    const BR_HEAD: &[u8] = &[
        11, 70, 0, 0, 156, 7, 182, 173, 228, 252, 114, 100, 203, 159, 177, 37, 124, 44, 97, 112,
        210, 26, 228, 165, 12, 78, 243, 244, 12, 189, 105, 50, 180, 54, 57, 110, 112, 192, 94, 5,
        182, 46, 58, 255, 52, 40, 239, 54, 118, 134, 58, 130, 144, 78, 232, 6, 44, 103, 119, 91, 3,
        89, 217, 235, 137, 25, 237, 135, 95, 193, 135, 182, 39, 17, 243, 5, 81, 8, 17, 20, 150,
        144, 186, 155, 8, 86, 55, 0,
    ];
    const BR_TAIL: &[u8] = &[
        65, 5, 128, 196, 72, 233, 234, 172, 212, 40, 41, 47, 105, 74, 196, 12, 28, 114, 192, 222,
        214, 37, 129, 72, 35, 8, 54, 224, 136, 178, 167, 35, 24, 1, 215, 241, 175, 128, 82, 226,
        61, 92, 149, 88, 47, 169, 27,
    ];
    for (coding, head, tail, corrupt) in [
        ("gzip", GZIP_HEAD, GZIP_TAIL, false),
        ("br", BR_HEAD, BR_TAIL, false),
        ("gzip", GZIP_HEAD, GZIP_TAIL, true),
        ("br", BR_HEAD, BR_TAIL, true),
    ] {
        let (mut app, tab, _render_started) = first_paint_app();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!(
            "http://{}/compressed",
            server.local_addr().unwrap()
        ))
        .unwrap();
        let (release, gate) = std::sync::mpsc::channel();
        let peer = compressed_stream_peer(server, coding, head, tail, corrupt, gate);
        let started = Instant::now();
        app.start_network_navigation(tab, url);
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            app.poll_network();
            app.poll_render_worker();
            if app.active_preview_visible() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no decoded {coding} first frame before EOF"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let first = started.elapsed();
        let (preview, viewport) = app.pages[&tab]
            .navigation
            .pending
            .as_ref()
            .unwrap()
            .preview_pixels
            .as_ref()
            .unwrap();
        assert_eq!(preview[50 * viewport.width as usize + 50], 0x0000_8000);
        let preview = preview.clone();
        let chrome = app.layout.as_ref().unwrap().chrome_height as usize;
        assert_eq!(app.frame[(chrome + 50) * 800 + 50], 0x0000_8000);
        assert!(app.pages[&tab].geometry.is_empty());
        release.send(()).unwrap();
        peer.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        while app.pages[&tab].navigation.pending.is_some() {
            app.poll_network();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!app.active_preview_visible());
        app.schedule_page_render_for_tab(tab);
        wait_first_paint(
            &mut app,
            tab,
            if corrupt { "Load error" } else { "Finished" },
        );
        if corrupt {
            assert_ne!(app.pages[&tab].frame, preview);
        } else {
            assert_eq!(app.pages[&tab].frame, preview);
        }
        eprintln!(
            "COMPRESSED_STREAM_PRE_EOF coding={coding} malformed={corrupt} first_ms={} final_validated=true pixels={}",
            first.as_millis(),
            preview.len()
        );
    }
}

#[test]
fn streamed_preview_generation_never_repaints_superseding_navigation() {
    use std::io::Write;
    let (mut app, tab, _render_started) = first_paint_app();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/old", server.local_addr().unwrap())).unwrap();
    let (release, gate) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut doc, _) = server.accept().unwrap();
        assert!(read_http_request(&mut doc).request_line.contains("/old"));
        let head = "<!doctype html><title>Old</title><body><p style='width:100px;height:100px;background:red'>Old content</p>";
        let tail = "<p>Late old tail</p>";
        write!(doc,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}",head.len()+tail.len()).unwrap();
        gate.recv_timeout(Duration::from_secs(20)).unwrap();
        let _ = doc.write_all(tail.as_bytes());
    });
    app.start_network_navigation(tab, url);
    let deadline = Instant::now() + Duration::from_secs(12);
    let stale = loop {
        app.poll_network();
        if let Some(frame) = app.render_worker.drain_latest().into_iter().next() {
            break frame;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(
        stale.identity.document_serial,
        crate::page_state::PROVISIONAL_DOCUMENT_SERIAL
    );
    assert!(stale.result.is_ok());
    let new = FirstPaintPeer::new(
        "/new",
        "200 OK",
        "text/html; charset=utf-8",
        "<!doctype html><title>Replacement</title><body><p>New content</p>",
    );
    app.start_network_navigation(tab, new.url.clone());
    app.commit_render(stale);
    assert!(!app.active_preview_visible());
    assert!(
        app.pages[&tab]
            .navigation
            .pending
            .as_ref()
            .unwrap()
            .preview_pixels
            .is_none()
    );
    release.send(()).unwrap();
    peer.join().unwrap();
    new.wait_started();
    assert!(new.finish().1.is_ok());
    let deadline = Instant::now() + Duration::from_secs(12);
    while app.pages[&tab].navigation.pending.is_some() {
        app.poll_network();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    // Headless harness has no window to trigger the normal relayout callback.
    app.schedule_page_render_for_tab(tab);
    wait_first_paint(&mut app, tab, "Replacement");
    assert!(app.pages[&tab].navigation.pending.is_none());
    assert!(!app.active_preview_visible());
    eprintln!(
        "STREAM_SUPERSEDE_STALE_PIXELS_REJECTED exact_completed_old_frame=true replacement_committed=true"
    );
}

fn progressive_stream_peer(
    server: std::net::TcpListener,
    image_gate: std::sync::mpsc::Receiver<()>,
    dom_gate: std::sync::mpsc::Receiver<()>,
    tail_gate: std::sync::mpsc::Receiver<()>,
) -> std::thread::JoinHandle<()> {
    use std::io::Write;
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    std::thread::spawn(move || {
        let (mut doc, _) = server.accept().unwrap();
        assert!(read_http_request(&mut doc).request_line.contains("/index"));
        let head = "<!doctype html><meta charset=utf-8><title>Stream</title><link rel=stylesheet href=/style><script defer src=/code></script><body><p id=hero>Visible</p><img id=pic src=/pic width=80 height=80>";
        let middle = "<p id=added>New content</p>";
        let tail = "<!-- real EOF -->";
        write!(doc,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}",head.len()+middle.len()+tail.len()).unwrap();
        let mut image = None;
        let sheet = "body{margin:0} #hero,#added{position:absolute;margin:0;color:white;width:100px;height:100px;top:0} #hero{left:0;background:#008000} #pic{position:absolute;left:120px;top:0;width:80px;height:80px} #added{left:220px;background:#0000ff}";
        for _ in 0..3 {
            let (mut socket, _) = server.accept().unwrap();
            let request = read_http_request(&mut socket);
            if request.request_line.contains("/style") {
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sheet}",sheet.len()).unwrap();
            } else if request.request_line.contains("/code") {
                let code = "document.title=document.getElementById('added')?'Finished':'WRONG';";
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{code}",code.len()).unwrap();
            } else {
                assert!(request.request_line.contains("/pic"));
                assert!(image.replace(socket).is_none());
            }
        }
        image_gate.recv_timeout(Duration::from_secs(20)).unwrap();
        let mut image = image.unwrap();
        write!(image,"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",PNG.len()).unwrap();
        image.write_all(PNG).unwrap();
        drop(image);
        dom_gate.recv_timeout(Duration::from_secs(20)).unwrap();
        doc.write_all(middle.as_bytes()).unwrap();
        tail_gate.recv_timeout(Duration::from_secs(20)).unwrap();
        doc.write_all(tail.as_bytes()).unwrap();
        server.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        let mut seen_favicon = false;
        while Instant::now() < until {
            if let Ok((mut socket, _)) = server.accept() {
                socket.set_nonblocking(false).unwrap();
                let request = read_http_request(&mut socket).request_line;
                // This is a newly supported browser-chrome request, not a
                // duplicate stylesheet/script/image transfer.
                assert_eq!(
                    request.split_whitespace().nth(1),
                    Some("/favicon.ico"),
                    "unexpected duplicate content request {request:?}"
                );
                assert!(!seen_favicon, "duplicate favicon request");
                seen_favicon = true;
                write!(
                    socket,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

#[test]
fn canonical_stream_image_handoff_rejects_final_base_retarget() {
    use std::io::Write;
    const RED: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    const BLUE: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 96, 96, 248, 255, 31,
        0, 3, 2, 1, 255, 230, 119, 11, 174, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let (mut app, tab, _render_started) = first_paint_app();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/index", server.local_addr().unwrap())).unwrap();
    let old_url = url.join("/pic").unwrap();
    let new_url = url.join("/new/pic").unwrap();
    let (release, gate) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut doc, _) = server.accept().unwrap();
        assert!(read_http_request(&mut doc).request_line.contains("/index"));
        let head = "<!doctype html><title>Stale</title><style>body{margin:0} #hero{margin:0;width:100px;height:100px;background:#008000} #pic{position:absolute;left:120px;top:0;width:80px;height:80px}</style><body><p id=hero>Old</p><img id=pic src=pic width=80 height=80>";
        let tail = "<base href=/new/><script>document.title='Finished';</script>";
        write!(doc,"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}",head.len()+tail.len()).unwrap();
        let image_response = |server: &std::net::TcpListener, path: &str, body: &[u8]| {
            let (mut socket, _) = server.accept().unwrap();
            assert_eq!(
                read_http_request(&mut socket)
                    .request_line
                    .split_whitespace()
                    .nth(1),
                Some(path)
            );
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).unwrap();
            socket.write_all(body).unwrap();
        };
        image_response(&server, "/pic", RED);
        gate.recv_timeout(Duration::from_secs(20)).unwrap();
        doc.write_all(tail.as_bytes()).unwrap();
        drop(doc);
        image_response(&server, "/new/pic", BLUE);
    });
    app.start_network_navigation(tab, url);
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        app.poll_network();
        app.poll_render_worker();
        let pending = app.pages[&tab].navigation.pending.as_ref().unwrap();
        if let Some((pixels, viewport)) = &pending.preview_pixels
            && pixels[50 * viewport.width as usize + 160] == 0x00ff_0000
        {
            break;
        }
        assert!(Instant::now() < deadline, "old preview image missing");
        std::thread::sleep(Duration::from_millis(2));
    }
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    while app.pages[&tab].navigation.pending.is_some() {
        app.poll_network();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    let owner = find_id(app.pages[&tab].page.document().dom(), "pic");
    assert!(
        app.pages[&tab]
            .images
            .get_for_node_url(owner, &old_url)
            .is_none(),
        "stale preview must not become a canonical image"
    );
    app.schedule_page_render_for_tab(tab);
    loop {
        app.poll_network();
        app.poll_render_worker();
        app.recover_unresolved_render_requests();
        app.start_images(tab);
        let page = &app.pages[&tab];
        if page.committed_render.is_some()
            && page.images.get_for_node_url(owner, &new_url).is_some()
            && page.frame[50 * page.surface_size.width as usize + 160] == 0x0000_00ff
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "retargeted image never displayed"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        app.pages[&tab]
            .images
            .get_for_node_url(owner, &old_url)
            .is_none()
    );
    peer.join().unwrap();
    eprintln!(
        "CANONICAL_IMAGE_HANDOFF_STALE_BASE old_red_rejected=true new_blue_rendered=true actual_new_request=true"
    );
}

fn assert_first_canonical_preview_image(app: &mut BrowserApp, tab: TabId, final_preview: &[u32]) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        app.poll_network();
        app.poll_render_worker();
        let page = &app.pages[&tab];
        if page.committed_render.is_some() {
            // A settled later frame is insufficient: the very first canonical
            // accepted frame must not lose an already displayed image.
            assert_eq!(
                page.frame, final_preview,
                "image vanished on initial canonical handoff"
            );
            let owner = find_id(page.page.document().dom(), "pic");
            let image = page
                .images
                .get_for_node(owner)
                .expect("canonical resource is installed");
            assert_eq!(image.image.intrinsic_size(), (1, 1));
            assert!(page.paint_images.get_for_node(owner).is_some());
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn progressive_stream_presents_css_then_image_then_dom_before_eof() {
    use std::net::TcpListener;
    let (mut app, tab, _render_started) = first_paint_app();
    app.network = NetworkWorker::start_with_config(
        HttpTransport::new(FetchConfig::default()),
        render_net::NetworkWorkerConfig {
            worker_count: 4,
            ..Default::default()
        },
    )
    .unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/index", server.local_addr().unwrap())).unwrap();
    let (release_image, image_gate) = std::sync::mpsc::channel();
    let (release_dom, dom_gate) = std::sync::mpsc::channel();
    let (release_tail, tail_gate) = std::sync::mpsc::channel();
    let peer = progressive_stream_peer(server, image_gate, dom_gate, tail_gate);
    let started = Instant::now();
    app.start_network_navigation(tab, url);
    let wait_frame = |app: &mut BrowserApp, prior: Option<RenderIdentity>| {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            app.poll_network();
            app.poll_render_worker();
            let pending = app.pages[&tab].navigation.pending.as_ref().unwrap();
            if pending.preview_presented_identity != prior
                && let Some(identity) = pending.preview_presented_identity
            {
                assert!(app.active_preview_visible());
                assert!(app.pages[&tab].geometry.is_empty());
                assert_ne!(app.pages[&tab].navigation.committed().title, "Finished");
                assert_ne!(app.pages[&tab].navigation.committed().title, "WRONG");
                let (pixels, dimensions) = pending.preview_pixels.as_ref().unwrap();
                let samples = [50, 160, 270].map(|x| pixels[50 * dimensions.width as usize + x]);
                let chrome = app.layout.as_ref().unwrap().chrome_height as usize;
                assert_eq!(
                    samples,
                    [50, 160, 270].map(|x| app.frame[(chrome + 50) * 800 + x])
                );
                break (identity, samples, started.elapsed());
            }
            if prior.is_some() {
                assert!(
                    app.active_preview_visible(),
                    "accepted frame must survive next job"
                );
            }
            assert!(
                Instant::now() < deadline,
                "successive provisional frame did not arrive"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    let (first, a, t1) = wait_frame(&mut app, None);
    assert_eq!(a[0], 0x0000_8000);
    assert_ne!(a[1], 0x00ff_0000);
    release_image.send(()).unwrap();
    let (second, b, t2) = wait_frame(&mut app, Some(first));
    assert_eq!(b[0], a[0]);
    assert_eq!(b[1], 0x00ff_0000);
    assert_eq!(b[2], a[2]);
    release_dom.send(()).unwrap();
    let (_, c, t3) = wait_frame(&mut app, Some(second));
    assert_eq!(c, [0x0000_8000, 0x00ff_0000, 0x0000_00ff]);
    let final_preview = app.pages[&tab]
        .navigation
        .pending
        .as_ref()
        .unwrap()
        .preview_pixels
        .as_ref()
        .unwrap()
        .0
        .clone();
    release_tail.send(()).unwrap();
    assert_first_canonical_preview_image(&mut app, tab, &final_preview);
    wait_first_paint(&mut app, tab, "Finished");
    assert_eq!(app.pages[&tab].frame, final_preview);
    peer.join().unwrap();
    eprintln!(
        "PROGRESSIVE_STREAM_NATIVE css_ms={} image_ms={} dom_ms={} canonical_pixels_exact={} duplicate_requests=0 deferred_script_after_eof=true first_canonical_image_exact=true",
        t1.as_millis(),
        t2.as_millis(),
        t3.as_millis(),
        final_preview.len()
    );
}

#[test]
fn initial_css_and_script_requests_overlap_before_first_native_render() {
    let fallback = first_paint_overlap_frame(false);
    let early = first_paint_overlap_frame(true);
    assert_eq!(
        early, fallback,
        "the full framebuffer must match the unchanged fallback route"
    );
    eprintln!("FIRST_PAINT_PIXELS_EXACT count={}", early.len());
}

#[test]
fn initial_empty_or_failed_css_still_releases_first_paint_and_inline_script() {
    for (status, errors) in [("200 OK", 0), ("404 Not Found", 1)] {
        let css = FirstPaintPeer::new("/sheet.css", status, "text/css", "");
        let (mut app, tab, render_started) = first_paint_app();
        let base = css.url.join("/page.html").unwrap();
        install_first_paint_document(
            &mut app,
            tab,
            base,
            format!(
                "<!doctype html><title>Static</title><link rel=stylesheet href='{}'><p>Shown</p><script>document.title='Ran';</script>",
                css.url
            ),
        );
        css.wait_started();
        assert!(app.pages[&tab].held_scripts.is_some());
        assert_eq!(app.pages[&tab].navigation.committed().title, "Static");
        assert!(render_started.try_recv().is_err());
        css.finish().1.unwrap();
        wait_first_paint(&mut app, tab, "Ran");
        assert!(render_started.try_recv().unwrap().1);
        assert_ne!(app.pages[&tab].frame, [] as [u32; 0]);
        assert_eq!(app.pages[&tab].script_runtime_errors, 0);
        assert_eq!(app.stylesheet_errors, errors);
    }
}

#[test]
fn initial_without_eligible_external_css_starts_normal_first_render() {
    for head in [
        "",
        "<style>p{color:red}</style>",
        "<link rel=stylesheet media=print href='http://127.0.0.1:9/unused.css'>",
    ] {
        let (mut app, tab, render_started) = first_paint_app();
        install_first_paint_document(
            &mut app,
            tab,
            Url::parse("http://127.0.0.1:9/page.html").unwrap(),
            format!(
                "<!doctype html><title>Static</title>{head}<p>Shown</p><script>document.title='Ran';</script>"
            ),
        );
        assert!(app.pages[&tab].pending_style_sheets.is_none());
        let (_, styled) = render_started
            .recv_timeout(Duration::from_secs(20))
            .expect("normal first render starts");
        assert!(!styled);
        wait_first_paint(&mut app, tab, "Ran");
        assert_eq!(app.stylesheet_errors, 0);
        assert_eq!(app.pages[&tab].script_runtime_errors, 0);
    }
}

#[test]
fn navigation_cancels_early_first_paint_fetches_without_blocking_replacement() {
    let css = FirstPaintPeer::new("/sheet.css", "200 OK", "text/css", "body{background:red}");
    let script = FirstPaintPeer::new(
        "/app.js",
        "200 OK",
        "text/javascript",
        "document.title='Old script ran';",
    );
    let (mut app, tab, render_started) = first_paint_app();
    let base = css.url.join("/page.html").unwrap();
    install_first_paint_document(
        &mut app,
        tab,
        base.clone(),
        format!(
            "<!doctype html><title>Static</title><link rel=stylesheet href='{}'><script src='{}'></script>",
            css.url, script.url
        ),
    );
    css.wait_started();
    script.wait_started();
    assert!(render_started.try_recv().is_err());
    install_first_paint_document(&mut app, tab, base.join("/replacement.html").unwrap(),
        "<!doctype html><title>Static</title><script>document.title='Replacement';</script><p>New</p>".into());
    assert!(app.pages[&tab].pending_style_sheets.is_none());
    assert!(app.pages[&tab].pending_scripts.is_none());
    // Complete old server writes even if cancellation closed either socket.
    // Their replies must not be applied to the replacement document.
    let _old_css_write = css.finish().1;
    let _old_script_write = script.finish().1;
    wait_first_paint(&mut app, tab, "Replacement");
    assert!(!render_started.try_recv().unwrap().1);
    assert!(app.pages[&tab].style_sheets.is_empty());
    assert_eq!(app.pages[&tab].navigation.committed().title, "Replacement");
    assert_eq!(app.pages[&tab].script_runtime_errors, 0);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one end-to-end decoded-frame, render-worker and retained compositor regression"
)]
fn native_decoded_video_round_clip_survives_retained_root_scroll() {
    use render_core::image::{
        DecodedImage, ImageLimits, ImageResourceKey, ImageSelectionContext, ImageSource,
    };
    const AVC: &[u8] = include_bytes!("../tests/fixtures/video-geometry-green.mp4");
    let fonts = Arc::new(SystemFontBackend::load().unwrap());
    let worker_fonts = Arc::clone(&fonts);
    let loader = render_browser::font_faces::DocumentFontLoader::new();
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions::default(),
        move |job, cancellation| {
            crate::render_worker::process_page_render(job, cancellation, &worker_fonts, &loader)
        },
        || {},
    )
    .unwrap();
    let (mut app, tab) = headless_app_with_render_worker(
        "<!doctype html><style>html,body{margin:0;padding:0;background:white} #spacer{height:150px} #shell{margin:40px 60px;width:160px;height:90px;background:#e02020} video{display:block;width:160px;height:90px;border-radius:25px;object-fit:fill} #tail{height:1000px}</style><div id=spacer></div><div id=shell><video id=v src='https://example.test/green.mp4'></video></div><div id=tail></div>",
        worker,
        Arc::clone(&fonts),
    );
    app.compositor_worker =
        Some(render_browser::compositor::start_compositor_worker(fonts, || {}).unwrap());
    app.layout = Some(ChromeLayout::new(800, 600, 1.5, app.tabs.tabs()));
    {
        let page = &mut app.pages.get_mut(&tab).unwrap().page;
        page.queue_script("document.getElementById('v').play()")
            .unwrap();
        page.pump_until_idle_without_render(Duration::ZERO).unwrap();
        let requests = page.take_pending_fetch_requests();
        assert_eq!(requests.len(), 1, "actual video fetch must be requested");
        page.settle_fetch(
            requests[0].id,
            Ok(render_core::js::FetchOutcome {
                status: 200,
                status_text: "OK".to_owned(),
                headers: Vec::new(),
                body: AVC.to_vec(),
            }),
        )
        .unwrap();
        page.pump_until_idle_without_render(Duration::ZERO).unwrap();
        let node = find_id(page.document().dom(), "v");
        let (_, images) = page.publish_render_resources();
        let image = &images
            .get_for_node(node)
            .expect("actual decoded AVC published")
            .image;
        assert_eq!(image.intrinsic_size(), (160, 90));
        assert!(images.video_frame_nodes().contains(&node));
    }
    let page = app.pages.get_mut(&tab).unwrap();
    page.dom_revision = page.page.document().dom().revision().as_u64();
    app.schedule_page_render_for_tab(tab);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.poll_render_worker();
        app.recover_unresolved_render_requests();
        let page = &app.pages[&tab];
        if page.committed_render.is_some() && page.expected_render.is_none() && !page.render_dirty {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "native video full frame did not commit"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let green = |pixel: u32| {
        let r = (pixel >> 16) & 255;
        let g = (pixel >> 8) & 255;
        let b = pixel & 255;
        g > 130 && g > r + 50 && g > b + 50
    };
    let check = |page: &PageState, top: usize, expected: usize, tolerance: usize| {
        let width = page.surface_size.width as usize;
        let pixel = |x: usize, y: usize| page.frame[y * width + x];
        let mut mask_bounds = [usize::MAX, usize::MAX, 0, 0];
        let mut count: usize = 0;
        for (index, &value) in page.frame.iter().enumerate() {
            if green(value) {
                let (x, y) = (index % width, index / width);
                mask_bounds = [
                    mask_bounds[0].min(x),
                    mask_bounds[1].min(y),
                    mask_bounds[2].max(x + 1),
                    mask_bounds[3].max(y + 1),
                ];
                count += 1;
            }
        }
        let height = if page.scroll.offset_y().to_bits() == 101.0_f32.to_bits() {
            134
        } else {
            135
        };
        assert_eq!(
            mask_bounds,
            [90, top, 330, top + height],
            "decoded video must follow accepted content box"
        );
        assert!(
            !green(pixel(90, top)),
            "video must not leak at rounded corner"
        );
        assert!(
            green(pixel(210, top + 60)),
            "real decoded video interior missing"
        );
        assert!(
            count.abs_diff(expected) <= tolerance,
            "DPR1.5 AVC rounded coverage: got {count}, expected near {expected}"
        );
        count
    };
    let page = &app.pages[&tab];
    let before = check(page, 285, 31_139, 60); // 190 CSS px at DPR1.5.
    assert!(
        page.compositor.is_some(),
        "video clip fixture must exercise retained compositor"
    );
    let viewport = page.viewport;
    // Simulate a network image arriving after the accepted full scene. Its
    // local ID collides with the video in the accepted merged resource table.
    // Neither retained replay may look up that ID in the live network table.
    let page = app.pages.get_mut(&tab).unwrap();
    let node = find_id(page.page.document().dom(), "v");
    let accepted_id = page.paint_images.get_for_node(node).unwrap().id;
    let new_id = page
        .images
        .insert(
            ImageResourceKey {
                owner: node,
                requested_url: Url::parse("https://example.test/poster.png").unwrap(),
                source_snapshot: "poster.png".to_owned(),
                source: ImageSource::VideoPoster,
                selection_context: ImageSelectionContext::default(),
            },
            DecodedImage::from_rgba8(1, 1, &[224, 32, 32, 255]).unwrap(),
            ImageLimits::default(),
        )
        .unwrap();
    assert_eq!(
        accepted_id, new_id,
        "fixture must exercise colliding resource identities"
    );
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(100.0));
    app.schedule_page_render(tab, viewport, true);
    assert!(
        app.pages[&tab].expected_compositor.is_some(),
        "retained worker submitted"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.pages[&tab].expected_compositor.is_some() {
        app.poll_compositor_worker();
        assert!(
            Instant::now() < deadline,
            "retained video frame did not commit"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let page = &app.pages[&tab];
    let after = check(page, 135, 31_139, 60); // 90 CSS px after 100 CSS px root scroll.
    assert_eq!(
        before, after,
        "integer-device-pixel scroll should preserve coverage"
    );
    assert!(
        !green(page.frame[352 * page.surface_size.width as usize + 210]),
        "old video frame must not remain at stale position"
    );
    // At DPR1.5 a one-CSS-pixel scroll uses exact-scene fractional replay.
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(1.0));
    app.schedule_page_render(tab, viewport, true);
    assert!(app.pages[&tab].expected_compositor.is_some());
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.pages[&tab].expected_compositor.is_some() {
        app.poll_compositor_worker();
        assert!(
            Instant::now() < deadline,
            "fractional video frame did not commit"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    // The independent full headless rENDER result at scrollY=101 has
    // exactly 30,992 green pixels. Chromium's 31,139 differ only at the
    // one-physical-pixel antialias boundary, not interior or outside.
    check(&app.pages[&tab], 134, 30_992, 0);
    let fractional = app.pages[&tab].frame.clone();
    app.schedule_page_render(tab, viewport, false);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.poll_render_worker();
        app.recover_unresolved_render_requests();
        let page = &app.pages[&tab];
        if page.expected_render.is_none() && !page.render_dirty {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "full fractional comparison did not commit"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        fractional, app.pages[&tab].frame,
        "retained fractional replay must agree with fresh full render"
    );
    // The main render worker is also used for retained-raster fallback.
    app.compositor_worker = None;
    assert!(app.pages.get_mut(&tab).unwrap().scroll.scroll_by(-1.0));
    app.schedule_page_render(tab, viewport, true);
    assert!(app.pages[&tab].expected_render.is_some());
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.pages[&tab].expected_render.is_some() {
        app.poll_render_worker();
        app.recover_unresolved_render_requests();
        assert!(
            Instant::now() < deadline,
            "fallback retained video frame did not commit"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(before, check(&app.pages[&tab], 135, 31_139, 60));
}

fn drive_lazy_native_until(
    app: &mut BrowserApp,
    tab: TabId,
    mut settled: impl FnMut(&BrowserApp) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        app.poll_network();
        app.poll_render_worker();
        app.recover_unresolved_render_requests();
        if app.pages[&tab].committed_render.is_some() {
            let changed = app.pages.get_mut(&tab).unwrap().run_page_turns().0;
            if changed {
                app.schedule_page_render_for_tab(tab);
            }
            app.start_classic_scripts(tab);
            let changed = app.pages.get_mut(&tab).unwrap().fire_load_when_settled();
            if changed == Some(true) {
                app.schedule_page_render_for_tab(tab);
            }
            app.sync_page_title(tab);
        }
        if settled(app) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "lazy image native shell did not settle"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Actual native render/network workers with held responses. Confirm the
/// document's load event does not wait for a near lazy image, then exercise
/// accepted root wheel scroll and accepted larger layout viewport promotion.
#[test]
fn native_lazy_admission_load_scroll_and_resize() {
    const GREEN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="60" height="40"><rect width="60" height="40" fill="green"/></svg>"#;
    let eager = FirstPaintPeer::new("/eager.svg", "200 OK", "image/svg+xml", GREEN);
    let near = FirstPaintPeer::new("/near.svg", "200 OK", "image/svg+xml", GREEN);
    let far = FirstPaintPeer::new("/far.svg", "200 OK", "image/svg+xml", GREEN);
    let resize = FirstPaintPeer::new("/resize.svg", "200 OK", "image/svg+xml", GREEN);
    let (mut app, tab, _started) = first_paint_app();
    let html = format!(
        r"<!doctype html><style>html,body{{margin:0}}img{{display:block}}</style>
        <img src='{}' width=60 height=40><img id=near loading=lazy src='{}' width=60 height=40>
        <div style='height:3920px'></div><img id=far loading=lazy src='{}' width=60 height=40>
        <div style='height:2760px'></div><img id=resize loading=lazy src='{}' width=60 height=40>
        <div style='height:3000px'></div>
        <script>window.addEventListener('load',function(){{
          document.title='loaded:'+document.getElementById('near').complete;
        }});</script>",
        eager.url, near.url, far.url, resize.url
    );
    install_first_paint_document(&mut app, tab, eager.url.clone(), html);
    drive_lazy_native_until(&mut app, tab, |_| eager.arrived.try_recv().is_ok());
    assert!(near.arrived.try_recv().is_err());
    assert!(far.arrived.try_recv().is_err());
    eager.finish().1.unwrap();

    drive_lazy_native_until(&mut app, tab, |_| near.arrived.try_recv().is_ok());
    drive_lazy_native_until(&mut app, tab, |app| {
        app.pages[&tab].navigation.committed().title == "loaded:false"
    });
    assert!(far.arrived.try_recv().is_err());
    assert!(resize.arrived.try_recv().is_err());
    let near_node = find_id(app.pages[&tab].page.document().dom(), "near");
    assert_eq!(
        app.pages[&tab].page.document().dom().image_state(near_node),
        render_core::dom::ImageLoadState::Pending
    );
    near.finish().1.unwrap();
    drive_lazy_native_until(&mut app, tab, |app| {
        app.pages[&tab].images.get_for_node(near_node).is_some()
            && app.pages[&tab].expected_render.is_none()
    });
    assert!(app.pages[&tab].frame.contains(&0x0000_8000));

    // Ordinary wheel movement well outside a deferred range does not promote
    // or rediscover it; a later accepted offset crossing the range does.
    assert!(!app.pages[&tab].deferred_lazy_image_reaches_viewport());
    for delta in [100.0, 200.0] {
        app.pending_scroll_delta = delta;
        assert!(app.flush_pending_scroll());
        assert!(far.arrived.try_recv().is_err());
        assert!(!app.pages[&tab].deferred_lazy_image_reaches_viewport());
    }
    app.pending_scroll_delta = 3700.0;
    assert!(app.flush_pending_scroll());
    drive_lazy_native_until(&mut app, tab, |_| far.arrived.try_recv().is_ok());
    assert!(resize.arrived.try_recv().is_err());
    far.finish().1.unwrap();
    let far_node = find_id(app.pages[&tab].page.document().dom(), "far");
    drive_lazy_native_until(&mut app, tab, |app| {
        app.pages[&tab].images.get_for_node(far_node).is_some()
            && app.pages[&tab].expected_render.is_none()
    });
    assert!(app.pages[&tab].frame.contains(&0x0000_8000));
    assert!(app.pages[&tab].images.get_for_node(near_node).is_some());

    app.schedule_page_render(tab, WindowSize::new(800, 2000), false);
    drive_lazy_native_until(&mut app, tab, |_| resize.arrived.try_recv().is_ok());
    resize.finish().1.unwrap();
    let resize_node = find_id(app.pages[&tab].page.document().dom(), "resize");
    drive_lazy_native_until(&mut app, tab, |app| {
        app.pages[&tab].images.get_for_node(resize_node).is_some()
            && app.pages[&tab].expected_render.is_none()
    });
    assert!(app.pages[&tab].images.get_for_node(far_node).is_some());
    assert!(app.pages[&tab].deferred_lazy_images.is_empty());
    assert!(!app.pages[&tab].deferred_lazy_image_reaches_viewport());
    app.pending_scroll_delta = -100.0;
    assert!(app.flush_pending_scroll());
    assert!(!app.pages[&tab].deferred_lazy_image_reaches_viewport());
}

fn install_scaled_cache_test_image(
    app: &mut BrowserApp,
    tab: TabId,
    color: Color,
) -> std::sync::Weak<render_core::image::DecodedImage> {
    use render_core::image::{
        DecodedImage, ImageLimits, ImageResourceKey, ImageSelectionContext, ImageSource,
    };
    let page = app.pages.get_mut(&tab).unwrap();
    let node = find_id(page.page.document().dom(), "photo");
    let key = ImageResourceKey {
        owner: node,
        requested_url: Url::parse("file:///rENDER-test-fixtures/photo.png").unwrap(),
        source_snapshot: "photo.png".to_owned(),
        source: ImageSource::Element,
        selection_context: ImageSelectionContext::default(),
    };
    let image = DecodedImage::from_pixels(1024, 768, vec![color; 1024 * 768]).unwrap();
    let id = page
        .images
        .insert(key, image, ImageLimits::default())
        .unwrap();
    let image = page.images.get_shared(id).unwrap();
    let weak = Arc::downgrade(&image);
    page.page.install_canvas_image_shared(node, image);
    weak
}

/// Exercise an actual native-shell render worker and its tab/document
/// lifecycle without requiring a platform window or GPU. The original
/// decoded image must not outlive every scene and page that can use it.
#[test]
fn scaled_image_cache_releases_native_tab_and_navigation_sources() {
    use render_browser::font_faces::DocumentFontLoader;
    use render_browser::model::TabIntent;
    const HTML: &str = "<img id=photo src=photo.png style='width:320px;height:240px'>";
    let fonts = Arc::new(SystemFontBackend::load().unwrap());
    let worker_fonts = Arc::clone(&fonts);
    let loader = DocumentFontLoader::new();
    let worker = crate::render_worker::PageRenderWorker::start(
        RenderWorkerOptions {
            queue_capacity: 4,
            worker_count: 1,
        },
        move |job, cancel| {
            crate::render_worker::process_page_render(job, cancel, &worker_fonts, &loader)
        },
        || {},
    )
    .unwrap();
    let (mut app, first) = headless_app_with_render_worker(HTML, worker, fonts);
    let settle = |app: &mut BrowserApp, tab: TabId| {
        app.schedule_page_render(tab, RENDER_TEST_VIEWPORT, false);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            app.poll_render_worker();
            app.recover_unresolved_render_requests();
            if app.pages[&tab].committed_render.is_some()
                && app.pages[&tab].expected_render.is_none()
            {
                break;
            }
            assert!(Instant::now() < deadline, "native render did not commit");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    let red = Color::rgb(217, 32, 71);
    let first_image = install_scaled_cache_test_image(&mut app, first, red);
    settle(&mut app, first);
    assert!(app.pages[&first].frame.contains(&0x00d9_2047));
    let first_frame = app.pages[&first].frame.clone();

    app.handle_tab_intent(TabIntent::New);
    let second = app.tabs.active_id();
    app.install_source(
        second,
        PageSource {
            html: HTML.into(),
            title: "Second".into(),
            target: NavigationTarget::Url(
                Url::parse("file:///rENDER-test-fixtures/second.html").unwrap(),
            ),
        },
        false,
    );
    let second_image = install_scaled_cache_test_image(&mut app, second, Color::rgb(39, 132, 218));
    settle(&mut app, second);
    assert!(app.pages[&second].frame.contains(&0x0027_84da));
    assert!(first_image.strong_count() > 0);

    app.handle_tab_intent(TabIntent::Activate(first));
    settle(&mut app, first);
    assert_eq!(app.pages[&first].frame, first_frame);
    app.handle_tab_intent(TabIntent::Close(second));
    assert!(!app.pages.contains_key(&second));
    assert!(first_image.strong_count() > 0);
    assert_eq!(
        second_image.strong_count(),
        0,
        "closed tab original retained"
    );

    app.install_source(
        first,
        PageSource {
            html: "<main>New document</main>".into(),
            title: "Next".into(),
            target: NavigationTarget::Url(
                Url::parse("file:///rENDER-test-fixtures/next.html").unwrap(),
            ),
        },
        false,
    );
    settle(&mut app, first);
    assert!(!app.pages[&first].frame.contains(&0x00d9_2047));
    assert_eq!(first_image.strong_count(), 0, "navigated original retained");
}
