//! Native browser shell for the self-owned Rust rendering pipeline.
#![allow(clippy::cast_precision_loss)]
use crate::ACTIVE_PAGE_TURN_BUDGET;
use crate::BACKGROUND_PAGE_TURN_BUDGET;
use crate::INITIAL_HEIGHT;
use crate::INITIAL_WIDTH;
use crate::SCROLL_LINE_PIXELS;
use crate::UserEvent;
use crate::content_interaction;
use crate::content_interaction::ContentNavigation;
use crate::content_interaction::content_text_input_value;
use crate::content_interaction::content_wrapper_control;
use crate::diagnostics::dump_debug_frame;
use crate::diagnostics::log_completed_frame_debug;
use crate::diagnostics::report_image_diagnostics;
use crate::diagnostics::report_script_diagnostics;
use crate::diagnostics::report_script_discovery_diagnostics;
use crate::diagnostics::report_stylesheet_diagnostics;
use crate::fetch_handles::CachedBatchHandle;
use crate::fetch_handles::CachedFetchResult;
use crate::fetch_handles::CachedRequestHandle;
use crate::fetch_handles::CachedRequestState;
use crate::frame::FrameDamage;
use crate::frame::FrameRect;
use crate::frame::ScrollbarPatchPixels;
use crate::frame::blit_page;
use crate::frame::prepare_scrollbar_patch;
use crate::interaction_state::FocusSource;
use crate::page_source::PageSource;
use crate::page_source::error_source;
use crate::page_source::settings_source;
use crate::page_source::source_from_local_file;
use crate::page_source::source_from_network_response;
use crate::page_state::ModulePhase;
use crate::page_state::PageState;
use crate::page_state::PendingDynamicImport;
use crate::page_state::PendingFonts;
use crate::page_state::PendingImages;
use crate::page_state::PendingScripts;
use crate::page_state::PendingStyleSheets;
use crate::page_state::{FinalParseState, PendingFinalParse};
use crate::platform_presenter::SoftbufferPresenter;
use crate::profile::ProfileCookies;
use crate::profile::ProfileProxy;
use crate::profile::ProfileStorage;
use crate::profile::ProxySetting;
use crate::profile::profile_directory;
use crate::render_worker::FullPageRenderPayload;
use crate::render_worker::PageRenderFrame;
use crate::render_worker::PageRenderPayload;
use crate::render_worker::PageRenderWorker;
use render_browser::cache::CacheEpoch;
use render_browser::cache::CacheLookup;
use render_browser::cache::HttpCache;
use render_browser::cache::disk::DiskCacheEvent;
use render_browser::cache::disk::DiskCacheOperationId;
use render_browser::cache::disk::DiskCacheWorker;
use render_browser::chrome::AddressClickTracker;
use render_browser::chrome::AddressContextMenu;
use render_browser::chrome::Canvas;
use render_browser::chrome::ChromeLayout;
use render_browser::chrome::ChromeTheme;
use render_browser::chrome::HitTarget;
use render_browser::chrome::MIN_WINDOW_HEIGHT;
use render_browser::chrome::MIN_WINDOW_WIDTH;
use render_browser::chrome::Point;
use render_browser::chrome::Rect;
use render_browser::chrome::ScrollbarGeometry;
use render_browser::chrome::TabDrag;
use render_browser::chrome::TextPainter;
use render_browser::chrome::TitleBarClickTracker;
use render_browser::chrome::TitleBarGesture;
use render_browser::chrome::WindowAction;
use render_browser::chrome::address_index_at_x;
use render_browser::chrome::focus_accent;
use render_browser::chrome::paint_address_context_menu;
use render_browser::chrome::paint_chrome;
use render_browser::chrome::paint_scrollbar;
use render_browser::chrome::scrollbar_geometry;
use render_browser::chrome::scrollbar_scroll_offset;
use render_browser::compositor::CompositorFrame;
use render_browser::compositor::CompositorScroll;
use render_browser::compositor::CompositorWorker;
use render_browser::compositor::PlatformPresenter;
use render_browser::compositor::SharedPresenter;
use render_browser::compositor::present_packed_page_with_overlay;
use render_browser::cors;
use render_browser::editor::AddressCommand;
use render_browser::editor::AddressEditor;
use render_browser::editor::Clipboard;
use render_browser::editor::NativeClipboard;
use render_browser::font_backend::SystemFontBackend;
use render_browser::font_faces::FontFetchPlan;
use render_browser::font_faces::apply_font_batch;
use render_browser::gpu_presenter::GpuPresenter;
use render_browser::images::ImageDiagnosticSeverity;
use render_browser::images::ImageFetchPlan;
#[cfg(test)]
use render_browser::images::apply_image_batch;
#[cfg(test)]
use render_browser::images::apply_image_batch_prepared;
use render_browser::images::plan_images_with_styles_and_context;
use render_browser::images::{IMAGE_ACCEPT, ImageBatchApplication};
use render_browser::images::{
    PreparedImageResult, apply_prepared_image_result, prepare_image_result,
};
use render_browser::model::TabIntent;
use render_browser::model::TabModel;
use render_browser::model::{PageZoom, TabId};
use render_browser::navigation::NavigationIntent;
use render_browser::navigation::NavigationTarget;
use render_browser::navigation::intent_from_address;
use render_browser::pipeline::{EarlyResources, NavigationStream, ResourceKind};
use render_browser::resources::StylesheetDiagnosticSeverity;
use render_browser::resources::StylesheetFetchPlan;
use render_browser::resources::plan_external_style_sheets;
use render_browser::scripts::SCRIPT_ACCEPT;
use render_browser::scripts::ScriptBatchPreparation;
use render_browser::scripts::ScriptFetchPlan;
use render_browser::scripts::plan_unstarted_classic_scripts;
use render_browser::settings::CacheClearUiState;
use render_browser::settings::HTTP_PROXY_INPUT_ID;
use render_browser::settings::ProxyFeedbackKind;
use render_browser::settings::ProxyUiState;
use render_browser::settings::is_trusted_clear_http_cache_action;
use render_browser::settings::is_trusted_save_http_proxy_action;
use render_browser::worker::CompletedRender;
use render_browser::worker::RenderIdentity;
use render_browser::worker::RenderJob;
use render_browser::worker::RenderOffset;
use render_browser::worker::RenderViewport;
use render_core::dom::ImageLoadState;
use render_core::image::ImageLimits;
use render_core::image::ImageResources;
use render_core::image::ImageSelectionContext;
use render_core::image::ImageSource;
use render_core::image::{ImageResourceKey, image_key_is_current};
use render_core::interaction::FocusNavigationDirection;
use render_core::interaction::hit_test::PointerDownMode;
use render_core::navigation::HistoryEntry;

use render_core::import_map::ImportMapMiss;
use render_core::js::{DynamicModuleUnit, HistoryRequest, PendingFetch};
use render_core::js::{JsError, JsValue, RuntimeLimits};
use render_core::layout::PhysicalPoint;
use render_core::module_graph::{ModuleGraph, module_key};
use render_core::page::PageDomEvent;
use render_core::paint::DisplayCommand;
use render_core::script::ScriptDiscoveryLimits;
use render_net::CancelToken;
use render_net::FetchError;
use render_net::FetchRequest;
use render_net::FetchResponse;
use render_net::FetchResult;
use render_net::HttpMethod;
use render_net::HttpProxyConfig;
use render_net::NetworkWorker;
use render_net::ProxyConfigError;
use render_net::ProxyConfigErrorKind;
use render_net::Url;
use softbuffer::Context;
use std::collections::HashMap;
use std::collections::VecDeque;
pub(super) mod compiler;
pub(super) mod favicon_worker;
pub(super) mod image_decoder;
mod menus;
pub(super) mod page_turn_scheduler;

#[derive(Clone, Copy)]
enum ZoomAction {
    In,
    Out,
    Reset,
}
pub(super) mod native_input;
mod page_commands;
use native_input::{Completion, NativeInput, Origin, Phase, Press, Work};
use std::env;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io;
use std::num::NonZeroU32;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;
use std::time::Duration;
use std::time::Instant;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::dpi::PhysicalPosition;
use winit::dpi::PhysicalSize as WindowSize;
use winit::event::DeviceEvent;
use winit::event::DeviceId;
use winit::event::ElementState;
use winit::event::Ime;
use winit::event::MouseButton;
use winit::event::MouseScrollDelta;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::ControlFlow;
use winit::keyboard::Key;
use winit::keyboard::ModifiersState;
use winit::keyboard::NamedKey;
use winit::window::CursorIcon;
use winit::window::Theme;
use winit::window::Window;
use winit::window::WindowAttributes;
use winit::window::WindowId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HistoryMode {
    Push,
    Current,
}

/// One primary-button gesture that began on selectable page text.
#[derive(Clone, Copy, Debug)]
pub(super) struct PageGesture {
    tab: TabId,
    /// The click target captured at press time, so release activates the same
    /// node even when script moved the page's hover chain in between.
    target: Option<render_core::dom::NodeId>,
    press: Point,
    /// The pointer crossed the drag threshold. Selection extension is owned by
    /// the core gesture; this only decides whether release may click.
    dragged: bool,
    /// A double-click (word selection) and a shift-click (extension) do not
    /// run the ordinary click default action.
    activate_on_release: bool,
}

/// CSS-pixel movement before a press becomes a text-selection drag rather than
/// a click. Keeping a small threshold means a shaky mouse still activates a
/// link.
const PAGE_DRAG_THRESHOLD_CSS_PX: f32 = 2.0;

/// Rejection message produced by the render-net worker when its bounded
/// command queue is full. The two crates share the wording by contract.
const NETWORK_QUEUE_FULL_MESSAGE: &str = "network worker queue is full";

/// A `fetch()` or XHR transfer the shell carries out for a page.
pub(super) struct PendingPageFetch {
    tab: TabId,
    /// Fetch ids are local to the document and can be reused after navigation.
    document_serial: u64,
    id: u64,
    /// Local validation failures wait for a task slot just like network errors.
    transfer: Result<(CachedRequestHandle, PageFetchStage), String>,
}

/// A privileged action on the built-in settings page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SettingsAction {
    ClearHttpCache,
    SaveHttpProxy,
}

/// What a page transfer does when the request it is waiting on completes.
pub(super) enum PageFetchStage {
    Response(cors::Policy),
    Preflight {
        policy: cors::Policy,
        actual: Box<FetchRequest>,
    },
}

/// A skipped swapchain acquisition must not consume the only redraw of a
/// static page. Retry at a bounded cadence while the native window is visible;
/// suspend when occluded or in a deliberately hidden screenshot run.
#[derive(Default, Debug)]
pub(super) struct PresentationRetry {
    pub(super) deadline: Option<Instant>,
    occluded: bool,
}

impl PresentationRetry {
    pub(super) fn defer(&mut self, now: Instant, hidden_screenshot: bool) {
        self.deadline =
            (!self.occluded && !hidden_screenshot).then_some(now + Duration::from_millis(50));
    }

    pub(super) fn clear(&mut self) {
        self.deadline = None;
    }

    pub(super) fn set_occluded(&mut self, occluded: bool) {
        self.occluded = occluded;
        self.clear();
    }

    pub(super) fn take_due(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.clear();
            true
        } else {
            false
        }
    }
}

/// Window-local, memory-only. Each URL is also subject to the history byte limit.
const CLOSED_TAB_LIMIT: usize = 16;

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag tracks an independent input-pipeline stage: pointer, selection, focus"
)]
pub(super) struct BrowserApp {
    pub(super) activity: render_browser::home::HomeActivity,
    pub(super) popup: Option<menus::OpenMenu>,
    pub(super) tabs: TabModel,
    pub(super) closed_tabs: VecDeque<(usize, NavigationTarget)>,
    pub(super) pages: HashMap<TabId, PageState>,
    pub(super) page_turn_scheduler: page_turn_scheduler::PageTurnScheduler,
    pub(super) fonts: Arc<SystemFontBackend>,
    pub(super) render_worker: PageRenderWorker,
    /// Dedicated scroll compositor. `None` (a headless test, or a platform
    /// whose worker failed to start) keeps scrolling on the retained-raster or
    /// complete-render path instead.
    pub(super) compositor_worker: Option<CompositorWorker>,
    pub(super) network: NetworkWorker,
    pub(super) http_cache: HttpCache,
    /// One cookie jar for every tab, persisted to the profile directory.
    pub(super) cookies: ProfileCookies,
    /// Origin-keyed `localStorage` persisted under the profile directory.
    pub(super) storage: ProfileStorage,
    /// In-flight `fetch()`/XHR transfers awaiting completion, keyed by tab
    /// and the runtime's correlation id.
    pub(super) pending_fetches: Vec<PendingPageFetch>,
    pub(super) compiler: compiler::ScriptCompiler,
    pub(super) image_decoder: image_decoder::ImageDecoder,
    pub(super) favicon_decoder: favicon_worker::FaviconDecoder,
    pub(super) last_image_decode_tab: Option<TabId>,
    pub(super) disk_cache: Option<DiskCacheWorker>,
    pub(super) pending_disk_clear: Option<DiskCacheOperationId>,
    pub(super) cache_clear_state: CacheClearUiState,
    /// The persisted proxy choice and the settings page's presentation state.
    pub(super) proxy: ProfileProxy,
    pub(super) proxy_ui: ProxyUiState,
    pub(super) editor: AddressEditor,
    pub(super) content_editor: Option<ContentTextEditor>,
    pub(super) clipboard: Box<dyn Clipboard>,
    pub(super) window: Option<Arc<Window>>,
    pub(super) context: Option<Context<Arc<Window>>>,
    /// Platform sink used by the app event thread after accepting a current
    /// active-page frame. Raster workers never receive this handle.
    pub(super) presenter: SharedPresenter,
    pub(super) layout: Option<ChromeLayout>,
    pub(super) frame: Vec<u32>,
    /// True when the platform presented a composited page directly and the
    /// CPU frame no longer matches the window.
    ///
    /// A later present refreshes it with [`BrowserApp::compose_frame`] before
    /// uploading, so an operating-system redraw can never show the older
    /// scroll position.
    pub(super) cpu_frame_stale: bool,
    /// Wheel movement accumulated since the last redraw, in document pixels.
    ///
    /// A high-resolution trackpad reports several wheel events per display
    /// frame. Applying each one immediately would compose, submit and present
    /// once per event; applying the sum at redraw time keeps scrolling at the
    /// frame rate instead.
    pub(super) pending_scroll_delta: f32,
    /// A pending `--screenshot` request: where to write the composed frame and
    /// when. The event loop exits once it is written.
    pub(super) screenshot: Option<ScreenshotRequest>,
    /// Stylesheet diagnostics for the active page, for the health summary.
    pub(super) stylesheet_errors: usize,
    pub(super) stylesheet_warnings: usize,
    pub(super) frame_size: WindowSize<u32>,
    pub(super) frame_damage: FrameDamage,
    pub(super) presentation_retry: PresentationRetry,
    pub(super) theme: ChromeTheme,
    pub(super) cursor: Point,
    pub(super) hot: HitTarget,
    /// Chrome control held by the primary button. Painted darker for the
    /// duration of the press, and cleared on release or focus loss.
    pub(super) pressed: Option<HitTarget>,
    pub(super) cursor_icon: CursorIcon,
    pub(super) drag: Option<TabDrag>,
    /// Live tab-drag paint state: the dragged tab and per-tab paint offsets.
    pub(super) tab_drag_paint: Option<(TabId, Vec<f32>)>,
    /// Active page-scrollbar thumb drag: the pointer's grab offset inside
    /// the thumb at press time.
    pub(super) scrollbar_drag: Option<f32>,
    /// Whether the pointer hovers the scrollbar track (thumb highlight).
    pub(super) scrollbar_hot: bool,
    pub(super) address_selecting: bool,
    /// True while the primary pointer is dragging through a focused page
    /// text control.  The page editor owns the anchor/caret; this flag only
    /// keeps pointer motion from being mistaken for tab dragging.
    pub(super) content_selecting: bool,
    /// The active page text-selection gesture, if the press began on text.
    pub(super) page_gesture: Option<PageGesture>,
    /// Double-click detection for page text (the address field has its own).
    pub(super) content_clicks: AddressClickTracker,
    pub(super) address_menu: Option<AddressContextMenu>,
    pub(super) modifiers: ModifiersState,
    pub(super) title_bar_clicks: TitleBarClickTracker,
    pub(super) address_clicks: AddressClickTracker,
    pub(super) left_pointer_down: bool,
    /// Native primary press originated in web content, not browser chrome.
    pub(super) primary_press_on_content: bool,
    /// UI Events buttons mask for non-primary native mouse buttons.
    pub(super) other_pointer_buttons: u16,
    /// Compatibility mouse events are suppressed for a canceled pointerdown
    /// until the last physical mouse button is released.
    pub(super) suppress_compat_mouse: bool,
    /// The document in which the current physical button stream began, if
    /// the first button was pressed on content rather than native chrome.
    pub(super) native_mouse_document: Option<Origin>,
    /// Native primary press document and target; never activate a different
    /// document after a script navigates during the gesture.
    pub(super) native_primary_press: Option<Press>,
    pub(super) native_input: NativeInput,
    pub(super) started_at: Instant,
}

/// Maps the transport's proxy parse error to text for the settings page.
fn proxy_error_message(error: &ProxyConfigError) -> String {
    match error.kind() {
        ProxyConfigErrorKind::Empty => {
            "请输入代理地址，例如 http://127.0.0.1:8080；留空保存会关闭代理。".to_owned()
        }
        ProxyConfigErrorKind::InvalidUrl => {
            "代理地址格式无效，请输入 host:port 或 http://host:port。".to_owned()
        }
        ProxyConfigErrorKind::UnsupportedScheme => "仅支持 HTTP 代理（http://）。".to_owned(),
        ProxyConfigErrorKind::MissingHost => "代理地址缺少主机名。".to_owned(),
        ProxyConfigErrorKind::UnexpectedPath => "代理地址不能包含路径、查询或片段。".to_owned(),
        ProxyConfigErrorKind::InvalidProxy => format!("代理地址无效：{}", error.message()),
    }
}

/// The operating system, not the rasterized browser frame, owns the native
/// window envelope. On macOS that requires a titled `NSWindow` even when the
/// compact tab strip fills the area behind its transparent titlebar.
fn browser_window_attributes(screenshot: bool) -> WindowAttributes {
    platform_window_chrome(
        Window::default_attributes()
            .with_title("rENDER")
            .with_inner_size(LogicalSize::new(
                f64::from(INITIAL_WIDTH),
                f64::from(INITIAL_HEIGHT),
            ))
            .with_min_inner_size(LogicalSize::new(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT))
            .with_resizable(true)
            // Screenshot runs are measurements; don't steal focus or cover
            // other work while the page settles.
            .with_visible(!screenshot)
            .with_active(!screenshot),
    )
}

#[cfg(target_os = "macos")]
fn platform_window_chrome(attributes: WindowAttributes) -> WindowAttributes {
    use winit::platform::macos::WindowAttributesExtMacOS;

    attributes
        // A borderless NSWindow loses AppKit's rounded window outline and
        // native close/zoom buttons. Keep it titled and resizable, without a
        // second title row: AppKit composites the chrome over our tab strip.
        .with_decorations(true)
        .with_titlebar_hidden(false)
        .with_title_hidden(true)
        .with_titlebar_transparent(true)
        .with_titlebar_buttons_hidden(false)
        .with_fullsize_content_view(true)
        .with_has_shadow(true)
        // Only our explicit tab-strip drag target should start a drag,
        // never address fields, tabs, or page content.
        .with_movable_by_window_background(false)
}

#[cfg(not(target_os = "macos"))]
fn platform_window_chrome(attributes: WindowAttributes) -> WindowAttributes {
    // Preserve the existing Linux/Windows compact custom caption row.
    attributes.with_decorations(false)
}

#[cfg(target_os = "macos")]
fn verify_macos_window_chrome(window: &Window) -> io::Result<()> {
    use winit::window::WindowButtons;

    if window.is_decorated()
        && window.is_resizable()
        && window.enabled_buttons().contains(WindowButtons::all())
    {
        eprintln!(
            "render-browser native window: AppKit titled, resizable, system close/minimize/zoom enabled"
        );
        Ok(())
    } else {
        Err(io::Error::other(
            "expected AppKit titled/resizable window with native close/minimize/zoom controls",
        ))
    }
}

#[test]
fn window_attributes_keep_platform_frame_and_interactive_controls() {
    use winit::window::WindowButtons;

    let visible = browser_window_attributes(false);
    assert_eq!(visible.decorations, cfg!(target_os = "macos"));
    assert!(visible.resizable);
    assert!(visible.enabled_buttons.contains(WindowButtons::all()));
    assert!(visible.visible);
    assert!(visible.active);
    assert!(
        !visible.transparent,
        "AppKit clips the opaque content; no fake alpha mask"
    );
    let screenshot = browser_window_attributes(true);
    assert_eq!(screenshot.decorations, visible.decorations);
    assert!(screenshot.resizable);
    assert_eq!(screenshot.enabled_buttons, visible.enabled_buttons);
    assert!(!screenshot.visible);
    assert!(!screenshot.active);
}

impl BrowserApp {
    fn close_window(&mut self, event_loop: &ActiveEventLoop) {
        for page in self.pages.values_mut() {
            page.sync_local_storage(&mut self.storage);
            page.sync_indexed_db(&mut self.storage);
        }
        event_loop.exit();
    }

    pub(super) fn new(
        initial: PageSource,
        fonts: Arc<SystemFontBackend>,
        network: NetworkWorker,
        render_worker: PageRenderWorker,
        compositor_worker: Option<CompositorWorker>,
        presenter: SharedPresenter,
        proxy: ProfileProxy,
    ) -> Self {
        let tabs = TabModel::new(initial.title.clone(), initial.target.display_address());
        let active = tabs.active_id();
        let editor = AddressEditor::new(initial.target.display_address());
        let proxy_ui = match proxy.setting() {
            Some(ProxySetting::Address(address)) => ProxyUiState::new(Some(address.clone())),
            Some(ProxySetting::Direct) => ProxyUiState::direct(),
            None => ProxyUiState::new(None),
        };
        let disk_cache = match render_browser::cache::disk::DiskCacheConfig::from_environment() {
            Ok(config) => match DiskCacheWorker::start(config) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    eprintln!("render-browser disk cache disabled: {error}");
                    None
                }
            },
            Err(error) => {
                eprintln!("render-browser disk cache disabled: {error}");
                None
            }
        };
        let completion_wake = network.completion_wake();
        let mut app = Self {
            activity: render_browser::home::HomeActivity::default(),
            popup: None,
            tabs,
            closed_tabs: VecDeque::new(),
            pages: HashMap::from([(active, PageState::new(initial))]),
            page_turn_scheduler: page_turn_scheduler::PageTurnScheduler::default(),
            fonts,
            render_worker,
            compositor_worker,
            network,
            http_cache: HttpCache::default(),
            cookies: ProfileCookies::open(profile_directory()),
            storage: ProfileStorage::open(profile_directory()),
            pending_fetches: Vec::new(),
            compiler: compiler::ScriptCompiler::with_wake(completion_wake.clone()),
            image_decoder: image_decoder::ImageDecoder::new(completion_wake.clone()),
            favicon_decoder: favicon_worker::FaviconDecoder::new(completion_wake),
            last_image_decode_tab: None,
            screenshot: None,
            stylesheet_errors: 0,
            stylesheet_warnings: 0,
            disk_cache,
            pending_disk_clear: None,
            cache_clear_state: CacheClearUiState::Ready,
            proxy,
            proxy_ui,
            editor,
            content_editor: None,
            clipboard: Box::new(NativeClipboard::default()),
            window: None,
            context: None,
            presenter,
            layout: None,
            frame: Vec::new(),
            cpu_frame_stale: false,
            pending_scroll_delta: 0.0,
            frame_size: WindowSize::new(0, 0),
            frame_damage: FrameDamage {
                full: true,
                rects: Vec::new(),
            },
            presentation_retry: PresentationRetry::default(),
            theme: ChromeTheme::Light,
            cursor: Point::default(),
            hot: HitTarget::Chrome,
            pressed: None,
            cursor_icon: CursorIcon::Default,
            drag: None,
            tab_drag_paint: None,
            scrollbar_drag: None,
            scrollbar_hot: false,
            address_selecting: false,
            content_selecting: false,
            page_gesture: None,
            content_clicks: AddressClickTracker::default(),
            address_menu: None,
            modifiers: ModifiersState::default(),
            title_bar_clicks: TitleBarClickTracker::default(),
            address_clicks: AddressClickTracker::default(),
            left_pointer_down: false,
            primary_press_on_content: false,
            other_pointer_buttons: 0,
            suppress_compat_mouse: false,
            native_mouse_document: None,
            native_primary_press: None,
            native_input: NativeInput::default(),
            started_at: Instant::now(),
        };
        if let Some(page) = app.pages.get_mut(&active) {
            page.restore_local_storage(&app.storage);
            page.restore_indexed_db(&app.storage);
        }
        app
    }

    pub(super) fn initialize(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<(), Box<dyn Error>> {
        let attributes = browser_window_attributes(self.screenshot.is_some());
        // Wayland resolves the icon through its desktop entry; X11 and
        // Windows also receive the actual icon pixels at window creation.
        #[cfg(target_os = "linux")]
        let attributes = winit::platform::wayland::WindowAttributesExtWayland::with_name(
            attributes,
            "org.elyar-adil.render",
            "rENDER",
        )
        .with_window_icon(Some(application_icon()?));
        #[cfg(target_os = "windows")]
        let attributes = {
            use winit::platform::windows::WindowAttributesExtWindows;
            let icon = application_icon()?;
            attributes
                .with_window_icon(Some(icon.clone()))
                .with_taskbar_icon(Some(icon))
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        #[cfg(target_os = "macos")]
        if let Err(error) = verify_macos_window_chrome(&window) {
            // The native smoke tests actually construct this NSWindow and
            // must fail if it regresses into a borderless/custom-button shell.
            // The internal PNG cannot measure the WindowServer's clipping.
            if self.screenshot.is_some() {
                return Err(error.into());
            }
            eprintln!("render-browser: {error}");
        }
        self.theme = window.theme().map_or(ChromeTheme::Light, theme_from_winit);
        // Diagnostic/screenshot override for verifying both palettes without
        // changing the user's system appearance.
        if let Ok(value) = env::var("RENDER_CHROME_THEME") {
            match value.as_str() {
                "dark" => self.theme = ChromeTheme::Dark,
                "light" => self.theme = ChromeTheme::Light,
                _ => {}
            }
        }
        // Prefer the GPU swapchain path. The compositor worker owns the
        // presenter and presents scroll frames on its own thread; softbuffer is
        // the explicit fallback when this process has no usable adapter,
        // surface or device.
        let gpu = if env::var_os("RENDER_FORCE_SOFTBUFFER").is_some() {
            Err("RENDER_FORCE_SOFTBUFFER is set".to_owned())
        } else {
            GpuPresenter::new(window.clone())
        };
        let mut context = None;
        let presenter: Box<dyn PlatformPresenter> = match gpu {
            Ok(presenter) => {
                eprintln!(
                    "render-browser GPU presenter: adapter={} backend={}",
                    presenter.adapter_name(),
                    presenter.backend()
                );
                Box::new(presenter)
            }
            Err(error) => {
                eprintln!(
                    "render-browser GPU presenter unavailable ({error}); falling back to softbuffer"
                );
                let softbuffer_context = Context::new(window.clone())?;
                let presenter = SoftbufferPresenter::new(&softbuffer_context, window.clone())
                    .map_err(io::Error::other)?;
                context = Some(softbuffer_context);
                Box::new(presenter)
            }
        };
        *self
            .presenter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(presenter);
        self.window = Some(window);
        self.context = context;
        self.relayout_and_render(true);
        let initial_network_url = self
            .pages
            .get(&self.tabs.active_id())
            .map(|page| page.navigation.committed().target.clone())
            .and_then(|target| match target {
                NavigationTarget::Url(url) if matches!(url.scheme(), "http" | "https" | "data") => {
                    Some(url)
                }
                _ => None,
            });
        if let Some(url) = initial_network_url {
            self.start_network_navigation(self.tabs.active_id(), url);
        }
        self.request_redraw();
        self.presentation_retry
            .defer(Instant::now(), self.screenshot.is_some());
        Ok(())
    }

    fn page_zoom(&self, id: TabId) -> PageZoom {
        self.pages
            .get(&id)
            .map_or_else(PageZoom::default, |page| page.zoom)
    }

    /// The browser toolbar uses the monitor scale. Only document units
    /// (including script geometry and raster resolution) include zoom.
    fn page_scale(&self, id: TabId) -> f32 {
        self.page_zoom(id)
            .scale(self.layout.as_ref().map_or(1.0, |layout| layout.scale))
            .max(f32::EPSILON)
    }

    fn page_viewport(&self, id: TabId, layout: &ChromeLayout) -> WindowSize<u32> {
        css_content_viewport(
            self.frame_size,
            layout.chrome_height,
            self.page_zoom(id).scale(layout.scale),
        )
    }

    fn adjust_zoom(&mut self, action: ZoomAction) {
        let id = self.tabs.active_id();
        let current = self.page_zoom(id);
        let next = match action {
            ZoomAction::In => current.step(true),
            ZoomAction::Out => current.step(false),
            ZoomAction::Reset => PageZoom::default(),
        };
        if next == current {
            return;
        }
        self.invalidate_native_input();
        self.pending_scroll_delta = 0.0;
        self.scrollbar_drag = None;
        self.address_menu = None;
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        page.zoom = next;
        // A scroll may arrive before the replacement frame. Its retained
        // raster must never be reused at a different scale.
        page.compositor = None;
        page.paint_scene = None;
        page.retained_raster = None;
        page.retained_layout = None;
        page.layout_reused = false;
        page.style_reused_roots = None;
        page.retained_raster_tiles = None;
        page.paint_images = ImageResources::default();
        page.expected_compositor = None;
        page.compositor_dirty = false;
        if let Some(worker) = &self.compositor_worker {
            worker.cancel_tab(id.as_u64());
        }
        self.frame_damage.mark_full();
        self.schedule_page_render_for_tab(id);
        self.request_redraw();
    }

    pub(super) fn relayout_and_render(&mut self, render_page: bool) {
        let Some((size, scale)) = self
            .window
            .as_ref()
            .map(|window| (window.inner_size(), finite_f32(window.scale_factor())))
        else {
            return;
        };
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.frame_damage.mark_full();
        let layout = ChromeLayout::new(size.width, size.height, scale, self.tabs.tabs());
        let viewport = css_content_viewport(
            size,
            layout.chrome_height,
            self.page_zoom(self.tabs.active_id()).scale(scale),
        );
        self.layout = Some(layout);
        self.sync_page_device_metrics(scale);
        if render_page {
            self.schedule_page_render(self.tabs.active_id(), viewport, false);
        }
        self.mark_chrome_damage(size);
        self.compose_frame(size);
        self.update_window_title();
    }

    /// Switches the chrome palette and asks each page to re-render with the
    /// window's new `prefers-color-scheme`. Retained compositor rasters were
    /// painted with the old palette, so they cannot be reused for this frame.
    pub(super) fn apply_chrome_theme(&mut self, theme: ChromeTheme) {
        if self.theme == theme {
            return;
        }
        self.theme = theme;
        for page in self.pages.values_mut() {
            page.compositor = None;
        }
        let Some((size, scale)) = self
            .window
            .as_ref()
            .map(|window| (window.inner_size(), finite_f32(window.scale_factor())))
        else {
            return;
        };
        if let Some(layout) = &self.layout {
            let viewport = css_content_viewport(
                size,
                layout.chrome_height,
                self.page_zoom(self.tabs.active_id()).scale(scale),
            );
            self.schedule_page_render(self.tabs.active_id(), viewport, false);
        }
        self.repaint_chrome();
    }

    /// Publishes the window's device scale to every document, so a script that
    /// reads `devicePixelRatio` before its first frame sees the real display
    /// rather than the initial `1`.
    fn sync_page_device_metrics(&mut self, scale: f32) {
        for page in self.pages.values_mut() {
            let ratio = f64::from(page.zoom.scale(scale));
            page.page.runtime_mut().install_device_pixel_ratio(ratio);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "submission policy reads as one ordered decision over compositor, retained raster and full render"
    )]
    pub(super) fn schedule_page_render(
        &mut self,
        id: TabId,
        viewport: WindowSize<u32>,
        prefer_retained_raster: bool,
    ) {
        let active = self.tabs.active_id();
        // One bounded retained surface for the active tab, never per-tab
        // accumulation. A cross-tab switch releases older raw pixels.
        for (other, page) in &mut self.pages {
            if *other != active {
                page.retained_raster = None;
                page.retained_layout = None;
                page.layout_reused = false;
                page.style_reused_roots = None;
                page.retained_raster_tiles = None;
            }
        }
        let device_scale = self.page_scale(id);
        if let Some(page) = self.pages.get_mut(&id) {
            page.page
                .runtime_mut()
                .install_device_pixel_ratio(f64::from(device_scale));
        }
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        page.requested_viewport = viewport;
        // A host yield is not a rendering opportunity. Commit only the
        // settled DOM when the outstanding microtask checkpoint completes.
        if page.page.has_suspended_checkpoint() {
            page.dom_changed_in_turn = true;
            return;
        }
        if viewport.width == 0 || viewport.height == 0 {
            page.render_generation = page.render_generation.saturating_add(1);
            page.clear_accepted_raster();
            page.viewport = viewport;
            page.surface_size = WindowSize::new(0, 0);
            page.expected_render = None;
            page.expected_compositor = None;
            self.forget_dirty_render(id);
            self.render_worker.cancel_tab(id.as_u64());
            if let Some(worker) = &self.compositor_worker {
                worker.cancel_tab(id.as_u64());
            }
            return;
        }
        // The first frame cannot commit before its blocking sheets settle.
        // Their completion schedules a fresh frame with the current cascade
        // and viewport. A previously painted page still rerenders normally
        // while a later stylesheet loads.
        if page.committed_render.is_none()
            && page.pending_style_sheets.is_some()
            && page.style_batch.is_none()
        {
            return;
        }
        // A retained scene only contains the nested offsets at its own generation.
        let prefer_retained_raster = prefer_retained_raster
            && page
                .committed_render
                .map_or(0, |identity| identity.element_scroll_generation)
                == page.page.runtime().element_scroll_generation();
        // Scroll frames are composed on a dedicated worker, so they do not
        // wait behind a full render. The older render stays committable; a
        // composited frame only replaces the page surface.
        let can_composite = self.compositor_worker.is_some()
            && prefer_retained_raster
            && page.viewport == viewport
            && page.style_batch.is_none()
            && (page.compositor.is_some() || page.paint_scene.is_some())
            // The selection overlay is painted by `compose_frame`, after the
            // page surface. A compositor frame presents the page surface
            // alone, so selecting text while scrolling must fall back to the
            // retained-raster path until the selection is cleared.
            && !page.has_page_selection();
        // Compositing an updated scroll offset must not lose a semantic
        // frame (hover, DOM, stylesheet, etc.) already building on the full
        // worker. Its pixels will be rejected if the old offset completes
        // after the new one. Retain the repaint request even when the latest
        // wheel event did not change any selector itself.
        if can_composite
            && page.expected_render.is_some_and(|expected| {
                expected.document_serial == page.document_serial
                    && expected.scroll_offset.y.to_bits() != page.scroll.offset_y().to_bits()
            })
        {
            page.render_dirty = true;
            page.render_dirty_viewport = Some(viewport);
        }
        // A compositor frame for this tab is still in flight. Keep at most one
        // scroll composite outstanding: a wheel that arrives meanwhile only
        // records that the newest offset still needs a frame. Submitting every
        // event instead makes the queue lag seconds behind a fast scroll.
        if can_composite && page.expected_compositor.is_some() {
            page.compositor_dirty = true;
            return;
        }
        // A render for this tab is still running and its result stays
        // committable. Superseding it on every DOM mutation would starve
        // commits whenever mutations arrive faster than renders finish
        // (the classic live-page stall); instead the running render wins,
        // the mutation is remembered, and the coordinator resubmits right
        // after the commit lands.
        if !can_composite && self.render_worker.is_tab_busy(id.as_u64()) {
            page.render_dirty = true;
            page.render_dirty_viewport = Some(viewport);
            return;
        }
        page.render_generation = page.render_generation.saturating_add(1);
        let identity = RenderIdentity {
            tab_id: id.as_u64(),
            generation: page.render_generation,
            document_serial: page.document_serial,
            dom_revision: page.dom_revision,
            element_scroll_generation: page.page.runtime().element_scroll_generation(),
            viewport: RenderViewport {
                width: viewport.width,
                height: viewport.height,
            },
            scroll_offset: RenderOffset {
                x: 0.0,
                y: page.scroll.offset_y(),
            },
            device_scale,
            external_styles_generation: page.external_styles_generation,
            animation_time_millis: u32::try_from(page.created_at.elapsed().as_millis())
                .unwrap_or(u32::MAX),
            dark_mode: self.theme == ChromeTheme::Dark,
        };
        if can_composite {
            let payload = CompositorScroll {
                compositor: page.compositor.clone(),
                exact_scene: page
                    .paint_scene
                    .as_ref()
                    .map(|scene| (Arc::clone(scene), page.raster_background)),
                images: page.paint_images.clone(),
                content_height: page.scroll.content_height(),
                viewport_height: page.scroll.viewport_height(),
            };
            let source_snapshot = Arc::clone(&page.navigation.committed().html);
            page.expected_compositor = Some(identity);
            page.compositor_dirty = false;
            let worker = self
                .compositor_worker
                .as_ref()
                .expect("compositor worker was checked");
            if let Err(error) = worker.submit(RenderJob {
                identity,
                source_snapshot,
                payload,
            }) {
                page.expected_compositor = None;
                eprintln!("render-browser could not submit a compositor job: {error}");
            }
            return;
        }
        // A full or complete-raster frame supersedes any scroll frame still
        // using the previous layer tree.
        page.expected_compositor = None;
        if let Some(worker) = &self.compositor_worker {
            worker.cancel_tab(id.as_u64());
        }
        let can_raster_retained = prefer_retained_raster
            && page.viewport == viewport
            && page.style_batch.is_none()
            && page.paint_scene.is_some();
        let payload = if can_raster_retained {
            PageRenderPayload::RetainedRaster {
                scene: Arc::clone(
                    page.paint_scene
                        .as_ref()
                        .expect("retained paint scene was checked"),
                ),
                raster_background: page.raster_background,
                images: page.paint_images.clone(),
                content_height: page.scroll.content_height(),
                viewport_height: page.scroll.viewport_height(),
            }
        } else {
            let base_url = page.navigation.committed().target.history_url();
            // The fragment target follows the document as scripts mutate it,
            // so recompute it for every full frame rather than only on load.
            let _target_changed = page.set_target_url(&base_url);
            // Canvas and video pixels live in the page's own image store while
            // network images live in the tab's. The render worker has the
            // document clone but not the page, so hand it both stores merged.
            let (_, canvas_images) = page.page.publish_render_resources();
            let mut render_images = page.images.clone();
            if let Err(error) = render_images.overlay(&canvas_images, ImageLimits::default()) {
                eprintln!("render-browser could not publish canvas pixels: {error}");
            }
            // The accepted DOM lineage must still be available. Actual
            // display-list damage is the final conservative paint boundary;
            // the journal prevents reuse across lost or unrelated revisions.
            let retained_raster = page
                .retained_raster
                .as_ref()
                .filter(|retained| {
                    let dom = page.page.document().dom();
                    let prior = retained.scene().revision();
                    id == active
                        && page.committed_render.is_some_and(|committed| {
                            committed.document_serial == page.document_serial
                        })
                        && render_core::invalidation::RenderingInvalidationPlan::from_dom(
                            dom, prior,
                        )
                        .is_ok_and(|plan| plan.full_refresh_reason.is_none())
                        && retained.viewport_origin().x.to_bits() == 0.0_f32.to_bits()
                        && retained.viewport_origin().y.to_bits()
                            == (page.scroll.offset_y() * device_scale).to_bits()
                })
                .cloned();
            let previous_layout = (id == active
                && page
                    .committed_render
                    .is_some_and(|previous| previous.document_serial == page.document_serial))
            .then(|| page.retained_layout.clone())
            .flatten();
            PageRenderPayload::Full(Box::new(FullPageRenderPayload {
                previous_compositor: (id == active
                    && page
                        .committed_render
                        .is_some_and(|old| old.document_serial == page.document_serial))
                .then(|| page.compositor.clone())
                .flatten(),
                previous_layout,
                retained_raster,
                retain_raster: id == active,
                document: page.page.document().clone(),
                base_url,
                document_serial: page.document_serial,
                external_style_sheets: page.style_sheets.clone(),
                style_batch: page.style_batch.clone(),
                font_resources: Arc::clone(&page.font_resources),
                // Re-scan after DOM mutations as well as on initial load.
                // Script-inserted links are common on real sites, and the
                // completed batch may itself have raced with a new link.
                discover_external_styles: page.pending_style_sheets.is_none(),
                images: render_images,
                interaction: page.interaction.clone(),
                transition_state: page.transition_state.clone(),
                frame_documents: page.page.runtime().frame_documents(),
                element_scroll_offsets: page.page.runtime().element_scroll_offsets().clone(),
            }))
        };
        let source_snapshot = Arc::clone(&page.navigation.committed().html);
        page.expected_render = Some(identity);
        if let Err(error) = self.render_worker.submit(RenderJob {
            identity,
            source_snapshot,
            payload,
        }) {
            page.expected_render = None;
            eprintln!("render-browser could not submit a render job: {error}");
        }
    }

    fn schedule_navigation_preview(&mut self) {
        let id = self.tabs.active_id();
        let Some(layout) = &self.layout else {
            return;
        };
        let viewport = self.page_viewport(id, layout);
        let scale = self.page_scale(id);
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        // Initially admit only a new/blank tab or browser-owned Home, never
        // cover a previously committed interactive web document.
        if (!page.navigation.committed().html.is_empty()
            && !matches!(page.navigation.committed().target, NavigationTarget::Home))
            || self.render_worker.is_tab_busy(id.as_u64())
            || viewport.width == 0
            || viewport.height == 0
            || f64::from(viewport.width) * f64::from(viewport.height) * f64::from(scale).powi(2)
                > 4_000_000.0
        {
            return;
        }
        let Some(pending) = &mut page.navigation.pending else {
            return;
        };
        // The worker is idle. Any obsolete in-flight identity no longer owns a job.
        pending.preview_identity = None;
        pending.preview_inflight_image_keys.clear();
        if pending.since.elapsed() < Duration::from_millis(80) {
            return;
        }
        let Some(preview) = pending
            .stream
            .as_ref()
            .and_then(|stream| stream.take_preview())
        else {
            return;
        };
        page.render_generation = page.render_generation.saturating_add(1);
        let identity = RenderIdentity {
            tab_id: id.as_u64(),
            generation: page.render_generation,
            document_serial: crate::page_state::PROVISIONAL_DOCUMENT_SERIAL,
            dom_revision: 0,
            element_scroll_generation: 0,
            viewport: RenderViewport {
                width: viewport.width,
                height: viewport.height,
            },
            scroll_offset: RenderOffset::default(),
            device_scale: scale,
            external_styles_generation: 0,
            animation_time_millis: 0,
            dark_mode: self.theme == ChromeTheme::Dark,
        };
        let image_keys = preview.image_keys.clone();
        if self
            .render_worker
            .submit(RenderJob {
                identity,
                source_snapshot: Arc::from(""),
                payload: PageRenderPayload::Provisional(Box::new(preview)),
            })
            .is_ok()
        {
            pending.preview_identity = Some(identity);
            pending.preview_inflight_image_keys = image_keys;
        }
    }

    pub(super) fn active_preview_visible(&self) -> bool {
        let id = self.tabs.active_id();
        let Some(layout) = &self.layout else {
            return false;
        };
        let viewport = self.page_viewport(id, layout);
        self.pages
            .get(&id)
            .and_then(|page| page.navigation.pending.as_ref())
            .is_some_and(|pending| {
                pending.preview_pixels.is_some()
                    && pending.preview_presented_identity.is_some_and(|identity| {
                        identity.viewport.width == viewport.width
                            && identity.viewport.height == viewport.height
                            && (identity.device_scale - self.page_scale(id)).abs() <= f32::EPSILON
                            && identity.dark_mode == (self.theme == ChromeTheme::Dark)
                    })
            })
    }

    fn commit_navigation_preview(
        &mut self,
        id: TabId,
        completed: CompletedRender<PageRenderFrame>,
    ) {
        if let Some(pending) = self
            .pages
            .get_mut(&id)
            .and_then(|p| p.navigation.pending.as_mut())
            && pending.preview_identity == Some(completed.identity)
        {
            pending.preview_identity = None;
            let Ok(frame) = completed.result else {
                self.resubmit_dirty_render(id);
                return;
            };
            pending.preview_presented_identity = Some(completed.identity);
            pending.preview_presented_image_keys =
                std::mem::take(&mut pending.preview_inflight_image_keys);
            pending.preview_pixels = Some((frame.frame, frame.viewport));
            if self.active_preview_visible() {
                // No prior Home hit regions, scrollbar or editor may acquire
                // input while the pending document's inert pixels are shown.
                self.invalidate_native_input();
                self.frame_damage.mark_full();
                // Native presentation uploads the composed CPU buffer, not the
                // pending page's raw surface. Publish the new pixels before
                // requesting a redraw just like an accepted normal frame.
                let size = self
                    .window
                    .as_ref()
                    .map_or(self.frame_size, |window| window.inner_size());
                self.compose_frame(size);
                self.request_redraw();
                if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                    eprintln!("render-browser provisional pixels before document EOF");
                }
            }
        }
        self.resubmit_dirty_render(id);
    }

    pub(super) fn poll_render_worker(&mut self) {
        for completed in self.render_worker.drain_latest() {
            self.commit_render(completed);
        }
    }

    pub(super) fn poll_compositor_worker(&mut self) {
        let Some(worker) = &self.compositor_worker else {
            return;
        };
        for completed in worker.drain_latest() {
            self.commit_compositor_frame(completed);
        }
    }

    /// Submit the newest active-page scroll after consuming an older result.
    fn resubmit_compositor_scroll(&mut self, id: TabId) {
        if id != self.tabs.active_id() {
            return;
        }
        if let Some(layout) = &self.layout {
            let viewport = self.page_viewport(id, layout);
            self.schedule_page_render(id, viewport, true);
        }
    }

    /// A retained raster may update its own cache only while the expected
    /// identity still describes that page. In particular, a provisional shift
    /// already showing a newer scroll position must never be overwritten by
    /// the intermediate result. The app event thread owns all these fields.
    fn compositor_identity_current(&self, id: TabId, identity: RenderIdentity) -> bool {
        let Some(page) = self.pages.get(&id) else {
            return false;
        };
        let viewport = WindowSize::new(identity.viewport.width, identity.viewport.height);
        let current_page = identity.tab_id == id.as_u64()
            && identity.document_serial == page.document_serial
            && identity.dom_revision == page.dom_revision
            && identity.element_scroll_generation
                == page.page.runtime().element_scroll_generation()
            && identity.external_styles_generation == page.external_styles_generation
            && identity.dark_mode == (self.theme == ChromeTheme::Dark)
            && page.viewport == viewport
            && page.requested_viewport == viewport
            && identity.scroll_offset.x.to_bits() == 0.0_f32.to_bits()
            && identity.scroll_offset.y.to_bits() == page.scroll.offset_y().to_bits();
        current_page
            && (id != self.tabs.active_id()
                || self.layout.as_ref().is_some_and(|layout| {
                    self.page_viewport(id, layout) == viewport
                        && self.page_scale(id).to_bits() == identity.device_scale.to_bits()
                }))
    }

    /// Commits a scroll frame produced by the dedicated compositor.
    ///
    /// Raster work stays independent of the full render worker. Presentation
    /// is deliberately on the app event thread, after the exact current
    /// active-page identity is accepted. A cancelled, inactive, or superseded
    /// worker result cannot reach the platform sink before this gate.
    #[allow(
        clippy::too_many_lines,
        reason = "the exact identity, current overlay and native accepted presentation stay ordered"
    )]
    fn commit_compositor_frame(&mut self, completed: CompletedRender<CompositorFrame>) {
        let identity = completed.identity;
        let Some(id) = self
            .pages
            .keys()
            .copied()
            .find(|id| id.as_u64() == identity.tab_id)
        else {
            return;
        };
        if self.pages[&id].expected_compositor != Some(identity) {
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!(
                    "render-browser discarding superseded composited frame page={} generation={}",
                    identity.tab_id, identity.generation
                );
            }
            return;
        }
        let current = self.compositor_identity_current(id, identity);
        let active = id == self.tabs.active_id();
        let page = self.pages.get_mut(&id).expect("page identity was checked");
        page.expected_compositor = None;
        let dirty = page.compositor_dirty;
        let frame = match completed.result {
            Ok(frame)
                if current
                    && frame.content_height.to_bits() == page.scroll.content_height().to_bits()
                    && frame.viewport_height.to_bits()
                        == page.scroll.viewport_height().to_bits() =>
            {
                frame
            }
            Ok(_) => {
                if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                    eprintln!(
                        "render-browser discarding stale composited scroll page={} generation={}",
                        identity.tab_id, identity.generation
                    );
                }
                self.resubmit_compositor_scroll(id);
                return;
            }
            Err(error) => {
                eprintln!("render-browser scroll composite failed: {error}");
                if dirty || !current {
                    self.resubmit_compositor_scroll(id);
                }
                return;
            }
        };
        page.surface_size = WindowSize::new(frame.surface.width(), frame.surface.height());
        page.page.runtime_mut().install_viewport(
            page.viewport.width as f32,
            page.viewport.height as f32,
            0.0,
            page.scroll.offset_y(),
        );
        page.scroll
            .update_metrics(frame.content_height, frame.viewport_height);
        // The metrics and scroll offset were checked before replacing any
        // page state. A coalesced request that returned to the same offset
        // may still repaint; it does not invalidate these accepted pixels.
        let needs_resubmit = dirty;
        let can_present = active
            && !page.has_page_selection()
            && self.content_editor.is_none()
            && self.popup.is_none()
            && self.address_menu.is_none();
        let direct_rgba = can_present
            && self
                .presenter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|sink| sink.prefers_rgba_page());
        if !direct_rgba {
            page.install_surface_as_packed(&frame.surface);
        }
        let present_time = if can_present {
            self.layout.as_ref().and_then(|layout| {
                // The worker returns raw document pixels, not the browser's
                // own scrollbar. A native window must present its current
                // thumb in the same operation, never erase it with raw page
                // pixels. Focused native caret/selection use the ordinary
                // full-compose path above. Test sinks without a window still
                // receive canonical raw pixels.
                let overlay = if let Some(window) = &self.window {
                    let size = window.inner_size();
                    if self.frame_size != size {
                        return None;
                    }
                    if let Some(geometry) = scrollbar_geometry(
                        layout.content,
                        page.scroll.content_height(),
                        page.scroll.viewport_height(),
                        page.scroll.offset_y(),
                        layout.scale,
                    ) {
                        let pixels = if direct_rgba {
                            ScrollbarPatchPixels::Rgba(frame.surface.pixels())
                        } else {
                            ScrollbarPatchPixels::Packed(&page.frame)
                        };
                        Some(prepare_scrollbar_patch(
                            &mut self.frame,
                            size,
                            (pixels, page.surface_size, layout.chrome_height),
                            &geometry,
                            (
                                self.scrollbar_hot || self.scrollbar_drag.is_some(),
                                self.scrollbar_drag.is_some(),
                            ),
                            self.theme,
                        )?)
                    } else {
                        None
                    }
                } else {
                    None
                };
                present_packed_page_with_overlay(
                    &self.presenter,
                    &frame.surface,
                    if direct_rgba { &[] } else { &page.frame },
                    (0, layout.chrome_height),
                    overlay.as_ref(),
                )
            })
        } else {
            None
        };
        if direct_rgba {
            if present_time.is_some() {
                // The GPU already uploaded the exact accepted RGBA surface.
                // Move that allocation into the page; no full packed buffer
                // or duplicate viewport is needed until a CPU consumer asks.
                page.install_rgba_raster(frame.surface);
            } else {
                // A rejected overlay/drawable/device cannot leave the old
                // page as canonical. Install this accepted worker frame in
                // the CPU representation before ordinary compose/retry.
                page.install_surface_as_packed(&frame.surface);
            }
        }
        if env::var_os("RENDER_DEBUG_FRAME").is_some() {
            let rgba_bytes = page
                .accepted_rgba
                .as_ref()
                .map_or(0, |surface| std::mem::size_of_val(surface.pixels()));
            eprintln!(
                "render-browser composited scroll page={} generation={} render_time_us={} present_time_us={:?} rgba_bytes={rgba_bytes} packed_capacity_bytes={}",
                identity.tab_id,
                identity.generation,
                frame.render_time.as_micros(),
                present_time.map(|time| time.as_micros()),
                page.frame.capacity() * std::mem::size_of::<u32>()
            );
        }
        if active {
            if present_time.is_some() {
                // The accepted page was presented without touching chrome.
                // Refresh the CPU window lazily as before, avoiding a second
                // full-window pass for pixels already shown by the platform.
                self.cpu_frame_stale = true;
            } else {
                if let Some(size) = self.window.as_ref().map(|window| window.inner_size()) {
                    self.mark_page_damage(size);
                    self.compose_frame(size);
                }
                self.request_redraw();
            }
        }
        if needs_resubmit {
            self.resubmit_compositor_scroll(id);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "render commit reads as one pipeline of style/geometry/frame updates"
    )]
    pub(super) fn commit_render(&mut self, completed: CompletedRender<PageRenderFrame>) {
        let id = self
            .pages
            .keys()
            .copied()
            .find(|id| id.as_u64() == completed.identity.tab_id);
        let Some(id) = id else {
            return;
        };
        if completed.identity.document_serial == crate::page_state::PROVISIONAL_DOCUMENT_SERIAL {
            self.commit_navigation_preview(id, completed);
            return;
        }
        let frame = match completed.result {
            Ok(frame) => frame,
            Err(error) => {
                if self
                    .pages
                    .get(&id)
                    .is_some_and(|page| page.expected_render == Some(completed.identity))
                {
                    eprintln!("render-browser background render failed: {error}");
                }
                self.resubmit_dirty_render(id);
                return;
            }
        };
        // A completed frame is safe to present when it still belongs to the
        // document on screen, was built for the viewport and scroll position
        // currently requested, and is newer than the last frame installed.
        // It does not have to be the newest *submitted* generation: waiting for
        // that frame is what left heavy sites frozen on a pre-hydration image.
        let window_scale = self.layout.as_ref().map(|_| self.page_scale(id));
        let accepted = self.pages.get(&id).is_some_and(|page| {
            completed.identity.document_serial == page.document_serial
                && completed.identity.element_scroll_generation
                    == page.page.runtime().element_scroll_generation()
                && completed.identity.viewport.width == page.requested_viewport.width
                && completed.identity.viewport.height == page.requested_viewport.height
                && window_scale.is_none_or(|scale| {
                    (completed.identity.device_scale - scale).abs() <= f32::EPSILON
                })
                && page
                    .committed_render
                    .is_none_or(|previous| completed.identity.generation > previous.generation)
                && (!page.has_accepted_raster()
                    || completed.identity.scroll_offset.y.to_bits()
                        == page.scroll.offset_y().to_bits())
        });
        if !accepted {
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!(
                    "render-browser discarding stale frame page={} generation={}",
                    completed.identity.tab_id, completed.identity.generation
                );
            }
            self.resubmit_dirty_render(id);
            return;
        }
        log_completed_frame_debug(&frame, completed.identity.tab_id);
        // A document's first paint is render-blocking on its `<link
        // rel=stylesheet>` sheets. This frame was built before those sheets
        // were applied; installing it is how a page flashed as unstyled text
        // and then reflowed. Start the fetch and wait for the styled frame.
        // Only the first paint is gated: a sheet added later must keep the
        // existing page visible while the new rules arrive.
        let first_paint_style_plan = self.pages.get(&id).and_then(|page| {
            (page.committed_render.is_none()
                && page.style_sheets.is_empty()
                && frame.applied_style_sheets.is_none())
            .then(|| frame.style_plan.clone())
            .flatten()
            .filter(|plan| !plan.is_empty())
        });
        if let Some(mut plan) = first_paint_style_plan {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            if page.expected_render == Some(completed.identity) {
                page.expected_render = None;
            }
            plan.resources
                .retain(|resource| !page.started_style_sheets.contains(&resource.key));
            if plan.resources.is_empty() {
                // The blocking sheet is already in flight; its completion
                // triggers the next render.
                return;
            }
            page.started_style_sheets
                .extend(plan.resources.iter().map(|resource| resource.key.clone()));
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!(
                    "render-browser deferring first paint until {} stylesheet(s) resolve page={} generation={}",
                    plan.resources.len(),
                    completed.identity.tab_id,
                    completed.identity.generation
                );
            }
            self.start_external_style_sheets(id, plan);
            return;
        }
        // Retained paint-only changes (e.g. animated CSS shadows) should
        // upload only the changed page tiles. Compare the actual accepted
        // page buffers, not a worker's older retained damage lineage.
        // Keep the full repaint whenever chrome/content overlays, resizing,
        // scrolling, or a provisional frame could change the displayed base.
        let page_damage = if id == self.tabs.active_id()
            && frame.layout_reused
            && frame.retained_raster_tiles.is_some()
            && !self.cpu_frame_stale
            && !self.frame_damage.full
            && self.content_editor.is_none()
            && self.popup.is_none()
            && self.address_menu.is_none()
            && !self.active_preview_visible()
        {
            self.window.as_ref().and_then(|window| {
                let size = window.inner_size();
                let layout = self.layout.as_ref()?;
                let page = self.pages.get(&id)?;
                if self.frame_size != size
                    || page.committed_render.is_none()
                    || page.has_page_selection()
                    || page.surface_size != frame.viewport
                    || page.scroll.content_height().to_bits() != frame.content_height.to_bits()
                    || page.scroll.viewport_height().to_bits() != frame.viewport_height.to_bits()
                {
                    return None;
                }
                crate::frame::changed_page_damage(
                    &page.frame,
                    &frame.frame,
                    frame.viewport,
                    size,
                    layout.chrome_height,
                )
            })
        } else {
            None
        };
        let (style_plan, font_plan) = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            if page.expected_render == Some(completed.identity) {
                page.expected_render = None;
            }
            page.committed_render = Some(completed.identity);
            // The full frame owns the new layer tree. Any scroll job still
            // using the previous tree must not paint over it when it lands.
            page.expected_compositor = None;
            page.compositor_dirty = false;
            if let Some(worker) = &self.compositor_worker {
                worker.cancel_tab(id.as_u64());
            }
            page.install_packed_raster(frame.frame);
            page.surface_size = frame.viewport;
            page.viewport = WindowSize::new(
                completed.identity.viewport.width,
                completed.identity.viewport.height,
            );
            if let Some(fragments) = frame.fragments {
                page.fragments = Some(fragments);
            }
            if let Some(display_list) = frame.display_list {
                page.display_list = Some(display_list);
            }
            if let Some(paint_scene) = frame.paint_scene {
                // A full paint scene owns its optional retained band cache.
                // If the new scene cannot be composited, do not keep the old
                // scene's bands. Raster-only results carry neither and keep
                // the already accepted pair.
                page.paint_scene = Some(paint_scene);
                page.retained_raster = (id == self.tabs.active_id())
                    .then_some(frame.retained_raster)
                    .flatten();
                page.retained_raster_tiles = frame.retained_raster_tiles;
                page.retained_layout = (id == self.tabs.active_id())
                    .then_some(frame.retained_layout)
                    .flatten();
                page.layout_reused = frame.layout_reused;
                page.style_reused_roots = frame.style_reused_roots;
                page.paint_images = frame.paint_images.unwrap_or_default();
                page.compositor = frame.compositor;
            }
            page.raster_background = frame.raster_background;
            if let Some(dependencies) = frame.hover_dependencies {
                page.hover_dependencies = (completed.identity.dom_revision
                    == frame.document_revision)
                    .then_some((completed.identity, dependencies));
            }
            if let Some(transition_state) = frame.transition_state {
                page.transition_state = transition_state;
            }
            if env::var_os("RENDER_DEBUG_FRAME").is_some() && !frame.transition_events.is_empty() {
                eprintln!(
                    "render-browser transition events={:?}",
                    frame.transition_events
                );
            }
            for event in frame.transition_events {
                let _ = page
                    .page
                    .queue_dom_event(PageDomEvent::from_transition(&event));
            }
            page.scroll
                .update_metrics(frame.content_height, frame.viewport_height);
            page.page.runtime_mut().install_viewport(
                page.viewport.width as f32,
                page.viewport.height as f32,
                0.0,
                page.scroll.offset_y(),
            );
            if let Some(style_sheets) = frame.applied_style_sheets {
                page.style_sheets = style_sheets;
                page.style_batch = None;
                page.styles_resolved = true;
                self.tabs.set_loading(id, false);
            }
            if let Some(font_loader) = frame.geometry_fonts {
                let (_, canvas_images) = page.page.publish_render_resources();
                let mut images = page.images.clone();
                if let Err(error) = images.overlay(&canvas_images, ImageLimits::default()) {
                    eprintln!("render-browser could not publish geometry canvas pixels: {error}");
                }
                let context = render_browser::geometry::GeometryContext {
                    quirks_mode: page.page.document().quirks_mode(),
                    base_url: page.navigation.committed().target.history_url(),
                    styles: page.style_sheets.clone(),
                    images,
                    interaction: page.interaction.clone(),
                    transitions: page.transition_state.clone(),
                    options: render_core::document::DocumentRenderOptions {
                        device_scale: completed.identity.device_scale,
                        color_scheme: if completed.identity.dark_mode {
                            render_core::css::selector::ColorScheme::Dark
                        } else {
                            render_core::css::selector::ColorScheme::Light
                        },
                        ..render_core::document::DocumentRenderOptions::default()
                    },
                    document_started: page.created_at,
                    font_loader,
                };
                if let Some(host) = &page.geometry_host {
                    host.update(context);
                    page.page.runtime_mut().invalidate_element_geometry();
                } else {
                    let host = render_browser::geometry::GeometryHandle::new(
                        Arc::new(self.fonts.fork_document_table()),
                        context,
                    );
                    page.page
                        .runtime_mut()
                        .install_geometry_host(Box::new(host.clone()));
                    page.geometry_host = Some(host);
                }
            }
            if let Some(metrics) = frame.geometry_metrics {
                let _published = page.page.publish_render_metrics_with_projection(
                    frame.document_revision,
                    metrics,
                    frame.geometry_projection,
                );
            } else if let Some(geometry) = &frame.geometry {
                let _published = page
                    .page
                    .publish_render_geometry(frame.document_revision, geometry.clone());
            }
            // Updating the CSSOM host invalidates non-DOM inputs. Install
            // this frame's matching cascade after the new context/viewport
            // so a clean subsequent style read does not recascade it.
            if let Some(styles) = frame.computed_styles {
                let _published = page
                    .page
                    .publish_computed_styles(frame.document_revision, &styles);
                page.computed_styles = styles;
            }
            page.note_rendered_timeline(Duration::from_millis(u64::from(
                completed.identity.animation_time_millis,
            )));
            // Full renders already publish metrics to the runtime. Move
            // their border map into the hit-test cache without cloning it.
            if let Some(geometry) = frame.geometry {
                page.geometry = geometry;
                page.nested_hit_clips = frame.nested_hit_clips.unwrap_or_default();
                page.hit_bands.take();
            }
            // HTML's "update the style sheet" steps fire `load` after the
            // sheet is applied and `error` when its fetch fails. Deferring
            // the events to the commit that installs the new sheets means an
            // `onload` handler already sees the updated CSSOM, which is what
            // CSS capability probes and preload polyfills inspect.
            for event in frame.style_events {
                let event_type = if event.loaded { "load" } else { "error" };
                let _ = page
                    .page
                    .queue_dom_event(PageDomEvent::new(event.owner, event_type));
            }
            if !frame.installed_fonts.is_empty() {
                let resources = Arc::make_mut(&mut page.font_resources);
                for url in &frame.installed_fonts {
                    resources.remove(url);
                }
            }
            let style_plan = frame
                .style_plan
                .map(|mut plan| {
                    // Retargeting a link invalidates its old key. If it later
                    // points back to that URL, it needs a fresh request because
                    // the parsed sheet was pruned from the active map.
                    page.started_style_sheets
                        .retain(|key| plan.resources.iter().any(|resource| &resource.key == key));
                    page.started_style_sheets.extend(
                        plan.resources
                            .iter()
                            .filter(|resource| page.style_sheets.get(&resource.key).is_some())
                            .map(|resource| resource.key.clone()),
                    );
                    plan.resources
                        .retain(|resource| !page.started_style_sheets.contains(&resource.key));
                    plan
                })
                .filter(|plan| !plan.is_empty() || !page.styles_resolved);
            (style_plan, frame.font_plan.clone())
        };
        self.count_stylesheet_diagnostics(&frame.style_diagnostics);
        report_stylesheet_diagnostics(&frame.style_diagnostics);

        if id == self.tabs.active_id() {
            if let Some(size) = self.window.as_ref().map(|window| window.inner_size()) {
                if let Some(damage) = page_damage {
                    if env::var_os("RENDER_STAGE_TIMING").is_some() {
                        let pixels = damage
                            .rects
                            .iter()
                            .map(|r| u64::from(r.width) * u64::from(r.height))
                            .sum::<u64>();
                        eprintln!(
                            "NATIVE_PRESENT_DAMAGE full={} rects={} pixels={pixels}",
                            damage.full,
                            damage.rects.len()
                        );
                    }
                    if damage.full {
                        self.frame_damage.mark_full();
                    } else {
                        for rect in damage.rects {
                            self.frame_damage.mark_rect(rect, size.width, size.height);
                        }
                    }
                } else {
                    self.mark_page_damage(size);
                }
                self.compose_frame(size);
            }
            // A styled frame accepted during loading should not wait behind
            // the next parser/defer script or load listener. Present the
            // already composed, identity-checked buffer at this safe task
            // boundary. A later RedrawRequested sees no duplicate damage.
            if self.pages.get(&id).is_some_and(|page| {
                page.page.runtime().document_ready_state()
                    == render_core::js::DocumentReadyState::Loading
                    && !page.page.has_suspended_checkpoint()
            }) {
                self.present_before_script_work();
            }
            self.request_redraw();
        } else {
            self.repaint_chrome();
        }
        if let Some(plan) = font_plan {
            self.start_font_fetches(id, plan);
        }
        if let Some(plan) = style_plan {
            self.start_external_style_sheets(id, plan);
        } else {
            self.start_images(id);
            self.start_classic_scripts(id);
        }
        // A DOM mutation arrived while this render was running: the commit
        // just landed, so the worker is free and the page can resubmit to
        // converge on its latest revision (bounded by the busy check inside
        // schedule_page_render).
        self.resubmit_dirty_render(id);
    }

    /// Clears a coalesced repaint request without acting on it.
    fn forget_dirty_render(&mut self, id: TabId) {
        if let Some(page) = self.pages.get_mut(&id) {
            page.render_dirty = false;
            page.render_dirty_viewport = None;
        }
    }

    /// Whether a tab still owes a repaint that nothing else will trigger.
    fn has_unresolved_render_request(&self) -> bool {
        self.pages
            .values()
            .any(PageState::has_unresolved_render_request)
    }

    /// Re-submits coalesced repaints whose running render was cancelled.
    ///
    /// A cancelled render reports no completion, so the event loop is never
    /// woken for it. Without this recovery a repaint coalesced behind such a
    /// render waits for an event that cannot arrive, and the tab keeps its
    /// previous frame indefinitely.
    pub(super) fn recover_unresolved_render_requests(&mut self) {
        let idle = self
            .pages
            .iter()
            .filter(|(_, page)| page.has_unresolved_render_request())
            .map(|(id, _)| *id)
            .filter(|id| !self.render_worker.is_tab_busy(id.as_u64()))
            .collect::<Vec<_>>();
        for id in idle {
            self.resubmit_dirty_render(id);
        }
    }

    /// Repaints a tab whose state changed while a render was running.
    ///
    /// Every path that finishes a render calls this, including the ones that
    /// discard the frame: the request is only ever coalesced behind a running
    /// render, so consuming it exclusively after a successful commit loses the
    /// last known page state whenever that render is superseded. The viewport
    /// is the one the request was made for rather than the last committed one,
    /// which a navigation resets to zero.
    fn resubmit_dirty_render(&mut self, id: TabId) {
        let Some(viewport) = self
            .pages
            .get(&id)
            .and_then(|page| page.render_dirty_viewport)
        else {
            return;
        };
        self.forget_dirty_render(id);
        self.schedule_page_render(id, viewport, false);
    }

    fn sync_history_controls(&mut self) {
        // The forward button shows only while the active page has a forward
        // entry, so the chrome state is synced from history on every compose.
        let (back_available, forward_available) = self
            .pages
            .get(&self.tabs.active_id())
            .map_or((false, false), |page| {
                (page.history.can_go_back(), page.history.can_go_forward())
            });
        if let Some(layout) = self.layout.as_mut() {
            layout.set_history_available(back_available, forward_available);
        }
    }

    pub(super) fn compose_frame(&mut self, size: WindowSize<u32>) {
        // Reconcile page selection offsets with any DOM mutation that landed
        // since the gesture. This runs before the page raster is blitted so a
        // cleared or clamped selection never paints a stale range.
        self.repair_active_page_selection();
        if self.frame_size != size {
            self.frame_damage.mark_full();
        }
        self.sync_history_controls();
        let preview_visible = self.active_preview_visible();
        let Some(layout) = &self.layout else {
            return;
        };
        let pixel_count = size.width as usize * size.height as usize;
        self.frame.resize(pixel_count, 0x00ff_ffff);
        self.frame.fill(if self.theme == ChromeTheme::Dark {
            0x001e_2026
        } else {
            0x00ff_ffff
        });
        if let Some(page) = self.pages.get_mut(&self.tabs.active_id()) {
            page.ensure_packed_raster();
            let preview = preview_visible
                .then(|| {
                    page.navigation
                        .pending
                        .as_ref()
                        .and_then(|p| p.preview_pixels.as_ref())
                })
                .flatten();
            let (pixels, surface) = preview
                .map_or((&page.frame, page.surface_size), |(pixels, size)| {
                    (pixels, *size)
                });
            blit_page(&mut self.frame, size, pixels, surface, layout.chrome_height);
        }
        let content_caret = self.content_caret_geometry(layout.chrome_height);
        let content_selection = self.content_selection_geometry(layout.chrome_height);
        let page_selection = self.page_selection_geometry(layout.chrome_height);
        let theme = self.theme;
        // Scrollbar state is read before the canvas borrows the frame.
        let scrollbar = self.active_scrollbar_geometry();
        let scrollbar_dragging = self.scrollbar_drag.is_some();
        let scrollbar_hot = self.scrollbar_hot || scrollbar_dragging;
        let mut canvas = Canvas::new(&mut self.frame, size.width, size.height);
        for selection in page_selection {
            // Page selection is a native overlay on the retained page raster,
            // exactly like the focused-control caret: the glyphs underneath
            // stay visible and no re-render is needed to select text.
            canvas.with_clip(selection.clip, |canvas| {
                canvas.blend_rect(selection.rect, content_selection_color(theme), 112);
            });
        }
        if let Some(selection) = content_selection {
            // Blend the highlight so the page's existing glyphs stay legible.
            // The retained page raster is painted before this native editing
            // overlay, so selection does not require a full page re-render.
            canvas.with_clip(selection.clip, |canvas| {
                canvas.blend_rect(selection.rect, content_selection_color(theme), 112);
            });
        }
        if let Some(caret) = content_caret {
            paint_content_caret(&mut canvas, caret, theme);
        }
        // The page scrollbar overlays the content raster beneath the chrome.
        if let Some(geometry) = &scrollbar {
            paint_scrollbar(
                &mut canvas,
                geometry,
                scrollbar_hot,
                scrollbar_dragging,
                theme,
            );
        }
        let maximized = self
            .window
            .as_ref()
            .is_some_and(|window| window.is_maximized());
        let drag_paint = self
            .tab_drag_paint
            .as_ref()
            .map(|(tab, offsets)| (*tab, offsets.as_slice()));
        paint_chrome(
            &mut canvas,
            layout,
            self.tabs.tabs(),
            self.tabs.active_id(),
            &self.editor,
            self.theme,
            self.hot,
            self.pressed,
            maximized,
            drag_paint,
            self.fonts.as_ref(),
        );
        if let Some(menu) = &self.address_menu {
            paint_address_context_menu(
                &mut canvas,
                menu,
                self.theme,
                self.cursor,
                self.fonts.as_ref(),
            );
        }
        if let Some(menu) = &self.popup {
            menu.list
                .paint(&mut canvas, self.theme, self.fonts.as_ref());
        }
        dump_debug_frame(&self.frame, size);
        self.frame_size = size;
        self.cpu_frame_stale = false;
    }

    /// Paint the insertion caret for the focused page control on top of the
    /// retained page raster. Page controls are represented as ordinary layout
    /// boxes and their value is converted to a formatting text child, so the
    /// display list gives us the exact text origin and font size whenever the
    /// control is non-empty. Empty controls use their computed padding and
    /// border as a stable fallback until the first glyph is available.
    pub(super) fn content_caret_geometry(&self, chrome_height: u32) -> Option<ContentCaret> {
        if self.active_preview_visible() {
            return None;
        }
        let content = self.content_editor.as_ref()?;
        if !content.editor.is_focused() || content.editor.selection().is_some() {
            return None;
        }
        let page = self.pages.get(&content.tab)?;
        let rect = page.geometry.get(&content.node.as_u64())?;
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return None;
        }

        let mut glyph_origin = None;
        let mut font_size = 16.0;
        if let Some(display_list) = page.display_list.as_ref() {
            for item in display_list.items() {
                if item.source != Some(content.node) {
                    continue;
                }
                if let DisplayCommand::GlyphRun(run) = &item.command {
                    font_size = run.font_size.max(1.0);
                    if let Some(first) = run.glyphs.first() {
                        glyph_origin = Some(first.position.x);
                    }
                    break;
                }
            }
        }

        let border_left = page
            .computed_styles
            .get(&content.node)
            .and_then(|style| style.get("border-left-width"))
            .and_then(|value| parse_css_pixels(value.css_text()))
            .unwrap_or(1.0)
            .max(0.0);
        let padding_left = page
            .computed_styles
            .get(&content.node)
            .and_then(|style| style.get("padding-left"))
            .and_then(|value| parse_css_pixels(value.css_text()))
            .unwrap_or(4.0)
            .max(0.0);
        if glyph_origin.is_none() {
            font_size = page
                .computed_styles
                .get(&content.node)
                .and_then(|style| style.get("font-size"))
                .and_then(|value| parse_css_pixels(value.css_text()))
                .unwrap_or(font_size)
                .max(1.0);
        }
        let base_x = glyph_origin.unwrap_or(rect.x + border_left + padding_left);
        let prefix = &content.editor.text()[..content.editor.cursor()];
        let cursor_width = self.fonts.measure(prefix, font_size);
        let min_x = rect.x + border_left + 0.5;
        let max_x = (rect.x + rect.width - border_left - 0.5).max(min_x);
        let cursor_x = base_x.mul_add(1.0, cursor_width).clamp(min_x, max_x);

        let scroll_y = page.scroll.offset_y();
        // Page geometry is CSS; the native frame is physical.
        let scale = self.page_scale(self.tabs.active_id());
        let viewport_y = chrome_height as f32 + (rect.y - scroll_y) * scale;
        let caret_height = font_size.min((rect.height - 2.0).max(1.0));
        let caret_y = viewport_y + (rect.height - caret_height).max(0.0) * 0.5 * scale;
        Some(ContentCaret {
            clip: Rect {
                x: rect.x * scale,
                y: viewport_y,
                width: rect.width * scale,
                height: rect.height * scale,
            },
            rect: Rect {
                x: cursor_x * scale,
                y: caret_y,
                width: 1.5 * scale,
                height: caret_height * scale,
            },
        })
    }

    /// Paint geometry for a native selection in a page text control.  Page
    /// text controls are rasterized as ordinary content, so selection is a
    /// lightweight overlay that follows the same glyph origin as the caret.
    pub(super) fn content_selection_geometry(
        &self,
        chrome_height: u32,
    ) -> Option<ContentSelection> {
        if self.active_preview_visible() {
            return None;
        }
        let content = self.content_editor.as_ref()?;
        let (start, end) = content.editor.selection()?;
        let page = self.pages.get(&content.tab)?;
        let rect = page.geometry.get(&content.node.as_u64())?;
        if rect.width <= 0.0 || rect.height <= 0.0 || start == end {
            return None;
        }

        let mut base_x = rect.x + 1.0 + 4.0;
        let mut font_size = 16.0;
        let mut has_glyph_run = false;
        if let Some(display_list) = page.display_list.as_ref() {
            for item in display_list.items() {
                if item.source != Some(content.node) {
                    continue;
                }
                if let DisplayCommand::GlyphRun(run) = &item.command {
                    has_glyph_run = true;
                    font_size = run.font_size.max(1.0);
                    if let Some(first) = run.glyphs.first() {
                        base_x = first.position.x;
                    }
                    break;
                }
            }
        }
        let (border_left, padding_left) =
            page.computed_styles
                .get(&content.node)
                .map_or((1.0, 4.0), |style| {
                    let border = style
                        .get("border-left-width")
                        .and_then(|value| parse_css_pixels(value.css_text()))
                        .unwrap_or(1.0)
                        .max(0.0);
                    let padding = style
                        .get("padding-left")
                        .and_then(|value| parse_css_pixels(value.css_text()))
                        .unwrap_or(4.0)
                        .max(0.0);
                    if has_glyph_run {
                        (border, padding)
                    } else {
                        font_size = style
                            .get("font-size")
                            .and_then(|value| parse_css_pixels(value.css_text()))
                            .unwrap_or(font_size)
                            .max(1.0);
                        (border, padding)
                    }
                });
        if !has_glyph_run {
            base_x = rect.x + border_left + padding_left;
        }
        let value = content.editor.text();
        let start_x = base_x + self.fonts.measure(&value[..start], font_size);
        let end_x = base_x + self.fonts.measure(&value[..end], font_size);
        let left = start_x.min(end_x).max(rect.x + border_left);
        let right = end_x
            .max(start_x)
            .min(rect.x + rect.width - border_left)
            .max(left);
        let scroll_y = page.scroll.offset_y();
        let scale = self.page_scale(self.tabs.active_id());
        let viewport_y = chrome_height as f32 + (rect.y - scroll_y) * scale;
        Some(ContentSelection {
            clip: Rect {
                x: rect.x * scale,
                y: viewport_y,
                width: rect.width * scale,
                height: rect.height * scale,
            },
            rect: Rect {
                x: left * scale,
                y: viewport_y,
                width: (right - left) * scale,
                height: rect.height * scale,
            },
        })
    }

    /// Page text selection rectangles in physical window coordinates.
    ///
    /// Layout and the selection geometry are CSS pixels; the native frame and
    /// the chrome offset are physical. The scroll offset is already applied by
    /// `SelectionRect::viewport_rect`, so scrolling moves the highlight with
    /// the retained page raster without touching the selection boundaries.
    pub(super) fn page_selection_geometry(&self, chrome_height: u32) -> Vec<ContentSelection> {
        if self.active_preview_visible() {
            return Vec::new();
        }
        let Some(layout) = &self.layout else {
            return Vec::new();
        };
        let Some(page) = self.pages.get(&self.tabs.active_id()) else {
            return Vec::new();
        };
        let scale = self.page_scale(self.tabs.active_id());
        page.page_selection_rects(self.fonts.as_ref())
            .into_iter()
            .filter_map(|rect| {
                let viewport = rect.viewport_rect;
                let raw = Rect {
                    x: viewport.origin.x * scale,
                    y: chrome_height as f32 + viewport.origin.y * scale,
                    width: viewport.size.width * scale,
                    height: viewport.size.height * scale,
                };
                intersect_rect(raw, layout.content).map(|clip| ContentSelection { clip, rect: raw })
            })
            .collect()
    }

    fn repair_active_page_selection(&mut self) {
        if let Some(page) = self.pages.get_mut(&self.tabs.active_id()) {
            page.repair_page_selection();
        }
    }

    /// Recompose after native selection changed. The page region must be
    /// marked damaged because the selection overlay is drawn after the
    /// retained raster and is not part of the page's own damage tracking.
    fn repaint_page_selection(&mut self) {
        let id = self.tabs.active_id();
        if let Some(page) = self.pages.get_mut(&id)
            && page.has_page_selection()
        {
            // A scroll compositor job would present the page surface without
            // this overlay, so supersede it and repaint through `compose_frame`.
            page.expected_compositor = None;
            if let Some(worker) = &self.compositor_worker {
                worker.cancel_tab(id.as_u64());
            }
        }
        if let Some(window) = &self.window {
            let size = window.inner_size();
            self.mark_page_damage(size);
        }
        self.repaint_chrome();
    }

    fn clear_page_selection_for(&mut self, id: TabId) {
        let changed = self.pages.get_mut(&id).is_some_and(|page| {
            let had_selection = page.has_page_selection();
            page.clear_page_selection();
            had_selection
        });
        if changed && let Some(window) = &self.window {
            let size = window.inner_size();
            self.mark_page_damage(size);
        }
    }

    fn clear_active_page_selection(&mut self) {
        let id = self.tabs.active_id();
        self.clear_page_selection_for(id);
    }

    /// Copy the current page selection through the DOM Range's `toString`, so
    /// the text matches exactly what the mirrored Selection API reports.
    /// Focused form controls never reach this path; their editor owns copy.
    pub(super) fn copy_page_selection(&mut self) -> bool {
        let Some(page) = self.pages.get(&self.tabs.active_id()) else {
            return false;
        };
        let text = page.page_selection_text();
        if text.is_empty() {
            return false;
        }
        self.clipboard.write_text(&text)
    }

    /// Schedules a PNG of the composed frame once `delay` has elapsed.
    ///
    /// The event loop keeps running normally until then; after writing the
    /// image it exits. This is how a real page is inspected without a human at
    /// the screen, with the same fonts and the same frame the window shows.
    pub(super) fn schedule_screenshot(&mut self, path: PathBuf, delay: Duration) {
        self.screenshot = Some(ScreenshotRequest {
            path,
            deadline: Instant::now() + delay,
        });
    }

    /// Writes the scheduled screenshot once its deadline has passed and a
    /// frame has been composed. Returns whether the event loop should exit.
    fn take_due_screenshot(&mut self) -> bool {
        let Some(request) = &self.screenshot else {
            return false;
        };
        if Instant::now() < request.deadline {
            return false;
        }
        if self.frame.is_empty() {
            // A zero-delay screenshot can come due before `resumed` creates
            // the window. Keep the request pending until the window exists;
            // once it does, an empty frame means the platform could not give
            // us a renderable surface, so report that instead of spinning or
            // waiting forever.
            if self.window.is_none() {
                return false;
            }
            let request = self.screenshot.take().expect("checked above");
            eprintln!(
                "render-browser screenshot failed: no composed frame is available for {} (window size {}x{}); the platform did not provide a renderable window surface",
                request.path.display(),
                self.frame_size.width,
                self.frame_size.height
            );
            return true;
        }
        let request = self.screenshot.take().expect("checked above");
        // The CPU frame may be one composited scroll behind when the platform
        // presented the page directly; recompose from the latest page surface
        // so the file matches what the window shows.
        if let Some(size) = self.window.as_ref().map(|window| window.inner_size()) {
            self.compose_frame(size);
        }
        if env::var_os("RENDER_DEBUG_LAYOUT").is_some() {
            self.debug_layout_dump();
        }
        eprintln!("render-browser health {}", self.health_line());
        if let Some(path) = env::var_os("RENDER_DUMP_DOM")
            && let Some(page) = self.pages.get(&self.tabs.active_id())
        {
            let dom = page.page.document().dom();
            let markup = render_core::html::serialize_html_node(dom, dom.document());
            match std::fs::write(&path, markup) {
                Ok(()) => eprintln!("render-browser DOM written to {}", path.display()),
                Err(error) => eprintln!("render-browser DOM write failed: {error}"),
            }
        }
        match write_frame_png(&self.frame, self.frame_size, &request.path) {
            Ok(()) => eprintln!(
                "render-browser screenshot written to {}",
                request.path.display()
            ),
            Err(error) => eprintln!("render-browser screenshot failed: {error}"),
        }
        true
    }

    /// Adds one batch of stylesheet diagnostics to the health summary.
    fn count_stylesheet_diagnostics(
        &mut self,
        diagnostics: &[render_browser::resources::StylesheetResourceDiagnostic],
    ) {
        for diagnostic in diagnostics {
            match diagnostic.severity {
                StylesheetDiagnosticSeverity::Error => {
                    self.stylesheet_errors = self.stylesheet_errors.saturating_add(1);
                }
                StylesheetDiagnosticSeverity::Warning => {
                    self.stylesheet_warnings = self.stylesheet_warnings.saturating_add(1);
                }
            }
        }
    }

    /// One line per pipeline layer, printed with a screenshot: how much of the
    /// document produced boxes, and what each stage reported as failed. This is
    /// the difference between "the page looks wrong" and "three scripts failed
    /// and 60% of the elements have no box".
    /// Prints the geometry and relevant computed style of every element that
    /// carries an id or class, for diagnosing a page that renders the wrong
    /// box tree (`RENDER_DEBUG_LAYOUT=1`). Geometry is the committed layout's
    /// border box; a missing rect means the element has no box at all.
    #[allow(
        clippy::too_many_lines,
        reason = "one diagnostic dump reads as a single inspection"
    )]
    fn debug_layout_dump(&self) {
        let id = self.tabs.active_id();
        let Some(page) = self.pages.get(&id) else {
            return;
        };
        let dom = page.page.document().dom();
        let scripts = env::var_os("RENDER_DEBUG_SCRIPTS").is_some();
        for (node, candidate) in dom.nodes().filter(|_| scripts) {
            if let render_core::dom::NodeKind::Element(element) = candidate.kind()
                && element.local_name == "script"
            {
                let src = dom
                    .attribute(node, "src")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let kind = dom
                    .attribute(node, "type")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let attributes: Vec<String> = element
                    .attributes
                    .iter()
                    .map(|attribute| format!("{}={:?}", attribute.local_name, attribute.value))
                    .collect();
                let parent = dom
                    .parent(node)
                    .and_then(|parent| dom.node(parent))
                    .map_or_else(
                        || "-".to_owned(),
                        |parent| match parent.kind() {
                            render_core::dom::NodeKind::Element(element) => {
                                element.local_name.clone()
                            }
                            _ => "?".to_owned(),
                        },
                    );
                eprintln!(
                    "script-node {:?} src={src} type={kind} connected={} parent={parent} children={} attrs={attributes:?}",
                    node,
                    dom.is_connected(node),
                    candidate.children().len()
                );
            }
        }
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if let Some(children) = dom.children(node) {
                pending.extend(children.iter().rev().copied());
            }
            let Some(render_core::dom::NodeKind::Element(element)) =
                dom.node(node).map(render_core::dom::Node::kind)
            else {
                continue;
            };
            let id_attr = dom.attribute(node, "id").ok().flatten().unwrap_or_default();
            let class = dom
                .attribute(node, "class")
                .ok()
                .flatten()
                .unwrap_or_default();
            if id_attr.is_empty()
                && class.is_empty()
                && element.namespace != render_core::dom::Namespace::Svg
            {
                continue;
            }
            let rect = page.geometry.get(&node.as_u64());
            let style = page.computed_styles.get(&node);
            let property = |name: &str| {
                style
                    .and_then(|style| style.get(name))
                    .map(|value| value.css_text().to_owned())
                    .unwrap_or_default()
            };
            let background = property("background-color");
            let background_image = property("background-image");
            let background_image = background_image
                .char_indices()
                .take_while(|(index, _)| *index < 80)
                .map(|(_, character)| character)
                .collect::<String>();
            let svg_extra = if element.namespace == render_core::dom::Namespace::Svg {
                let view_box = dom
                    .attribute(node, "viewBox")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let intrinsic = page
                    .images
                    .get_for_node(node)
                    .map(|image| image.image.intrinsic_size());
                let parent = dom
                    .parent(node)
                    .and_then(|parent| dom.attribute(parent, "class").ok().flatten())
                    .unwrap_or_default();
                format!(" viewBox={view_box:?} parentclass={parent:?} intrinsic={intrinsic:?}")
            } else {
                String::new()
            };
            for pseudo_element in [
                render_core::css::pseudo::PseudoElement::Before,
                render_core::css::pseudo::PseudoElement::After,
            ] {
                let generated = render_core::css::pseudo::style_source(node, pseudo_element);
                if let Some(style) = page.computed_styles.get(&generated) {
                    let property = |name: &str| {
                        style
                            .get(name)
                            .map(|value| value.css_text().to_owned())
                            .unwrap_or_default()
                    };
                    eprintln!(
                        "pseudo <{}> id={} class={} {} content={} display={} position={} z={} width={} height={} top={} right={} bottom={} left={} bg={}",
                        element.local_name,
                        id_attr,
                        class,
                        pseudo_element.name(),
                        property("content"),
                        property("display"),
                        property("position"),
                        property("z-index"),
                        property("width"),
                        property("height"),
                        property("top"),
                        property("right"),
                        property("bottom"),
                        property("left"),
                        property("background-color"),
                    );
                }
            }
            let padding = format!("{}/{}", property("padding-left"), property("padding-right"));
            eprintln!(
                "layout <{}> id={} class={} rect={:?} display={} position={} z={} opacity={} visibility={} top={} left={} right={} bottom={} width={} height={} min-width={} max-width={} flex={} flex-basis={} flex-shrink={} padding={} box-sizing={} justify={} align={} margin={} float={} transform={} overflow={} bg={} bgimg={}{}",
                element.local_name,
                id_attr,
                class,
                rect,
                property("display"),
                property("position"),
                property("z-index"),
                property("opacity"),
                property("visibility"),
                property("top"),
                property("left"),
                property("right"),
                property("bottom"),
                property("width"),
                property("height"),
                property("min-width"),
                property("max-width"),
                property("flex"),
                property("flex-basis"),
                property("flex-shrink"),
                padding,
                property("box-sizing"),
                property("justify-content"),
                property("align-items"),
                property("margin"),
                property("float"),
                property("transform"),
                property("overflow"),
                background,
                background_image,
                svg_extra,
            );
        }
        self.debug_paint_dump(dom);
    }

    /// Prints display-list items that touch the page's main content boxes, so
    /// a missing element can be told apart from one painted under an overlay.
    fn debug_paint_dump(&self, dom: &render_core::dom::Dom) {
        let id = self.tabs.active_id();
        let Some(page) = self.pages.get(&id) else {
            return;
        };
        let Some(list) = &page.display_list else {
            eprintln!("paint display list: none");
            return;
        };
        let mut printed = 0usize;
        let print_all = env::var_os("RENDER_DEBUG_PAINT_ALL").is_some();
        for (index, item) in list.items().iter().enumerate() {
            let source = item.source.map(|node| {
                let id = dom.attribute(node, "id").ok().flatten().unwrap_or_default();
                let class = dom
                    .attribute(node, "class")
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                format!("{id}.{class}")
            });
            let source = source.unwrap_or_default();
            let watched = [
                "img_cont",
                "hp_cont",
                "hp_media",
                "hp_top_cover",
                "sbox",
                "sb_form",
                "hpl",
                "hp_body",
                "b_content",
            ]
            .iter()
            .any(|name| source.contains(name));
            let command = match &item.command {
                DisplayCommand::SolidRect { color, .. } => Some(format!(
                    "solid #{:02x}{:02x}{:02x}{:02x}",
                    color.red, color.green, color.blue, color.alpha
                )),
                DisplayCommand::Image(_) => Some("image".to_owned()),
                DisplayCommand::GlyphRun(_) => Some("text".to_owned()),
                DisplayCommand::PushClip(_) => Some("push-clip".to_owned()),
                DisplayCommand::PopClip => Some("pop-clip".to_owned()),
                DisplayCommand::PushStackingContext(context) => Some(format!(
                    "stacking opacity={} reason={:?} transform={:?}",
                    context.opacity, context.reason, context.transform
                )),
                DisplayCommand::PopStackingContext => Some("pop-stacking".to_owned()),
                _ => None,
            };
            let Some(command) = command else {
                continue;
            };
            if !print_all
                && !watched
                && !matches!(item.command, DisplayCommand::PushStackingContext(_))
            {
                continue;
            }
            if printed >= 300 {
                eprintln!("paint display list truncated");
                break;
            }
            printed += 1;
            eprintln!(
                "paint #{index} phase={:?} source={} bounds={:?} space={:?} {}",
                item.id.phase, source, item.bounds, item.coordinate_space, command,
            );
        }
    }

    fn health_line(&self) -> String {
        let id = self.tabs.active_id();
        let Some(page) = self.pages.get(&id) else {
            return "no page".to_owned();
        };
        let dom = page.page.document().dom();
        let mut elements = 0usize;
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if matches!(
                dom.node(node).map(render_core::dom::Node::kind),
                Some(render_core::dom::NodeKind::Element(_))
            ) {
                elements = elements.saturating_add(1);
            }
            if let Some(children) = dom.children(node) {
                pending.extend(children.iter().copied());
            }
        }
        format!(
            "page={} ready={:?} dom_elements={elements} boxes={} scripts_failed={} scripts_threw={} css_errors={} css_warnings={} images_failed={}",
            page.navigation.committed().target.display_address(),
            page.page.runtime().document_ready_state(),
            page.geometry.len(),
            page.script_load_errors,
            page.script_runtime_errors,
            self.stylesheet_errors,
            self.stylesheet_warnings,
            page.image_errors,
        )
    }

    pub(super) fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    pub(super) fn repaint_chrome(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let size = window.inner_size();
        self.mark_chrome_damage(size);
        // The focused page control caret is composited below the browser
        // chrome. Include the page damage whenever it may have changed so a
        // softbuffer present does not leave the old caret on screen.
        if self.content_editor.is_some() {
            self.mark_page_damage(size);
        }
        self.compose_frame(size);
        self.request_redraw();
    }

    pub(super) fn mark_page_damage(&mut self, size: WindowSize<u32>) {
        let Some(chrome_height) = self.layout.as_ref().map(|layout| layout.chrome_height) else {
            self.frame_damage.mark_full();
            return;
        };
        self.frame_damage.mark_rect(
            FrameRect {
                x: 0,
                y: chrome_height,
                width: size.width,
                height: size.height.saturating_sub(chrome_height),
            },
            size.width,
            size.height,
        );
    }

    pub(super) fn mark_chrome_damage(&mut self, size: WindowSize<u32>) {
        let chrome_height = self
            .layout
            .as_ref()
            .map_or(size.height, |layout| layout.chrome_height);
        self.frame_damage.mark_rect(
            FrameRect {
                x: 0,
                y: 0,
                width: size.width,
                height: chrome_height.min(size.height),
            },
            size.width,
            size.height,
        );
    }

    /// Publish a complete, already composed frame before entering a potentially
    /// long page task. Retry through the ordinary redraw route on failure.
    fn present_before_script_work(&mut self) {
        if self.window.is_none()
            || self.cpu_frame_stale
            || (!self.frame_damage.full && self.frame_damage.rects.is_empty())
        {
            return;
        }
        if let Err(error) = self.present() {
            self.frame_damage.mark_full();
            self.request_redraw();
            eprintln!("render-browser early page presentation failed: {error}");
        }
    }

    pub(super) fn present(&mut self) -> Result<(), Box<dyn Error>> {
        if self.cpu_frame_stale && !self.frame_damage.full && self.frame_damage.rects.is_empty() {
            // An accepted dedicated page already reached the platform; an
            // otherwise empty RedrawRequested has nothing to present. Do not
            // rewrite the entire stale CPU frame merely to return on empty
            // damage below. Drawable/device retries still require composition.
            let presenter = self
                .presenter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if presenter
                .as_ref()
                .is_some_and(|sink| !sink.needs_present_retry())
            {
                return Ok(());
            }
        }
        if self.cpu_frame_stale
            && let Some(size) = self.window.as_ref().map(|window| window.inner_size())
        {
            self.compose_frame(size);
        }
        let width = NonZeroU32::new(self.frame_size.width)
            .ok_or_else(|| io::Error::other("cannot present a zero-width frame"))?;
        let height = NonZeroU32::new(self.frame_size.height)
            .ok_or_else(|| io::Error::other("cannot present a zero-height frame"))?;
        let needs_retry = {
            let mut slot = self
                .presenter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let presenter = slot
                .as_mut()
                .ok_or_else(|| io::Error::other("native surface is not initialized"))?;
            if presenter.needs_present_retry() {
                self.frame_damage.mark_full();
            }
            let damage = self
                .frame_damage
                .take_for_present(self.frame_size.width, self.frame_size.height);
            if damage.is_empty() {
                return Ok(());
            }
            let damaged: Vec<(u32, u32, u32, u32)> = damage
                .iter()
                .map(|rect| (rect.x, rect.y, rect.width.get(), rect.height.get()))
                .collect();
            if let Some(window) = &self.window {
                window.pre_present_notify();
            }
            presenter
                .present_frame(&self.frame, width.get(), height.get(), &damaged)
                .map_err(io::Error::other)?;
            presenter.needs_present_retry()
        };
        if needs_retry {
            // The upload may have completed without acquiring a drawable.
            // Preserve the last complete raster and retry; do not lose the
            // only paint request of an otherwise static window.
            self.frame_damage.mark_full();
            self.presentation_retry
                .defer(Instant::now(), self.screenshot.is_some());
        } else {
            self.presentation_retry.clear();
        }
        Ok(())
    }

    fn session_home(&self) -> PageSource {
        PageSource {
            html: self.activity.html().into(),
            title: render_browser::home::HOME_TITLE.to_owned(),
            target: NavigationTarget::Home,
        }
    }

    pub(super) fn handle_tab_intent(&mut self, intent: TabIntent) {
        self.dismiss_popup();
        if matches!(intent, TabIntent::New)
            || matches!(intent, TabIntent::Activate(id) if id != self.tabs.active_id())
            || matches!(intent, TabIntent::Close(id) if id == self.tabs.active_id())
        {
            self.invalidate_native_input();
        }
        if matches!(intent, TabIntent::Close(_)) {
            self.drag = None;
            self.tab_drag_paint = None;
        }
        match intent {
            TabIntent::New => {
                self.close_content_editor();
                let id = self.tabs.apply(intent).expect("new tab creates an id");
                self.pages.insert(id, PageState::new(self.session_home()));
                self.editor.set_text(self.tabs.active().address.clone());
                self.select_address();
                self.relayout_and_render(true);
            }
            TabIntent::Close(id) => {
                self.render_worker.cancel_tab(id.as_u64());
                if let Some(worker) = &self.compositor_worker {
                    worker.cancel_tab(id.as_u64());
                }
                if let Some(mut page) = self.pages.remove(&id) {
                    self.remember_closed_tab(id, &page.navigation.committed().target);
                    page.sync_local_storage(&mut self.storage);
                    page.sync_indexed_db(&mut self.storage);
                    page.cancel_pending();
                }
                render_core::paint::prune_unused_scaled_images();
                if let Some(created) = self.tabs.apply(intent) {
                    self.pages
                        .insert(created, PageState::new(self.session_home()));
                }
                self.sync_active_address();
                self.relayout_and_render(true);
            }
            TabIntent::Activate(_) => {
                self.tabs.apply(intent);
                self.sync_active_address();
                self.relayout_and_render(true);
            }
            TabIntent::Move { .. } => {
                self.tabs.apply(intent);
                self.relayout_and_render(false);
            }
        }
        self.request_redraw();
    }

    /// Save the committed destination only. Never retain the document, history
    /// state, pending form submission, embedded credentials or inline data.
    fn remember_closed_tab(&mut self, id: TabId, target: &NavigationTarget) {
        if let NavigationTarget::Url(url) = target
            && (!matches!(url.scheme(), "http" | "https" | "file")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.as_str().len()
                    > render_core::navigation::NavigationLimits::default().max_url_bytes)
        {
            return;
        }
        let Some(index) = self.tabs.tabs().iter().position(|tab| tab.id == id) else {
            return;
        };
        if self.closed_tabs.len() == CLOSED_TAB_LIMIT {
            self.closed_tabs.pop_front();
        }
        self.closed_tabs.push_back((index, target.clone()));
    }

    fn reopen_closed_tab(&mut self) {
        let Some((index, target)) = self.closed_tabs.pop_back() else {
            return;
        };
        self.address_menu = None;
        self.open_destination_tab(target, index);
    }

    pub(super) fn sync_active_address(&mut self) {
        self.close_content_editor();
        self.editor.set_text(self.tabs.active().address.clone());
        self.editor.set_focused(false);
        if let Some(window) = &self.window {
            window.set_ime_allowed(false);
        }
    }

    pub(super) fn emit_navigation(&mut self, intent: NavigationIntent) {
        let tab = self.tabs.active_id();
        match intent {
            NavigationIntent::Navigate(input) => self.navigate_target(
                tab,
                NavigationTarget::from_address_input(input),
                HistoryMode::Push,
            ),
            NavigationIntent::Home => {
                self.navigate_target(tab, NavigationTarget::Home, HistoryMode::Push);
            }
            NavigationIntent::Settings => {
                self.navigate_target(tab, NavigationTarget::Settings, HistoryMode::Push);
            }
            NavigationIntent::Reload => self.reload_active(),
            NavigationIntent::Back => self.traverse_active(false),
            NavigationIntent::Forward => self.traverse_active(true),
        }
    }

    /// Applies the session-history changes a page's script requested, in order.
    /// A push or replace records the entry and the URL the document reports; it
    /// loads nothing. A traversal ends the batch: see `traverse_history_by`.
    pub(super) fn drain_history_requests(&mut self, id: TabId) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        if page.page.has_suspended_checkpoint() {
            return;
        }
        let requests = page.page.runtime_mut().take_pending_history_requests();
        for request in requests {
            match request {
                HistoryRequest::Push { url, state } => {
                    self.record_history_entry(id, &url, state, false);
                }
                HistoryRequest::Replace { url, state } => {
                    self.record_history_entry(id, &url, state, true);
                }
                HistoryRequest::Go { delta } => {
                    self.traverse_history_by(id, delta);
                    return;
                }
            }
        }
    }

    /// Records a `pushState` or `replaceState` entry for `id`. The entry belongs
    /// to the document the page is showing, so traversal can return to it
    /// without a load.
    fn record_history_entry(&mut self, id: TabId, url: &str, state: Option<String>, replace: bool) {
        let Ok(url) = Url::parse(url) else {
            eprintln!("render-browser ignoring an invalid history URL");
            return;
        };
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        let mut entry = HistoryEntry::new(url.clone());
        entry.state = state;
        entry.document = Some(page.document_serial);
        let recorded = if replace {
            page.history.replace(entry)
        } else {
            page.history.push(entry)
        };
        if let Err(error) = recorded {
            eprintln!("render-browser history entry refused: {error}");
            return;
        }
        if self.commit_history_url(id, url) {
            self.schedule_page_render_for_tab(id);
        }
    }

    /// Moves the committed URL of `id` after a history change that loads
    /// nothing, so the address bar and relative links follow the document.
    /// Returns whether `:target` changed and therefore needs a new frame.
    fn commit_history_url(&mut self, id: TabId, url: Url) -> bool {
        let Some(page) = self.pages.get_mut(&id) else {
            return false;
        };
        page.navigation.committed.target = NavigationTarget::from_url(url);
        // `pushState` and `popstate` can change the fragment without reloading,
        // so `:target` follows the committed URL rather than only the load.
        let target_url = page.navigation.committed().target.history_url();
        let target_changed = page.set_target_url(&target_url);
        let title = page.navigation.committed().title.clone();
        let address = page.navigation.committed().target.display_address();
        self.tabs.update(id, title, address);
        if id == self.tabs.active_id() {
            self.sync_active_address();
        }
        self.repaint_chrome();
        target_changed
    }

    /// Moves `id` through its session history by `delta` entries, as the
    /// toolbar, `history.back()` and `history.go()` do. An entry of the document
    /// on show changes without a load: its URL and state apply and `popstate`
    /// fires. Any other entry is loaded, which replaces the document. A `delta`
    /// of zero reloads, as `history.go()` does.
    fn traverse_history_by(&mut self, id: TabId, delta: isize) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        page.cancel_pending();
        let Some(entry) = page.history.go(delta).cloned() else {
            self.repaint_chrome();
            return;
        };
        if delta != 0 && entry.document == Some(page.document_serial) {
            self.traverse_same_document(id, entry);
        } else {
            self.navigate_target(
                id,
                NavigationTarget::from_url(entry.url),
                HistoryMode::Current,
            );
        }
    }

    /// Runs a traversal between entries of the document already shown. Nothing
    /// reloads: the page sees the new URL and state through `popstate`.
    fn traverse_same_document(&mut self, id: TabId, entry: HistoryEntry) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        page.traverse_document_history(&entry.url, entry.state.as_deref());
        page.scripts_resolved = false;
        let _ = self.commit_history_url(id, entry.url);
        self.sync_page_title(id);
        self.start_classic_scripts(id);
        if id == self.tabs.active_id() {
            self.schedule_page_render_for_tab(id);
        }
    }

    /// Drain script-requested navigations for every page. The pump must not
    /// inspect the queue with a consuming `take`: that would leave
    /// `drain_script_navigations` with nothing to load.
    pub(super) fn drain_all_script_navigations(&mut self) {
        let ids: Vec<TabId> = self.pages.keys().copied().collect();
        for id in ids {
            self.drain_script_navigations(id);
        }
    }

    /// Perform any navigations the page's script requested since the last
    /// pump (`location.assign`/`replace`/`href`). Only the newest request is
    /// honored; scripts that redirect repeatedly cannot loop the browser.
    pub(super) fn drain_script_navigations(&mut self, id: TabId) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        if page.page.has_suspended_checkpoint() {
            return;
        }
        let base = page.navigation.committed().target.history_url();
        let requests = page.page.runtime_mut().take_pending_navigations();
        if let Some(url) = page.page.runtime_mut().take_requested_tab()
            && id == self.tabs.active_id()
        {
            self.open_web_tab(url);
        }
        let Some(request) = requests.into_iter().next_back() else {
            return;
        };
        let Ok(url) = Url::options().base_url(Some(&base)).parse(&request.url) else {
            eprintln!("render-browser ignoring invalid script navigation URL");
            return;
        };
        let mode = if request.replace {
            HistoryMode::Current
        } else {
            HistoryMode::Push
        };
        self.navigate_target(id, NavigationTarget::from_url(url), mode);
    }

    /// Construct the tab with its destination as its first history entry.
    /// No temporary home document or opener is exposed to the destination.
    fn open_web_tab(&mut self, url: Url) {
        if !matches!(url.scheme(), "http" | "https")
            || url.as_str().len()
                > render_core::navigation::NavigationLimits::default().max_url_bytes
        {
            return;
        }
        self.open_destination_tab(NavigationTarget::Url(url), self.tabs.tabs().len());
    }

    fn open_destination_tab(&mut self, target: NavigationTarget, index: usize) {
        self.invalidate_native_input();
        self.close_content_editor();
        let id = self
            .tabs
            .apply(TabIntent::New)
            .expect("new tab creates an id");
        if index < self.tabs.tabs().len() - 1 {
            self.tabs.apply(TabIntent::Move { tab: id, index });
        }
        let source = match &target {
            NavigationTarget::Home => self.session_home(),
            NavigationTarget::Settings => settings_source(self.cache_clear_state, &self.proxy_ui),
            NavigationTarget::Url(url) => crate::page_source::network_start_source(url.clone()),
        };
        self.tabs
            .update(id, source.title.clone(), target.display_address());
        self.pages.insert(id, PageState::new(source));
        match target {
            NavigationTarget::Url(url) if url.scheme() == "file" => {
                self.navigate_target(id, NavigationTarget::Url(url), HistoryMode::Current);
            }
            NavigationTarget::Url(url) => {
                self.start_network_navigation(id, url);
                self.relayout_and_render(false);
            }
            NavigationTarget::Home | NavigationTarget::Settings => {
                self.sync_active_address();
                if target == NavigationTarget::Home {
                    self.select_address();
                }
                self.relayout_and_render(true);
            }
        }
        self.request_redraw();
    }

    pub(super) fn navigate_target(
        &mut self,
        id: TabId,
        target: NavigationTarget,
        mode: HistoryMode,
    ) {
        if id == self.tabs.active_id() {
            self.invalidate_native_input();
        }
        if self
            .content_editor
            .as_ref()
            .is_some_and(|editor| editor.tab == id)
        {
            self.close_content_editor();
        }
        let target_url = target.history_url();
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        page.cancel_pending();
        if mode == HistoryMode::Push
            && let Err(error) = page.history.push(HistoryEntry::new(target_url.clone()))
        {
            self.install_source(id, error_source(target, &error.to_string()), false);
            return;
        }

        match target {
            NavigationTarget::Home => self.install_source(id, self.session_home(), false),
            NavigationTarget::Settings => {
                self.install_source(
                    id,
                    settings_source(self.cache_clear_state, &self.proxy_ui),
                    false,
                );
            }
            NavigationTarget::Url(url) if matches!(url.scheme(), "http" | "https" | "data") => {
                self.start_network_navigation(id, url);
            }
            NavigationTarget::Url(url) if url.scheme() == "file" => {
                let target = NavigationTarget::Url(url.clone());
                let source = url.to_file_path().map_or_else(
                    |()| {
                        error_source(
                            target.clone(),
                            "The file URL cannot be converted to a local absolute path.",
                        )
                    },
                    |path| {
                        source_from_local_file(path).unwrap_or_else(|error| {
                            error_source(target.clone(), &error.to_string())
                        })
                    },
                );
                self.install_source(id, source, false);
            }
            NavigationTarget::Url(url) => {
                let scheme = url.scheme().to_owned();
                self.install_source(
                    id,
                    error_source(
                        NavigationTarget::Url(url),
                        &format!("The {scheme} URL scheme is not supported by this build."),
                    ),
                    false,
                );
            }
        }
    }

    pub(super) fn reload_active(&mut self) {
        let id = self.tabs.active_id();
        let Some(url) = self
            .pages
            .get(&id)
            .map(|page| page.history.reload().url.clone())
        else {
            return;
        };
        self.navigate_target(id, NavigationTarget::from_url(url), HistoryMode::Current);
    }

    pub(super) fn traverse_active(&mut self, forward: bool) {
        let id = self.tabs.active_id();
        self.traverse_history_by(id, if forward { 1 } else { -1 });
    }

    pub(super) fn start_network_navigation(&mut self, id: TabId, url: Url) {
        let request = FetchRequest::get(url.clone())
            .for_document_navigation()
            .with_accept("text/html,text/plain;q=0.8,*/*;q=0.1");
        let request = self.cookies.decorate_request(request);
        let stream = NavigationStream::new(
            url.clone(),
            self.network.clone(),
            self.cookies.snapshot(),
            Some(&self.http_cache),
            Self::runtime_limits(),
        );
        let handle = self.submit_cached_observed(request, Some(stream.clone()));
        self.begin_network_navigation(id, url, handle);
        if let Some(pending) = self
            .pages
            .get_mut(&id)
            .and_then(|page| page.navigation.pending.as_mut())
        {
            pending.stream = Some(stream);
        }
    }

    /// Starts a form submission as a navigation that adds a history entry for
    /// its target URL, the way a link does. The body is sent with the POST.
    pub(super) fn submit_form_navigation(&mut self, id: TabId, url: Url, body: String) {
        if self
            .content_editor
            .as_ref()
            .is_some_and(|editor| editor.tab == id)
        {
            self.close_content_editor();
        }
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        page.cancel_pending();
        if let Err(error) = page.history.push(HistoryEntry::new(url.clone())) {
            self.install_source(
                id,
                error_source(NavigationTarget::from_url(url), &error.to_string()),
                false,
            );
            return;
        }
        let request = FetchRequest::new(HttpMethod::Post, url.clone())
            .for_document_navigation()
            .with_header("Content-Type", "application/x-www-form-urlencoded")
            .with_body(body)
            .with_accept("text/html,text/plain;q=0.8,*/*;q=0.1");
        let request = self.cookies.decorate_request(request);
        let handle = self.submit_cached_fetch(request);
        self.begin_network_navigation(id, url, handle);
    }

    fn begin_network_navigation(&mut self, id: TabId, url: Url, handle: CachedRequestHandle) {
        let Some(page) = self.pages.get_mut(&id) else {
            handle.cancel();
            return;
        };
        let committed_title = page.navigation.committed().title.clone();
        page.navigation.begin(url, handle);
        let pending_address = page
            .navigation
            .pending_url()
            .expect("a just-started navigation has a pending URL")
            .as_str()
            .to_owned();
        self.tabs.update(id, committed_title, pending_address);
        self.tabs.set_loading(id, true);
        if id == self.tabs.active_id() {
            self.sync_active_address();
        }
        self.repaint_chrome();
        self.request_redraw();
    }

    /// Submits one `fetch()`/XHR transfer drained from a page runtime.
    /// The transport carries all standard methods with custom headers and
    /// request bodies.
    pub(super) fn submit_page_fetch(&mut self, tab: TabId, request: &PendingFetch) {
        let Some(page) = self.pages.get_mut(&tab) else {
            return;
        };
        let document_serial = page.document_serial;
        let page_url = page.navigation.committed().target.history_url();
        let transfer = cors::Transfer::prepare(
            &page_url,
            request,
            page.page.runtime().is_pending_video_fetch(request.id),
            |outgoing| self.cookies.decorate_request(outgoing),
        )
        .and_then(|transfer| {
            if page.page.runtime().is_pending_nested_fetch(request.id) {
                transfer.restrict_nested()
            } else {
                Ok(transfer)
            }
        });
        let transfer = transfer.map(
            |cors::Transfer {
                 policy,
                 actual,
                 preflight,
             }| {
                let (first, stage) = match preflight {
                    Some(options) => (
                        options,
                        PageFetchStage::Preflight {
                            policy,
                            actual: Box::new(actual),
                        },
                    ),
                    None => (actual, PageFetchStage::Response(policy)),
                };
                (self.submit_cached_fetch(first), stage)
            },
        );
        self.pending_fetches.push(PendingPageFetch {
            tab,
            document_serial,
            id: request.id,
            transfer,
        });
    }

    pub(super) fn submit_cached_fetch(&mut self, request: FetchRequest) -> CachedRequestHandle {
        self.submit_cached_observed(request, None)
    }

    fn submit_cached_observed(
        &mut self,
        request: FetchRequest,
        observer: Option<Arc<dyn render_net::TransferObserver>>,
    ) -> CachedRequestHandle {
        let epoch = self.http_cache.epoch();
        let now = Instant::now();
        match self.http_cache.lookup(&request, now) {
            CacheLookup::Hit(response) => CachedRequestHandle::ready(request, epoch, *response),
            CacheLookup::Miss => {
                let submitted_request = self
                    .http_cache
                    .revalidation_request(&request, now)
                    .unwrap_or_else(|| request.clone());
                self.submit_with_queue_full_backoff(submitted_request, epoch, observer)
            }
        }
    }

    /// Submits one request without ever blocking the event loop on a full
    /// network-worker queue.
    ///
    /// Real pages fire dozens of concurrent subresource fetches; a burst like
    /// that fills the worker's bounded command queue and a submission is then
    /// rejected synchronously. Instead of sleeping on the UI thread (which
    /// stalled first paints on resource-heavy pages), the request parks as
    /// deferred work and the polling pass resubmits it once the queue drains.
    /// Every other immediate outcome, such as a stopped worker, is surfaced
    /// exactly as the worker produced it.
    fn submit_with_queue_full_backoff(
        &mut self,
        request: FetchRequest,
        epoch: CacheEpoch,
        observer: Option<Arc<dyn render_net::TransferObserver>>,
    ) -> CachedRequestHandle {
        let handle = self.network.submit_observed(request.clone(), observer);
        Self::adopt_request(request, epoch, handle)
    }

    fn adopt_request(
        request: FetchRequest,
        epoch: CacheEpoch,
        handle: render_net::RequestHandle<FetchResult>,
    ) -> CachedRequestHandle {
        match handle.try_recv() {
            Err(TryRecvError::Empty) => CachedRequestHandle::pending(request, epoch, handle),
            Err(TryRecvError::Disconnected) => {
                unreachable!("submit always answers its handle exactly once")
            }
            Ok(Err(FetchError::Transport(message))) if message == NETWORK_QUEUE_FULL_MESSAGE => {
                CachedRequestHandle::deferred(request, epoch)
            }
            Ok(result) => CachedRequestHandle {
                request,
                epoch,
                state: CachedRequestState::Received(Box::new(Some(result))),
            },
        }
    }

    fn submit_document_batch(
        &mut self,
        id: TabId,
        requests: Vec<FetchRequest>,
        kind: impl Fn(usize) -> ResourceKind,
    ) -> CachedBatchHandle {
        let epoch = self.http_cache.epoch();
        let mut handles = Vec::with_capacity(requests.len());
        let mut accept = None;
        for (index, request) in requests.into_iter().enumerate() {
            let Some(page) = self.pages.get_mut(&id) else {
                break;
            };
            if page.early_epoch.is_some_and(|old| old != epoch) {
                page.early = EarlyResources::default();
                page.early_epoch = None;
            }
            if index == 0 {
                accept.clone_from(&request.accept);
            }
            let handle = if let Some(result) = page.early.claim_completed(&request) {
                CachedRequestHandle {
                    request,
                    epoch,
                    state: CachedRequestState::Received(Box::new(Some(result))),
                }
            } else if let Some(handle) = page.early.claim(&request) {
                Self::adopt_request(request, epoch, handle)
            } else {
                let observer = if index < 32 && kind(index) != ResourceKind::Image {
                    page.early
                        .prepared
                        .observer(kind(index), Self::runtime_limits())
                } else {
                    None
                };
                self.submit_cached_observed(request, observer)
            };
            handles.push(handle);
        }
        if let Some(accept) = accept
            && let Some(page) = self.pages.get_mut(&id)
        {
            page.early.discard(&accept);
        }
        CachedBatchHandle::new(handles)
    }

    pub(super) fn submit_cached_batch(&mut self, requests: Vec<FetchRequest>) -> CachedBatchHandle {
        CachedBatchHandle::new(
            requests
                .into_iter()
                .map(|request| self.submit_cached_fetch(request))
                .collect(),
        )
    }

    pub(super) fn finish_cached_fetch(&mut self, completion: CachedFetchResult) -> FetchResult {
        let CachedFetchResult {
            request,
            epoch,
            from_cache,
            result,
        } = completion;
        match result {
            Ok(response) if response.status.as_u16() == 304 => self
                .http_cache
                .merge_not_modified(&request, &response, Instant::now(), epoch)
                .ok_or(FetchError::WorkerStopped),
            Ok(response) => {
                if !from_cache {
                    let _outcome =
                        self.http_cache
                            .store(&request, &response, Instant::now(), epoch);
                }
                Ok(response)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn finish_cached_batch(
        &mut self,
        completions: Vec<CachedFetchResult>,
    ) -> Vec<FetchResult> {
        completions
            .into_iter()
            .map(|completion| self.finish_cached_fetch(completion))
            .collect()
    }

    pub(super) fn install_source(&mut self, id: TabId, source: PageSource, loading: bool) {
        self.install_document(id, source, loading, None, Vec::new(), None);
    }

    fn install_document(
        &mut self,
        id: TabId,
        source: PageSource,
        loading: bool,
        stream: Option<Arc<NavigationStream>>,
        preview_keys: Vec<ImageResourceKey>,
        network_document: Option<bool>,
    ) {
        if id == self.tabs.active_id() {
            self.dismiss_popup();
            self.invalidate_native_input();
        }
        // A committed navigation supersedes every frame still being computed
        // for the document it replaces. `set_source` clears the expected
        // render identity, so without this the old job would finish, fail the
        // commit gate, and leave the tab showing the previous document.
        self.render_worker.cancel_tab(id.as_u64());
        if let Some(worker) = &self.compositor_worker {
            worker.cancel_tab(id.as_u64());
        }
        let fallback_title = source.title.clone();
        let mut title = fallback_title;
        let mut address = source.target.display_address();
        let mut verified_stream = false;
        if let Some(page) = self.pages.get_mut(&id) {
            page.sync_local_storage(&mut self.storage);
            page.sync_indexed_db(&mut self.storage);
            let (document, early) = stream.map(|s| s.finish()).unwrap_or_default();
            verified_stream = document.is_some();
            page.set_parsed_source(source, document);
            page.page
                .runtime_mut()
                .set_nested_network_allowed(network_document.unwrap_or(false));
            page.favicon.reset(
                network_document.is_some()
                    && loading
                    && matches!(
                        page.navigation.committed().target.history_url().scheme(),
                        "http" | "https"
                    ),
            );
            page.early = early;
            page.early_epoch = Some(self.http_cache.epoch());
            page.restore_local_storage(&self.storage);
            page.restore_indexed_db(&self.storage);
            page.sync_committed_title();
            title.clone_from(&page.navigation.committed().title);
            address = page.navigation.committed().target.display_address();
        }
        if verified_stream {
            self.adopt_presented_stream_images(id, preview_keys);
        }
        self.tabs.update(id, title, address);
        self.tabs.set_loading(id, loading);
        self.tabs.set_favicon(id, None);
        // The DOM is already parsed here. Discover the first external style
        // batch before starting layout/raster, rather than waiting for an
        // unstyled frame that the first-paint gate would discard. Use the
        // same discovery limits and fetch/prepare path as the render worker.
        // No eligible sheet means the ordinary unstyled/inline first paint
        // and its script ordering stay unchanged.
        let initial_styles = self.pages.get(&id).and_then(|page| {
            let base = page.navigation.committed().target.history_url();
            if !loading || !matches!(base.scheme(), "http" | "https") {
                return None;
            }
            let plan = plan_external_style_sheets(
                page.page.document(),
                &base,
                render_core::document::DocumentRenderOptions::default().document_limits,
            );
            (!plan.is_empty()).then_some(plan)
        });
        if let Some(plan) = initial_styles {
            self.start_external_style_sheets(id, plan);
        }
        if id == self.tabs.active_id() {
            self.sync_active_address();
            self.relayout_and_render(true);
        } else {
            self.repaint_chrome();
        }
        self.request_redraw();
        self.refresh_favicon(id);
    }

    /// A displayed prefix already proved these pixels came from settled,
    /// same-origin image transfers. Revalidate each key against the exact
    /// committed DOM and its decorated request, assign fresh canonical image
    /// IDs, and retain the immutable bitmaps before the first canonical frame.
    fn adopt_presented_stream_images(&mut self, id: TabId, keys: Vec<ImageResourceKey>) {
        let mut adopted = Vec::new();
        for key in keys {
            let request = self.cookies.decorate_request(
                FetchRequest::get(key.requested_url.clone()).with_accept(IMAGE_ACCEPT),
            );
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            let base = page.navigation.committed().target.history_url();
            let dom = page.page.document().dom();
            if key.source != ImageSource::Element
                || key.requested_url.origin() != base.origin()
                || dom.attribute(key.owner, "srcset").ok().flatten().is_some()
                || dom.attribute(key.owner, "loading").ok().flatten().is_some_and(|v| v.eq_ignore_ascii_case("lazy"))
                || dom.parent(key.owner).and_then(|parent| dom.node(parent)).is_some_and(|node| matches!(node.kind(), render_core::dom::NodeKind::Element(element) if element.local_name == "picture"))
                || !image_key_is_current(dom, &base, &key)
            { continue; }
            let Some(response) = page.early.completed_response(&request) else {
                continue;
            };
            let Some(image) = page.early.prepared.preview_image_exact(response) else {
                continue;
            };
            let (width, height) = image.intrinsic_size();
            if page
                .images
                .insert_shared(key.clone(), Arc::clone(&image), ImageLimits::default())
                .is_err()
            {
                continue;
            }
            page.page
                .document_mut()
                .dom_mut()
                .set_image_state(key.owner, ImageLoadState::Loaded { width, height });
            page.page.install_canvas_image_shared(key.owner, image);
            page.initial_image_loads.push(key);
            if !adopted.contains(&request) {
                adopted.push(request);
            }
        }
        // Canonical cache ownership consumes the same settled transport once.
        for request in adopted {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            let Some(result) = page.early.claim_completed(&request) else {
                continue;
            };
            if let Ok(response) = &result {
                page.early.prepared.discard_preview_image(response);
            }
            let epoch = self.http_cache.epoch();
            let _ = self.finish_cached_fetch(CachedFetchResult {
                request,
                epoch,
                from_cache: false,
                result,
            });
        }
    }

    /// Propagate the document's `<title>` (including script-driven updates) to
    /// the tab label and window title.
    pub(super) fn sync_page_title(&mut self, id: TabId) {
        self.refresh_favicon(id);
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        if !page.sync_committed_title() {
            return;
        }
        if env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!(
                "render-browser tab title update -> {:?}",
                page.navigation.committed().title
            );
        }
        let title = page.navigation.committed().title.clone();
        let address = page.navigation.committed().target.display_address();
        self.tabs.update(id, title, address);
        if id == self.tabs.active_id() {
            self.update_window_title();
        }
        self.repaint_chrome();
    }

    pub(super) fn start_external_style_sheets(&mut self, id: TabId, plan: StylesheetFetchPlan) {
        if env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!(
                "render-browser stylesheet plan resources={} diagnostics={}",
                plan.resources.len(),
                plan.diagnostics.len()
            );
            for resource in &plan.resources {
                eprintln!(
                    "render-browser stylesheet request owner={:?} url={}",
                    resource.key.owner, resource.key.requested_url
                );
            }
        }
        if plan.is_empty() {
            self.count_stylesheet_diagnostics(&plan.diagnostics);
            report_stylesheet_diagnostics(&plan.diagnostics);
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            page.cancel_style_sheets();
            page.styles_resolved = true;
            self.tabs.set_loading(id, false);
            if !page.initial_image_loads.is_empty() {
                self.start_images(id);
            }
            self.start_classic_scripts(id);
            self.repaint_chrome();
            return;
        }
        let requests = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            page.cancel_style_sheets();
            page.started_style_sheets
                .extend(plan.resources.iter().map(|resource| resource.key.clone()));
            plan.requests()
                .into_iter()
                .map(|request| self.cookies.decorate_request(request))
                .collect::<Vec<_>>()
        };
        let handle = self.submit_document_batch(id, requests, |_| ResourceKind::Css);
        if let Some(page) = self.pages.get_mut(&id) {
            page.pending_style_sheets = Some(PendingStyleSheets {
                plan,
                handle,
                since: Instant::now(),
                stall_reported: false,
            });
        } else {
            handle.cancel();
            return;
        }
        self.tabs.set_loading(id, true);
        self.repaint_chrome();
        // Script discovery and fetching proceed in parallel with the
        // stylesheet transfer; only execution waits for it.
        self.start_classic_scripts(id);
    }

    /// Put a script batch in flight. `module_preparation` is set when the
    /// requests are module dependencies of an already-prepared batch.
    fn submit_script_batch(
        &mut self,
        id: TabId,
        plan: ScriptFetchPlan,
        requests: Vec<FetchRequest>,
        module_preparation: Option<ScriptBatchPreparation>,
    ) {
        let module_requests = module_preparation.as_ref().map(|_| requests.clone());
        let handle = if module_preparation.is_none() {
            self.submit_document_batch(id, requests, |index| plan.resource_kind(index))
        } else {
            self.submit_cached_batch(requests)
        };
        let Some(page) = self.pages.get_mut(&id) else {
            handle.cancel();
            return;
        };
        page.pending_scripts = Some(PendingScripts {
            plan,
            handle,
            since: Instant::now(),
            stall_reported: false,
            module_phase: module_preparation
                .zip(module_requests)
                .map(|(preparation, requests)| ModulePhase {
                    preparation,
                    requests,
                }),
        });
        self.tabs.set_loading(id, true);
    }

    /// The interpreter budget for this page. `RENDER_JS_STEPS` overrides the
    /// default step limit for diagnosis of a bundle that exceeds it.
    fn runtime_limits() -> RuntimeLimits {
        crate::page_state::runtime_limits()
    }

    pub(super) fn start_classic_scripts(&mut self, id: TabId) {
        let mut rerender = false;
        let mut loading_complete = false;
        let mut pending_request = None;
        loop {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            if page.has_pending_script_batch() || page.page.has_suspended_checkpoint() {
                break;
            }
            // Stylesheets block script *execution*, not discovery or
            // fetching (HTML: "a style sheet that is blocking scripts").
            // A batch prepared while the first stylesheet batch was still
            // loading is flushed here, in document order, once it resolves.
            if let Some(mut preparation) = page.held_scripts.take() {
                if !page.styles_resolved {
                    page.held_scripts = Some(preparation);
                    break;
                }
                preparation.revision = page.page.document().dom().revision();
                rerender |= page.execute_script_batch(preparation, &mut self.cookies);
                continue;
            }
            if page.scripts_resolved || page.preparing_scripts() {
                break;
            }

            let base_url = page.navigation.committed().target.history_url();
            let limits = ScriptDiscoveryLimits::default();
            if page.started_scripts.len() >= limits.max_script_elements {
                eprintln!(
                    "render-browser stopped dynamic script discovery after {} started scripts",
                    limits.max_script_elements
                );
                page.scripts_resolved = true;
                loading_complete = true;
                break;
            }
            let follow_up_scan = page.initial_script_scan_completed;
            let plan = plan_unstarted_classic_scripts(
                page.page.document(),
                &base_url,
                limits,
                &page.started_scripts,
                follow_up_scan,
            );
            if !follow_up_scan {
                report_script_discovery_diagnostics(&plan.discovery_diagnostics);
            }
            page.module_import_map = plan.import_map().clone();
            Self::report_script_requests(&plan);
            page.initial_script_scan_completed = true;
            page.started_scripts.extend(plan.owners());
            if plan.is_empty() {
                page.scripts_resolved = true;
                loading_complete = true;
                break;
            }
            if plan.resources.is_empty() {
                let Some((plan, mut preparation)) =
                    self.compiler
                        .prepare_inline(page, plan, Self::runtime_limits())
                else {
                    break;
                };
                let module_requests =
                    PageState::module_round_requests(&mut preparation, &self.cookies);
                if !module_requests.is_empty() {
                    // An inline module with imports: fetch its dependency
                    // graph before anything in the batch runs.
                    pending_request = Some((plan, module_requests, Some(preparation)));
                    break;
                }
                preparation.finish_modules();
                report_script_diagnostics(&preparation.diagnostics);
                if page.styles_resolved {
                    rerender |= page.execute_script_batch(preparation, &mut self.cookies);
                } else {
                    page.held_scripts = Some(preparation);
                    break;
                }
            } else {
                let requests = plan
                    .requests()
                    .into_iter()
                    .map(|request| self.cookies.decorate_request(request))
                    .collect::<Vec<_>>();
                pending_request = Some((plan, requests, None));
                break;
            }
        }

        if let Some((plan, requests, module_preparation)) = pending_request {
            self.submit_script_batch(id, plan, requests, module_preparation);
        }

        self.sync_page_title(id);
        if loading_complete {
            if let Some(page) = self.pages.get_mut(&id) {
                rerender |= page.fire_dom_content_loaded().unwrap_or(false);
            }
            self.tabs.set_loading(id, false);
        }
        if rerender {
            self.schedule_page_render_for_tab(id);
        }
        self.repaint_chrome();
        self.request_redraw();
    }

    /// Prints each planned script request under `RENDER_DEBUG_FRAME`.
    fn report_script_requests(plan: &render_browser::scripts::ScriptFetchPlan) {
        if env::var_os("RENDER_DEBUG_FRAME").is_none() {
            return;
        }
        for resource in &plan.resources {
            eprintln!(
                "render-browser script request owner={:?} url={}",
                resource.owner, resource.request.url
            );
        }
    }

    pub(super) fn start_images(&mut self, id: TabId) {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a window scale factor is a small positive finite number"
        )]
        let device_pixel_ratio_milli = (self.page_scale(id).max(0.001) * 1_000.0).round() as u32;
        let (plan, requests) = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            if page.pending_images.is_some() {
                return;
            }
            if page.committed_render.is_some() && page.styles_resolved {
                let base = page.navigation.committed().target.history_url();
                for key in std::mem::take(&mut page.initial_image_loads) {
                    if image_key_is_current(page.page.document().dom(), &base, &key)
                        && page
                            .images
                            .get_for_node_url(key.owner, &key.requested_url)
                            .is_some()
                    {
                        let _ = page
                            .page
                            .queue_dom_event(PageDomEvent::new(key.owner, "load"));
                    }
                }
            }
            let mut plan = plan_images_with_styles_and_context(
                page.page.document(),
                &page.computed_styles,
                &page.navigation.committed().target.history_url(),
                &page.images,
                ImageLimits::default(),
                ImageSelectionContext {
                    viewport_width: page.viewport.width.max(1),
                    viewport_height: page.viewport.height.max(1),
                    device_pixel_ratio_milli,
                },
            );
            page.attempted_images
                .retain(|key| plan.resources.iter().any(|resource| &resource.key == key));
            plan.resources
                .retain(|resource| !page.attempted_images.contains(&resource.key));
            plan.resources = page.admit_image_resources(plan.resources);
            page.attempted_images
                .extend(plan.resources.iter().map(|resource| resource.key.clone()));
            // A planned element image is loading from now on, so
            // `img.complete` reads false and `drawImage` refuses it until the
            // batch settles.
            for resource in &plan.resources {
                if resource.key.source == ImageSource::Element {
                    page.page
                        .document_mut()
                        .dom_mut()
                        .set_image_state(resource.key.owner, ImageLoadState::Pending);
                    page.page.remove_canvas_image(resource.key.owner);
                }
            }
            let requests = plan
                .requests()
                .into_iter()
                .map(|request| self.cookies.decorate_request(request))
                .collect::<Vec<_>>();
            (plan, requests)
        };
        report_image_diagnostics(&plan.diagnostics);
        if env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!(
                "render-browser image plan resources={}",
                plan.resources.len()
            );
            for resource in plan.resources.iter().take(12) {
                eprintln!(
                    "render-browser image request owner={:?} source={:?} url={}",
                    resource.key.owner, resource.key.source, resource.key.requested_url
                );
            }
        }
        if plan.is_empty() {
            return;
        }
        let handle = self.submit_document_batch(id, requests, |_| ResourceKind::Image);
        if let Some(page) = self.pages.get_mut(&id) {
            page.image_batch_serial = page.image_batch_serial.saturating_add(1);
            page.pending_images = Some(PendingImages {
                plan,
                handle,
                serial: page.image_batch_serial,
                decode: None,
                since: Instant::now(),
                stall_reported: false,
            });
        } else {
            handle.cancel();
        }
    }

    /// Starts the HTTP(S) font transfers a frame's rule set needs.
    ///
    /// The plan came from `DocumentFontLoader::plan_fetches`, so it already
    /// excludes families the page does not name, slices no document character
    /// falls into, and URLs whose bytes are cached. A failed URL stays in
    /// `attempted_fonts` and is not retried until the document changes.
    pub(super) fn start_font_fetches(&mut self, id: TabId, plan: FontFetchPlan) {
        let (plan, requests) = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            if page.pending_fonts.is_some() {
                return;
            }
            let mut plan = plan;
            page.attempted_fonts.retain(|url| plan.urls.contains(url));
            plan.urls.retain(|url| !page.attempted_fonts.contains(url));
            if plan.is_empty() {
                return;
            }
            page.attempted_fonts.extend(plan.urls.iter().cloned());
            let requests = plan
                .requests()
                .into_iter()
                .map(|request| self.cookies.decorate_request(request))
                .collect::<Vec<_>>();
            (plan, requests)
        };
        if env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!("render-browser font plan resources={}", plan.urls.len());
            for url in plan.urls.iter().take(12) {
                eprintln!("render-browser font request url={url}");
            }
        }
        let handle = self.submit_cached_batch(requests);
        if let Some(page) = self.pages.get_mut(&id) {
            page.pending_fonts = Some(PendingFonts {
                plan,
                handle,
                since: Instant::now(),
                stall_reported: false,
            });
        } else {
            handle.cancel();
        }
    }

    /// Reports resource batches that stay in flight suspiciously long, once
    /// each. A hung transfer used to be invisible: the page just never
    /// advanced. Surfacing the stuck batch makes the stall diagnosable
    /// without stopping the pipeline.
    fn report_stalled_batches(&mut self) {
        const STALL_REPORT_AFTER: Duration = Duration::from_secs(30);
        for page in self.pages.values_mut() {
            if let Some(pending) = page.navigation.pending.as_mut()
                && !pending.stall_reported
                && pending.since.elapsed() >= STALL_REPORT_AFTER
            {
                pending.stall_reported = true;
                eprintln!(
                    "render-browser navigation still in flight after {:?}: {}",
                    pending.since.elapsed(),
                    pending.requested_url,
                );
            }
            if let Some(pending) = page.pending_style_sheets.as_mut()
                && !pending.stall_reported
                && pending.since.elapsed() >= STALL_REPORT_AFTER
            {
                pending.stall_reported = true;
                eprintln!(
                    "render-browser stylesheet batch still in flight after {:?} ({} resources)",
                    pending.since.elapsed(),
                    pending.plan.resources.len(),
                );
            }
            if let Some(pending) = page.pending_fonts.as_mut()
                && !pending.stall_reported
                && pending.since.elapsed() >= STALL_REPORT_AFTER
            {
                pending.stall_reported = true;
                eprintln!(
                    "render-browser font batch still in flight after {:?} ({} resources)",
                    pending.since.elapsed(),
                    pending.plan.urls.len(),
                );
            }
            if let Some(pending) = page.pending_scripts.as_mut()
                && !pending.stall_reported
                && pending.since.elapsed() >= STALL_REPORT_AFTER
            {
                pending.stall_reported = true;
                eprintln!(
                    "render-browser script batch still in flight after {:?} ({} resources)",
                    pending.since.elapsed(),
                    pending.plan.resources.len(),
                );
            }
            if let Some(pending) = page.pending_images.as_mut()
                && !pending.stall_reported
                && pending.since.elapsed() >= STALL_REPORT_AFTER
            {
                pending.stall_reported = true;
                eprintln!(
                    "render-browser image batch still in flight after {:?} ({} resources)",
                    pending.since.elapsed(),
                    pending.plan.resources.len(),
                );
            }
            for pending in &mut page.pending_dynamic_imports {
                if !pending.stall_reported && pending.since.elapsed() >= STALL_REPORT_AFTER {
                    pending.stall_reported = true;
                    eprintln!(
                        "render-browser dynamic import still in flight after {:?} ({} dependencies)",
                        pending.since.elapsed(),
                        pending.requests.len(),
                    );
                }
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one polling pass over independent resource pipelines reads as one dispatch"
    )]
    pub(super) fn poll_network(&mut self) {
        self.report_stalled_batches();
        self.poll_compiler();
        self.poll_dynamic_module_imports();
        let mut completed_documents = Vec::new();
        let mut parsed_documents = Vec::new();
        let mut completed_style_sheets = Vec::new();
        let mut completed_fonts = Vec::new();
        let mut completed_scripts = Vec::new();
        let mut decoded_images = Vec::new();
        let mut new_fetches: Vec<(TabId, PendingFetch)> = Vec::new();
        // Queue-full-parked requests retry from this polling pass: the
        // event loop must never block on submission, and a parked request
        // only becomes live again once the worker's queue drains. The
        // closure owns a worker handle clone so polling can keep mutating
        // the rest of the app while parked requests resubmit.
        let network = self.network.clone();
        let resubmit = &mut move |request: FetchRequest, cancel: CancelToken| {
            network.submit_with_cancellation(request, cancel)
        };
        for (id, page) in &mut self.pages {
            if let Some(pending) = page.navigation.pending.as_mut() {
                if let Some(final_parse) = pending.final_parse.take() {
                    let PendingFinalParse { epoch, state } = final_parse;
                    match state {
                        FinalParseState::Waiting(response) => {
                            let stream = pending
                                .stream
                                .as_ref()
                                .expect("waiting final parser belongs to stream");
                            pending.final_parse = Some(PendingFinalParse {
                                epoch,
                                state: match stream.submit_final_response(*response) {
                                    Ok(receiver) => FinalParseState::Running(receiver),
                                    Err(response) => FinalParseState::Waiting(response),
                                },
                            });
                        }
                        FinalParseState::Running(receiver) => match receiver.try_recv() {
                            Ok(response) => parsed_documents.push((*id, epoch, Ok(response))),
                            Err(TryRecvError::Empty) => {
                                pending.final_parse = Some(PendingFinalParse {
                                    epoch,
                                    state: FinalParseState::Running(receiver),
                                });
                            }
                            Err(TryRecvError::Disconnected) => {
                                parsed_documents.push((*id, epoch, Err(FetchError::WorkerStopped)));
                            }
                        },
                    }
                } else {
                    pending.handle.retry_deferred(resubmit);
                    match pending.handle.try_recv() {
                        Ok(result) => completed_documents.push((*id, result)),
                        Err(TryRecvError::Empty) => {}
                        Err(TryRecvError::Disconnected) => {
                            unreachable!("cache request handle maps disconnects")
                        }
                    }
                }
            }
            if page.page.has_suspended_checkpoint() {
                continue;
            }
            if let Some(pending) = page.pending_style_sheets.as_mut() {
                pending.handle.retry_deferred(resubmit);
                match pending.handle.try_recv() {
                    Ok(results) => completed_style_sheets.push((*id, results)),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        unreachable!("cache batch handle maps disconnects")
                    }
                }
            }
            if let Some(pending) = page.pending_fonts.as_mut() {
                pending.handle.retry_deferred(resubmit);
                match pending.handle.try_recv() {
                    Ok(results) => completed_fonts.push((*id, results)),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        unreachable!("cache batch handle maps disconnects")
                    }
                }
            }
            if let Some(pending) = page.pending_scripts.as_mut() {
                pending.handle.retry_deferred(resubmit);
                match pending.handle.try_recv() {
                    Ok(results) => completed_scripts.push((*id, results)),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        unreachable!("cache batch handle maps disconnects")
                    }
                }
            }
            if let Some(pending) = page.pending_images.as_mut() {
                pending.handle.retry_deferred(resubmit);
                if let Some((indices, decode)) = pending.decode.as_ref() {
                    let prepared = match decode.try_recv() {
                        Ok(result) => Some(Ok(result)),
                        Err(TryRecvError::Disconnected) => Some(Err(())),
                        Err(TryRecvError::Empty) => None,
                    };
                    if let Some(prepared) = prepared {
                        decoded_images.push((
                            *id,
                            page.document_serial,
                            pending.serial,
                            indices.clone(),
                            prepared,
                        ));
                        pending.decode = None;
                    }
                }
            }
            for request in page.page.take_pending_fetch_requests() {
                new_fetches.push((*id, request));
            }
        }
        for (tab, request) in new_fetches {
            self.submit_page_fetch(tab, &request);
        }
        self.poll_pending_fetch_settlements(resubmit);
        for (id, completion) in completed_documents {
            let epoch = completion.epoch;
            let result = self.finish_cached_fetch(completion);
            let can_parse = epoch == self.http_cache.epoch()
                && result.as_ref().is_ok_and(|response| {
                    response.status.as_u16() == 200
                        && response.redirects.is_empty()
                        && response.body.len() <= 32 * 1024 * 1024
                        && response
                            .content_type
                            .as_ref()
                            .is_some_and(|kind| kind.media_type == "text/html")
                })
                && self
                    .pages
                    .get(&id)
                    .and_then(|page| page.navigation.pending.as_ref())
                    .is_some_and(|pending| {
                        pending.stream.is_some()
                            && result
                                .as_ref()
                                .is_ok_and(|response| response.final_url == pending.requested_url)
                    })
                && NavigationStream::final_parser_available();
            if can_parse {
                let response = result.expect("validated successful response");
                let pending = self
                    .pages
                    .get_mut(&id)
                    .and_then(|page| page.navigation.pending.as_mut())
                    .expect("validated pending navigation");
                let stream = pending.stream.as_ref().expect("validated stream");
                pending.final_parse = Some(PendingFinalParse {
                    epoch,
                    state: match stream.submit_final_response(response) {
                        Ok(receiver) => FinalParseState::Running(receiver),
                        Err(response) => FinalParseState::Waiting(response),
                    },
                });
            } else {
                self.finish_pending_navigation(id, epoch, result, false);
            }
        }
        for (id, epoch, result) in parsed_documents {
            self.finish_pending_navigation(id, epoch, result, true);
        }
        for (id, completions) in completed_style_sheets {
            let results = self.finish_cached_batch(completions);
            self.finish_external_style_sheets(id, results);
        }
        for (id, completions) in completed_fonts {
            let results = self.finish_cached_batch(completions);
            self.finish_font_fetches(id, results);
        }
        for (id, completions) in completed_scripts {
            let results = self.finish_cached_batch(completions);
            self.finish_classic_scripts(id, results);
        }
        for (id, serial, batch_serial, indices, prepared) in decoded_images {
            match prepared {
                Ok(decoded) => {
                    self.finish_decoded_images(id, serial, batch_serial, &indices, decoded.results);
                }
                Err(()) => {
                    self.finish_decoded_images(id, serial, batch_serial, &indices, Vec::new());
                }
            }
        }
        self.submit_next_image_decode();
        self.schedule_navigation_preview();
        self.poll_favicons();
    }

    /// Work-conserving round-robin admission of canonical responses. A tab
    /// with thousands of thumbnails cannot starve a newly opened tab.
    fn submit_next_image_decode(&mut self) {
        if !self.image_decoder.available() {
            return;
        }
        let mut ids: Vec<_> = self.pages.keys().copied().collect();
        ids.sort_unstable_by_key(|id| id.as_u64());
        if let Some(last) = self.last_image_decode_tab {
            let next = ids.partition_point(|id| id.as_u64() <= last.as_u64());
            ids.rotate_left(next);
        }
        for id in ids {
            let Some(page) = self.pages.get_mut(&id) else {
                continue;
            };
            let Some(pending) = page
                .pending_images
                .as_mut()
                .filter(|pending| pending.decode.is_none())
            else {
                continue;
            };
            // Do not take ownership of any more transport responses while
            // a canonical decode is running or waiting for application.
            let completions = pending
                .handle
                .drain_ready_until(image_decoder::MAX_GROUP, |result| {
                    image_decoder::coalescible_response(&result.result)
                });
            if completions.is_empty() {
                continue;
            }
            let results: Vec<_> = completions
                .into_iter()
                .map(|(index, completion)| (index, self.finish_cached_fetch(completion)))
                .collect();
            let Some(page) = self.pages.get_mut(&id) else {
                continue;
            };
            let Some(pending) = page.pending_images.as_mut() else {
                continue;
            };
            let (indices, inputs): (Vec<_>, Vec<_>) = results
                .into_iter()
                .filter_map(|(index, result)| {
                    pending
                        .plan
                        .resources
                        .get(index)
                        .cloned()
                        .map(|resource| (index, (resource, result)))
                })
                .unzip();
            if indices.is_empty() {
                continue;
            }
            pending.decode = Some((
                indices,
                self.image_decoder
                    .submit(inputs, page.early.prepared.clone()),
            ));
            self.last_image_decode_tab = Some(id);
            break;
        }
    }

    fn finish_pending_navigation(
        &mut self,
        id: TabId,
        epoch: CacheEpoch,
        result: FetchResult,
        use_stream: bool,
    ) {
        let pending = self
            .pages
            .get_mut(&id)
            .and_then(|page| page.navigation.take_pending());
        if let Some(pending) = pending {
            let stream = pending.stream.filter(|stream| {
                let use_stream = use_stream && epoch == self.http_cache.epoch();
                if !use_stream {
                    stream.cancel_speculation();
                }
                use_stream
            });
            self.finish_network_navigation(
                id,
                pending.requested_url,
                result,
                stream,
                pending.preview_presented_image_keys,
            );
        }
    }

    pub(super) fn finish_network_navigation(
        &mut self,
        id: TabId,
        requested_url: Url,
        result: FetchResult,
        stream: Option<Arc<NavigationStream>>,
        preview_keys: Vec<ImageResourceKey>,
    ) {
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                self.install_source(
                    id,
                    error_source(
                        NavigationTarget::Url(requested_url),
                        &format!("Network request failed: {error}"),
                    ),
                    false,
                );
                return;
            }
        };
        let final_url = response.final_url.clone();
        if let Some(page) = self.pages.get_mut(&id) {
            for issue in self.cookies.absorb_response(&response) {
                eprintln!("browser cookie rejected: {}", issue.message);
            }
            let _history_result = page.history.replace(HistoryEntry::new(final_url.clone()));
        }
        let source = if let Some(html) = stream.as_ref().and_then(|s| s.source()) {
            Ok(PageSource {
                html,
                title: final_url
                    .host_str()
                    .unwrap_or(final_url.as_str())
                    .to_owned(),
                target: NavigationTarget::Url(final_url.clone()),
            })
        } else {
            source_from_network_response(&response)
        };
        match source {
            Ok(source) => {
                if response.status.is_success() && self.pages.contains_key(&id) {
                    self.activity.record(&final_url);
                }
                self.install_document(
                    id,
                    source,
                    true,
                    stream,
                    preview_keys,
                    Some(cors::allows_nested_network(&response)),
                );
            }
            Err(message) => self.install_source(
                id,
                error_source(NavigationTarget::Url(final_url), &message),
                false,
            ),
        }
    }

    pub(super) fn finish_external_style_sheets(&mut self, id: TabId, results: Vec<FetchResult>) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        let Some(pending) = page.pending_style_sheets.take() else {
            return;
        };
        for response in results.iter().flatten() {
            for issue in self.cookies.absorb_response(response) {
                eprintln!("browser cookie rejected: {}", issue.message);
            }
        }
        page.style_batch = Some((pending.plan, results, page.early.prepared.clone()));
        page.external_styles_generation = page.external_styles_generation.saturating_add(1);

        if id == self.tabs.active_id() {
            let viewport = self
                .layout
                .as_ref()
                .map(|layout| self.page_viewport(id, layout));
            if let Some(viewport) = viewport {
                self.schedule_page_render(id, viewport, false);
            }
        } else {
            // Background tabs render when activated; the decoded batch remains
            // attached to the tab snapshot until then.
        }
        self.repaint_chrome();
        self.request_redraw();
    }

    pub(super) fn finish_font_fetches(&mut self, id: TabId, results: Vec<FetchResult>) {
        let installed = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            let Some(pending) = page.pending_fonts.take() else {
                return;
            };
            for response in results.iter().flatten() {
                for issue in self.cookies.absorb_response(response) {
                    eprintln!("browser cookie rejected: {}", issue.message);
                }
            }
            let batch = apply_font_batch(&pending.plan, results);
            for failure in &batch.failures {
                eprintln!(
                    "render-browser font request failed: {} ({})",
                    failure.url, failure.message
                );
            }
            if batch.resources.is_empty() {
                false
            } else {
                let resources = Arc::make_mut(&mut page.font_resources);
                for (url, bytes) in batch.resources {
                    resources.insert(url, Arc::from(bytes));
                }
                true
            }
        };
        if installed && id == self.tabs.active_id() {
            let viewport = self
                .layout
                .as_ref()
                .map(|layout| self.page_viewport(id, layout));
            if let Some(viewport) = viewport {
                self.schedule_page_render(id, viewport, false);
            }
        }
        self.repaint_chrome();
        self.request_redraw();
    }

    pub(super) fn finish_classic_scripts(&mut self, id: TabId, results: Vec<FetchResult>) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        let Some(pending) = page.pending_scripts.take() else {
            return;
        };
        for response in results.iter().flatten() {
            for issue in self.cookies.absorb_response(response) {
                eprintln!("browser cookie rejected: {}", issue.message);
            }
        }
        let job = compiler::CompileJob {
            prepared: page.early.prepared.clone(),
            plan: pending.plan,
            phase: pending.module_phase,
            results,
            limits: Self::runtime_limits(),
        };
        let job = match self.compiler.submit(job) {
            Ok(pending) => {
                page.compiling_scripts = Some(pending);
                return;
            }
            Err(job) => job,
        };
        let (plan, preparation) = job.run();
        self.accept_compiled_scripts(id, plan, preparation);
    }

    fn accept_compiled_scripts(
        &mut self,
        id: TabId,
        plan: ScriptFetchPlan,
        mut preparation: ScriptBatchPreparation,
    ) {
        let mut next_module_round = None;
        let rerender = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            preparation.revision = page.page.document().dom().revision();
            // Module dependencies are discovered one round at a time: each
            // arriving module can name more. The batch runs when none remain.
            let module_requests = PageState::module_round_requests(&mut preparation, &self.cookies);
            if module_requests.is_empty() {
                preparation.finish_modules();
                report_script_diagnostics(&preparation.diagnostics);
                if page.styles_resolved {
                    page.execute_script_batch(preparation, &mut self.cookies)
                } else {
                    // The bodies arrived before the stylesheets did; hold the
                    // batch until the stylesheets resolve.
                    page.held_scripts = Some(preparation);
                    false
                }
            } else {
                next_module_round = Some((plan, preparation, module_requests));
                false
            }
        };

        if let Some((plan, preparation, requests)) = next_module_round {
            self.submit_script_batch(id, plan, requests, Some(preparation));
            return;
        }

        self.sync_page_title(id);
        if rerender {
            self.schedule_page_render_for_tab(id);
        }
        self.start_images(id);
        self.start_classic_scripts(id);
        self.repaint_chrome();
        self.request_redraw();
    }

    /// Applies an image batch whose members have all settled.
    ///
    /// This is the test-facing ordered-batch entry point; network polling
    /// uses [`Self::finish_image_results`] so decoded images are not held
    /// behind the slowest request.
    #[cfg(test)]
    pub(super) fn finish_images(&mut self, id: TabId, results: Vec<FetchResult>) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        let Some(pending) = page.pending_images.take() else {
            return;
        };
        let application = apply_image_batch(
            page.page.document(),
            &pending.plan,
            results,
            &mut page.images,
            ImageLimits::default(),
        );
        self.finish_image_application(id, &pending.plan, &application, true);
    }

    /// Test-facing ordered subset path.
    #[cfg(test)]
    /// Applies the subset of an in-flight image batch that has already
    /// settled. Each result keeps its index in the original plan.
    ///
    /// Only the settled subset is handed to `apply_image_batch`, so members
    /// still in flight are not reported as missing results. `complete` closes
    /// the pending batch and starts a fresh scan for changed `src` values.
    pub(super) fn finish_image_results(
        &mut self,
        id: TabId,
        results: Vec<(usize, FetchResult)>,
        complete: bool,
    ) {
        let applied = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            let Some(pending) = page.pending_images.as_ref() else {
                return;
            };
            let (resources, results): (Vec<_>, Vec<_>) = results
                .into_iter()
                .filter_map(|(index, result)| {
                    pending
                        .plan
                        .resources
                        .get(index)
                        .cloned()
                        .map(|resource| (resource, result))
                })
                .unzip();
            if resources.is_empty() {
                if complete {
                    page.pending_images = None;
                }
                None
            } else {
                let subset = ImageFetchPlan {
                    revision: pending.plan.revision,
                    document_url: pending.plan.document_url.clone(),
                    resources,
                    // Discovery diagnostics were reported once when the batch
                    // started. Re-reporting them for every straggler would
                    // multiply one warning by the number of in-flight images.
                    diagnostics: Vec::new(),
                };
                let application = apply_image_batch_prepared(
                    page.page.document(),
                    &subset,
                    results,
                    &mut page.images,
                    ImageLimits::default(),
                    &page.early.prepared,
                );
                if complete {
                    page.pending_images = None;
                }
                Some((subset, application))
            }
        };
        let Some((subset, application)) = applied else {
            if complete {
                self.start_images(id);
            }
            return;
        };
        self.finish_image_application(id, &subset, &application, complete);
    }

    fn finish_decoded_images(
        &mut self,
        id: TabId,
        serial: u64,
        batch_serial: u64,
        indices: &[usize],
        decoded: Vec<PreparedImageResult>,
    ) {
        let Some(page) = self
            .pages
            .get_mut(&id)
            .filter(|page| page.document_serial == serial)
        else {
            return;
        };
        let Some(pending) = page
            .pending_images
            .as_ref()
            .filter(|pending| pending.serial == batch_serial)
        else {
            return;
        };
        let resources: Vec<_> = indices
            .iter()
            .filter_map(|index| pending.plan.resources.get(*index).cloned())
            .collect();
        let subset = ImageFetchPlan {
            revision: pending.plan.revision,
            // pushState can change the document's fallback base without a
            // new document serial. Re-resolve against the live history URL.
            document_url: page.navigation.committed().target.history_url(),
            resources,
            diagnostics: Vec::new(),
        };
        let mut decoded = decoded.into_iter();
        let mut application = ImageBatchApplication {
            plan_revision: subset.revision,
            applied_revision: page.page.document().dom().revision(),
            loaded: Vec::new(),
            diagnostics: Vec::new(),
        };
        for resource in &subset.resources {
            let next = decoded.next().unwrap_or_else(|| {
                prepare_image_result(
                    resource.clone(),
                    Err(render_net::FetchError::WorkerStopped),
                    ImageLimits::default(),
                    &page.early.prepared,
                )
            });
            let result = apply_prepared_image_result(
                page.page.document(),
                &subset,
                next,
                &mut page.images,
                ImageLimits::default(),
            );
            application.loaded.extend(result.loaded);
            application.diagnostics.extend(result.diagnostics);
        }
        let complete = pending.handle.is_complete();
        if complete {
            page.pending_images = None;
        }
        self.finish_image_application(id, &subset, &application, complete);
    }

    fn finish_image_application(
        &mut self,
        id: TabId,
        plan: &ImageFetchPlan,
        application: &ImageBatchApplication,
        complete: bool,
    ) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        report_image_diagnostics(&application.diagnostics);
        page.image_errors = page.image_errors.saturating_add(
            application
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == ImageDiagnosticSeverity::Error)
                .count(),
        );
        if env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!("render-browser image loaded={}", application.loaded.len());
            for loaded in application.loaded.iter().take(12) {
                eprintln!(
                    "render-browser image result owner={:?} source={:?} size={}x{}",
                    loaded.owner, loaded.source, loaded.width, loaded.height
                );
            }
        }
        for loaded in &application.loaded {
            if loaded.source == ImageSource::Element {
                // The decoded size is what script reads through
                // `naturalWidth`/`naturalHeight`, and the pixels are what
                // `drawImage` samples.
                page.page.document_mut().dom_mut().set_image_state(
                    loaded.owner,
                    ImageLoadState::Loaded {
                        width: loaded.width,
                        height: loaded.height,
                    },
                );
                if let Some(image) = page.images.get_for_node(loaded.owner) {
                    page.page
                        .install_canvas_image_shared(loaded.owner, Arc::clone(&image.image));
                }
            }
            if matches!(
                loaded.source,
                ImageSource::Element | ImageSource::VideoPoster
            ) {
                let _ = page
                    .page
                    .queue_dom_event(PageDomEvent::new(loaded.owner, "load"));
            }
        }
        // A transport, decode or missing-result failure ends the load: the
        // element is broken, which reads as `complete` with a zero natural
        // size. Stale-source outcomes are warnings for a superseded URL and
        // must not mark the current element.
        let element_owners: Vec<render_core::dom::NodeId> = plan
            .resources
            .iter()
            .filter(|resource| resource.key.source == ImageSource::Element)
            .map(|resource| resource.key.owner)
            .collect();
        for diagnostic in &application.diagnostics {
            if diagnostic.severity != ImageDiagnosticSeverity::Error {
                continue;
            }
            let Some(owner) = diagnostic.owner else {
                continue;
            };
            if !element_owners.contains(&owner) {
                continue;
            }
            page.page
                .document_mut()
                .dom_mut()
                .set_image_state(owner, ImageLoadState::Broken);
            page.page.remove_canvas_image(owner);
            // HTML "update the image data": a failed load fires `error` at the
            // element, which is what fallback chains (`onerror`, `<picture>`
            // source switching, AVIF/WebP probes) react to.
            if matches!(
                plan.resources
                    .iter()
                    .find(|resource| resource.key.owner == owner)
                    .map(|resource| resource.key.source),
                Some(ImageSource::Element | ImageSource::VideoPoster)
            ) {
                let _ = page.page.queue_dom_event(PageDomEvent::new(owner, "error"));
            }
        }
        if let Some(host) = &page.geometry_host {
            // The queued load/error callback can run before the worker's next
            // paint commit. Publish decoded image inputs now for any forced
            // layout it requests, without synchronously painting a frame.
            let (_, canvas_images) = page.page.publish_render_resources();
            let mut images = page.images.clone();
            if let Err(error) = images.overlay(&canvas_images, ImageLimits::default()) {
                eprintln!("render-browser could not publish geometry image pixels: {error}");
            }
            host.update_images(images);
            page.page.runtime_mut().invalidate_element_geometry();
        }
        // Every applied image result marks the page dirty, not only one that
        // decoded something. A result whose pixels were stale or failed still
        // changes the element's state, and the page must repaint so the
        // remaining plan converges.
        page.external_styles_generation = page.external_styles_generation.saturating_add(1);
        self.schedule_page_render_for_tab(id);
        if complete {
            // An img can change src while the previous batch is in flight.
            // That response is correctly discarded as stale, but without a
            // follow-up scan the new URL would wait for an unrelated future
            // render.
            self.start_images(id);
        }
    }

    pub(super) fn schedule_page_render_for_tab(&mut self, id: TabId) {
        if id != self.tabs.active_id() {
            return;
        }
        let viewport = self
            .layout
            .as_ref()
            .map(|layout| self.page_viewport(id, layout));
        if let Some(viewport) = viewport {
            self.schedule_page_render(id, viewport, false);
        }
    }

    /// Recomputes the `:hover` chain from the current pointer position.
    ///
    /// Returns whether selector matching changed without scheduling a render;
    /// callers that are already scheduling one use the flag to choose between a
    /// full frame and a retained raster.
    fn refresh_content_hover(&mut self) -> bool {
        let id = self.tabs.active_id();
        let node = self.content_hover_target();
        self.pages
            .get_mut(&id)
            .is_some_and(|page| page.set_hovered(node))
    }

    fn schedule_content_hover(&mut self) {
        let id = self.tabs.active_id();
        if self.refresh_content_hover() {
            self.schedule_page_render_for_tab(id);
        }
    }

    fn clear_content_hover(&mut self) {
        let id = self.tabs.active_id();
        let changed = self
            .pages
            .get_mut(&id)
            .is_some_and(|page| page.set_hovered(None));
        if changed {
            self.schedule_page_render_for_tab(id);
        }
    }

    fn set_content_active(&mut self, node: Option<render_core::dom::NodeId>) {
        let id = self.tabs.active_id();
        let changed = self
            .pages
            .get_mut(&id)
            .is_some_and(|page| page.set_active(node));
        if changed {
            self.schedule_page_render_for_tab(id);
        }
    }

    fn set_content_focus(&mut self, node: Option<render_core::dom::NodeId>, source: FocusSource) {
        let id = self.tabs.active_id();
        let changed = self
            .pages
            .get_mut(&id)
            .is_some_and(|page| match page.focus(node, source) {
                Ok(changed) => changed,
                Err(error) => {
                    eprintln!("render-browser focus refused: {error}");
                    false
                }
            });
        if changed {
            self.schedule_page_render_for_tab(id);
        }
    }

    /// Runs one sequential focus step (Tab or Shift-Tab) in the page.
    ///
    /// The page sees a trusted cancelable `keydown` first, targeted at the
    /// focused element, and focus only moves when nothing prevented the
    /// default. The move runs the runtime's focusing steps, so `blur`,
    /// `focusout`, `focus` and `focusin` fire before the new frame.
    fn advance_content_focus(&mut self, backward: bool) {
        let id = self.tabs.active_id();
        let allowed = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            let target = page
                .page
                .document()
                .dom()
                .focused_element()
                .unwrap_or_else(|| page.page.document().dom().document());
            let task = page.page.queue_keydown_at(target, "Tab").ok();
            task.is_none_or(|task| {
                let (_, defaults) = page.run_page_turns();
                defaults.get(&task).copied().unwrap_or(true)
            })
        };
        if !allowed {
            return;
        }
        let direction = if backward {
            FocusNavigationDirection::Backward
        } else {
            FocusNavigationDirection::Forward
        };
        let changed =
            self.pages
                .get_mut(&id)
                .is_some_and(|page| match page.advance_focus(direction) {
                    Ok(changed) => changed,
                    Err(error) => {
                        eprintln!("render-browser focus refused: {error}");
                        false
                    }
                });
        // Focus listeners run scripts; settle them before the editor choice
        // reads the focused control, and take any script-driven focus move.
        let (rendered, settled) = {
            let Some(page) = self.pages.get_mut(&id) else {
                return;
            };
            let (rendered, _) = page.run_page_turns();
            (rendered, page.sync_focused_from_dom())
        };
        self.drain_script_navigations(id);
        self.sync_page_title(id);
        if rendered || changed || settled {
            self.schedule_page_render_for_tab(id);
        }
        self.open_editor_for_focused_control(id);
        self.repaint_chrome();
    }

    /// Opens the native text editor when sequential focus lands on a text
    /// control, and closes it when focus lands anywhere else.
    fn open_editor_for_focused_control(&mut self, id: TabId) {
        if id != self.tabs.active_id() {
            return;
        }
        let focused = self
            .pages
            .get(&id)
            .and_then(|page| page.page.document().dom().focused_element());
        let editable = focused.and_then(|node| {
            self.content_editable_node(id, node)
                .or_else(|| self.content_wrapper_control(id, node))
        });
        let Some(node) = editable else {
            self.close_content_editor_ui();
            return;
        };
        let Some(value) = self.content_text_input_value(id, node) else {
            self.close_content_editor_ui();
            return;
        };
        let mut editor = AddressEditor::new(value);
        editor.place_cursor(editor.text().len(), false);
        editor.set_focused(true);
        self.content_editor = Some(ContentTextEditor {
            tab: id,
            node,
            editor,
        });
        self.content_selecting = false;
        if let Some(window) = &self.window {
            window.set_ime_allowed(true);
        }
    }

    /// Transfer completions enter the page's networking task source. Running
    /// arbitrary promise chains here would bypass the native time slice and
    /// hold up unrelated tabs, input, and completed frames.
    fn poll_pending_fetch_settlements(
        &mut self,
        resubmit: &mut dyn FnMut(
            FetchRequest,
            CancelToken,
        ) -> render_net::RequestHandle<FetchResult>,
    ) {
        let mut waiting = Vec::new();
        for mut pending in std::mem::take(&mut self.pending_fetches) {
            let Some(page) = self
                .pages
                .get_mut(&pending.tab)
                .filter(|page| page.document_serial == pending.document_serial)
            else {
                if let Ok((handle, _)) = &pending.transfer {
                    handle.cancel();
                }
                continue;
            };
            if let Ok((handle, _)) = &mut pending.transfer {
                handle.retry_deferred(resubmit);
            }
            // Leave the receiver untouched if there is no room for another
            // task. This keeps the body with its original bounded transfer.
            let scheduler = page.page.event_loop();
            if page.page.has_suspended_checkpoint()
                || scheduler.pending_task_count() >= scheduler.limits().max_pending_tasks
            {
                waiting.push(pending);
                continue;
            }
            let (mut handle, stage) = match pending.transfer {
                Ok(transfer) => transfer,
                Err(error) => {
                    if let Err(error) = page.page.queue_fetch_response(pending.id, Err(error)) {
                        eprintln!("render-browser could not queue fetch rejection: {error}");
                    }
                    continue;
                }
            };
            let completion = match handle.try_recv() {
                Ok(completed) => {
                    Self::debug_log_fetch_exchange(&completed.request, &completed.result);
                    completed.result.map_err(|error| error.to_string())
                }
                Err(TryRecvError::Empty) => {
                    pending.transfer = Ok((handle, stage));
                    waiting.push(pending);
                    continue;
                }
                Err(TryRecvError::Disconnected) => Err("network worker stopped".to_owned()),
            };
            let outcome = match (stage, completion) {
                (PageFetchStage::Preflight { policy, actual }, Ok(response)) => {
                    if policy.permits(&response, &actual) {
                        let handle = self.submit_cached_fetch(*actual);
                        waiting.push(PendingPageFetch {
                            tab: pending.tab,
                            document_serial: pending.document_serial,
                            id: pending.id,
                            transfer: Ok((handle, PageFetchStage::Response(policy))),
                        });
                        continue;
                    }
                    Err(cors::BLOCKED_MESSAGE.to_owned())
                }
                (PageFetchStage::Response(policy), Ok(response)) => {
                    policy.finish(response, |url, field| {
                        if let Err(issue) = self.cookies.set_cookie(url, field) {
                            eprintln!("browser cookie rejected: {}", issue.message);
                        }
                    })
                }
                (_, Err(error)) => Err(error),
            };
            if let Err(error) = page.page.queue_fetch_response(pending.id, outcome) {
                eprintln!("render-browser could not queue fetch response: {error}");
            }
        }
        self.pending_fetches = waiting;
    }

    /// Logs one completed page fetch, including the response body. Failures are
    /// always logged while frame debugging is on because they explain the page;
    /// successful exchanges are opt-in through `RENDER_DEBUG_FETCH` so a normal
    /// frame log stays readable.
    fn debug_log_fetch_exchange(
        request: &FetchRequest,
        result: &Result<FetchResponse, FetchError>,
    ) {
        let all = env::var_os("RENDER_DEBUG_FETCH").is_some();
        if !all && result.is_ok() {
            return;
        }
        match result {
            Ok(response) => {
                let headers: Vec<(String, String)> = response
                    .headers
                    .iter()
                    .map(|header| {
                        (
                            header.name.clone(),
                            String::from_utf8_lossy(&header.value).into_owned(),
                        )
                    })
                    .collect();
                let body = String::from_utf8_lossy(&response.body);
                let body: String = body.chars().take(2000).collect();
                eprintln!(
                    "render-browser fetch exchange {} -> {} headers={headers:?} body={body:?}",
                    request.url,
                    response.status.as_u16()
                );
            }
            Err(error) => {
                eprintln!(
                    "render-browser fetch exchange {} failed: {error}",
                    request.url
                );
            }
        }
    }

    /// Drain dynamic `import()` requests, fetch their module graphs through
    /// the cache/network worker in rounds, and settle each promise once its
    /// graph is declared. Runs after page turns and from the network poll.
    #[allow(
        clippy::too_many_lines,
        reason = "one load walks resolution, fetch rounds, graph declaration and promise settlement"
    )]
    fn poll_dynamic_module_imports(&mut self) {
        let mut new_states = Vec::new();
        let mut completions = Vec::new();
        let network = self.network.clone();
        let resubmit = &mut move |request: FetchRequest, cancel: CancelToken| {
            network.submit_with_cancellation(request, cancel)
        };
        for (tab, page) in &mut self.pages {
            if page.page.has_suspended_checkpoint() {
                continue;
            }
            for load in page.page.take_pending_module_loads() {
                if !page.page.pending_module_load_allowed(load.id) {
                    page.page
                        .reject_dynamic_import(load.id, cors::BLOCKED_MESSAGE);
                    page.page.drain_pending_microtasks();
                    continue;
                }
                if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                    eprintln!(
                        "render-browser dynamic import request id={} specifier={:?} referrer={}",
                        load.id, load.specifier, load.referrer
                    );
                }
                let referrer = Url::parse(&load.referrer)
                    .unwrap_or_else(|_| page.navigation.committed().target.history_url());
                let map = if load.nested_origin.is_some() {
                    render_core::import_map::ImportMap::default()
                } else {
                    page.module_import_map.clone()
                };
                let target = if load.inline_module.is_some() {
                    Ok(referrer.clone())
                } else {
                    map.resolve(&referrer, &load.specifier)
                };
                match target {
                    Ok(url) => {
                        if load.inline_module.is_none()
                            && load.nested_origin.is_some()
                            && page.page.reuse_child_module_graph(load.id, url.as_str())
                        {
                            page.page.drain_pending_microtasks();
                            continue;
                        }
                        let mut graph = ModuleGraph::new();
                        graph.set_import_map(map);
                        graph.reject_unhandled_attributes(load.nested_origin.is_some());
                        let (entry_key, urls) = if let Some(inline) = load.inline_module {
                            graph.add_inline_source(
                                &inline.key,
                                url,
                                &inline.source,
                                &Self::runtime_limits(),
                            );
                            (inline.key, graph.take_pending())
                        } else {
                            (module_key(&url), vec![url])
                        };
                        let mut requests = Vec::with_capacity(urls.len());
                        for url in urls {
                            match cors::restrict_nested_module_request(
                                FetchRequest::get(url.clone()).with_accept(SCRIPT_ACCEPT),
                                load.nested_origin.as_deref(),
                            ) {
                                Ok(request) => requests.push(request),
                                Err(error) => {
                                    graph.complete(&url, Err(error), &Self::runtime_limits());
                                }
                            }
                        }
                        new_states.push((
                            *tab,
                            load.id,
                            entry_key,
                            graph,
                            load.nested_origin,
                            requests,
                        ));
                    }
                    Err(ImportMapMiss::Blocked) => page.page.reject_dynamic_import(
                        load.id,
                        format!(
                            "import specifier {:?} is blocked by the import map",
                            load.specifier
                        ),
                    ),
                    Err(ImportMapMiss::Unmapped) => page.page.reject_dynamic_import(
                        load.id,
                        format!(
                            "import specifier {:?} is not a URL and has no import-map entry",
                            load.specifier
                        ),
                    ),
                }
            }
            let mut stale = Vec::new();
            for pending in &mut page.pending_dynamic_imports {
                if !page.page.pending_module_load_allowed(pending.request_id) {
                    if let Some(handle) = pending.handle.take() {
                        handle.cancel();
                    }
                    stale.push(pending.request_id);
                    continue;
                }
                let Some(handle) = pending.handle.as_mut() else {
                    continue;
                };
                handle.retry_deferred(resubmit);
                match handle.try_recv() {
                    Ok(results) => {
                        pending.handle = None;
                        completions.push((*tab, pending.request_id, results));
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        unreachable!("cache batch handle maps disconnects")
                    }
                }
            }
            if !stale.is_empty() {
                page.pending_dynamic_imports
                    .retain(|pending| !stale.contains(&pending.request_id));
                for id in stale {
                    page.page.reject_dynamic_import(id, cors::BLOCKED_MESSAGE);
                }
                page.page.drain_pending_microtasks();
            }
        }
        for (tab, request_id, entry_key, graph, nested_origin, requests) in new_states {
            let Some(page) = self.pages.get_mut(&tab) else {
                continue;
            };
            if !page.page.pending_module_load_allowed(request_id) {
                page.page
                    .reject_dynamic_import(request_id, cors::BLOCKED_MESSAGE);
                page.page.drain_pending_microtasks();
                continue;
            }
            let handle = self.submit_cached_batch(requests.clone());
            if let Some(page) = self.pages.get_mut(&tab) {
                page.pending_dynamic_imports.push(PendingDynamicImport {
                    request_id,
                    entry_key,
                    graph,
                    nested_origin,
                    handle: Some(handle),
                    requests,
                    since: Instant::now(),
                    stall_reported: false,
                });
            } else {
                handle.cancel();
            }
        }

        let limits = Self::runtime_limits();
        let mut next_rounds = Vec::new();
        let mut declarations = Vec::new();
        for (tab, request_id, results) in completions {
            let Some(page) = self.pages.get_mut(&tab) else {
                continue;
            };
            let Some(index) = page
                .pending_dynamic_imports
                .iter()
                .position(|pending| pending.request_id == request_id)
            else {
                continue;
            };
            let pending = &mut page.pending_dynamic_imports[index];
            for (request, result) in pending.requests.iter().zip(results) {
                let outcome = match result.result {
                    Ok(response) if !response.status.is_success() => Err(format!(
                        "module server returned HTTP status {}",
                        response.status.as_u16()
                    )),
                    Ok(response)
                        if !cors::nested_module_response_permitted(
                            request,
                            &response,
                            pending.nested_origin.as_deref(),
                        ) =>
                    {
                        Err(cors::BLOCKED_MESSAGE.to_owned())
                    }
                    Ok(response) => Ok((
                        response.final_url,
                        String::from_utf8_lossy(&response.body).into_owned(),
                    )),
                    Err(error) => Err(error.to_string()),
                };
                pending.graph.complete(&request.url, outcome, &limits);
            }
            let dependencies = pending.graph.take_pending();
            let mut requests = Vec::with_capacity(dependencies.len());
            for url in dependencies {
                match cors::restrict_nested_module_request(
                    FetchRequest::get(url.clone()).with_accept(SCRIPT_ACCEPT),
                    pending.nested_origin.as_deref(),
                ) {
                    Ok(request) => requests.push(request),
                    Err(error) => pending.graph.complete(&url, Err(error), &limits),
                }
            }
            if requests.is_empty() {
                let graph_failures = pending.graph.take_failures();
                if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                    eprintln!(
                        "render-browser dynamic import graph complete id={request_id} diagnostics={graph_failures:?}"
                    );
                }
                let entry_key = pending.entry_key.clone();
                let units = if graph_failures.is_empty() {
                    pending.graph.entry(&entry_key).map(|entry| {
                        entry
                            .units
                            .into_iter()
                            .map(|unit| DynamicModuleUnit {
                                key: unit.key,
                                compiled: unit.compiled,
                                resolutions: unit.resolutions,
                            })
                            .collect::<Vec<_>>()
                    })
                } else {
                    // Never link a rejected dependency against a previously
                    // loaded module record, even if its key is already cached.
                    None
                };
                page.pending_dynamic_imports.remove(index);
                declarations.push((tab, request_id, entry_key, units, graph_failures));
            } else {
                next_rounds.push((tab, request_id, requests));
            }
        }
        for (tab, request_id, requests) in next_rounds {
            let Some(page) = self.pages.get_mut(&tab) else {
                continue;
            };
            if !page.page.pending_module_load_allowed(request_id) {
                page.pending_dynamic_imports
                    .retain(|pending| pending.request_id != request_id);
                page.page
                    .reject_dynamic_import(request_id, cors::BLOCKED_MESSAGE);
                page.page.drain_pending_microtasks();
                continue;
            }
            let handle = self.submit_cached_batch(requests.clone());
            let Some(page) = self.pages.get_mut(&tab) else {
                handle.cancel();
                continue;
            };
            if let Some(pending) = page
                .pending_dynamic_imports
                .iter_mut()
                .find(|pending| pending.request_id == request_id)
            {
                pending.handle = Some(handle);
                pending.requests = requests;
            } else {
                handle.cancel();
            }
        }
        for (tab, request_id, entry_key, units, failures) in declarations {
            let Some(page) = self.pages.get_mut(&tab) else {
                continue;
            };
            if let Some(units) = units {
                if let Err(error) = page
                    .page
                    .resolve_dynamic_import(request_id, &entry_key, &units)
                {
                    eprintln!("render-browser dynamic import declaration failed: {error}");
                    page.page.reject_dynamic_import_error(request_id, &error);
                }
            } else {
                let error = failures.into_iter().next().map_or_else(
                    || JsError::type_error("module graph could not be fetched"),
                    |failure| {
                        eprintln!(
                            "render-browser dynamic import failed: {}",
                            failure.diagnostic
                        );
                        failure.error
                    },
                );
                page.page.reject_dynamic_import_error(request_id, &error);
            }
            // Settlement queues promise reactions inside the runtime, outside
            // a page turn. Move them into the event loop so the next pump runs
            // the `.then`/`.catch` callbacks.
            // Settlement happened outside a page task, so its promise
            // reactions have no checkpoint to run at. Drain them now: the
            // chain is `import promise -> module evaluation -> user .then`.
            page.page.drain_pending_microtasks();
        }
    }

    pub(super) fn has_pending_network(&self) -> bool {
        !self.pending_fetches.is_empty()
            || self.pages.values().any(|page| {
                page.navigation.pending.is_some()
                    || page.pending_style_sheets.is_some()
                    || page.pending_fonts.is_some()
                    || page.pending_scripts.is_some()
                    || page.compiling_scripts.is_some()
                    || page.pending_images.is_some()
                    || page.favicon.pending()
                    || !page.page.pending_fetch_queue_empty()
                    || !page.page.pending_module_load_queue_empty()
                    || !page.pending_dynamic_imports.is_empty()
            })
    }

    pub(super) fn has_pending_script_work(&self) -> bool {
        self.pages.values().any(PageState::has_pending_script_work)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the pointer policy reads as one dispatch over every hit target"
    )]
    pub(super) fn handle_pointer_press(&mut self, event_loop: &ActiveEventLoop) {
        if self.left_pointer_down {
            return;
        }
        let before = self.native_buttons();
        self.left_pointer_down = true;
        self.primary_press_on_content = false;
        self.native_primary_press = None;
        // A new press ends the previous active chain. Content presses install
        // their own chain in `handle_content_press`.
        self.set_content_active(None);
        if let Some(menu) = &self.popup {
            let command = menu.list.at(self.cursor);
            self.finish_popup(command);
            return;
        }
        if let Some(menu) = self.address_menu.take() {
            self.frame_damage.mark_full();
            self.invalidate_native_input();
            if let Some(item) = menu.item_at(self.cursor)
                && item.enabled
            {
                self.editor.execute(item.command, self.clipboard.as_mut());
            }
            self.repaint_chrome();
            return;
        }
        let Some((target, scale)) = self
            .layout
            .as_ref()
            .map(|layout| (layout.hit_test(self.cursor), layout.scale))
        else {
            return;
        };
        if target != HitTarget::TitleBar {
            self.title_bar_clicks.reset();
        }
        if target != HitTarget::AddressBar {
            self.address_clicks.reset();
            self.address_selecting = false;
        }
        if target != HitTarget::Content {
            self.invalidate_native_input();
            self.content_clicks.reset();
            // Clicking chrome or the title bar clears a page selection, the
            // same way clicking outside a document does.
            self.clear_active_page_selection();
        }
        // The scrollbar overlay sits inside the content rect; it takes
        // pointer priority so page links underneath stay unpressed.
        if target == HitTarget::Content
            && let Some(geometry) = self.active_scrollbar_geometry()
            && geometry.track.contains(self.cursor)
        {
            self.invalidate_native_input();
            self.begin_scrollbar_interaction(&geometry);
            return;
        }
        // Pressed chrome controls darken on the mouse-down frame. The action
        // itself still runs on the same event, so a click never feels delayed.
        self.pressed = matches!(
            target,
            HitTarget::Tab(_)
                | HitTarget::CloseTab(_)
                | HitTarget::NewTab
                | HitTarget::Toolbar(_)
                | HitTarget::WindowControl(_)
        )
        .then_some(target);
        if self.pressed.is_some() {
            self.repaint_chrome();
        }
        match target {
            HitTarget::Tab(id) => {
                self.drag = Some(TabDrag::new(id, self.cursor.x));
                self.tab_drag_paint = None;
                self.handle_tab_intent(TabIntent::Activate(id));
            }
            HitTarget::CloseTab(id) => self.handle_tab_intent(TabIntent::Close(id)),
            HitTarget::NewTab => self.handle_tab_intent(TabIntent::New),
            HitTarget::Toolbar(button) => {
                if let Some(intent) = button.navigation_intent() {
                    self.emit_navigation(intent);
                } else {
                    self.open_browser_menu();
                }
            }
            HitTarget::WindowControl(control) => {
                self.handle_window_action(event_loop, control.action());
            }
            HitTarget::TitleBar => {
                let gesture = self.title_bar_clicks.register(
                    Instant::now().duration_since(self.started_at),
                    self.cursor,
                    scale,
                );
                self.editor.set_focused(false);
                if let Some(window) = &self.window {
                    window.set_ime_allowed(false);
                }
                self.repaint_chrome();
                match gesture {
                    TitleBarGesture::BeginDrag => {
                        if let Some(window) = &self.window
                            && let Err(error) = window.drag_window()
                        {
                            eprintln!("render-browser could not begin a window drag: {error}");
                        }
                    }
                    TitleBarGesture::ToggleMaximize => {
                        self.handle_window_action(event_loop, WindowAction::ToggleMaximize);
                    }
                }
            }
            HitTarget::AddressBar => {
                self.close_content_editor();
                if !self.editor.is_focused() && self.editor.text() == "render://home" {
                    self.select_address();
                    self.repaint_chrome();
                    return;
                }
                let index = self.layout.as_ref().map_or(0, |layout| {
                    address_index_at_x(layout, &self.editor, self.cursor.x, self.fonts.as_ref())
                });
                let is_double_click = self.address_clicks.register(
                    Instant::now().duration_since(self.started_at),
                    self.cursor,
                    scale,
                );
                self.editor.set_focused(true);
                if is_double_click && !self.modifiers.shift_key() {
                    self.editor.select_word_at(index);
                    self.address_selecting = false;
                } else {
                    self.editor
                        .begin_pointer_selection(index, self.modifiers.shift_key());
                    self.address_selecting = true;
                }
                if let Some(window) = &self.window {
                    window.set_ime_allowed(true);
                }
                self.repaint_chrome();
            }
            HitTarget::Content => self.begin_native_content_press(before),
            HitTarget::Chrome => {
                self.close_content_editor();
                self.editor.set_focused(false);
                if let Some(window) = &self.window {
                    window.set_ime_allowed(false);
                }
                self.repaint_chrome();
            }
        }
    }

    /// Performs the navigation a clicked link or submit control leads to.
    fn perform_content_navigation(&mut self, id: TabId, navigation: Option<ContentNavigation>) {
        match navigation {
            Some(ContentNavigation::Get(url)) => {
                self.navigate_target(id, NavigationTarget::from_url(url), HistoryMode::Push);
            }
            Some(ContentNavigation::Post { url, body }) => {
                self.submit_form_navigation(id, url, body);
            }
            None => {}
        }
    }

    pub(super) fn begin_native_content_press(&mut self, before: u16) {
        self.primary_press_on_content = true;
        let (Some(origin), Some(target), Some(point)) = (
            self.native_origin(),
            self.content_pointer_target(),
            self.native_document_point(),
        ) else {
            self.native_input.reset_click_sequence();
            return;
        };
        let pressed_at = Instant::now().duration_since(self.started_at);
        let scale = self.page_scale(self.tabs.active_id());
        let click_count =
            self.native_input
                .next_click_count(origin, target, pressed_at, self.cursor, scale);
        let press = Press {
            origin,
            target,
            hit: self.content_node_at_cursor(),
            point,
            physical: self.cursor,
            modifiers: self.modifiers,
            pressed_at,
            scale,
            dragged: false,
            click_count,
        };
        self.native_primary_press = Some(press);
        if !self.queue_native_button_transition(0, before, Completion::Press(press)) {
            self.native_primary_press = None;
        }
    }

    #[cfg(test)]
    pub(super) fn handle_content_press(&mut self) {
        self.handle_content_press_for_hit(self.content_node_at_cursor());
    }

    fn handle_content_press_for_hit(&mut self, hit_node: Option<render_core::dom::NodeId>) {
        if self.active_preview_visible() {
            return;
        }
        self.primary_press_on_content = true;
        self.content_selecting = false;
        self.editor.set_focused(false);
        let id = self.tabs.active_id();
        // `:active` is the element the primary button went down on, plus its
        // ancestors, and lasts until the release.
        self.set_content_active(hit_node);
        if self.press_settings_control(id, hit_node) {
            return;
        }
        let editable = hit_node.and_then(|node| {
            self.content_editable_node(id, node)
                .or_else(|| self.content_wrapper_control(id, node))
        });
        if let Some(node) = editable
            && let Some(value) = self.content_text_input_value(id, node)
        {
            // A text control's selection belongs to its native editor, never
            // to page selection. Pressing it also ends any page selection.
            self.clear_page_selection_for(id);
            let mut editor = AddressEditor::new(value);
            let click_index = self.content_index_at_x(id, node, self.cursor.x);
            editor.place_cursor(click_index, false);
            editor.set_focused(true);
            self.content_editor = Some(ContentTextEditor {
                tab: id,
                node,
                editor,
            });
            self.content_selecting = true;
            self.set_content_focus(Some(node), FocusSource::Pointer);
            if let Some(window) = &self.window {
                window.set_ime_allowed(true);
            }
            self.repaint_chrome();
            return;
        }
        self.close_content_editor();
        self.set_content_focus(
            self.content_focus_target(id, hit_node),
            FocusSource::Pointer,
        );
        if let Some(window) = &self.window {
            window.set_ime_allowed(false);
        }
        // A press on rendered text starts a native selection gesture. The
        // click (including link activation) is deferred to release so a drag
        // can select text instead of navigating.
        if let Some(gesture) = self.begin_page_selection_press(id) {
            // The scene hit is a text node, which is deeper than the geometry
            // hit used for controls; an inline link often has no box geometry
            // of its own, so focus and the deferred click must use it.
            if let Some(target) = gesture.target {
                self.set_content_active(Some(target));
                self.set_content_focus(
                    self.content_focus_target(id, Some(target)),
                    FocusSource::Pointer,
                );
            }
            self.page_gesture = Some(gesture);
            self.repaint_page_selection();
            return;
        }
        self.clear_page_selection_for(id);
        if self.native_primary_press.is_none() {
            self.perform_content_click(id, hit_node);
        }
        self.repaint_chrome();
    }

    /// Starts a per-tab page selection gesture when the press is on text.
    /// Returns `None` for blank areas and non-text content so the ordinary
    /// click path keeps its existing press-time behavior.
    fn begin_page_selection_press(&mut self, id: TabId) -> Option<PageGesture> {
        let point = self.content_cursor()?;
        let scale = self.page_scale(id);
        let shift = self.modifiers.shift_key();
        let (pressed_at, pressed_cursor, pressed_scale) = self.native_primary_press.map_or(
            (
                Instant::now().duration_since(self.started_at),
                self.cursor,
                scale,
            ),
            |press| (press.pressed_at, press.physical, press.scale),
        );
        let double_click = !shift
            && self
                .content_clicks
                .register(pressed_at, pressed_cursor, pressed_scale);
        let mode = if double_click {
            PointerDownMode::SelectWord
        } else if shift {
            PointerDownMode::Extend
        } else {
            PointerDownMode::Replace
        };
        let fonts = self.fonts.as_ref();
        let target = self.pages.get_mut(&id).and_then(|page| {
            page.begin_page_selection(
                fonts,
                PhysicalPoint {
                    x: point.x,
                    y: point.y,
                },
                mode,
            )
            .ok()
            .flatten()
        })?;
        Some(PageGesture {
            tab: id,
            target: Some(target),
            press: self.cursor,
            dragged: false,
            activate_on_release: !double_click && !shift,
        })
    }

    /// Moves the active page selection focus to the pointer. Returns whether
    /// the selection range actually changed.
    fn extend_page_selection(&mut self, tab: TabId) -> bool {
        let Some(point) = self.content_cursor() else {
            return false;
        };
        let fonts = self.fonts.as_ref();
        self.pages.get_mut(&tab).is_some_and(|page| {
            page.drag_page_selection(
                fonts,
                PhysicalPoint {
                    x: point.x,
                    y: point.y,
                },
            )
            .unwrap_or(false)
        })
    }

    /// Completes a page selection gesture and, for an un-dragged click, runs
    /// the click that was deferred at press time.
    fn finish_page_gesture(&mut self, gesture: PageGesture) {
        let Some(point) = self.content_cursor() else {
            self.page_gesture = None;
            return;
        };
        let dragged = self
            .pages
            .get(&gesture.tab)
            .is_some_and(|page| page.page_selection.is_dragged());
        let base_url = self
            .pages
            .get(&gesture.tab)
            .map(|page| page.navigation.committed().target.history_url());
        let fonts = self.fonts.as_ref();
        if let Some(base_url) = base_url
            && let Some(page) = self.pages.get_mut(&gesture.tab)
        {
            let _ = page.finish_page_selection(
                fonts,
                PhysicalPoint {
                    x: point.x,
                    y: point.y,
                },
                &base_url,
            );
        }
        if !dragged && gesture.activate_on_release && self.native_primary_press.is_none() {
            self.perform_content_click(gesture.tab, gesture.target);
        }
        self.repaint_page_selection();
    }

    /// Dispatches the trusted `click` for `hit_node` and then runs the submit
    /// and navigation default actions it left enabled.
    fn perform_content_click(&mut self, id: TabId, hit_node: Option<render_core::dom::NodeId>) {
        // Non-native embedding/test gesture path retains its existing behavior.
        // Native clicks use the watched-event continuation instead.
        let mut default_allowed = true;
        let click_task =
            hit_node.and_then(|node| self.pages.get_mut(&id)?.page.queue_click(node).ok());
        if let Some(task) = click_task
            && let Some(page) = self.pages.get_mut(&id)
        {
            let (_, defaults) = page.run_page_turns();
            default_allowed = defaults.get(&task).copied().unwrap_or(true);
            self.drain_script_navigations(id);
            self.sync_page_title(id);
        }
        let submit_allowed = if default_allowed {
            let form = hit_node.and_then(|node| {
                let page = self.pages.get(&id)?;
                content_interaction::submit_form_for_node(page.page.document().dom(), node)
            });
            form.is_none_or(|form| {
                let task = self
                    .pages
                    .get_mut(&id)
                    .and_then(|page| page.page.queue_submit_event(form).ok());
                let allowed = task.is_none_or(|task| {
                    self.pages.get_mut(&id).is_some_and(|page| {
                        let (_, defaults) = page.run_page_turns();
                        defaults.get(&task).copied().unwrap_or(true)
                    })
                });
                self.drain_script_navigations(id);
                allowed
            })
        } else {
            false
        };
        self.perform_content_click_defaults(id, hit_node, submit_allowed);
    }

    fn perform_content_click_defaults(
        &mut self,
        id: TabId,
        hit_node: Option<render_core::dom::NodeId>,
        submit_allowed: bool,
    ) {
        // Recompute the target after click/submit listeners ran: handlers are
        // allowed to update the live input value or form action. A submit
        // intent with no associated form falls back to the page's unique
        // unrendered form, so first mirror the typed text into that form's
        // query control (the script-driven replacement for `submit`).
        if submit_allowed
            && let Some(node) = hit_node
            && let Some(page) = self.pages.get(&id)
            && let Some((url, blank)) = page_commands::link_destination(
                page.page.document().dom(),
                node,
                &page.navigation.committed().target.history_url(),
            )
        {
            if blank && matches!(url.scheme(), "http" | "https") {
                self.open_web_tab(url);
            } else {
                self.perform_content_navigation(id, Some(ContentNavigation::Get(url)));
            }
            return;
        }
        let rendered = self.content_node_rendered(id);
        if submit_allowed
            && let Some(hit_node) = hit_node
            && let Some(page) = self.pages.get_mut(&id)
        {
            let geometry = page.geometry.clone();
            content_interaction::sync_formless_submit_value(
                page.page.document_mut().dom_mut(),
                &geometry,
                hit_node,
                &rendered,
            );
        }
        let navigation = submit_allowed
            .then_some(hit_node)
            .flatten()
            .and_then(|hit_node| {
                let page = self.pages.get(&id)?;
                content_interaction::content_navigation(
                    page.page.document().dom(),
                    hit_node,
                    &page.navigation.committed().target.history_url(),
                    &rendered,
                )
            });
        self.perform_content_navigation(id, navigation);
    }

    fn press_settings_control(
        &mut self,
        id: TabId,
        hit_node: Option<render_core::dom::NodeId>,
    ) -> bool {
        let Some(action) = self.settings_action(id, hit_node) else {
            return false;
        };
        // The save action rebuilds the settings document. Close the page text
        // editor first so it cannot keep a stale node id for the replaced
        // proxy field.
        self.close_content_editor();
        match action {
            SettingsAction::ClearHttpCache => self.clear_http_cache(),
            SettingsAction::SaveHttpProxy => self.save_http_proxy_setting(id),
        }
        self.set_content_focus(
            self.content_focus_target(id, hit_node),
            FocusSource::Pointer,
        );
        self.repaint_chrome();
        true
    }

    /// The privileged action under `hit_node`, if the tab shows the trusted
    /// settings document. The walk covers an inner span inside a control as
    /// well as the control itself.
    pub(super) fn settings_action(
        &self,
        id: TabId,
        hit_node: Option<render_core::dom::NodeId>,
    ) -> Option<SettingsAction> {
        let mut node = hit_node?;
        let page = self.pages.get(&id)?;
        if page.navigation.committed().target != NavigationTarget::Settings {
            return None;
        }
        let dom = page.page.document().dom();
        loop {
            let element_id = dom.attribute(node, "id").ok().flatten();
            let action = dom.attribute(node, "data-render-action").ok().flatten();
            if is_trusted_clear_http_cache_action(true, element_id, action) {
                return Some(SettingsAction::ClearHttpCache);
            }
            if is_trusted_save_http_proxy_action(true, element_id, action) {
                return Some(SettingsAction::SaveHttpProxy);
            }
            node = dom.parent(node)?;
        }
    }

    /// Reads the proxy field from the trusted settings document.
    fn settings_proxy_input(&self, id: TabId) -> Option<String> {
        let page = self.pages.get(&id)?;
        let dom = page.page.document().dom();
        let mut stack = vec![dom.document()];
        while let Some(node) = stack.pop() {
            if dom.attribute(node, "id").ok().flatten() == Some(HTTP_PROXY_INPUT_ID) {
                return self.content_text_input_value(id, node);
            }
            stack.extend(dom.children(node).unwrap_or_default().iter().rev().copied());
        }
        None
    }

    /// Applies the field's proxy address to the live transport and persists the
    /// choice. An empty field means an explicit direct connection.
    pub(super) fn save_http_proxy_setting(&mut self, id: TabId) {
        let input = self.settings_proxy_input(id).unwrap_or_default();
        let trimmed = input.trim();
        let result = if trimmed.is_empty() {
            Ok(None)
        } else {
            HttpProxyConfig::parse(trimmed).map(Some)
        };
        match result {
            Ok(config) => {
                let address = config.as_ref().map(|config| config.address().to_owned());
                self.network.set_http_proxy(config);
                let saved = self.proxy.save(address.as_deref());
                self.proxy_ui = ProxyUiState::saved(address);
                if let Err(error) = saved {
                    eprintln!("render-browser proxy setting not saved: {error}");
                    if let Some(feedback) = self.proxy_ui.feedback.as_mut() {
                        feedback.kind = ProxyFeedbackKind::Error;
                        feedback.message = format!("代理已应用，但无法保存到配置目录：{error}");
                    }
                }
            }
            Err(error) => {
                eprintln!("render-browser rejected proxy address: {error}");
                let mut state = ProxyUiState::invalid(input, proxy_error_message(&error));
                // The previous proxy (if any) stays in effect after a rejected
                // save, so keep showing it as the active choice.
                state.address.clone_from(&self.proxy_ui.address);
                state.direct = self.proxy_ui.direct;
                self.proxy_ui = state;
            }
        }
        self.refresh_settings_pages();
    }

    pub(super) fn clear_http_cache(&mut self) {
        if self.cache_clear_state.is_busy() {
            return;
        }
        let result = self.http_cache.clear();
        let memory_entries = result.memory_entries;
        let memory_bytes = result.memory_bytes;
        if let Some(worker) = self.disk_cache.as_ref() {
            match worker.clear() {
                Ok(operation) => {
                    self.pending_disk_clear = Some(operation);
                    self.cache_clear_state = CacheClearUiState::ClearingDisk {
                        memory_entries,
                        memory_bytes,
                    };
                }
                Err(error) => {
                    eprintln!("render-browser could not clear disk cache: {error}");
                    self.cache_clear_state = CacheClearUiState::DiskClearFailed {
                        memory_entries,
                        memory_bytes,
                    };
                }
            }
        } else {
            self.cache_clear_state = CacheClearUiState::Cleared {
                memory_entries,
                memory_bytes,
            };
        }
        self.refresh_settings_pages();
    }

    pub(super) fn poll_disk_cache(&mut self) {
        let events = {
            let Some(worker) = self.disk_cache.as_ref() else {
                return;
            };
            let mut events = Vec::new();
            while let Ok(event) = worker.poll() {
                events.push(event);
            }
            events
        };
        let mut refresh_settings = false;
        for event in events {
            match event {
                DiskCacheEvent::Ready { result: Err(error) } => {
                    eprintln!("render-browser disk cache disabled: {error}");
                    self.disk_cache = None;
                    if self.pending_disk_clear.take().is_some() {
                        self.cache_clear_state = CacheClearUiState::DiskClearFailed {
                            memory_entries: 0,
                            memory_bytes: 0,
                        };
                        refresh_settings = true;
                    }
                }
                DiskCacheEvent::ClearFinished { id, result } => {
                    if self.pending_disk_clear != Some(id) {
                        continue;
                    }
                    self.pending_disk_clear = None;
                    let (memory_entries, memory_bytes) = match self.cache_clear_state {
                        CacheClearUiState::ClearingDisk {
                            memory_entries,
                            memory_bytes,
                        } => (memory_entries, memory_bytes),
                        _ => (0, 0),
                    };
                    self.cache_clear_state = match result {
                        Ok(_) => CacheClearUiState::Cleared {
                            memory_entries,
                            memory_bytes,
                        },
                        Err(error) => {
                            eprintln!("render-browser disk cache cleanup failed: {error}");
                            CacheClearUiState::DiskClearFailed {
                                memory_entries,
                                memory_bytes,
                            }
                        }
                    };
                    refresh_settings = true;
                }
                DiskCacheEvent::Ready { result: Ok(_) }
                | DiskCacheEvent::Read { .. }
                | DiskCacheEvent::Write { .. }
                | DiskCacheEvent::ClearStarted { .. } => {}
            }
        }
        if refresh_settings {
            self.refresh_settings_pages();
        }
    }

    pub(super) fn refresh_settings_pages(&mut self) {
        let settings_tabs = self
            .pages
            .iter()
            .filter_map(|(id, page)| {
                (page.navigation.committed().target == NavigationTarget::Settings).then_some(*id)
            })
            .collect::<Vec<_>>();
        for id in settings_tabs {
            self.install_source(
                id,
                settings_source(self.cache_clear_state, &self.proxy_ui),
                false,
            );
        }
    }

    pub(super) fn content_text_input_value(
        &self,
        tab: TabId,
        node: render_core::dom::NodeId,
    ) -> Option<String> {
        let dom = self.pages.get(&tab)?.page.document().dom();
        content_text_input_value(dom, node)
    }

    pub(super) fn content_wrapper_control(
        &self,
        tab: TabId,
        node: render_core::dom::NodeId,
    ) -> Option<render_core::dom::NodeId> {
        let page = self.pages.get(&tab)?;
        content_wrapper_control(page.page.document().dom(), &page.geometry, node)
    }

    /// Whether a DOM node produced a laid-out box this frame. Unrendered
    /// (for example `display:none`) nodes have no geometry entry.
    pub(super) fn content_node_rendered(
        &self,
        tab: TabId,
    ) -> impl Fn(render_core::dom::NodeId) -> bool + use<> {
        let geometry = self
            .pages
            .get(&tab)
            .map(|page| page.geometry.clone())
            .unwrap_or_default();
        move |node: render_core::dom::NodeId| geometry.contains_key(&node.as_u64())
    }

    pub(super) fn content_editable_node(
        &self,
        tab: TabId,
        node: render_core::dom::NodeId,
    ) -> Option<render_core::dom::NodeId> {
        let page = self.pages.get(&tab)?;
        let dom = page.page.document().dom();
        let mut candidate = Some(node);
        while let Some(current) = candidate {
            if self.content_text_input_value(tab, current).is_some() {
                return Some(current);
            }
            candidate = dom.parent(current);
        }
        None
    }

    /// Whether the open content control is a textarea.
    fn content_editor_is_multiline(&self) -> bool {
        self.content_editor.as_ref().is_some_and(|content| {
            self.pages.get(&content.tab).is_some_and(|page| {
                content_interaction::is_multiline_text_control(
                    page.page.document().dom(),
                    content.node,
                )
            })
        })
    }

    /// Enter in a textarea: the keydown still reaches the page, and a line break
    /// is inserted unless the page cancelled the key. The editor stays open.
    fn insert_content_line_break(&mut self) {
        let Some((tab, node)) = self
            .content_editor
            .as_ref()
            .map(|content| (content.tab, content.node))
        else {
            return;
        };
        let key_task = self
            .pages
            .get_mut(&tab)
            .and_then(|page| page.page.queue_keydown_at(node, "Enter").ok());
        let key_allowed = key_task.is_none_or(|task| {
            self.pages.get_mut(&tab).is_some_and(|page| {
                let (_, defaults) = page.run_page_turns();
                defaults.get(&task).copied().unwrap_or(true)
            })
        });
        self.drain_script_navigations(tab);
        if key_allowed && let Some(content) = self.content_editor.as_mut() {
            content.editor.insert_line_break();
            self.sync_content_editor();
        }
        self.repaint_chrome();
    }

    pub(super) fn sync_content_editor(&mut self) {
        let Some(content) = self.content_editor.as_ref() else {
            return;
        };
        let tab = content.tab;
        let node = content.node;
        let value = content.editor.text().to_owned();
        if self.content_text_input_value(tab, node).as_deref() == Some(value.as_str()) {
            return;
        }
        if let Some(page) = self.pages.get_mut(&tab) {
            let _ = content_interaction::set_content_text_value(
                page.page.document_mut().dom_mut(),
                node,
                &value,
            );
            let _ = page.page.queue_input_event(node);
            page.run_page_turns();
            self.drain_script_navigations(tab);
            self.sync_page_title(tab);
        }
        // The committed value mutation lands before `run_page_turns` captures
        // its revision baseline, so the turn outcome cannot report this change;
        // repaint unconditionally so typed text stays visible even when no
        // page script reacted to the `input` event.
        self.schedule_page_render_for_tab(tab);
    }

    /// Writes the focused control's visible text (committed text plus any live
    /// IME composition) into the DOM without firing an `input` event, then
    /// repaints. Composition updates are display-only until the IME commits.
    pub(super) fn sync_content_editor_display(&mut self) {
        let Some(content) = self.content_editor.as_ref() else {
            return;
        };
        let tab = content.tab;
        let node = content.node;
        let mut display = content.editor.text().to_owned();
        display.push_str(content.editor.preedit());
        if self.content_text_input_value(tab, node).as_deref() == Some(display.as_str()) {
            return;
        }
        if let Some(page) = self.pages.get_mut(&tab) {
            let _ = content_interaction::set_content_text_value(
                page.page.document_mut().dom_mut(),
                node,
                &display,
            );
        }
        self.schedule_page_render_for_tab(tab);
    }

    /// The pointer icon for the current hit target, including the pointer over
    /// a navigable page element and the default over the scrollbar overlay.
    pub(super) fn hover_cursor_icon(&self) -> CursorIcon {
        match self.hot {
            HitTarget::AddressBar => CursorIcon::Text,
            HitTarget::Content if self.scrollbar_hot || self.scrollbar_drag.is_some() => {
                CursorIcon::Default
            }
            HitTarget::Content => self
                .content_node_at_cursor()
                .and_then(|node| {
                    let page = self.pages.get(&self.tabs.active_id())?;
                    content_interaction::content_navigation(
                        page.page.document().dom(),
                        node,
                        &page.navigation.committed().target.history_url(),
                        &|node| page.geometry.contains_key(&node.as_u64()),
                    )
                })
                .map_or(CursorIcon::Default, |_| CursorIcon::Pointer),
            // Native chrome uses the arrow over every titlebar/toolbar
            // control; a hand cursor is a page-link affordance, not an app
            // button affordance on macOS and Windows.
            HitTarget::NewTab
            | HitTarget::Toolbar(_)
            | HitTarget::WindowControl(_)
            | HitTarget::Tab(_)
            | HitTarget::CloseTab(_)
            | HitTarget::TitleBar
            | HitTarget::Chrome => CursorIcon::Default,
        }
    }

    /// The node `:hover` should name at the current pointer position.
    ///
    /// Chrome and the scrollbar overlay cover the page, so hovering either of
    /// them clears the page's hover chain. Paint order decides the element
    /// under the pointer; geometry is the fallback for boxes whose paint item
    /// only exposed an ancestor background.
    fn content_hover_target(&self) -> Option<render_core::dom::NodeId> {
        if self.hot != HitTarget::Content || self.scrollbar_hot || self.scrollbar_drag.is_some() {
            return None;
        }
        self.content_hover_node_at_cursor()
    }

    /// The pointer in page CSS coordinates, with the native chrome row removed.
    ///
    /// Window input arrives in physical pixels; every value in the page's
    /// display list and element geometry is CSS. Converting once here keeps
    /// hit testing independent of the device ratio.
    pub(super) fn content_cursor(&self) -> Option<Point> {
        if self.active_preview_visible() {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let scale = self.page_scale(self.tabs.active_id());
        Some(Point {
            x: self.cursor.x / scale,
            y: (self.cursor.y - layout.chrome_height as f32) / scale,
        })
    }

    fn content_hover_node_at_cursor(&self) -> Option<render_core::dom::NodeId> {
        let id = self.tabs.active_id();
        let page = self.pages.get(&id)?;
        let content_cursor = self.content_cursor()?;
        let display_hit = page.display_list.as_ref().and_then(|display_list| {
            if !page.nested_hit_clips.is_empty() {
                return render_core::paint::hit_test_scoped_display_list(
                    display_list,
                    PhysicalPoint {
                        x: content_cursor.x,
                        y: content_cursor.y,
                    },
                    PhysicalPoint {
                        x: 0.0,
                        y: page.scroll.offset_y(),
                    },
                );
            }
            content_interaction::hit_test_content_regions(
                display_list
                    .items()
                    .iter()
                    .map(|item| content_interaction::ContentHitRegion {
                        bounds: item.bounds,
                        source: item.source,
                        coordinate_space: item.coordinate_space,
                        hit_testable: content_interaction::is_content_hit_command(&item.command),
                    }),
                content_cursor,
                0,
                PhysicalPoint {
                    x: 0.0,
                    y: page.scroll.offset_y(),
                },
            )
        });
        let point = PhysicalPoint {
            x: content_cursor.x,
            y: content_cursor.y + page.scroll.offset_y(),
        };
        let dom = page.page.document().dom();
        // A transparent child can provide the hit box even when the only
        // paint here is its ancestor's background. Never cross a sibling overlay.
        let mut hit = display_hit;
        let mut smallest = None;
        for (raw, rect) in page.boxes_at(point) {
            let node = render_core::dom::NodeId::from_u64(raw);
            if let Some(cover) = display_hit
                && (cover == node || !dom.is_shadow_including_inclusive_ancestor(cover, node))
            {
                continue;
            }
            let key = (rect.width * rect.height, raw);
            if smallest.is_none_or(|old| key < old) {
                smallest = Some(key);
                hit = Some(node);
            }
        }
        hit
    }

    /// The focusable element a press on `node` focuses, searching from the hit
    /// node towards the root as browsers do for a click on a child of a control.
    fn content_focus_target(
        &self,
        id: TabId,
        node: Option<render_core::dom::NodeId>,
    ) -> Option<render_core::dom::NodeId> {
        let page = self.pages.get(&id)?;
        let dom = page.page.document().dom();
        let mut current = node;
        while let Some(candidate) = current {
            if dom.is_focusable_area(candidate) {
                return Some(candidate);
            }
            current = dom.parent(candidate);
        }
        None
    }

    pub(super) fn content_node_at_cursor(&self) -> Option<render_core::dom::NodeId> {
        let id = self.tabs.active_id();
        let page = self.pages.get(&id)?;
        let content_cursor = self.content_cursor()?;
        let point = PhysicalPoint {
            x: content_cursor.x,
            y: content_cursor.y + page.scroll.offset_y(),
        };
        let dom = page.page.document().dom();
        let candidates = page.boxes_at(point).filter_map(|(raw, rect)| {
            let node = render_core::dom::NodeId::from_u64(raw);
            let editable = content_interaction::is_text_control(dom, node);
            (editable
                || render_core::interaction::activation_plan(dom, node).is_some()
                || content_interaction::is_clickable_wrapper(dom, node))
            .then_some((!editable, rect.width * rect.height, node))
        });
        let display_hit = page.display_list.as_ref().and_then(|display_list| {
            if !page.nested_hit_clips.is_empty() {
                return render_core::paint::hit_test_scoped_display_list(
                    display_list,
                    PhysicalPoint {
                        x: content_cursor.x,
                        y: content_cursor.y,
                    },
                    PhysicalPoint {
                        x: 0.0,
                        y: page.scroll.offset_y(),
                    },
                );
            }
            content_interaction::hit_test_content_regions(
                display_list
                    .items()
                    .iter()
                    .map(|item| content_interaction::ContentHitRegion {
                        bounds: item.bounds,
                        source: item.source,
                        coordinate_space: item.coordinate_space,
                        hit_testable: content_interaction::is_content_hit_command(&item.command),
                    }),
                content_cursor,
                0,
                PhysicalPoint {
                    x: 0.0,
                    y: page.scroll.offset_y(),
                },
            )
        });
        let geometry_hit = candidates
            .filter(|(_, _, node)| {
                display_hit.is_none_or(|painted| {
                    dom.is_shadow_including_inclusive_ancestor(painted, *node)
                        || dom.is_shadow_including_inclusive_ancestor(*node, painted)
                })
            })
            .min_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then(a.2.cmp(&b.2))
            });
        if let Some((non_editable, _, node)) = geometry_hit
            && (!non_editable
                || display_hit.is_none_or(|p| dom.is_shadow_including_inclusive_ancestor(p, node)))
        {
            return Some(node);
        }
        display_hit
    }

    /// Map a page-control click to the nearest UTF-8 boundary. The text child
    /// generated for an input is present in the display list with the same
    /// glyph origin and font size used by rasterization; empty/stale frames
    /// fall back to the control's computed border and padding.
    pub(super) fn content_index_at_x(
        &self,
        tab: TabId,
        node: render_core::dom::NodeId,
        x: f32,
    ) -> usize {
        let Some(page) = self.pages.get(&tab) else {
            return 0;
        };
        let Some(value) = content_text_input_value(page.page.document().dom(), node) else {
            return 0;
        };
        let Some(rect) = page.geometry.get(&node.as_u64()) else {
            return value.len();
        };
        // The pointer arrives in physical pixels; glyph origins and advances
        // from the display list are CSS.
        let x = x / self.page_scale(tab);
        let mut base_x = rect.x + 1.0 + 4.0;
        let mut font_size = 16.0;
        let mut has_glyph_run = false;
        if let Some(display_list) = page.display_list.as_ref() {
            for item in display_list.items() {
                if item.source != Some(node) {
                    continue;
                }
                if let DisplayCommand::GlyphRun(run) = &item.command {
                    has_glyph_run = true;
                    font_size = run.font_size.max(1.0);
                    if let Some(first) = run.glyphs.first() {
                        base_x = first.position.x;
                    }
                    break;
                }
            }
        }
        if !has_glyph_run && let Some(style) = page.computed_styles.get(&node) {
            let border = style
                .get("border-left-width")
                .and_then(|value| parse_css_pixels(value.css_text()))
                .unwrap_or(1.0);
            let padding = style
                .get("padding-left")
                .and_then(|value| parse_css_pixels(value.css_text()))
                .unwrap_or(4.0);
            base_x = rect.x + border.max(0.0) + padding.max(0.0);
            font_size = style
                .get("font-size")
                .and_then(|value| parse_css_pixels(value.css_text()))
                .unwrap_or(font_size)
                .max(1.0);
        }
        let target = (x - base_x).max(0.0);
        let mut previous = 0.0;
        for (index, character) in value.char_indices() {
            let end = index + character.len_utf8();
            let width = self.fonts.measure(&value[index..end], font_size);
            if target < previous + width * 0.5 {
                return index;
            }
            previous += width;
        }
        value.len()
    }

    pub(super) fn handle_context_menu_press(&mut self) {
        self.dismiss_popup();
        self.frame_damage.mark_full();
        let Some((target, scale)) = self
            .layout
            .as_ref()
            .map(|layout| (layout.hit_test(self.cursor), layout.scale))
        else {
            return;
        };
        self.address_selecting = false;
        if target == HitTarget::AddressBar {
            self.editor.set_focused(true);
            if let Some(window) = &self.window {
                window.set_ime_allowed(true);
            }
            let paste_available = self.clipboard.read_text().is_some();
            self.address_menu = Some(AddressContextMenu::new(
                self.cursor,
                self.frame_size.width,
                self.frame_size.height,
                scale,
                &self.editor,
                paste_available,
            ));
        } else {
            self.address_menu = None;
            if target == HitTarget::Content && !self.scrollbar_hot {
                self.request_page_menu();
                return;
            }
        }
        self.repaint_chrome();
    }

    pub(super) fn handle_window_action(
        &mut self,
        event_loop: &ActiveEventLoop,
        action: WindowAction,
    ) {
        match action {
            WindowAction::Minimize => {
                if let Some(window) = &self.window {
                    window.set_minimized(true);
                }
            }
            WindowAction::ToggleMaximize => {
                if let Some(window) = &self.window {
                    window.set_maximized(!window.is_maximized());
                }
                self.repaint_chrome();
            }
            WindowAction::Close => event_loop.exit(),
        }
    }

    /// Do not send web events to native chrome, its popup menu, or a
    /// chrome-originated drag which happens to cross the content area.
    fn content_pointer_eligible(&self) -> bool {
        !self.active_preview_visible()
            && self.hot == HitTarget::Content
            && !self.scrollbar_hot
            && !self
                .active_scrollbar_geometry()
                .is_some_and(|g| g.track.contains(self.cursor))
            && self.scrollbar_drag.is_none()
            && !self.address_selecting
            && self.address_menu.is_none()
            && self.popup.is_none()
            && self.drag.is_none()
            && self.pressed.is_none()
            && (!self.left_pointer_down || self.primary_press_on_content)
    }

    pub(super) fn handle_other_pointer_button(&mut self, button: MouseButton, state: ElementState) {
        if self.popup.is_some() || self.address_menu.is_some() {
            if state == ElementState::Pressed {
                self.address_menu = None;
                self.dismiss_popup();
                self.repaint_popup();
            }
            return;
        }
        let previous_page_press = self.native_mouse_document.is_some()
            && self.native_mouse_document == self.native_origin();
        let before = self.native_buttons();
        self.update_other_pointer_button(button, state);
        let button_number = match button {
            MouseButton::Right => Some(2),
            MouseButton::Middle => Some(1),
            MouseButton::Back => Some(3),
            MouseButton::Forward => Some(4),
            _ => None,
        };
        if let Some(button) = button_number {
            self.dispatch_native_button_transition(button, before);
        }
        if button == MouseButton::Right
            && state == ElementState::Released
            && before & 2 != 0
            && self.native_buttons() == 0
            && (self.hot != HitTarget::Content || previous_page_press)
        {
            self.handle_context_menu_press();
        }
    }

    pub(super) fn update_other_pointer_button(&mut self, button: MouseButton, state: ElementState) {
        let mask = match button {
            MouseButton::Right => 2,
            MouseButton::Middle => 4,
            MouseButton::Back => 8,
            MouseButton::Forward => 16,
            _ => return,
        };
        if state == ElementState::Pressed {
            self.other_pointer_buttons |= mask;
        } else {
            self.other_pointer_buttons &= !mask;
        }
    }

    /// A mouse event targets an element, not a glyph text node. Use the same
    /// committed paint/geometry hit as native hover; never turn the parent
    /// iframe's painted image into an event dispatched in its outer document.
    fn content_pointer_target(&self) -> Option<render_core::dom::NodeId> {
        let page = self.pages.get(&self.tabs.active_id())?;
        if !page.has_accepted_raster() && page.display_list.is_none() {
            return None;
        }
        let dom = page.page.document().dom();
        let mut target = self.content_hover_node_at_cursor().or_else(|| {
            dom.children(dom.document())?.iter().copied().find(|node| {
                matches!(
                    dom.node(*node).map(render_core::dom::Node::kind),
                    Some(render_core::dom::NodeKind::Element(_))
                )
            })
        })?;
        loop {
            match dom.node(target)?.kind() {
                render_core::dom::NodeKind::Element(element) => {
                    if element.local_name.eq_ignore_ascii_case("iframe")
                        || !dom.is_connected(target)
                        || dom.root_node(target, true) != dom.document()
                    {
                        return None;
                    }
                    return Some(target);
                }
                _ => target = dom.parent(target)?,
            }
        }
    }

    /// Queue the primary mouse's actual movement in the DOM user-interaction
    /// task source. CSSOM View coordinates are CSS pixels (the native chrome
    /// is outside the page viewport); a stationary wheel scroll is not a
    /// mouse movement. Pointer Events 3 §4.1.1 and §11 order the pointer event
    /// before the compatibility mouse event.
    #[allow(
        clippy::too_many_lines,
        reason = "coordinate conversion and the paired event dictionary stay together"
    )]
    fn queue_content_pointer_move(&mut self, previous: Point, previously_over_content: bool) {
        if !self.content_pointer_eligible()
            || (self.native_buttons() != 0 && self.native_mouse_document != self.native_origin())
            || (previously_over_content
                && previous.x.to_bits() == self.cursor.x.to_bits()
                && previous.y.to_bits() == self.cursor.y.to_bits())
        {
            return;
        }
        let Some(target) = self.content_pointer_target() else {
            return;
        };
        let id = self.tabs.active_id();
        let scale = self.page_scale(id);
        let movement = if previously_over_content {
            Point {
                x: (self.cursor.x - previous.x) / scale,
                y: (self.cursor.y - previous.y) / scale,
            }
        } else {
            Point::default()
        };
        let buttons = self.native_buttons();
        let mouse_button = if buttons & 1 != 0 {
            0.0
        } else if buttons & 2 != 0 {
            2.0
        } else if buttons & 4 != 0 {
            1.0
        } else if buttons & 8 != 0 {
            3.0
        } else if buttons & 16 != 0 {
            4.0
        } else {
            0.0
        };
        // Compute hit-fragment offsets and native window position once for
        // the hot motion pair, not separately for each compatibility event.
        let Some(common) = self.native_mouse_properties(target, movement, 0.0) else {
            return;
        };
        let pending = self.native_input.pending();
        let mouse = (pending || !self.suppress_compat_mouse).then(|| {
            Self::native_mouse_event_from_properties(
                target,
                "mousemove",
                mouse_button,
                false,
                buttons,
                common.clone(),
            )
        });
        let pointer = Self::native_mouse_event_from_properties(
            target,
            "pointermove",
            -1.0,
            true,
            buttons,
            common,
        );
        if pending {
            if let Some(origin) = self.native_origin() {
                self.enqueue_native_work(
                    Work {
                        origin,
                        phase: Phase::Motion,
                        event: Some(pointer),
                        mouse,
                        completion: Completion::None,
                    },
                    0,
                );
            }
            return;
        }
        if let Some(page) = self.pages.get_mut(&id) {
            let _ = page.page.queue_dom_event(pointer);
            if let Some(mouse) = mouse {
                let _ = page.page.queue_dom_event(mouse);
            }
        }
    }

    pub(super) fn native_buttons(&self) -> u16 {
        self.other_pointer_buttons | u16::from(self.left_pointer_down)
    }

    fn native_mouse_event(
        &self,
        target: render_core::dom::NodeId,
        event_type: &str,
        button: f32,
        movement: Point,
        detail: f32,
        pointer: bool,
    ) -> Option<PageDomEvent> {
        Some(Self::native_mouse_event_from_properties(
            target,
            event_type,
            button,
            pointer,
            self.native_buttons(),
            self.native_mouse_properties(target, movement, detail)?,
        ))
    }

    fn native_mouse_properties(
        &self,
        target: render_core::dom::NodeId,
        movement: Point,
        detail: f32,
    ) -> Option<Vec<(String, JsValue)>> {
        let client = self.content_cursor()?;
        let id = self.tabs.active_id();
        let scale = self
            .layout
            .as_ref()
            .map_or(1.0, |layout| layout.scale)
            .max(f32::EPSILON);
        let page = self.pages.get(&id)?;
        let page_point = Point {
            x: client.x,
            y: client.y + page.scroll.offset_y(),
        };
        // Wayland can intentionally withhold global window position. Use
        // zero there rather than claiming the client origin is the screen.
        let screen = self
            .window
            .as_ref()
            .and_then(|window| window.inner_position().ok())
            .map_or(Point::default(), |origin| Point {
                x: (origin.x as f32 + self.cursor.x) / scale,
                y: (origin.y as f32 + self.cursor.y) / scale,
            });
        let buttons = self.native_buttons();
        let number = |name: &str, value: f32| (name.to_owned(), JsValue::Number(f64::from(value)));
        let boolean = |name: &str, value: bool| (name.to_owned(), JsValue::Boolean(value));
        let mut common = vec![
            number("clientX", client.x),
            number("clientY", client.y),
            number("x", client.x),
            number("y", client.y),
            number("pageX", page_point.x),
            number("pageY", page_point.y),
            number("screenX", screen.x),
            number("screenY", screen.y),
            number("movementX", movement.x),
            number("movementY", movement.y),
            number("detail", detail),
            number("buttons", f32::from(buttons)),
            boolean("ctrlKey", self.modifiers.control_key()),
            boolean("shiftKey", self.modifiers.shift_key()),
            boolean("altKey", self.modifiers.alt_key()),
            boolean("metaKey", self.modifiers.super_key()),
            ("relatedTarget".to_owned(), JsValue::Null),
        ];
        // Ordinary untransformed document-space boxes have a real padding
        // edge in the committed layout. Do not fabricate local offsets for
        // fixed/sticky/transform scopes whose hit-test geometry still lacks
        // the required inverse transform.
        let dom = page.page.document().dom();
        let mut ancestor = Some(target);
        let mut document_space = true;
        while let Some(node) = ancestor {
            if page.computed_styles.get(&node).is_some_and(|style| {
                style
                    .get("position")
                    .is_some_and(|value| matches!(value.css_text(), "fixed" | "sticky"))
                    || style
                        .get("transform")
                        .is_some_and(|value| value.css_text() != "none")
            }) {
                document_space = false;
                break;
            }
            ancestor = dom.parent(node).or_else(|| dom.shadow_host(node));
        }
        if document_space
            && let Some(rect) = page.fragments.as_ref().and_then(|fragments| {
                fragments.iter().find_map(|fragment| {
                    if fragment.source != Some(target) {
                        return None;
                    }
                    match &fragment.kind {
                        render_core::layout::FragmentKind::Box(geometry) => {
                            Some(geometry.padding_rect())
                        }
                        render_core::layout::FragmentKind::Text(_) => None,
                    }
                })
            })
        {
            common.push(number("offsetX", page_point.x - rect.origin.x));
            common.push(number("offsetY", page_point.y - rect.origin.y));
        }
        Some(common)
    }

    fn native_mouse_event_from_properties(
        target: render_core::dom::NodeId,
        event_type: &str,
        button: f32,
        pointer: bool,
        buttons: u16,
        common: Vec<(String, JsValue)>,
    ) -> PageDomEvent {
        let number = |name: &str, value: f32| (name.to_owned(), JsValue::Number(f64::from(value)));
        let boolean = |name: &str, value: bool| (name.to_owned(), JsValue::Boolean(value));
        if !pointer {
            let mut mouse = PageDomEvent::new(target, event_type)
                .bubbles(true)
                .cancelable(true)
                .composed(true);
            mouse.properties = common;
            mouse.properties.push(number("button", button));
            return mouse;
        }
        let mut pointer = PageDomEvent::new(target, event_type)
            .bubbles(true)
            .cancelable(true)
            .composed(true);
        pointer.properties = common;
        pointer.properties.extend([
            number("button", button),
            number("pointerId", 1.0),
            number("width", 1.0),
            number("height", 1.0),
            number("pressure", if buttons == 0 { 0.0 } else { 0.5 }),
            number("tangentialPressure", 0.0),
            number("tiltX", 0.0),
            number("tiltY", 0.0),
            number("twist", 0.0),
            (
                "altitudeAngle".to_owned(),
                JsValue::Number(std::f64::consts::FRAC_PI_2),
            ),
            number("azimuthAngle", 0.0),
            boolean("isPrimary", true),
            ("pointerType".to_owned(), JsValue::String("mouse".into())),
        ]);
        pointer
    }

    pub(super) fn dispatch_native_button_transition(&mut self, button: u8, before: u16) -> bool {
        self.queue_native_button_transition(button, before, Completion::None)
    }

    /// Snapshot a real transition; process pointer then compatibility event
    /// and the resulting default action in the host's ordered continuation.
    fn queue_native_button_transition(
        &mut self,
        button: u8,
        before: u16,
        completion: Completion,
    ) -> bool {
        let after = self.native_buttons();
        if before == after {
            return false;
        }
        let previous_origin = self.native_mouse_document;
        if before == 0 || after == 0 {
            self.native_mouse_document = None;
        }
        let phase = if before == 0 {
            Phase::First
        } else if after == 0 {
            Phase::Last
        } else {
            Phase::Other
        };
        let Some(origin) = self.native_origin() else {
            return false;
        };
        let target = self
            .content_pointer_eligible()
            .then(|| self.content_pointer_target())
            .flatten();
        let valid = target.is_some() && (before == 0 || previous_origin == Some(origin));
        if !valid {
            if previous_origin == Some(origin)
                && (phase == Phase::Last || matches!(completion, Completion::Release { .. }))
            {
                self.enqueue_native_work(
                    Work {
                        origin,
                        phase,
                        event: None,
                        mouse: None,
                        completion,
                    },
                    2,
                );
            }
            return false;
        }
        let target = target.expect("validated native hit");
        if before == 0 {
            self.native_mouse_document = Some(origin);
        }
        let pointer_type = match phase {
            Phase::First => "pointerdown",
            Phase::Last => "pointerup",
            _ => "pointermove",
        };
        let mouse_type = if after.count_ones() > before.count_ones() {
            "mousedown"
        } else {
            "mouseup"
        };
        let pointer = self.native_mouse_event(
            target,
            pointer_type,
            f32::from(button),
            Point::default(),
            0.0,
            true,
        );
        let click_detail = match &completion {
            Completion::Press(press) | Completion::Release { press, .. } => {
                f32::from(press.click_count)
            }
            _ => 1.0,
        };
        let mouse = self.native_mouse_event(
            target,
            mouse_type,
            f32::from(button),
            Point::default(),
            click_detail,
            false,
        );
        self.enqueue_native_work(
            Work {
                origin,
                phase,
                event: pointer,
                mouse,
                completion,
            },
            2,
        );
        true
    }

    #[allow(
        clippy::too_many_lines,
        reason = "preserve ordered native gesture, hover and event routing"
    )]
    pub(super) fn handle_cursor_move(&mut self, position: PhysicalPosition<f64>) {
        let previous_cursor = self.cursor;
        let previously_over_content = self.content_pointer_eligible();
        self.cursor = Point {
            x: finite_f32(position.x),
            y: finite_f32(position.y),
        };
        if let Some(menu) = &mut self.popup {
            if menu.list.hover(self.cursor) {
                self.repaint_popup();
            }
            return;
        }
        if let Some(menu) = &self.address_menu {
            if menu.item_at(previous_cursor) != menu.item_at(self.cursor) {
                self.repaint_popup();
            }
            return;
        }
        let Some(layout) = &self.layout else {
            return;
        };
        let previous_hot = self.hot;
        self.hot = layout.hit_test(self.cursor);
        let hot_changed = self.hot != previous_hot;
        let previous_scrollbar_hot = self.scrollbar_hot;
        self.scrollbar_hot = self.scrollbar_drag.is_none()
            && self
                .active_scrollbar_geometry()
                .is_some_and(|geometry| geometry.track.contains(self.cursor));
        let cursor_icon = self.hover_cursor_icon();
        if cursor_icon != self.cursor_icon {
            if let Some(window) = &self.window {
                window.set_cursor(cursor_icon);
            }
            self.cursor_icon = cursor_icon;
        }
        let pending_native = self.native_input.pending();
        if let Some(press) = &mut self.native_primary_press {
            let limit = PAGE_DRAG_THRESHOLD_CSS_PX * press.scale.max(f32::EPSILON);
            let dx = self.cursor.x - press.physical.x;
            let dy = self.cursor.y - press.physical.y;
            press.dragged |= dx.mul_add(dx, dy * dy) > limit * limit;
        }
        self.queue_content_pointer_move(previous_cursor, previously_over_content);
        if pending_native && self.primary_press_on_content {
            self.schedule_content_hover();
            return;
        }
        let Some(layout) = &self.layout else {
            return;
        };
        if let Some(mut gesture) = self.page_gesture
            && self.left_pointer_down
        {
            let scale = self.page_scale(gesture.tab);
            let limit = PAGE_DRAG_THRESHOLD_CSS_PX * scale;
            let dx = self.cursor.x - gesture.press.x;
            let dy = self.cursor.y - gesture.press.y;
            if !gesture.dragged && dx.mul_add(dx, dy * dy) <= limit * limit {
                // Mouse jitter inside the threshold is still a click.
                self.schedule_content_hover();
                return;
            }
            if !gesture.dragged {
                gesture.dragged = true;
                self.page_gesture = Some(gesture);
            }
            self.extend_page_selection(gesture.tab);
            self.repaint_page_selection();
            self.schedule_content_hover();
            return;
        }
        if self.address_selecting {
            let index =
                address_index_at_x(layout, &self.editor, self.cursor.x, self.fonts.as_ref());
            self.editor.extend_pointer_selection(index);
            self.repaint_chrome();
            self.schedule_content_hover();
            return;
        }
        if let Some(grab) = self.scrollbar_drag {
            if let Some(geometry) = self.active_scrollbar_geometry()
                && let Some(page) = self.pages.get(&self.tabs.active_id())
            {
                let target = scrollbar_scroll_offset(
                    &geometry,
                    self.cursor.y,
                    grab,
                    page.scroll.content_height(),
                    page.scroll.viewport_height(),
                    self.page_scale(self.tabs.active_id()),
                );
                let delta = target - page.scroll.offset_y();
                self.apply_scroll_delta(delta);
            }
            self.schedule_content_hover();
            return;
        }
        if self.content_selecting
            && self.left_pointer_down
            && let Some(content) = self.content_editor.as_ref()
        {
            let tab = content.tab;
            let node = content.node;
            let index = self.content_index_at_x(tab, node, self.cursor.x);
            if let Some(content) = self.content_editor.as_mut() {
                content.editor.extend_pointer_selection(index);
            }
            self.repaint_chrome();
            self.schedule_content_hover();
            return;
        }
        let move_intent = self.left_pointer_down.then(|| {
            self.drag
                .as_mut()
                .and_then(|drag| drag.paint_offsets(self.cursor.x, layout))
        });
        if let Some(offsets) = move_intent.flatten() {
            if let Some(drag) = self.drag.as_ref() {
                self.tab_drag_paint = Some((drag.tab(), offsets));
            }
            self.repaint_chrome();
        } else if hot_changed || previous_scrollbar_hot != self.scrollbar_hot || self.drag.is_some()
        {
            self.repaint_chrome();
        }
        self.schedule_content_hover();
    }

    fn handle_cursor_left(&mut self) {
        self.hot = HitTarget::Chrome;
        self.scrollbar_hot = false;
        self.clear_content_hover();
        self.repaint_chrome();
    }

    pub(super) fn handle_pointer_release(&mut self) {
        let before = self.native_buttons();
        // macOS may report the same release through both the device and
        // window streams. A deferred logical page release still owns its
        // selection/click; the duplicate must never run the legacy handler.
        if before & 1 == 0 && !self.primary_press_on_content {
            return;
        }
        self.left_pointer_down = false;
        if let Some(press) = self.native_primary_press.take() {
            let point = self.native_document_point();
            let click = (before & 1 != 0
                && self.native_target_live(press.origin, press.target)
                && self.content_pointer_eligible()
                && self.content_pointer_target() == Some(press.target))
            .then(|| {
                self.native_mouse_event(
                    press.target,
                    "click",
                    0.0,
                    Point::default(),
                    f32::from(press.click_count),
                    true,
                )
            })
            .flatten();
            let double_click = (click.is_some() && press.click_count == 2)
                .then(|| {
                    self.native_mouse_event(
                        press.target,
                        "dblclick",
                        0.0,
                        Point::default(),
                        2.0,
                        false,
                    )
                })
                .flatten();
            self.native_input
                .record_physical_click(press, click.is_some());
            let completion = Completion::Release {
                press,
                point,
                click,
                double_click,
            };
            self.queue_native_button_transition(0, before, completion);
            self.primary_press_on_content = false;
            self.schedule_content_hover();
            return;
        }
        if before & 1 != 0 && self.primary_press_on_content {
            self.dispatch_native_button_transition(0, before);
        }
        if self.native_buttons() == 0 {
            self.native_mouse_document = None;
        }
        self.primary_press_on_content = false;
        let had_pressed_chrome = self.pressed.take().is_some();
        // The active chain ends at the release, before the click's default
        // action, so a navigation cannot leave `:active` stuck on the document
        // it replaced.
        self.set_content_active(None);
        let was_dragging = self.drag.is_some() || self.tab_drag_paint.is_some();
        let release_intent = self.layout.as_ref().and_then(|layout| {
            self.drag
                .as_mut()
                .and_then(|drag| drag.release(self.cursor.x, layout))
        });
        self.drag = None;
        self.tab_drag_paint = None;
        self.scrollbar_drag = None;
        if let Some(intent) = release_intent {
            self.handle_tab_intent(intent);
        }
        if was_dragging || had_pressed_chrome {
            // The last live-drag/pressed frame still reflects the held state;
            // recompose so the control returns to rest.
            self.repaint_chrome();
        }
        if self.address_selecting {
            self.address_selecting = false;
            self.editor.finish_pointer_selection();
            self.repaint_chrome();
        }
        if self.content_selecting {
            self.content_selecting = false;
            if let Some(content) = self.content_editor.as_mut() {
                content.editor.finish_pointer_selection();
            }
            self.repaint_chrome();
        }
        if let Some(gesture) = self.page_gesture.take() {
            self.finish_page_gesture(gesture);
        }
        // A scrollbar drag suppresses the page's hover chain. Releasing the
        // button can leave the pointer over the page, so refresh it now rather
        // than waiting for the next mouse move.
        self.schedule_content_hover();
    }

    /// Scrollbar geometry for the active tab's current frame, if any.
    fn active_scrollbar_geometry(&self) -> Option<ScrollbarGeometry> {
        if self.active_preview_visible() {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let page = self.pages.get(&self.tabs.active_id())?;
        scrollbar_geometry(
            layout.content,
            page.scroll.content_height(),
            page.scroll.viewport_height(),
            page.scroll.offset_y(),
            layout.scale,
        )
    }

    /// Starts a scrollbar interaction on the content area's right edge:
    /// pressing the thumb grabs it; pressing the track pages toward the
    /// pointer and then grabs the thumb at its center.
    fn begin_scrollbar_interaction(&mut self, geometry: &ScrollbarGeometry) {
        if geometry.thumb.contains(self.cursor) {
            self.scrollbar_drag = Some(self.cursor.y - geometry.thumb.y);
        } else {
            let viewport = self
                .pages
                .get(&self.tabs.active_id())
                .map_or(0.0, |page| page.scroll.viewport_height());
            let delta = if self.cursor.y < geometry.thumb.y {
                -viewport
            } else {
                viewport
            };
            self.apply_scroll_delta(delta);
            let Some(jumped) = self.active_scrollbar_geometry() else {
                return;
            };
            self.scrollbar_drag = Some(jumped.thumb.height * 0.5);
        }
        self.scrollbar_hot = true;
        self.repaint_chrome();
    }

    pub(super) fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        if self.active_preview_visible() {
            return;
        }
        if self.popup.is_some() || self.address_menu.is_some() {
            return;
        }
        if !self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.hit_test(self.cursor) == HitTarget::Content)
        {
            return;
        }
        let scale = self.page_scale(self.tabs.active_id());
        let delta_y = wheel_document_delta_y(delta, scale);
        if !delta_y.is_finite() || delta_y == 0.0 {
            return;
        }
        if self.modifiers == ModifiersState::CONTROL {
            self.adjust_zoom(if delta_y < 0.0 {
                ZoomAction::In
            } else {
                ZoomAction::Out
            });
            return;
        }
        // Trackpads emit many events between two display frames. Accumulating
        // here means one scroll application, one composite submission and one
        // native present per redraw instead of one per input event.
        self.pending_scroll_delta += delta_y;
        self.request_redraw();
    }

    /// Applies wheel movement accumulated since the last redraw.
    ///
    /// Returns whether the scroll position was updated. The caller is the
    /// redraw path, so the frame it is about to present reflects the sum of
    /// every wheel event that arrived since the previous frame.
    pub(super) fn flush_pending_scroll(&mut self) -> bool {
        let delta_y = std::mem::take(&mut self.pending_scroll_delta);
        if !delta_y.is_finite() || delta_y == 0.0 {
            return false;
        }
        let id = self.tabs.active_id();
        let target = self.content_hover_node_at_cursor();
        let (remaining, nested_changed) =
            self.pages.get_mut(&id).map_or((delta_y, false), |page| {
                let generation = page.page.runtime().element_scroll_generation();
                let remaining = target.map_or(delta_y, |target| {
                    page.page.scroll_element_wheel(target, delta_y)
                });
                let changed = page.page.runtime().element_scroll_generation() != generation;
                if changed {
                    page.apply_pending_scroll_requests();
                }
                (remaining, changed)
            });
        // Never reuse a scene with stale nested placement. The root's leftover
        // wheel motion is applied independently by its existing path.
        if nested_changed
            && let Some(viewport) = self
                .layout
                .as_ref()
                .map(|layout| self.page_viewport(id, layout))
        {
            self.schedule_page_render(id, viewport, false);
        }
        self.apply_scroll_delta(remaining) || nested_changed
    }

    /// Applies one document-space scroll delta to the active tab and, when
    /// the offset changed, refreshes the viewport bookkeeping, the scroll
    /// event, and the (retained-raster) repaint. Shared by the wheel and the
    /// scrollbar thumb/track interactions.
    fn apply_scroll_delta(&mut self, delta_y: f32) -> bool {
        let id = self.tabs.active_id();
        let (changed, applied) = self.pages.get_mut(&id).map_or((false, 0.0), |page| {
            let before = page.scroll.offset_y();
            let changed = page.scroll.scroll_by(delta_y);
            (changed, page.scroll.offset_y() - before)
        });
        if changed {
            if let Some(page) = self.pages.get_mut(&id) {
                page.page.runtime_mut().install_viewport(
                    page.viewport.width as f32,
                    page.viewport.height as f32,
                    0.0,
                    page.scroll.offset_y(),
                );
                page.page.queue_pending_runtime_microtasks();
                let document = page.page.document().dom().document();
                let _scroll_event = page
                    .page
                    .queue_dom_event(PageDomEvent::new(document, "scroll").bubbles(true));
            }
            // Provisional document-only feedback is grid-aligned to physical
            // pixels. An accepted frame containing fixed/sticky ink cannot
            // be shifted as one bitmap: keep it intact until the exact
            // worker result instead of dragging the navigation/header along
            // with document pixels or leaving a ghost in the exposed strip.
            let shifted = self.shift_page_surface_for_scroll(id, applied);
            let viewport = self
                .layout
                .as_ref()
                .map(|layout| self.page_viewport(id, layout));
            // Scrolling moves the content under a stationary pointer, so the
            // hover chain changes even without a CursorMoved event.
            let hover_changed = self.refresh_content_hover();
            let dedicated =
                viewport.is_some_and(|viewport| self.can_composite_scroll(id, viewport));
            if let Some(viewport) = viewport {
                if dedicated {
                    // A hover change needs a new style pass, but it must not
                    // displace the scroll frame: the retained compositor keeps
                    // the page moving while the styled frame builds in the
                    // background and supersedes it when it is ready.
                    if hover_changed {
                        self.queue_hover_repaint(id, viewport);
                    }
                    self.schedule_page_render(id, viewport, true);
                } else {
                    self.schedule_page_render(id, viewport, !hover_changed);
                }
            }
            if shifted && let Some(size) = self.window.as_ref().map(|window| window.inner_size()) {
                self.mark_page_damage(size);
            }
            // Do not rediscover every image on an ordinary wheel event.
            // Only a previously accepted deferred rectangle can trigger this
            // extra admission check; render/resize/mutation commits replan.
            if self
                .pages
                .get(&id)
                .is_some_and(PageState::deferred_lazy_image_reaches_viewport)
            {
                self.start_images(id);
            }
            // A fixed/sticky scene cannot be provisionally shifted. Keep its
            // last exact native page and thumb until the dedicated worker's
            // accepted frame replaces them together; browser chrome did not
            // change. The shifted/fallback/selection paths retain the
            // previous full-compose behavior and damage bookkeeping.
            if shifted
                || !dedicated
                || self.content_editor.is_some()
                || self.popup.is_some()
                || self.address_menu.is_some()
            {
                self.repaint_chrome();
            }
        }
        changed
    }

    /// Shifts the page surface by a CSS-pixel scroll delta.
    ///
    /// This is a presentation approximation for the window between a wheel
    /// event and the next correct frame: the exposed strip is filled with the
    /// page's background because the pixels it would contain have not been
    /// rasterized yet. It deliberately does not touch the scroll state, the
    /// retained scene or hit testing; the render worker owns those.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the shift is clamped to the page height before the integer conversion"
    )]
    fn shift_page_surface_for_scroll(&mut self, id: TabId, delta_y: f32) -> bool {
        let scale = self.page_scale(id);
        let rows = (delta_y * scale).round();
        if !rows.is_finite() || rows == 0.0 {
            return false;
        }
        let Some(page) = self.pages.get_mut(&id) else {
            return false;
        };
        // Use the accepted scene that owns these pixels, not pending layout
        // state. Unknown/preview frames cannot prove a document-only shift.
        let Some(background_color) = page
            .paint_scene
            .as_ref()
            .and_then(|scene| scene.provisional_bitmap_scroll_background(page.raster_background))
        else {
            return false;
        };
        // This provisional document-only bitmap path is a genuine CPU
        // consumer. Materialize the exact current GPU page before shifting;
        // fixed/sticky scenes returned above and keep their lazy RGBA.
        page.ensure_packed_raster();
        let width = page.surface_size.width as usize;
        let height = page.surface_size.height as usize;
        if width == 0 || height == 0 || page.frame.len() != width.saturating_mul(height) {
            return false;
        }
        let background = (u32::from(background_color.red) << 16)
            | (u32::from(background_color.green) << 8)
            | u32::from(background_color.blue);
        shift_frame_rows(&mut page.frame, width, height, rows as i64, background);
        true
    }

    /// Whether a scroll frame for `id` can use the independent scroll worker.
    /// Complex scenes may replay their exact accepted display list instead
    /// of waiting behind the concurrent styled frame.
    ///
    /// This mirrors the compositor branch of [`Self::schedule_page_render`]
    /// so scroll handling can decide between composing and a full restyle
    /// without submitting a job first.
    fn can_composite_scroll(&self, id: TabId, viewport: WindowSize<u32>) -> bool {
        self.compositor_worker.is_some()
            && self.pages.get(&id).is_some_and(|page| {
                page.viewport == viewport
                    && page.style_batch.is_none()
                    && (page.compositor.is_some() || page.paint_scene.is_some())
                    && !page.has_page_selection()
            })
    }

    /// Requests a new styled frame for a hover-chain change without blocking
    /// scrolling.
    ///
    /// A render already in flight stays committable; the hover repaint is
    /// coalesced behind it exactly like any other mutation. When the worker is
    /// idle the full render starts immediately in parallel with the composited
    /// scroll frame.
    fn queue_hover_repaint(&mut self, id: TabId, viewport: WindowSize<u32>) {
        if self.render_worker.is_tab_busy(id.as_u64()) {
            if let Some(page) = self.pages.get_mut(&id) {
                page.render_dirty = true;
                page.render_dirty_viewport = Some(viewport);
            }
        } else {
            self.schedule_page_render(id, viewport, false);
        }
    }

    fn select_address(&mut self) {
        self.address_selecting = false;
        self.editor.set_focused(true);
        self.editor.select_all();
        if let Some(window) = &self.window {
            window.set_ime_allowed(true);
        }
    }

    /// Reserved browser shortcuts run before the page input queue. Match
    /// exact modifiers so `AltGr` and platform key combinations keep working.
    fn handle_browser_shortcut(&mut self, key: &Key) -> bool {
        let primary = if cfg!(target_os = "macos") {
            ModifiersState::SUPER
        } else {
            ModifiersState::CONTROL
        };
        let modifiers = self.modifiers;
        if modifiers.difference(ModifiersState::SHIFT) == primary {
            let zoom = if key_character_is(key, "+") || key_character_is(key, "=") {
                Some(ZoomAction::In)
            } else if key_character_is(key, "-") {
                Some(ZoomAction::Out)
            } else if modifiers == primary && key_character_is(key, "0") {
                Some(ZoomAction::Reset)
            } else {
                None
            };
            if let Some(action) = zoom {
                self.adjust_zoom(action);
                return true;
            }
        }
        let active = self.tabs.active_id();
        let tabs = self.tabs.tabs();
        let target = match key {
            Key::Named(NamedKey::Tab)
                if modifiers.difference(ModifiersState::SHIFT) == ModifiersState::CONTROL =>
            {
                let index = tabs
                    .iter()
                    .position(|tab| tab.id == active)
                    .expect("active tab");
                let step = if modifiers.shift_key() {
                    tabs.len() - 1
                } else {
                    1
                };
                Some(tabs[(index + step) % tabs.len()].id)
            }
            Key::Character(value) if modifiers == primary => match value.as_bytes() {
                [b'9'] => tabs.last().map(|tab| tab.id),
                [digit @ b'1'..=b'8'] => tabs.get(usize::from(*digit - b'1')).map(|tab| tab.id),
                _ => None,
            },
            _ => None,
        };
        if let Some(id) = target {
            if id != active {
                self.address_menu = None;
                self.handle_tab_intent(TabIntent::Activate(id));
            }
            return true;
        }
        let navigation = match key {
            Key::Named(NamedKey::F5) if modifiers.is_empty() => NavigationIntent::Reload,
            Key::Named(NamedKey::ArrowLeft) if modifiers == ModifiersState::ALT => {
                NavigationIntent::Back
            }
            Key::Named(NamedKey::ArrowRight) if modifiers == ModifiersState::ALT => {
                NavigationIntent::Forward
            }
            _ if modifiers == (primary | ModifiersState::SHIFT) && key_character_is(key, "t") => {
                self.reopen_closed_tab();
                return true;
            }
            _ if modifiers != primary => return false,
            _ if key_character_is(key, "r") => NavigationIntent::Reload,
            _ if key_character_is(key, "l") => {
                self.address_menu = None;
                self.invalidate_native_input();
                self.close_content_editor();
                self.select_address();
                self.repaint_chrome();
                return true;
            }
            _ if key_character_is(key, "t") || key_character_is(key, "w") => {
                self.address_menu = None;
                self.handle_tab_intent(if key_character_is(key, "t") {
                    TabIntent::New
                } else {
                    TabIntent::Close(active)
                });
                return true;
            }
            _ => return false,
        };
        self.address_menu = None;
        self.invalidate_native_input();
        self.emit_navigation(navigation);
        true
    }

    pub(super) fn handle_keyboard(&mut self, key: &RawKeyInput) {
        if key.state != ElementState::Pressed {
            return;
        }
        if self.handle_menu_key(&key.logical_key) || self.handle_browser_shortcut(&key.logical_key)
        {
            return;
        }
        // A real content press may still be waiting for permission to focus
        // an input. Keep following keystrokes ordered after that continuation.
        if self.native_input.pending()
            && let Some(origin) = self.native_origin()
        {
            self.enqueue_native_work(
                Work {
                    origin,
                    phase: Phase::Direct,
                    event: None,
                    mouse: None,
                    completion: Completion::Keyboard {
                        key: key.clone(),
                        modifiers: self.modifiers,
                    },
                },
                0,
            );
            return;
        }
        self.handle_keyboard_now(key);
    }

    fn handle_keyboard_now(&mut self, key: &RawKeyInput) {
        if key.state != ElementState::Pressed {
            return;
        }
        if matches!(key.logical_key, Key::Named(NamedKey::Escape))
            && self.address_menu.take().is_some()
        {
            self.repaint_chrome();
            return;
        }
        let menu_was_open = self.address_menu.take().is_some();
        let primary = primary_modifier_active(self.modifiers);
        let shift = self.modifiers.shift_key();
        if primary
            && self.editor.is_focused()
            && let Some(command) = address_shortcut(&key.logical_key, shift)
        {
            self.editor.execute(command, self.clipboard.as_mut());
            self.repaint_chrome();
            return;
        }
        // Page text copy. A focused page control has its own editor selection
        // and is handled below, so form-control text never travels through
        // the document Range path.
        if primary
            && key_character_is(&key.logical_key, "c")
            && !self.editor.is_focused()
            && self.content_editor.is_none()
            && self.copy_page_selection()
        {
            return;
        }
        // Tab belongs to sequential focus navigation, including while a page
        // control's native editor is open: the move commits and closes it.
        if matches!(key.logical_key, Key::Named(NamedKey::Tab))
            && !primary
            && !self.modifiers.alt_key()
            && !self.editor.is_focused()
        {
            self.advance_content_focus(shift);
            return;
        }
        if self.content_editor.is_some() && self.handle_content_keyboard(key) {
            return;
        }
        if !self.editor.is_focused() {
            if menu_was_open {
                self.repaint_chrome();
            }
            self.forward_keydown_to_page(key);
            return;
        }
        self.handle_address_key(key, shift, primary);
    }

    /// Routes a key press to the address field, whose editor owns text entry
    /// and Enter navigation while it holds focus.
    fn handle_address_key(&mut self, key: &RawKeyInput, shift: bool, primary: bool) {
        let ime_enter_pending = self.editor.take_pending_ime_enter();
        let composing = !self.editor.preedit().is_empty();
        match &key.logical_key {
            Key::Named(NamedKey::Enter) if composing || ime_enter_pending => {
                // Enter belongs to the IME: it confirms (or just confirmed) a
                // composition and must not trigger address navigation.
                self.repaint_chrome();
                return;
            }
            Key::Named(NamedKey::Enter) => {
                match intent_from_address(self.editor.text()) {
                    Ok(intent) => self.emit_navigation(intent),
                    Err(error) => {
                        let id = self.tabs.active_id();
                        let target = self.pages.get(&id).map_or(NavigationTarget::Home, |page| {
                            page.navigation.committed().target.clone()
                        });
                        if let Some(page) = self.pages.get_mut(&id) {
                            page.cancel_pending();
                        }
                        self.install_source(
                            id,
                            error_source(target, &format!("Invalid address: {error}")),
                            false,
                        );
                    }
                }
                return;
            }
            Key::Named(NamedKey::Escape) => {
                self.sync_active_address();
                self.repaint_chrome();
                return;
            }
            Key::Named(NamedKey::Backspace) => self.editor.backspace(),
            Key::Named(NamedKey::Delete) => self.editor.delete(),
            Key::Named(NamedKey::Space) => self.editor.insert(" "),
            Key::Named(NamedKey::ArrowLeft) => self.editor.move_left(shift),
            Key::Named(NamedKey::ArrowRight) => self.editor.move_right(shift),
            Key::Named(NamedKey::Home) => self.editor.move_home(shift),
            Key::Named(NamedKey::End) => self.editor.move_end(shift),
            Key::Character(_) if !primary && !self.modifiers.alt_key() => {
                // Raw keystrokes during a live IME composition are dropped;
                // the composition commit carries the final text.
                if let Some(value) = &key.text
                    && self.editor.preedit().is_empty()
                {
                    self.editor.insert(value);
                }
            }
            _ => return,
        }
        self.repaint_chrome();
    }

    /// Forward a printable or named key to the page as a trusted `keydown`
    /// event so script can react to the keyboard.
    pub(super) fn forward_keydown_to_page(&mut self, key: &RawKeyInput) {
        let Some(key) = page_key_name(key) else {
            return;
        };
        let id = self.tabs.active_id();
        let queued = self
            .pages
            .get_mut(&id)
            .and_then(|page| page.page.queue_keydown(&key).ok());
        if queued.is_some()
            && let Some(page) = self.pages.get_mut(&id)
        {
            let (rendered, _) = page.run_page_turns();
            if rendered {
                self.schedule_page_render_for_tab(id);
            }
            self.drain_script_navigations(id);
            self.sync_page_title(id);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "keyboard editing keeps each native control operation explicit"
    )]
    pub(super) fn handle_content_keyboard(&mut self, key: &RawKeyInput) -> bool {
        if self.active_preview_visible() {
            return true;
        }
        if key.state != ElementState::Pressed {
            return true;
        }
        let shift = self.modifiers.shift_key();
        let primary = primary_modifier_active(self.modifiers);
        if primary && let Some(command) = address_shortcut(&key.logical_key, shift) {
            if matches!(command, AddressCommand::Cut | AddressCommand::Copy)
                && !self.page_copy_available()
            {
                return true;
            }
            let changed = self
                .content_editor
                .as_mut()
                .is_some_and(|content| content.editor.execute(command, self.clipboard.as_mut()));
            if changed && !matches!(command, AddressCommand::Copy | AddressCommand::SelectAll) {
                self.sync_content_editor();
            }
            self.repaint_chrome();
            return true;
        }
        // Read before the editor borrow below: a textarea takes Enter as a
        // line break, and only the other controls submit on it.
        let multiline = self.content_editor_is_multiline();
        let Some(content) = self.content_editor.as_mut() else {
            return false;
        };
        // Any keypress other than Enter ends the IME commit window; the latch
        // is only honored by the Enter arm right after a composition commits.
        let ime_enter_pending = content.editor.take_pending_ime_enter();
        let composing = !content.editor.preedit().is_empty();
        match &key.logical_key {
            Key::Named(NamedKey::Enter) if composing || ime_enter_pending => {
                // Enter belongs to the IME here: it either confirms the live
                // composition or just confirmed one, so it must not submit.
                true
            }
            Key::Named(NamedKey::Enter) if multiline => {
                self.insert_content_line_break();
                true
            }
            Key::Named(NamedKey::Enter) => {
                let tab = content.tab;
                let node = content.node;
                let key_task = self
                    .pages
                    .get_mut(&tab)
                    .and_then(|page| page.page.queue_keydown_at(node, "Enter").ok());
                let key_allowed = key_task.is_none_or(|task| {
                    self.pages.get_mut(&tab).is_some_and(|page| {
                        let (_, defaults) = page.run_page_turns();
                        defaults.get(&task).copied().unwrap_or(true)
                    })
                });
                self.drain_script_navigations(tab);
                self.close_content_editor();
                if key_allowed {
                    let mut form = self.pages.get(&tab).and_then(|page| {
                        content_interaction::associated_form_for_node(
                            page.page.document().dom(),
                            node,
                        )
                    });
                    if form.is_none() {
                        // The control has no form of its own. Pages whose
                        // visible search box is script-driven still ship one
                        // classic unrendered form as the no-script submission
                        // channel, so submit through that and carry the typed
                        // text into its query control.
                        let rendered = self.content_node_rendered(tab);
                        if let Some(page) = self.pages.get_mut(&tab) {
                            let fallback = content_interaction::fallback_submit_form(
                                page.page.document().dom(),
                                node,
                                &rendered,
                            );
                            if let Some(fallback) = fallback {
                                content_interaction::sync_submit_control_value(
                                    page.page.document_mut().dom_mut(),
                                    node,
                                    fallback,
                                );
                                form = Some(fallback);
                            }
                        }
                    }
                    let submit_allowed = form.is_none_or(|form| {
                        let task = self
                            .pages
                            .get_mut(&tab)
                            .and_then(|page| page.page.queue_submit_event(form).ok());
                        task.is_none_or(|task| {
                            self.pages.get_mut(&tab).is_some_and(|page| {
                                let (_, defaults) = page.run_page_turns();
                                defaults.get(&task).copied().unwrap_or(true)
                            })
                        })
                    });
                    self.drain_script_navigations(tab);
                    let target = submit_allowed
                        .then(|| {
                            self.pages.get(&tab).and_then(|page| {
                                let dom = page.page.document().dom();
                                let document_url =
                                    &page.navigation.committed().target.history_url();
                                render_core::interaction::plan_form_submission(
                                    dom,
                                    node,
                                    document_url,
                                )
                                .ok()
                                .or_else(|| {
                                    form.and_then(|form| {
                                        render_core::interaction::plan_form_submission(
                                            dom,
                                            form,
                                            document_url,
                                        )
                                        .ok()
                                    })
                                })
                            })
                        })
                        .flatten()
                        .and_then(content_interaction::navigation_from_plan);
                    match target {
                        Some(ContentNavigation::Get(url)) => {
                            self.navigate_target(
                                tab,
                                NavigationTarget::from_url(url),
                                HistoryMode::Push,
                            );
                        }
                        Some(ContentNavigation::Post { url, body }) => {
                            self.submit_form_navigation(tab, url, body);
                        }
                        None => {}
                    }
                }
                true
            }
            Key::Named(NamedKey::Backspace) => {
                content.editor.backspace();
                self.sync_content_editor();
                self.repaint_chrome();
                true
            }
            Key::Named(NamedKey::Delete) => {
                content.editor.delete();
                self.sync_content_editor();
                self.repaint_chrome();
                true
            }
            Key::Named(NamedKey::Space) => {
                // Some Winit backends expose the spacebar as a named key and
                // leave `KeyEvent.text` empty.  It is still printable input.
                if content.editor.preedit().is_empty() {
                    content.editor.insert(" ");
                    self.sync_content_editor();
                    self.repaint_chrome();
                }
                true
            }
            Key::Named(NamedKey::ArrowLeft) => {
                content.editor.move_left(shift);
                self.repaint_chrome();
                true
            }
            Key::Named(NamedKey::ArrowRight) => {
                content.editor.move_right(shift);
                self.repaint_chrome();
                true
            }
            Key::Named(NamedKey::Home) => {
                content.editor.move_home(shift);
                self.repaint_chrome();
                true
            }
            Key::Named(NamedKey::End) => {
                content.editor.move_end(shift);
                self.repaint_chrome();
                true
            }
            Key::Character(_) if !primary && !self.modifiers.alt_key() => {
                // While an IME composition is live the platform may still
                // deliver raw keystrokes; the composition commit carries the
                // final text, so raw characters must not be double-inserted.
                if let Some(value) = &key.text
                    && content.editor.preedit().is_empty()
                {
                    content.editor.insert(value);
                    self.sync_content_editor();
                    self.repaint_chrome();
                }
                true
            }
            _ => true,
        }
    }

    /// Applies a live IME composition update to the focused content control
    /// so the composition text is visible before the user commits it.
    pub(super) fn handle_content_preedit(&mut self, preedit: &str) {
        let Some(content) = self.content_editor.as_mut() else {
            return;
        };
        content.editor.set_preedit(preedit);
        self.sync_content_editor_display();
        self.repaint_chrome();
    }

    /// Commits IME text into the focused content control and fires the
    /// resulting `input` event. The Enter keydown that confirmed the
    /// composition is latched so it cannot immediately submit the form.
    pub(super) fn handle_content_ime_commit(&mut self, value: &str) {
        if self.active_preview_visible() {
            return;
        }
        let Some(content) = self.content_editor.as_mut() else {
            return;
        };
        content.editor.note_ime_composition_end();
        content.editor.insert(value);
        self.sync_content_editor();
        self.repaint_chrome();
    }

    /// Commits IME text into the focused address field.
    pub(super) fn handle_address_ime_commit(&mut self, value: &str) {
        self.editor.note_ime_composition_end();
        self.editor.insert(value);
        self.repaint_chrome();
    }

    /// Drops the focused content control, reverting any uncommitted IME
    /// composition text so the control keeps only its committed value, and
    /// blurs the page.
    pub(super) fn close_content_editor(&mut self) {
        self.close_content_editor_ui();
        self.set_content_focus(None, FocusSource::Pointer);
    }

    /// The editor half of [`Self::close_content_editor`], without touching
    /// page focus: sequential focus moves the page's focus first, and an extra
    /// blur would fire `blur`/`focusout` twice.
    fn close_content_editor_ui(&mut self) {
        if let Some(content) = self.content_editor.as_ref()
            && !content.editor.preedit().is_empty()
        {
            let tab = content.tab;
            let node = content.node;
            let value = content.editor.text().to_owned();
            if let Some(page) = self.pages.get_mut(&tab) {
                let _ = content_interaction::set_content_text_value(
                    page.page.document_mut().dom_mut(),
                    node,
                    &value,
                );
            }
            self.schedule_page_render_for_tab(tab);
        }
        if self
            .content_editor
            .as_ref()
            .is_some_and(|content| content.tab == self.tabs.active_id())
            && let Some(window) = &self.window
        {
            self.mark_page_damage(window.inner_size());
        }
        self.content_editor = None;
        self.content_selecting = false;
    }

    pub(super) fn update_window_title(&self) {
        let Some(window) = &self.window else {
            return;
        };
        window.set_title(&format!("{} - rENDER", self.tabs.active().title));
    }

    pub(super) fn report_and_exit(
        event_loop: &ActiveEventLoop,
        operation: &str,
        error: &dyn fmt::Display,
    ) {
        eprintln!("render-browser could not {operation}: {error}");
        event_loop.exit();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ContentCaret {
    pub(super) clip: Rect,
    pub(super) rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ContentSelection {
    pub(super) clip: Rect,
    pub(super) rect: Rect,
}

fn intersect_rect(rect: Rect, clip: Rect) -> Option<Rect> {
    let left = rect.x.max(clip.x);
    let top = rect.y.max(clip.y);
    let right = (rect.x + rect.width).min(clip.x + clip.width);
    let bottom = (rect.y + rect.height).min(clip.y + clip.height);
    (right > left && bottom > top).then_some(Rect {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    })
}

fn paint_content_caret(canvas: &mut Canvas<'_>, caret: ContentCaret, theme: ChromeTheme) {
    canvas.with_clip(caret.clip, |canvas| {
        canvas.rect(caret.rect, focus_accent(theme));
    });
}

fn content_selection_color(theme: ChromeTheme) -> u32 {
    match theme {
        ChromeTheme::Light => 0x0094_bff5,
        ChromeTheme::Dark => 0x0033_5f95,
    }
}

pub(super) struct ContentTextEditor {
    pub(super) tab: TabId,
    pub(super) node: render_core::dom::NodeId,
    pub(super) editor: AddressEditor,
}

/// A primary-button release, as winit reports it for the left button. `AppKit`
/// numbers the left button 0 and winit passes that number through unchanged.
pub(super) fn is_primary_button_release(event: &DeviceEvent) -> bool {
    matches!(
        event,
        DeviceEvent::Button {
            button: 0,
            state: ElementState::Released,
        }
    )
}

impl ApplicationHandler<UserEvent> for BrowserApp {
    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        // On macOS the release also arrives through the application's event
        // stream, not only the window's view. When the window misses it, a
        // tab drag would keep following the pointer, so the release ends the
        // press here too. A release the window already handled is a no-op
        // because the press is no longer recorded as down.
        if cfg!(target_os = "macos") && is_primary_button_release(&event) && self.left_pointer_down
        {
            self.handle_pointer_release();
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none()
            && let Err(error) = self.initialize(event_loop)
        {
            Self::report_and_exit(event_loop, "create its native window", error.as_ref());
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.window.as_ref().map(|window| window.id()) != Some(window_id) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => self.close_window(event_loop),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.dismiss_popup();
                self.address_menu = None;
                self.address_selecting = false;
                self.relayout_and_render(true);
                self.request_redraw();
            }
            WindowEvent::Moved(_)
                // A native window drag runs its own event loop and consumes the
                // button release, so a move while a press is recorded means that
                // press has ended.
                if self.left_pointer_down && !self.primary_press_on_content => {
                    self.handle_pointer_release();
                }
            WindowEvent::Occluded(occluded) => {
                self.presentation_retry.set_occluded(occluded);
                if !occluded {
                    // The window can become drawable without an input, size,
                    // or DOM event. Present its last complete frame again.
                    self.frame_damage.mark_full();
                    self.request_redraw();
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                self.apply_chrome_theme(theme_from_winit(theme));
            }
            WindowEvent::CursorMoved { position, .. } => self.handle_cursor_move(position),
            WindowEvent::CursorLeft { .. } => self.handle_cursor_left(),
            WindowEvent::MouseWheel { delta, .. } => self.handle_mouse_wheel(delta),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => self.handle_pointer_press(event_loop),
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => self.handle_pointer_release(),
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_other_pointer_button(button, state);
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::Focused(true) => {
                self.frame_damage.mark_full();
                self.request_redraw();
            }
            WindowEvent::Focused(false) => {
                self.dismiss_popup();
                self.frame_damage.mark_full();
                self.title_bar_clicks.reset();
                self.address_clicks.reset();
                self.address_selecting = false;
                self.address_menu = None;
                self.close_content_editor();
                self.content_selecting = false;
                self.left_pointer_down = false;
                self.primary_press_on_content = false;
                self.other_pointer_buttons = 0;
                self.invalidate_native_input();
                self.page_gesture = None;
                self.pressed = None;
                self.set_content_active(None);
                self.drag = None;
                self.tab_drag_paint = None;
                self.scrollbar_drag = None;
                if let Some(window) = &self.window {
                    window.set_ime_allowed(false);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_keyboard(&RawKeyInput::from_event(&event));
            }
            WindowEvent::Ime(_) if self.popup.is_some() => {}
            WindowEvent::Ime(Ime::Preedit(value, _)) if self.content_editor.is_some() => {
                self.handle_content_preedit(&value);
            }
            WindowEvent::Ime(Ime::Preedit(value, _)) if self.editor.is_focused() => {
                self.editor.set_preedit(value);
                self.repaint_chrome();
            }
            WindowEvent::Ime(Ime::Commit(value)) if self.content_editor.is_some() => {
                self.handle_content_ime_commit(&value);
            }
            WindowEvent::Ime(Ime::Commit(value)) if self.editor.is_focused() => {
                self.handle_address_ime_commit(&value);
            }
            WindowEvent::RedrawRequested => {
                // Wheel events coalesce into one scroll application per frame,
                // so the compose below paints the sum of every delta that
                // arrived since the previous redraw.
                let _ = self.flush_pending_scroll();
                if let Err(error) = self.present() {
                    Self::report_and_exit(event_loop, "present the CPU surface", error.as_ref());
                }
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::RenderReady => self.poll_render_worker(),
            UserEvent::CompositorReady => self.poll_compositor_worker(),
            UserEvent::PipelineWake(posted) => {
                if let Some(posted) = posted {
                    eprintln!(
                        "render-browser pipeline-ready delivery_us={}",
                        posted.elapsed().as_micros()
                    );
                }
                // Clear BEFORE checking queues: an HTTP/CPU producer racing
                // this drain can post a fresh event for its published result.
                self.network.completion_wake().begin_drain();
                self.poll_network();
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the event-loop turn reads as one ordered pass over network, scripts, animation and wakeups"
    )]
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Drain completed full frames before recovery decides the tab is idle.
        // Recovery used to submit a newer job in this window, which made
        // `drain_latest` drop the frame that was ready to present.
        self.poll_render_worker();
        self.poll_compositor_worker();
        if self.has_pending_script_work() {
            self.present_before_script_work();
        }
        self.poll_network();
        self.poll_render_worker();
        self.poll_compositor_worker();
        if self.has_pending_script_work() {
            self.present_before_script_work();
        }
        self.recover_unresolved_render_requests();
        self.poll_disk_cache();
        self.cookies.flush_if_dirty();
        self.storage.flush_if_dirty();
        let active = self.tabs.active_id();
        let mut rendered_active = false;
        let mut title_candidates = Vec::new();
        let mut script_candidates = Vec::new();
        // Give the entire page-pump pass one wall-clock slice, rather than
        // granting every open tab another full slice before native input can
        // run. JavaScript callbacks themselves still run to completion.
        let started = Instant::now();
        let deadline = started + crate::page_state::PAGE_TURN_TIME_BUDGET;
        let order = self.page_turn_scheduler.order(
            active,
            self.native_input.pending(),
            self.pages
                .iter()
                .map(|(&id, page)| (id, page_turn_ready(page, started))),
        );
        let mut attempted = false;
        let mut deferred_ready = false;
        for id in order {
            let Some(page) = self.pages.get_mut(&id) else {
                continue;
            };
            let now = Instant::now();
            let ready = page_turn_ready(page, now);
            if attempted && now >= deadline {
                deferred_ready |= ready;
                continue;
            }
            attempted = true;
            if ready {
                self.page_turn_scheduler.note_ready_turn(id);
            }
            let revision_before = page.dom_revision;
            let turn_budget = if id == active {
                ACTIVE_PAGE_TURN_BUDGET
            } else {
                BACKGROUND_PAGE_TURN_BUDGET
            };
            match page.pump_native_aware(page.created_at.elapsed(), turn_budget, Some(deadline)) {
                Ok(_) if page.page.has_suspended_checkpoint() => continue,
                Ok(_) => {
                    let revision_after = page.page.document().dom().revision().as_u64();
                    page.dom_revision = revision_after;
                    // A change made by an input handler was already counted by its
                    // turn, so the revision comparison alone would miss it.
                    let changed_in_turn = std::mem::take(&mut page.dom_changed_in_turn);
                    // `focus()` changes document state but not the DOM revision.
                    let focus_changed = page.sync_focused_from_dom();
                    // A canvas draw changes pixels without a DOM mutation.
                    let canvas_changed = page.page.publish_canvas_changes();
                    let scroll_changed = page.apply_pending_scroll_requests();
                    if revision_after != revision_before
                        || changed_in_turn
                        || focus_changed
                        || canvas_changed
                    {
                        rendered_active |= id == active;
                        title_candidates.push(id);
                        page.scripts_resolved = false;
                        script_candidates.push(id);
                    } else if scroll_changed {
                        rendered_active |= id == active;
                    }
                }
                Err(error) => eprintln!("render-browser page pump failed: {error}"),
            }
            page.drain_console();
            page.sync_local_storage(&mut self.storage);
            page.sync_indexed_db(&mut self.storage);
            // A timer or promise callback that writes `document.cookie` runs
            // during the pump, after the batch that queued it. Its writes must
            // reach the HTTP jar before the next subresource or script-driven
            // navigation, or the server sees the document without the cookie
            // the script just set.
            page.sync_js_cookies(&mut self.cookies);
        }
        // `load` waits for everything a document loads, so it is checked after
        // this pass has run the resource pipelines.
        let ids: Vec<TabId> = self.pages.keys().copied().collect();
        for id in ids {
            let Some(page) = self.pages.get_mut(&id) else {
                continue;
            };
            if let Some(changed) = page.fire_load_when_settled() {
                rendered_active |= changed && id == active;
            }
        }
        let ids: Vec<TabId> = self.pages.keys().copied().collect();
        for id in ids {
            self.drain_history_requests(id);
        }
        if rendered_active {
            self.schedule_page_render_for_tab(active);
        }
        for id in title_candidates {
            self.sync_page_title(id);
        }
        for id in script_candidates {
            self.start_classic_scripts(id);
        }
        self.drain_all_script_navigations();
        self.pump_native_input(0);
        if self.take_due_screenshot() {
            event_loop.exit();
            return;
        }
        let active = self.tabs.active_id();
        let (animating, timeline_frame_due) =
            self.pages.get_mut(&active).map_or((false, false), |page| {
                page.timeline_frame_due(page.created_at.elapsed())
            });
        if timeline_frame_due {
            // CSS animations need a clock even when nothing mutates the DOM.
            // The first inactive pump also requests a terminal sample. A
            // busy renderer coalesces it into render_dirty, so sampling the
            // exact filled end does not depend on its frame rate.
            self.schedule_page_render_for_tab(active);
        }
        let pending_work = self.has_pending_network()
            || self.has_pending_script_work()
            || self.native_input.pending()
            || self.has_unresolved_render_request()
            || self
                .pages
                .values()
                .any(|page| page.expected_compositor.is_some())
            || animating;
        let now = Instant::now();
        if self.presentation_retry.take_due(now) {
            self.request_redraw();
        }
        // A 16ms recovery poll must not limit a 120Hz (or faster) display.
        // Only active timelines need a display-paced wake; ordinary network
        // and worker recovery can keep the slower cadence, and resource
        // completion already posts event-loop wakes.
        let animation_wake = animating.then(|| {
            let refresh = self
                .window
                .as_ref()
                .and_then(|window| window.current_monitor())
                .and_then(|monitor| monitor.refresh_rate_millihertz());
            now + display_frame_interval(refresh)
        });
        let page_wake = self
            .pages
            .values()
            .filter_map(PageState::next_wake_instant)
            .chain(self.presentation_retry.deadline)
            .chain(animation_wake)
            .min();
        // The screenshot deadline is a wakeup like any page timer. Leaving it
        // out of the wait strands a settled page in `ControlFlow::Wait` forever,
        // because nothing else wakes the loop when the delay expires.
        let screenshot_deadline = if self.window.is_some() {
            self.screenshot.as_ref().map(|request| request.deadline)
        } else {
            None
        };
        // A ready page skipped only because the global slice expired can
        // continue immediately on the next event-loop pass. Poll still
        // delivers queued native events between passes. Idle/future timers
        // and pending network work keep the ordinary sleep policy.
        event_loop.set_control_flow(if deferred_ready {
            ControlFlow::Poll
        } else {
            next_control_flow(Instant::now(), pending_work, page_wake, screenshot_deadline)
        });
    }
}

/// Whether a page has runnable work or a due timer/media wake. Sleeping
/// pages are not a reason to spin the native event loop.
fn page_turn_ready(page: &PageState, now: Instant) -> bool {
    page.page.has_suspended_checkpoint()
        || page.has_pending_script_work()
        || page.next_wake_instant().is_some_and(|wake| wake <= now)
}

/// Convert millihertz to an actual display interval, retaining 60Hz for
/// headless or unknown-monitor environments. Reject impossible monitor
/// readings rather than turning a bad platform value into a busy loop.
fn display_frame_interval(refresh_millihertz: Option<u32>) -> Duration {
    let refresh = refresh_millihertz
        .filter(|hz| (10_000..=1_000_000).contains(hz))
        .unwrap_or(60_000);
    Duration::from_nanos(1_000_000_000_000 / u64::from(refresh))
}

/// Chooses how long the event loop may sleep after a pass of application work.
///
/// Pending pipeline work polls at frame cadence, page timers wake at their
/// deadline (capped so a far-future timer cannot stall other work), and a
/// pending screenshot contributes its own deadline.
pub(super) fn next_control_flow(
    now: Instant,
    pending_work: bool,
    page_wake: Option<Instant>,
    screenshot_deadline: Option<Instant>,
) -> ControlFlow {
    let mut wait_until = if pending_work {
        let recovery_poll = now + Duration::from_millis(16);
        // Never defer an earlier timer, presentation retry or animation
        // deadline just because an unrelated pipeline request is pending.
        Some(page_wake.map_or(recovery_poll, |wake| wake.min(recovery_poll)))
    } else {
        page_wake.map(|wake| wake.min(now + Duration::from_millis(250)))
    };
    if let Some(deadline) = screenshot_deadline {
        wait_until = Some(wait_until.map_or(deadline, |wait| wait.min(deadline)));
    }
    wait_until.map_or(ControlFlow::Wait, ControlFlow::WaitUntil)
}

/// One `--screenshot` request: where to write and when it is due.
pub(super) struct ScreenshotRequest {
    pub(super) path: PathBuf,
    pub(super) deadline: Instant,
}

/// Encodes the composed `0x00RRGGBB` frame as an RGBA PNG.
#[allow(
    clippy::cast_possible_truncation,
    reason = "each channel is masked out of a 0x00RRGGBB pixel and then truncated to its byte"
)]
fn write_frame_png(frame: &[u32], size: WindowSize<u32>, path: &Path) -> io::Result<()> {
    use image_codec::ImageEncoder as _;
    let mut rgba = Vec::with_capacity(frame.len() * 4);
    for pixel in frame {
        rgba.extend_from_slice(&[
            (*pixel >> 16) as u8,
            (*pixel >> 8) as u8,
            *pixel as u8,
            0xFF,
        ]);
    }
    image_codec::codecs::png::PngEncoder::new(File::create(path)?)
        .write_image(
            &rgba,
            size.width,
            size.height,
            image_codec::ExtendedColorType::Rgba8,
        )
        .map_err(|error| io::Error::other(error.to_string()))
}

/// Platform-independent snapshot of a key press, mapped from winit's
/// [`winit::event::KeyEvent`] at the event-loop boundary. Keeping the
/// keyboard policy on this type makes it testable without a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RawKeyInput {
    pub(super) state: ElementState,
    pub(super) logical_key: Key,
    pub(super) text: Option<String>,
}

impl RawKeyInput {
    fn from_event(event: &winit::event::KeyEvent) -> Self {
        Self {
            state: event.state,
            logical_key: event.logical_key.clone(),
            text: event.text.as_ref().map(ToString::to_string),
        }
    }
}

pub(super) fn key_character_is(key: &Key, expected: &str) -> bool {
    matches!(key, Key::Character(value) if value.eq_ignore_ascii_case(expected))
}

fn parse_css_pixels(value: &str) -> Option<f32> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("0") {
        return Some(0.0);
    }
    value
        .strip_suffix("px")
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite())
}

/// Map a key input to the DOM `KeyboardEvent.key` string it represents.
pub(super) fn page_key_name(key: &RawKeyInput) -> Option<String> {
    if let Some(text) = &key.text {
        return Some(text.clone());
    }
    let Key::Named(named) = &key.logical_key else {
        return None;
    };
    let name = match named {
        NamedKey::Enter => "Enter",
        NamedKey::Backspace => "Backspace",
        NamedKey::Delete => "Delete",
        NamedKey::Escape => "Escape",
        NamedKey::ArrowLeft => "ArrowLeft",
        NamedKey::ArrowRight => "ArrowRight",
        NamedKey::ArrowUp => "ArrowUp",
        NamedKey::ArrowDown => "ArrowDown",
        NamedKey::Home => "Home",
        NamedKey::End => "End",
        NamedKey::Tab => "Tab",
        NamedKey::Space => " ",
        _ => return None,
    };
    Some(name.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HostPlatform {
    MacOs,
    Other,
}

pub(super) const fn primary_modifier_for(
    platform: HostPlatform,
    control: bool,
    command: bool,
) -> bool {
    match platform {
        HostPlatform::MacOs => command,
        HostPlatform::Other => control,
    }
}

pub(super) fn primary_modifier_active(modifiers: ModifiersState) -> bool {
    let platform = if cfg!(target_os = "macos") {
        HostPlatform::MacOs
    } else {
        HostPlatform::Other
    };
    primary_modifier_for(platform, modifiers.control_key(), modifiers.super_key())
}

/// Moves the rows of a `0x00RRGGBB` page surface by `rows`.
///
/// Positive rows move content up (the user scrolled down). The exposed strip is
/// filled with `background`; the next correct frame replaces the approximation.
/// The caller has already checked that the frame is exactly `width * height`.
pub(super) fn shift_frame_rows(
    frame: &mut [u32],
    width: usize,
    height: usize,
    rows: i64,
    background: u32,
) {
    debug_assert_eq!(frame.len(), width.saturating_mul(height));
    if width == 0 || height == 0 || rows == 0 {
        return;
    }
    let shift = usize::try_from(rows.unsigned_abs())
        .unwrap_or(usize::MAX)
        .min(height);
    if rows > 0 {
        // Content moves up: rows [shift..] become [0..height-shift], and the
        // bottom strip is newly exposed.
        if shift < height {
            frame.copy_within(shift * width..width * height, 0);
        }
        frame[height.saturating_sub(shift) * width..].fill(background);
    } else {
        // Content moves down: rows [0..height-shift] become [shift..].
        if shift < height {
            frame.copy_within(0..width * (height - shift), shift * width);
        }
        frame[..shift * width].fill(background);
    }
}

pub(super) fn wheel_document_delta_y(delta: MouseScrollDelta, scale: f32) -> f32 {
    match delta {
        MouseScrollDelta::LineDelta(_, y) => -y * SCROLL_LINE_PIXELS,
        // Pixel deltas are physical on a high-DPI window; the document scrolls
        // in CSS pixels.
        MouseScrollDelta::PixelDelta(position) => -finite_f32(position.y) / scale.max(f32::EPSILON),
    }
}

pub(super) fn address_shortcut(key: &Key, shift: bool) -> Option<AddressCommand> {
    if key_character_is(key, "z") {
        Some(if shift {
            AddressCommand::Redo
        } else {
            AddressCommand::Undo
        })
    } else if key_character_is(key, "y") {
        Some(AddressCommand::Redo)
    } else if key_character_is(key, "x") {
        Some(AddressCommand::Cut)
    } else if key_character_is(key, "c") {
        Some(AddressCommand::Copy)
    } else if key_character_is(key, "v") {
        Some(AddressCommand::Paste)
    } else if key_character_is(key, "a") {
        Some(AddressCommand::SelectAll)
    } else {
        None
    }
}

/// Converts the native content area from physical to CSS pixels.
///
/// The window's `inner_size` and `ChromeLayout` are physical; layout, media
/// queries, script geometry and scroll offsets are CSS. Rounding at this one
/// boundary keeps a 2x 2360px window a 1180px viewport without accumulating a
/// per-frame error in the scroll position.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "window dimensions are positive integers bounded by the native surface limit"
)]
pub(super) fn css_content_viewport(
    size: WindowSize<u32>,
    chrome_height: u32,
    scale: f32,
) -> WindowSize<u32> {
    let scale = if scale.is_finite() && scale > 0.0 {
        f64::from(scale)
    } else {
        1.0
    };
    let width = (f64::from(size.width) / scale).round().max(1.0) as u32;
    let height = (f64::from(size.height.saturating_sub(chrome_height)) / scale)
        .round()
        .max(1.0) as u32;
    WindowSize::new(width, height)
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "winit coordinates and scale factors are finite and small"
)]
pub(super) fn finite_f32(value: f64) -> f32 {
    debug_assert!(value.is_finite());
    value as f32
}

pub(super) const fn theme_from_winit(theme: Theme) -> ChromeTheme {
    match theme {
        Theme::Light => ChromeTheme::Light,
        Theme::Dark => ChromeTheme::Dark,
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn application_icon() -> Result<winit::window::Icon, Box<dyn Error>> {
    let image = image_codec::load_from_memory_with_format(
        include_bytes!("../assets/render-256.png"),
        image_codec::ImageFormat::Png,
    )?
    .into_rgba8();
    let (width, height) = image.dimensions();
    Ok(winit::window::Icon::from_rgba(
        image.into_raw(),
        width,
        height,
    )?)
}

#[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
#[test]
fn embedded_application_icon_decodes() {
    assert!(application_icon().is_ok());
}

#[cfg(test)]
#[test]
fn active_display_interval_follows_monitor_refresh() {
    assert_eq!(
        display_frame_interval(Some(120_000)),
        Duration::from_nanos(8_333_333)
    );
    assert_eq!(
        display_frame_interval(Some(144_000)),
        Duration::from_nanos(6_944_444)
    );
    assert_eq!(
        display_frame_interval(None),
        Duration::from_nanos(16_666_666)
    );
    assert_eq!(
        display_frame_interval(Some(0)),
        display_frame_interval(None)
    );
}
