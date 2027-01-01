//! Native browser shell for the self-owned Rust rendering pipeline.
#![allow(clippy::cast_precision_loss)]
use crate::ACTIVE_PAGE_TURN_BUDGET;
use crate::fetch_handles::CachedBatchHandle;
use crate::fetch_handles::CachedRequestHandle;
use crate::frame::surface_to_softbuffer;
use crate::interaction_state;
use crate::interaction_state::FocusSource;
use crate::page_selection::PageSelection;
use crate::page_source::PageSource;
use crate::profile::ProfileCookies;
use crate::profile::ProfileStorage;
use render_browser::images::{
    DeferredLazyImage, ImageFetch, ImageFetchPlan, LazyImageViewport, admit_image_batch,
};
use render_browser::model::PageScrollState;
use render_browser::resources::StylesheetFetchPlan;
use render_browser::scripts::ScriptBatchPreparation;
use render_browser::scripts::ScriptFetchPlan;
use render_browser::scripts::ScriptResourceSeverity;
use render_browser::worker::RenderIdentity;
use render_core::css::computed::ComputedStyle;
use render_core::css::selector::{HoverDependencies, InteractionState};
use render_core::css::transition::TransitionState;
use render_core::document::DocumentRenderOptions;
use render_core::document::ExternalStyleSheetKey;
use render_core::document::ExternalStyleSheets;
use render_core::event_loop::{TaskId, TaskSource};
use render_core::image::ImageResourceKey;
use render_core::image::ImageResources;
use render_core::import_map::ImportMap;
use render_core::interaction::FocusNavigationDirection;
use render_core::interaction::hit_test::{
    HitTestError, InteractionLimits, InteractionScene, PointerDownMode, SelectionRect,
};
use render_core::js::DocumentReadyState;
use render_core::js::ElementRect;
use render_core::js::JsError;
use render_core::js::JsValue;
use render_core::layout::FragmentTree;
use render_core::layout::PhysicalPoint;
use render_core::layout::TextMeasurer;
use render_core::module_graph::ModuleGraph;
use render_core::navigation::HistoryEntry;
use render_core::navigation::NavigationLimits;
use render_core::navigation::SessionHistory;
use render_core::page::Page;
use render_core::page::PageDomEvent;
use render_core::page::PageError;
use render_core::page::PageJob;
use render_core::page::PageOptions;
use render_core::page::PagePumpOutcome;
use render_core::page::PageTask;
use render_core::paint::Color;
use render_core::paint::CompositorCache;
use render_core::paint::DisplayList;
use render_core::paint::PaintScene;
use render_core::paint::Surface;
use render_core::script::ScriptScheduling;
use render_net::Url;
use render_net::{FetchResponse, FetchResult};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::dpi::PhysicalSize as WindowSize;

/// Upper bound on event-loop turns drained while executing one prepared
/// classic-script batch.
///
/// The drain normally finishes once the queued scripts and their load/error
/// events have run (a handful of turns). A page whose scripts re-queue ready
/// tasks from within those tasks could otherwise keep the UI thread in this
/// loop forever, which blocks every other stage — network polling, render
/// commits, input — indefinitely. When the budget is hit the remaining work
/// stays in the page's event loop and drains through the normal bounded page
/// pump instead.
const SCRIPT_BATCH_TURN_BUDGET: usize = 1_024;

/// Wall-clock slice for one page pass. The pump can yield between callbacks
/// of a promise chain. Each individual JS callback runs to completion.
pub(super) const PAGE_TURN_TIME_BUDGET: Duration = Duration::from_millis(24);

type ScriptOrigin = (render_core::dom::NodeId, usize, Option<Url>);

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag tracks an independent pipeline stage: styles, scripts, images, pending rerender"
)]
pub(super) struct PageState {
    pub(super) zoom: render_browser::model::PageZoom,
    pub(super) navigation: PageNavigation<CachedRequestHandle>,
    pub(super) early: render_browser::pipeline::EarlyResources,
    pub(super) early_epoch: Option<render_browser::cache::CacheEpoch>,
    pub(super) page: Page,
    pub(super) geometry_host: Option<render_browser::geometry::GeometryHandle>,
    /// This document's `localStorage` as of the last sync with the profile.
    /// Changes are reported as a difference from it, so other documents of the
    /// same origin are not overwritten by a stale copy.
    pub(super) storage_baseline: Vec<(String, String)>,
    /// This document's serialized `IndexedDB` state as of the last profile sync.
    pub(super) indexed_db_baseline: String,
    pub(super) style_sheets: ExternalStyleSheets,
    /// Keys already submitted for this document. A failed stylesheet is not
    /// resubmitted on every paint; changing its URL creates a new key.
    pub(super) started_style_sheets: HashSet<ExternalStyleSheetKey>,
    pub(super) style_batch: Option<(
        StylesheetFetchPlan,
        Vec<FetchResult>,
        render_browser::pipeline::PreparedResources,
    )>,
    /// Fetched webfont bodies waiting for the next full render. `Arc` keeps the
    /// render payload clone cheap; the worker drops each body from this map once
    /// it has decoded it.
    pub(super) font_resources: Arc<HashMap<Url, Arc<[u8]>>>,
    /// Font URLs already submitted for this document, so a failed transfer is
    /// not retried on every frame.
    pub(super) attempted_fonts: HashSet<Url>,
    pub(super) pending_fonts: Option<PendingFonts>,
    pub(super) images: ImageResources,
    pub(super) initial_image_loads: Vec<ImageResourceKey>,
    /// Failed image loads are retried when their source changes, but not on
    /// every paint of the same broken URL.
    pub(super) attempted_images: HashSet<ImageResourceKey>,
    /// Distinguishes batches even when a navigation starts and cancels the
    /// old work before the document serial changes.
    pub(super) image_batch_serial: u64,
    /// Accepted offscreen lazy rectangles used to avoid expensive image
    /// rediscovery on unrelated root wheel events.
    pub(super) deferred_lazy_images: Vec<DeferredLazyImage>,
    /// Weak exact identity of the full layout that produced those rectangles.
    pub(super) deferred_lazy_layout: Option<std::sync::Weak<FragmentTree>>,
    pub(super) deferred_lazy_styles_generation: u64,
    pub(super) computed_styles: BTreeMap<render_core::dom::NodeId, ComputedStyle>,
    /// CSS transition targets and active transitions for this document.
    pub(super) transition_state: TransitionState,
    /// An active timeline on the last application pump needs one final
    /// sample when it becomes inactive, even if the clock crossed its end
    /// between two render requests.
    timeline_was_active: bool,
    /// The host's current `:hover`, `:active`, `:focus` and `:target` nodes.
    /// Every change schedules a full render, because these states participate
    /// in selector matching and cannot be applied by repainting an old frame.
    pub(super) interaction: InteractionState,
    /// Whether the last focus the user gave the page came from the keyboard.
    /// Script-initiated focus inherits it when deciding `:focus-visible`.
    keyboard_focus: bool,
    /// Script elements whose resource never compiled or loaded. Reported in the
    /// page health line; the page's own `error` listeners also saw them.
    pub(super) script_load_errors: usize,
    /// Uncaught exceptions from script tasks that did run.
    pub(super) script_runtime_errors: usize,
    /// Image resources whose transfer or decode failed.
    pub(super) image_errors: usize,
    pub(super) pending_images: Option<PendingImages>,
    pub(super) favicon: crate::app::favicon_worker::FaviconState,
    pub(super) styles_resolved: bool,
    pub(super) pending_style_sheets: Option<PendingStyleSheets>,
    pub(super) scripts_resolved: bool,
    pub(super) pending_scripts: Option<PendingScripts>,
    pub(super) compiling_scripts: Option<crate::app::compiler::PendingCompilation>,
    /// The document's import map, kept after the initial script plan so later
    /// dynamic imports resolve the same bare specifiers.
    pub(super) module_import_map: ImportMap,
    /// Dynamic `import()` loads waiting for render-net rounds.
    pub(super) pending_dynamic_imports: Vec<PendingDynamicImport>,
    /// A prepared script batch that finished while the page's first
    /// stylesheet batch was still loading. Stylesheets block script
    /// execution, not fetching, so the batch waits here in document order
    /// until the stylesheets resolve.
    pub(super) held_scripts: Option<ScriptBatchPreparation>,
    // Only these tasks block further script discovery and DOMContentLoaded.
    // Unrelated timers and native input retain their normal FIFO positions.
    script_origins: HashMap<TaskId, ScriptOrigin>,
    script_events: HashSet<TaskId>,
    pub(super) started_scripts: HashSet<render_core::dom::NodeId>,

    /// Modulepreload `<link>` elements whose `load` event has been queued.
    /// They are not fetched here: the `import()` the loader is waiting for
    /// performs the real fetch, so the event only releases that wait.
    pub(super) modulepreload_links: HashSet<render_core::dom::NodeId>,
    pub(super) initial_script_scan_completed: bool,
    /// The DOM changed in a page turn run from an input handler. The caller may
    /// ignore that turn's change flag, so the event loop takes this instead and
    /// repaints and rescans scripts for the page.
    pub(super) dom_changed_in_turn: bool,
    /// A DOM mutation (or style/image generation change) arrived while a
    /// render for this tab was already running. The running render stays
    /// committable, so instead of superseding it — which starves commits
    /// whenever mutations arrive faster than renders finish — the mutation is
    /// recorded here and the coordinator resubmits right after the commit.
    pub(super) render_dirty: bool,
    /// The viewport the coalesced request asked for. The committed
    /// `viewport` cannot stand in for it: a navigation resets that field to
    /// zero, and resubmitting a zero-sized viewport would cancel the tab
    /// instead of rendering the document the request was made for.
    pub(super) render_dirty_viewport: Option<WindowSize<u32>>,
    /// Canonical packed CPU raster when a full frame or CPU fallback owns
    /// the current pixels. Empty when the accepted GPU page owns RGBA below.
    pub(super) frame: Vec<u32>,
    /// A GPU-presented scroll frame can retain the worker's original RGBA
    /// allocation without also packing a complete CPU viewport. Exactly one
    /// of these representations owns the accepted page pixels at a time.
    pub(super) accepted_rgba: Option<Surface>,
    /// CSS-pixel viewport this document is laid out in. Script geometry, media
    /// queries, hit testing and scroll offsets all use this unit.
    pub(super) viewport: WindowSize<u32>,
    /// Physical pixel dimensions of `frame`. The device scale converts between
    /// this and `viewport`; they differ on a high-DPI window.
    pub(super) surface_size: WindowSize<u32>,
    /// The viewport the newest full-render request was made for. A frame for a
    /// different size must not be installed merely because it finished after a
    /// resize.
    pub(super) requested_viewport: WindowSize<u32>,
    /// The newest frame actually installed into `frame`. A later completion
    /// may be older than the newest submitted generation, but it must never
    /// replace a newer presented frame.
    pub(super) committed_render: Option<RenderIdentity>,
    /// Rule summary owned by the full rendered snapshot, never a later raster.
    pub(super) hover_dependencies: Option<(RenderIdentity, HoverDependencies)>,
    pub(super) display_list: Option<Arc<DisplayList>>,
    /// The fragment tree of the last committed full render. Page hit testing
    /// and selection geometry are bound to exactly this snapshot.
    pub(super) fragments: Option<Arc<FragmentTree>>,
    /// Native page text selection for this tab.
    pub(super) page_selection: PageSelection,
    pub(super) paint_scene: Option<Arc<PaintScene>>,
    pub(super) retained_raster: Option<Arc<render_core::paint::RetainedFrame>>,
    pub(super) retained_layout: Option<Arc<render_core::document::RetainedLayout>>,
    pub(super) layout_reused: bool,
    pub(super) style_reused_roots: Option<usize>,
    pub(super) retained_raster_tiles: Option<usize>,
    /// Resource IDs are local to the accepted scene, not the live network store.
    pub(super) paint_images: ImageResources,
    /// Retained compositor for scroll frames, when the scene is compositable.
    pub(super) compositor: Option<Arc<CompositorCache>>,
    pub(super) geometry: BTreeMap<u64, ElementRect>,
    pub(super) nested_hit_clips: BTreeMap<u64, ElementRect>,
    pub(super) hit_bands: std::cell::OnceCell<crate::content_interaction::HitBands>,
    pub(super) raster_background: Color,
    pub(super) scroll: PageScrollState,
    pub(super) history: SessionHistory,
    /// The number of the document on show. Each history entry records the
    /// number of the document it was made in.
    pub(super) document_serial: u64,
    /// The highest document number handed out so far.
    last_document_serial: u64,
    pub(super) dom_revision: u64,
    pub(super) external_styles_generation: u64,
    pub(super) render_generation: u64,
    pub(super) expected_render: Option<RenderIdentity>,
    /// A scroll frame submitted to the dedicated compositor worker. This is
    /// separate from `expected_render`, so a slow full render can stay in
    /// flight while independently composed scroll frames commit.
    pub(super) expected_compositor: Option<RenderIdentity>,
    /// A scroll arrived while a compositor frame was already in flight. The
    /// newest offset is submitted when that frame commits instead of queueing
    /// one composite per wheel event.
    pub(super) compositor_dirty: bool,
    /// Wall-clock anchor for the page's virtual event-loop clock.
    pub(super) created_at: Instant,
    /// One host input event waiting for its actual DOM result. A completed
    /// result is retained until the host runs the ordered default action.
    pub(super) native_input_task: Option<(TaskId, Option<bool>)>,
}

pub(super) struct PageNavigation<H> {
    pub(super) committed: PageSource,
    pub(super) pending: Option<PendingNavigation<H>>,
}

/// Serial zero is never assigned to an installed document. A preview job
/// with this serial can only enter its pending navigation's pixel slot.
pub(super) const PROVISIONAL_DOCUMENT_SERIAL: u64 = 0;

pub(super) struct PendingNavigation<H> {
    pub(super) preview_identity: Option<RenderIdentity>,
    pub(super) preview_presented_identity: Option<RenderIdentity>,
    pub(super) preview_inflight_image_keys: Vec<ImageResourceKey>,
    pub(super) preview_presented_image_keys: Vec<ImageResourceKey>,
    pub(super) preview_pixels: Option<(Vec<u32>, WindowSize<u32>)>,
    pub(super) stream: Option<Arc<render_browser::pipeline::NavigationStream>>,
    pub(super) final_parse: Option<PendingFinalParse>,
    pub(super) requested_url: Url,
    pub(super) handle: H,
    /// Wall-clock anchor for stall reporting; a navigation or resource batch
    /// that stays in flight this long is surfaced on stderr once.
    pub(super) since: Instant,
    pub(super) stall_reported: bool,
}

/// The HTTP completion remains owned by this pending navigation while a
/// bounded parser job is admitted or running. Dropping the navigation drops
/// any parked allocation or receiver without ever installing stale results.
pub(super) struct PendingFinalParse {
    pub(super) epoch: render_browser::cache::CacheEpoch,
    pub(super) state: FinalParseState,
}

pub(super) enum FinalParseState {
    Waiting(Box<FetchResponse>),
    Running(std::sync::mpsc::Receiver<FetchResponse>),
}

/// A resource batch in flight, with the wall-clock anchor for stall
/// reporting (`since`/`stall_reported`).
pub(super) struct PendingStyleSheets {
    pub(super) plan: StylesheetFetchPlan,
    pub(super) handle: CachedBatchHandle,
    pub(super) since: Instant,
    pub(super) stall_reported: bool,
}

pub(super) struct PendingScripts {
    pub(super) plan: ScriptFetchPlan,
    pub(super) handle: CachedBatchHandle,
    pub(super) since: Instant,
    pub(super) stall_reported: bool,
    /// Set while the batch is fetching module dependencies rather than the
    /// scripts themselves: the batch already prepared, and the requests whose
    /// results are in flight.
    pub(super) module_phase: Option<ModulePhase>,
}

pub(super) struct ModulePhase {
    pub(super) preparation: ScriptBatchPreparation,
    pub(super) requests: Vec<render_net::FetchRequest>,
}

/// One dynamic-import module graph being fetched a round at a time.
pub(super) struct PendingDynamicImport {
    /// Correlation id from the JavaScript runtime.
    pub(super) request_id: u64,
    pub(super) entry_key: String,
    pub(super) graph: ModuleGraph,
    /// Restricts every hop of a child document's asynchronous module graph.
    pub(super) nested_origin: Option<String>,
    pub(super) handle: Option<CachedBatchHandle>,
    pub(super) requests: Vec<render_net::FetchRequest>,
    pub(super) since: Instant,
    pub(super) stall_reported: bool,
}

pub(super) struct PendingImages {
    pub(super) plan: ImageFetchPlan,
    pub(super) handle: CachedBatchHandle,
    pub(super) serial: u64,
    pub(super) decode: Option<(Vec<usize>, crate::app::image_decoder::DecodeReply)>,
    pub(super) since: Instant,
    pub(super) stall_reported: bool,
}

pub(super) struct PendingFonts {
    pub(super) plan: render_browser::font_faces::FontFetchPlan,
    pub(super) handle: CachedBatchHandle,
    pub(super) since: Instant,
    pub(super) stall_reported: bool,
}

impl<H> PageNavigation<H> {
    pub(super) fn new(committed: PageSource) -> Self {
        Self {
            committed,
            pending: None,
        }
    }

    pub(super) fn begin(&mut self, requested_url: Url, handle: H) {
        if let Some(stream) = self.pending.as_ref().and_then(|p| p.stream.as_ref()) {
            stream.cancel_speculation();
        }
        self.pending = Some(PendingNavigation {
            preview_identity: None,
            preview_presented_identity: None,
            preview_inflight_image_keys: Vec::new(),
            preview_presented_image_keys: Vec::new(),
            preview_pixels: None,
            stream: None,
            final_parse: None,
            requested_url,
            handle,
            since: Instant::now(),
            stall_reported: false,
        });
    }

    pub(super) fn commit(&mut self, source: PageSource) {
        if let Some(stream) = self.pending.as_ref().and_then(|p| p.stream.as_ref()) {
            stream.cancel_speculation();
        }
        self.committed = source;
        self.pending = None;
    }

    pub(super) fn take_pending(&mut self) -> Option<PendingNavigation<H>> {
        self.pending.take()
    }

    pub(super) fn pending_url(&self) -> Option<&Url> {
        self.pending.as_ref().map(|pending| &pending.requested_url)
    }

    pub(super) const fn committed(&self) -> &PageSource {
        &self.committed
    }
}

/// The number of the first document a page shows.
const FIRST_DOCUMENT_SERIAL: u64 = 1;

/// The interpreter budget for a page. `RENDER_JS_STEPS` overrides the
/// per-script step limit, so an anti-bot bundle that legitimately needs more
/// interpreted steps can be diagnosed without rebuilding.
pub(super) fn runtime_limits() -> render_core::js::RuntimeLimits {
    let mut limits = render_core::js::RuntimeLimits::default();
    if let Ok(value) = std::env::var("RENDER_JS_STEPS")
        && let Ok(steps) = value.parse::<usize>()
    {
        limits.max_execution_steps = steps;
    }
    limits
}

fn page_options() -> PageOptions {
    PageOptions {
        runtime_limits: runtime_limits(),
        ..PageOptions::default()
    }
}

/// `RENDER_PROBE_SCRIPT` inserts one diagnostic script as the first script of
/// the document. It is site-neutral: the file is whatever the operator writes,
/// and the insertion point is the document's own `<head>` (or `<html>`), so a
/// probe observes the page before any page script runs without changing the
/// URL, origin or cookies.
fn page_html_with_probe(html: &str) -> std::borrow::Cow<'_, str> {
    let Ok(path) = env::var("RENDER_PROBE_SCRIPT") else {
        return std::borrow::Cow::Borrowed(html);
    };
    let script = match fs::read_to_string(&path) {
        Ok(script) => script,
        Err(error) => {
            eprintln!("render-browser probe script not loaded from {path}: {error}");
            return std::borrow::Cow::Borrowed(html);
        }
    };
    let probe = format!("<script>{script}</script>");
    let lower = html.to_ascii_lowercase();
    for anchor in ["<head", "<html"] {
        if let Some(start) = lower.find(anchor)
            && let Some(end) = html[start..].find('>')
        {
            let at = start + end + 1;
            let mut output = String::with_capacity(html.len() + probe.len());
            output.push_str(&html[..at]);
            output.push_str(&probe);
            output.push_str(&html[at..]);
            return output.into();
        }
    }
    let mut output = String::with_capacity(html.len() + probe.len());
    output.push_str(&probe);
    output.push_str(html);
    output.into()
}

fn page_scene<'a>(
    dom: &'a render_core::dom::Dom,
    fragments: &'a FragmentTree,
    fonts: &'a dyn TextMeasurer,
    scroll_y: f32,
) -> Option<InteractionScene<'a>> {
    InteractionScene::new(
        dom,
        fragments,
        fonts,
        PhysicalPoint {
            x: 0.0,
            y: scroll_y,
        },
        InteractionLimits::default(),
    )
    .ok()
}

impl PageState {
    pub(super) fn has_accepted_raster(&self) -> bool {
        self.accepted_rgba.is_some() || !self.frame.is_empty()
    }

    pub(super) fn clear_accepted_raster(&mut self) {
        self.accepted_rgba = None;
        self.frame.clear();
    }

    pub(super) fn install_packed_raster(&mut self, pixels: Vec<u32>) {
        self.accepted_rgba = None;
        self.frame = pixels;
    }

    pub(super) fn install_surface_as_packed(&mut self, surface: &Surface) {
        // The accepted worker frame supersedes the previous RGBA allocation
        // even if the installed presenter now needs CPU pixels. Release the
        // old RGBA before allocating the new packed representation.
        self.accepted_rgba = None;
        self.frame = surface_to_softbuffer(surface);
    }

    pub(super) fn install_rgba_raster(&mut self, surface: Surface) {
        // Release the old packed allocation rather than retaining two
        // viewport-sized representations of an accepted GPU page.
        self.frame = Vec::new();
        self.accepted_rgba = Some(surface);
    }

    pub(super) fn ensure_packed_raster(&mut self) {
        if let Some(surface) = self.accepted_rgba.take() {
            self.frame = surface_to_softbuffer(&surface);
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!(
                    "render-browser materialized accepted GPU page rgba_bytes={} packed_bytes={}",
                    std::mem::size_of_val(surface.pixels()),
                    std::mem::size_of_val(self.frame.as_slice())
                );
            }
        }
    }

    pub(super) fn new(source: PageSource) -> Self {
        let mut first_entry = HistoryEntry::new(source.target.history_url());
        first_entry.document = Some(FIRST_DOCUMENT_SERIAL);
        let history = SessionHistory::new(first_entry, NavigationLimits::default())
            .expect("browser-created page URLs fit the session-history limits");
        let html = page_html_with_probe(&source.html);
        let mut page = Page::with_options_and_url_unrendered(
            &html,
            page_options(),
            &source.target.history_url(),
        );
        page.runtime_mut()
            .set_native_background_mse(std::env::var_os("RENDER_VIDEO_SYNC_DECODE").is_none());
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        page.runtime_mut().set_audio_output(crate::audio::open);
        let interaction =
            interaction_state::initial_state(page.document().dom(), &source.target.history_url());
        Self {
            zoom: render_browser::model::PageZoom::default(),
            navigation: PageNavigation::new(source),
            early: render_browser::pipeline::EarlyResources::default(),
            early_epoch: None,
            page,
            geometry_host: None,
            storage_baseline: Vec::new(),
            indexed_db_baseline: String::new(),
            style_sheets: ExternalStyleSheets::default(),
            started_style_sheets: HashSet::new(),
            style_batch: None,
            font_resources: Arc::new(HashMap::new()),
            attempted_fonts: HashSet::new(),
            pending_fonts: None,
            images: ImageResources::default(),
            initial_image_loads: Vec::new(),
            attempted_images: HashSet::new(),
            image_batch_serial: 0,
            deferred_lazy_images: Vec::new(),
            deferred_lazy_layout: None,
            deferred_lazy_styles_generation: 0,
            computed_styles: BTreeMap::new(),
            transition_state: TransitionState::default(),
            timeline_was_active: false,
            interaction,
            keyboard_focus: false,
            script_load_errors: 0,
            script_runtime_errors: 0,
            image_errors: 0,
            pending_images: None,
            favicon: crate::app::favicon_worker::FaviconState::default(),
            styles_resolved: false,
            pending_style_sheets: None,
            scripts_resolved: false,
            pending_scripts: None,
            compiling_scripts: None,
            module_import_map: ImportMap::default(),
            pending_dynamic_imports: Vec::new(),
            held_scripts: None,
            script_origins: HashMap::new(),
            script_events: HashSet::new(),
            started_scripts: HashSet::new(),
            modulepreload_links: HashSet::new(),
            initial_script_scan_completed: false,
            dom_changed_in_turn: false,
            render_dirty: false,
            render_dirty_viewport: None,
            frame: Vec::new(),
            accepted_rgba: None,
            viewport: WindowSize::new(0, 0),
            surface_size: WindowSize::new(0, 0),
            requested_viewport: WindowSize::new(0, 0),
            committed_render: None,
            hover_dependencies: None,
            display_list: None,
            fragments: None,
            page_selection: PageSelection::default(),
            paint_scene: None,
            retained_raster: None,
            retained_layout: None,
            layout_reused: false,
            style_reused_roots: None,
            retained_raster_tiles: None,
            paint_images: ImageResources::default(),
            compositor: None,
            geometry: BTreeMap::new(),
            nested_hit_clips: BTreeMap::new(),
            hit_bands: std::cell::OnceCell::new(),
            raster_background: DocumentRenderOptions::default().raster_background,
            scroll: PageScrollState::default(),
            history,
            document_serial: FIRST_DOCUMENT_SERIAL,
            last_document_serial: FIRST_DOCUMENT_SERIAL,
            dom_revision: 1,
            external_styles_generation: 0,
            render_generation: 0,
            expected_render: None,
            expected_compositor: None,
            compositor_dirty: false,
            created_at: Instant::now(),
            native_input_task: None,
        }
    }

    /// The origin whose `localStorage` this document shares with the profile.
    /// Only tuple origins (`http` and `https`) persist. Opaque origins such as
    /// `file:` and `about:` documents keep their storage for the document only.
    pub(super) fn local_storage_origin(&self) -> Option<String> {
        let origin = self.navigation.committed().target.history_url().origin();
        origin.is_tuple().then(|| origin.ascii_serialization())
    }

    /// Seed this document's `localStorage` from the profile. Call it after the
    /// document is created and before it runs any script.
    pub(super) fn restore_local_storage(&mut self, storage: &ProfileStorage) {
        let Some(origin) = self.local_storage_origin() else {
            return;
        };
        let entries = storage.area(&origin);
        self.page.runtime_mut().seed_local_storage(&entries);
        self.storage_baseline = entries;
    }

    /// Write this document's `localStorage` changes to the profile, relative to
    /// the copy it started from.
    pub(super) fn sync_local_storage(&mut self, storage: &mut ProfileStorage) {
        let Some(origin) = self.local_storage_origin() else {
            return;
        };
        let current = self.page.runtime().local_storage_entries();
        if current == self.storage_baseline {
            return;
        }
        storage.apply_changes(&origin, &self.storage_baseline, &current);
        self.storage_baseline = current;
    }

    /// Seed this document's `IndexedDB` state from the profile. Call it after
    /// the document is created and before it runs any script.
    pub(super) fn restore_indexed_db(&mut self, storage: &ProfileStorage) {
        let Some(origin) = self.local_storage_origin() else {
            return;
        };
        let data = storage.indexed_db_area(&origin).unwrap_or_default();
        self.page.runtime_mut().seed_indexed_db(&data);
        self.indexed_db_baseline = data;
    }

    /// Write this document's `IndexedDB` state to the profile if it changed.
    pub(super) fn sync_indexed_db(&mut self, storage: &mut ProfileStorage) {
        let Some(origin) = self.local_storage_origin() else {
            return;
        };
        let current = self.page.runtime().indexed_db_data();
        if current == self.indexed_db_baseline {
            return;
        }
        storage.apply_indexed_db(&origin, &current);
        self.indexed_db_baseline = current;
    }

    #[cfg(test)]
    pub(super) fn set_source(&mut self, source: PageSource) {
        self.set_parsed_source(source, None);
    }

    pub(super) fn set_parsed_source(
        &mut self,
        source: PageSource,
        parsed: Option<render_core::document::Document>,
    ) {
        self.early = render_browser::pipeline::EarlyResources::default();
        self.early_epoch = None;
        self.cancel_style_sheets();
        self.cancel_scripts();
        self.favicon.reset(false);
        // A document switch cancels every running CSS transition. Dispatch the
        // cancellations in the old document before replacing its runtime.
        let cancellations = self
            .transition_state
            .cancel_all(self.created_at.elapsed().as_secs_f32());
        for event in &cancellations {
            let _ = self
                .page
                .queue_dom_event(PageDomEvent::from_transition(event));
        }
        if !cancellations.is_empty() {
            let _ = self.run_page_turns();
        }
        let html = page_html_with_probe(&source.html);
        let document = parsed
            .filter(|_| matches!(html, std::borrow::Cow::Borrowed(_)))
            .unwrap_or_else(|| render_core::document::Document::parse(&html));
        self.page =
            Page::from_document_unrendered(document, page_options(), &source.target.history_url());
        self.script_origins.clear();
        self.script_events.clear();
        self.page
            .runtime_mut()
            .set_native_background_mse(std::env::var_os("RENDER_VIDEO_SYNC_DECODE").is_none());
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        self.page.runtime_mut().set_audio_output(crate::audio::open);
        self.navigation.commit(source);
        // The new document gets a number of its own, and the entry being shown
        // now belongs to it. Entries made in the old document keep its number, so
        // traversing to them loads rather than changing this document.
        self.last_document_serial += 1;
        self.document_serial = self.last_document_serial;
        self.history.current_mut().document = Some(self.document_serial);
        self.style_sheets = ExternalStyleSheets::default();
        self.started_style_sheets.clear();
        self.style_batch = None;
        self.font_resources = Arc::new(HashMap::new());
        self.attempted_fonts.clear();
        self.cancel_fonts();
        self.images = ImageResources::default();
        self.initial_image_loads.clear();
        self.attempted_images.clear();
        self.deferred_lazy_images.clear();
        self.deferred_lazy_layout = None;
        self.deferred_lazy_styles_generation = 0;
        self.computed_styles.clear();
        self.transition_state = TransitionState::default();
        self.timeline_was_active = false;
        self.geometry_host = None;
        self.interaction = interaction_state::initial_state(
            self.page.document().dom(),
            &self.navigation.committed().target.history_url(),
        );
        self.keyboard_focus = false;
        self.script_load_errors = 0;
        self.script_runtime_errors = 0;
        self.image_errors = 0;
        self.styles_resolved = false;
        self.scripts_resolved = false;
        self.started_scripts.clear();
        self.modulepreload_links.clear();
        self.initial_script_scan_completed = false;
        self.render_dirty = false;
        self.render_dirty_viewport = None;
        self.clear_accepted_raster();
        self.viewport = WindowSize::new(0, 0);
        self.surface_size = WindowSize::new(0, 0);
        self.requested_viewport = WindowSize::new(0, 0);
        self.committed_render = None;
        self.hover_dependencies = None;
        self.display_list = None;
        self.fragments = None;
        // The replaced document cannot keep offsets into the old DOM.
        self.page_selection.clear();
        self.paint_scene = None;
        self.retained_raster = None;
        self.retained_layout = None;
        self.layout_reused = false;
        self.style_reused_roots = None;
        self.retained_raster_tiles = None;
        self.paint_images = ImageResources::default();
        self.compositor = None;
        self.geometry.clear();
        self.nested_hit_clips.clear();
        self.hit_bands.take();
        self.scroll.reset();
        self.dom_revision = self.page.document().dom().revision().as_u64();
        self.external_styles_generation = 0;
        self.expected_render = None;
        self.expected_compositor = None;
        self.compositor_dirty = false;
        self.created_at = Instant::now();
        self.native_input_task = None;
        render_core::paint::prune_unused_scaled_images();
    }

    /// Start a page selection at `point` when it lands on rendered text.
    /// Returns the hit node for the deferred click, or `None` for blank or
    /// non-text content, in which case the shell keeps its ordinary
    /// click/focus behavior.
    ///
    /// # Errors
    ///
    /// Returns an interaction error for invalid coordinates or exhausted
    /// traversal budgets.
    pub(super) fn begin_page_selection(
        &mut self,
        fonts: &dyn TextMeasurer,
        point: PhysicalPoint,
        mode: PointerDownMode,
    ) -> Result<Option<render_core::dom::NodeId>, HitTestError> {
        let Some(fragments) = self.fragments.as_deref() else {
            return Ok(None);
        };
        let Some(scene) = page_scene(
            self.page.document().dom(),
            fragments,
            fonts,
            self.scroll.offset_y(),
        ) else {
            return Ok(None);
        };
        let hit = scene.hit_test(point)?;
        let Some(hit) = hit.filter(|hit| hit.text_position.is_some()) else {
            return Ok(None);
        };
        let outcome = self.page_selection.begin(&scene, point, mode)?;
        if outcome.selection_changed {
            self.publish_page_selection();
        }
        Ok(outcome.selection_changed.then_some(hit.node))
    }

    /// Extend a page selection gesture to `point`.
    ///
    /// # Errors
    ///
    /// Returns an interaction error for invalid coordinates or exhausted
    /// traversal budgets.
    pub(super) fn drag_page_selection(
        &mut self,
        fonts: &dyn TextMeasurer,
        point: PhysicalPoint,
    ) -> Result<bool, HitTestError> {
        let Some(fragments) = self.fragments.as_deref() else {
            return Ok(false);
        };
        let Some(scene) = page_scene(
            self.page.document().dom(),
            fragments,
            fonts,
            self.scroll.offset_y(),
        ) else {
            return Ok(false);
        };
        let outcome = self.page_selection.drag(&scene, point)?;
        Ok(outcome.selection_changed)
    }

    /// Finish a page selection gesture and report whether it was a drag.
    /// The final range is published to the DOM Selection so `window`
    /// `getSelection()` and copy both observe the same boundaries.
    ///
    /// # Errors
    ///
    /// Returns an interaction error for invalid coordinates or exhausted
    /// traversal budgets.
    pub(super) fn finish_page_selection(
        &mut self,
        fonts: &dyn TextMeasurer,
        point: PhysicalPoint,
        document_base_url: &Url,
    ) -> Result<bool, HitTestError> {
        let Some(fragments) = self.fragments.as_deref() else {
            return Ok(false);
        };
        let Some(scene) = page_scene(
            self.page.document().dom(),
            fragments,
            fonts,
            self.scroll.offset_y(),
        ) else {
            return Ok(false);
        };
        let dragged = self.page_selection.is_dragged();
        self.page_selection
            .finish(&scene, point, document_base_url)?;
        self.publish_page_selection();
        Ok(dragged)
    }

    /// Mirror the native selection into the DOM's live Selection API.
    fn publish_page_selection(&mut self) {
        let anchor = self.page_selection.selection().anchor();
        let focus = self.page_selection.selection().focus();
        let document = self.page.document().dom().document();
        let dom = self.page.document_mut().dom_mut();
        match (anchor, focus) {
            (Some(anchor), Some(focus)) => {
                let _ = dom.selection_set_base_and_extent(
                    document,
                    render_core::dom::BoundaryPoint {
                        node: anchor.container,
                        offset: anchor.offset,
                    },
                    render_core::dom::BoundaryPoint {
                        node: focus.container,
                        offset: focus.offset,
                    },
                );
            }
            _ => {
                let _ = dom.selection_remove_all_ranges(document);
            }
        }
    }

    pub(super) fn clear_page_selection(&mut self) {
        if self.page_selection.is_empty() {
            return;
        }
        self.page_selection.clear();
        self.publish_page_selection();
    }

    /// Reconcile the selection with DOM mutations applied since it was made.
    pub(super) fn repair_page_selection(&mut self) -> bool {
        let repair = self.page_selection.repair(self.page.document().dom());
        if repair == render_core::interaction::SelectionRepair::Unchanged {
            return false;
        }
        self.publish_page_selection();
        true
    }

    #[must_use]
    pub(super) fn has_page_selection(&self) -> bool {
        self.page_selection.has_visible_range()
    }

    #[must_use]
    pub(super) fn page_selection_rects(&self, fonts: &dyn TextMeasurer) -> Vec<SelectionRect> {
        let Some(fragments) = self.fragments.as_deref() else {
            return Vec::new();
        };
        let Some(scene) = page_scene(
            self.page.document().dom(),
            fragments,
            fonts,
            self.scroll.offset_y(),
        ) else {
            return Vec::new();
        };
        self.page_selection
            .geometry(&scene)
            .map_or_else(|_| Vec::new(), |geometry| geometry.rects)
    }

    /// The text of the current DOM selection, which is the native page
    /// selection mirrored by [`Self::publish_page_selection`].
    #[must_use]
    pub(super) fn page_selection_text(&self) -> String {
        let dom = self.page.document().dom();
        dom.selection_to_string(dom.document()).unwrap_or_default()
    }

    /// Replaces the actual hover chain, while only requesting a style pass
    /// when the changed members may affect the current parsed rules. Never
    /// suppress the state or scroll events, even when no selector observes it.
    pub(super) fn set_hovered(&mut self, node: Option<render_core::dom::NodeId>) -> bool {
        let dom = self.page.document().dom();
        let hovered = interaction_state::ancestor_set(dom, node);
        if self.interaction.hovered == hovered {
            return false;
        }
        let could_affect_style =
            self.hover_dependencies
                .as_ref()
                .is_none_or(|(identity, dependencies)| {
                    // A pending DOM/style update or a different viewport might
                    // introduce new rules. Fall back until a matching full frame lands.
                    let fresh = identity.document_serial == self.document_serial
                        && identity.dom_revision == dom.revision().as_u64()
                        && identity.external_styles_generation == self.external_styles_generation
                        && identity.viewport.width == self.requested_viewport.width
                        && identity.viewport.height == self.requested_viewport.height
                        && self.expected_render.is_none()
                        && !self.render_dirty
                        && self.style_batch.is_none()
                        && self.pending_style_sheets.is_none()
                        && self.committed_render.is_some_and(|committed| {
                            committed.dark_mode == identity.dark_mode
                                && committed.device_scale.to_bits()
                                    == identity.device_scale.to_bits()
                        });
                    !fresh
                        || dependencies.may_affect(
                            dom,
                            self.interaction
                                .hovered
                                .symmetric_difference(&hovered)
                                .copied(),
                        )
                });
        self.interaction.hovered = hovered;
        could_affect_style
    }

    /// Replaces the active chain synchronously even when no parsed stylesheet
    /// can observe it. Request a full frame unless absence is proven by the
    /// exact current rendered style metadata, never by the input target.
    pub(super) fn set_active(&mut self, node: Option<render_core::dom::NodeId>) -> bool {
        let dom = self.page.document().dom();
        let active = interaction_state::ancestor_set(dom, node);
        if self.interaction.active == active {
            return false;
        }
        let could_affect_style =
            self.hover_dependencies
                .as_ref()
                .is_none_or(|(identity, dependencies)| {
                    let fresh = identity.document_serial == self.document_serial
                        && identity.dom_revision == dom.revision().as_u64()
                        && identity.external_styles_generation == self.external_styles_generation
                        && identity.viewport.width == self.requested_viewport.width
                        && identity.viewport.height == self.requested_viewport.height
                        && self.expected_render.is_none()
                        && self.expected_compositor.is_none()
                        && !self.render_dirty
                        && self.styles_resolved
                        && self.style_batch.is_none()
                        && self.pending_style_sheets.is_none()
                        && self.navigation.pending.is_none()
                        && self.committed_render.is_some_and(|committed| {
                            committed.document_serial == identity.document_serial
                                && committed.dom_revision == identity.dom_revision
                                && committed.external_styles_generation
                                    == identity.external_styles_generation
                                && committed.viewport == identity.viewport
                                && committed.dark_mode == identity.dark_mode
                                && committed.device_scale.to_bits()
                                    == identity.device_scale.to_bits()
                        });
                    !fresh || dependencies.active_may_affect()
                });
        self.interaction.active = active;
        could_affect_style
    }

    /// Moves focus through the script runtime's focusing steps and reports
    /// whether selector matching changed.
    ///
    /// The steps fire `blur`/`focusout`/`focus`/`focusin` and store the result
    /// on the DOM, so `document.activeElement` and the `:focus` cascade read
    /// the same value. `source` decides `:focus-visible`: keyboard navigation
    /// always shows the ring, a pointer press only on text entry, and script
    /// focus inherits the last real input. `None` blurs.
    ///
    /// # Errors
    ///
    /// Returns the typed error of a focus listener that throws.
    pub(super) fn focus(
        &mut self,
        node: Option<render_core::dom::NodeId>,
        source: FocusSource,
    ) -> Result<bool, JsError> {
        let transition = match node {
            Some(node) => self.page.focus_element(node)?,
            None => self.page.blur_focused()?,
        };
        if source != FocusSource::Script {
            self.keyboard_focus = source == FocusSource::Keyboard;
        }
        Ok(self.record_focus(transition.current, source))
    }

    /// Moves focus one step through the sequential focus order, wrapping at
    /// either end, and reports whether selector matching changed.
    ///
    /// # Errors
    ///
    /// Returns the typed error of a focus listener that throws.
    pub(super) fn advance_focus(
        &mut self,
        direction: FocusNavigationDirection,
    ) -> Result<bool, JsError> {
        let transition = self.page.advance_focus(direction)?;
        self.keyboard_focus = true;
        Ok(self.record_focus(transition.current, FocusSource::Keyboard))
    }

    /// Copies focus changes made by scripts into the host interaction state.
    /// Returns whether the `:focus` cascade needs a new frame.
    pub(super) fn sync_focused_from_dom(&mut self) -> bool {
        let focused = self.page.document().dom().focused_element();
        self.record_focus(focused, FocusSource::Script)
    }

    fn record_focus(
        &mut self,
        focused: Option<render_core::dom::NodeId>,
        source: FocusSource,
    ) -> bool {
        let visible = focused.filter(|node| {
            interaction_state::focus_visible(
                self.page.document().dom(),
                *node,
                source,
                self.keyboard_focus,
            )
        });
        if self.interaction.focused == focused && self.interaction.focus_visible == visible {
            return false;
        }
        self.interaction.focused = focused;
        self.interaction.focus_visible = visible;
        true
    }

    /// Recomputes `:target` after a URL change and reports whether it changed.
    pub(super) fn set_target_url(&mut self, url: &Url) -> bool {
        let target = interaction_state::target_node(self.page.document().dom(), url);
        if self.interaction.target == target {
            return false;
        }
        self.interaction.target = target;
        true
    }

    pub(super) fn cancel_pending(&mut self) {
        self.early = render_browser::pipeline::EarlyResources::default();
        if let Some(pending) = self.navigation.take_pending() {
            if let Some(stream) = pending.stream {
                stream.cancel_speculation();
            }
            pending.handle.cancel();
        }
        self.cancel_style_sheets();
        self.cancel_scripts();
        self.cancel_fonts();
        self.cancel_images();
        self.favicon.cancel();
    }

    pub(super) fn cancel_style_sheets(&mut self) {
        if let Some(pending) = self.pending_style_sheets.take() {
            pending.handle.cancel();
        }
    }

    pub(super) fn cancel_scripts(&mut self) {
        self.compiling_scripts = None;
        if let Some(pending) = self.pending_scripts.take() {
            pending.handle.cancel();
        }
        self.held_scripts = None;
    }

    pub(super) fn cancel_fonts(&mut self) {
        if let Some(pending) = self.pending_fonts.take() {
            pending.handle.cancel();
        }
    }

    pub(super) fn cancel_images(&mut self) {
        if let Some(pending) = self.pending_images.take() {
            pending.handle.cancel();
            // A cancelled batch never reports a result, so the elements it was
            // loading stop being pending: they are back to having no source,
            // which reads as complete with a zero natural size.
            for resource in &pending.plan.resources {
                if resource.key.source == render_core::image::ImageSource::Element {
                    self.page.document_mut().dom_mut().set_image_state(
                        resource.key.owner,
                        render_core::dom::ImageLoadState::Unavailable,
                    );
                }
            }
        }
    }

    /// The next round of module-dependency requests for a prepared batch,
    /// carrying the browser's cookies. Empty once the module graph is closed.
    pub(super) fn module_round_requests(
        preparation: &mut ScriptBatchPreparation,
        cookies: &ProfileCookies,
    ) -> Vec<render_net::FetchRequest> {
        preparation
            .pending_module_requests()
            .into_iter()
            .map(|request| cookies.decorate_request(request))
            .collect()
    }

    /// Moves `document.cookie` writes into the HTTP jar and seeds the JS jar
    /// with the HTTP cookies that apply to the committed document. Scripts set
    /// device/risk cookies through `document.cookie`, and the next XHR must
    /// carry them.
    pub(super) fn sync_js_cookies(&mut self, cookies: &mut ProfileCookies) {
        let url = self.navigation.committed().target.history_url();
        let writes = self.page.runtime_mut().take_pending_cookie_writes();
        for write in writes {
            if let Err(issue) = cookies.set_cookie(&url, &write) {
                eprintln!("browser cookie rejected: {}", issue.message);
            }
        }
        let header = cookies.cookie_header(&url);
        self.page.runtime_mut().set_document_cookies(&header);
    }

    pub(super) fn has_pending_script_batch(&self) -> bool {
        !self.script_origins.is_empty() || !self.script_events.is_empty()
    }

    pub(super) fn preparing_scripts(&self) -> bool {
        self.pending_scripts.is_some() || self.compiling_scripts.is_some()
    }

    pub(super) fn execute_script_batch(
        &mut self,
        preparation: ScriptBatchPreparation,
        cookies: &mut ProfileCookies,
    ) -> bool {
        self.sync_geometry_interaction();
        self.sync_js_cookies(cookies);
        let revision_before_execution = self.page.document().dom().revision();
        self.queue_script_batch(preparation);
        let deadline = Instant::now() + PAGE_TURN_TIME_BUDGET;
        if let Err(error) = self.pump_script_batch(SCRIPT_BATCH_TURN_BUDGET, Some(deadline)) {
            eprintln!("render-browser page turn failed: {error}");
        }
        if self.page.has_suspended_checkpoint() {
            return false;
        }
        self.sync_js_cookies(cookies);
        let scroll_changed = self.apply_pending_scroll_requests();
        self.dom_revision = self.page.document().dom().revision().as_u64();
        self.page.document().dom().revision() != revision_before_execution || scroll_changed
    }

    fn queue_script_batch(&mut self, preparation: ScriptBatchPreparation) {
        self.fire_script_element_errors(&preparation.diagnostics);
        let mut origins = preparation
            .scripts
            .iter()
            .enumerate()
            .map(|(input_order, script)| {
                (
                    script.scheduling,
                    script.source_order,
                    input_order,
                    script.owner,
                    script.final_url.clone(),
                )
            })
            .collect::<Vec<_>>();
        origins.sort_by_key(
            |(scheduling, source_order, input_order, _, _)| match scheduling {
                ScriptScheduling::ParserBlocking => (0, *source_order),
                ScriptScheduling::Async => (1, *input_order),
                ScriptScheduling::Defer => (2, *source_order),
            },
        );
        let queue = self.page.queue_prepared_scripts(
            preparation.revision,
            preparation.scripts.into_iter().map(Into::into).collect(),
        );
        let failed = queue
            .errors
            .iter()
            .filter_map(|error| match error {
                render_core::page::DocumentScriptQueueError::Queue {
                    owner,
                    source_order,
                    ..
                } => Some((*owner, *source_order)),
                _ => None,
            })
            .collect::<HashSet<_>>();
        for error in &queue.errors {
            eprintln!("render-browser could not queue classic script: {error}");
        }
        let origins = queue
            .queued
            .iter()
            .copied()
            .zip(
                origins
                    .into_iter()
                    .filter(|(_, source_order, _, owner, _)| {
                        !failed.contains(&(*owner, *source_order))
                    }),
            )
            .map(|(task, (_, source_order, _, owner, final_url))| {
                (task, (owner, source_order, final_url))
            })
            .collect::<HashMap<_, _>>();
        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            for (task, (owner, source_order, final_url)) in &origins {
                eprintln!(
                    "render-browser script task {task:?} node {owner:?} source {source_order} {}",
                    final_url.as_ref().map_or("inline", Url::as_str)
                );
            }
        }
        self.script_origins.extend(origins);
    }

    fn pump_script_batch(
        &mut self,
        turn_budget: usize,
        deadline: Option<Instant>,
    ) -> Result<PagePumpOutcome, PageError> {
        let mut outcome = PagePumpOutcome {
            executed_turns: 0,
            rendered_turns: 0,
            task_results: Vec::new(),
        };
        let watched = self.native_input_task.map(|(id, _)| id);
        while self.has_pending_script_batch() && outcome.executed_turns < turn_budget {
            if self
                .native_input_task
                .is_some_and(|(_, result)| result.is_some())
                || (outcome.executed_turns > 0 && deadline.is_some_and(|d| Instant::now() >= d))
            {
                break;
            }
            let turn_started = Instant::now();
            let turn = match self
                .page
                .run_one_turn_without_render_until(deadline, watched)
            {
                Ok(Some(turn)) => turn,
                Ok(None) => break,
                Err(error) => {
                    // A failed invalidation consumes the task. No completion
                    // can now release its ID. The normal queue still owns all
                    // unexecuted work, so release just the discovery barrier.
                    self.script_origins.clear();
                    self.script_events.clear();
                    self.scripts_resolved = false;
                    self.dom_changed_in_turn = true;
                    return Err(error);
                }
            };
            let task = turn.event_loop.task.id;
            let origin = self.script_origins.remove(&task);
            self.script_events.remove(&task);
            // HTML "execute the script element": one load per external
            // script, even on an uncaught exception. Microtasks don't fire it.
            if let Some((owner, _, Some(_))) = &origin {
                self.queue_script_event(*owner, "load");
            }
            for execution in turn.executions {
                if let Err(error) = &execution.result {
                    self.script_runtime_errors = self.script_runtime_errors.saturating_add(1);
                    self.report_script_failure(error, origin.as_ref());
                }
                if let PageJob::Task { id, .. } = execution.job {
                    outcome.task_results.push((id, execution.result));
                }
            }
            outcome.executed_turns += 1;
            let elapsed = turn_started.elapsed();
            if elapsed >= Duration::from_millis(250)
                && std::env::var_os("RENDER_DEBUG_FRAME").is_some()
            {
                let url = origin
                    .as_ref()
                    .and_then(|(_, _, url)| url.as_ref())
                    .map_or("inline", Url::as_str);
                eprintln!(
                    "render-browser slow script turn {elapsed:?} steps={} {url}",
                    self.page.runtime().steps_consumed()
                );
            }
            if watched == Some(task) {
                break;
            }
        }
        self.record_native_result(&outcome);
        Ok(outcome)
    }

    fn queue_script_event(&mut self, owner: render_core::dom::NodeId, event_type: &str) {
        let event = PageDomEvent::new(owner, event_type);
        match self
            .page
            .queue_task(TaskSource::Networking, PageTask::DispatchEvent(event))
        {
            Ok(id) => {
                self.script_events.insert(id);
            }
            Err(error) => eprintln!("render-browser could not queue script {event_type}: {error}"),
        }
    }

    /// Apply scroll targets requested by page script (`window.scrollTo`,
    /// `scrollBy`, `scroll` and `scrollIntoView`). The runtime owns the
    /// coordinates; this updates the tab's scroll state, queues the document
    /// `scroll` event and reports whether a repaint is needed.
    pub(super) fn apply_pending_scroll_requests(&mut self) -> bool {
        let targets = self.page.runtime_mut().take_pending_element_scroll();
        let nested_changed = !targets.is_empty();
        for target in targets {
            let _ = self
                .page
                .queue_dom_event(PageDomEvent::new(target, "scroll"));
        }
        let requests = self.page.runtime_mut().take_pending_scroll_requests();
        let mut changed = false;
        for request in requests {
            #[allow(clippy::cast_possible_truncation)]
            let target = request.y.max(0.0) as f32;
            changed |= self.scroll.scroll_to(target);
        }
        if changed {
            self.page.runtime_mut().install_viewport(
                self.viewport.width as f32,
                self.viewport.height as f32,
                0.0,
                self.scroll.offset_y(),
            );
            let document = self.page.document().dom().document();
            let _ = self
                .page
                .queue_dom_event(PageDomEvent::new(document, "scroll").bubbles(true));
            self.page.queue_pending_runtime_microtasks();
        }
        changed || nested_changed
    }

    /// Logs one script task failure, with the call-site lines the engine
    /// captured on the thrown error object when it has them.
    fn report_script_failure(
        &self,
        error: &render_core::js::JsError,
        origin: Option<&ScriptOrigin>,
    ) {
        let thrown = error.thrown_value();
        let detail = thrown
            .and_then(|value| self.page.runtime().error_message(value))
            .unwrap_or_else(|| error.message().to_owned());
        let position = error
            .position()
            .map(|(line, column)| format!(" at line {line}, column {column}"))
            .unwrap_or_default();
        let stack = thrown
            .and_then(|value| self.page.runtime().error_stack(value))
            .map(|stack| format!("\n{stack}"))
            .unwrap_or_default();
        if let Some((owner, source_order, final_url)) = origin {
            let url = final_url.as_ref().map_or("inline", Url::as_str);
            eprintln!(
                "render-browser classic script node {owner:?} source {source_order} {url} failed: {detail}{position}{stack}"
            );
        } else {
            eprintln!("render-browser classic script failed: {detail}{position}{stack}");
        }
    }

    /// Fires `error` at every script element whose resource failed to fetch or
    /// compile.
    ///
    /// HTML "execute the script element": a script whose result is null never
    /// runs, and the element gets an `error` event instead. Pages implement
    /// their own fallbacks on that event (CDN fallback chains, `<script
    /// onerror>` handlers), so dropping the script without firing it silently
    /// breaks them.
    fn fire_script_element_errors(
        &mut self,
        diagnostics: &[render_browser::scripts::ScriptResourceDiagnostic],
    ) {
        for diagnostic in diagnostics {
            if diagnostic.severity != ScriptResourceSeverity::Error {
                continue;
            }
            self.script_load_errors = self.script_load_errors.saturating_add(1);
            let Some(owner) = diagnostic.owner else {
                continue;
            };
            self.queue_script_event(owner, "error");
        }
    }

    /// Derive the committed page title from the document's `<title>` element,
    /// keeping the URL-based fallback when the document has none.
    ///
    /// Returns whether the committed title changed.
    pub(super) fn sync_committed_title(&mut self) -> bool {
        let derived = self.page.document_title().and_then(|title| {
            let trimmed = title.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        });
        let Some(title) = derived else {
            return false;
        };
        if self.navigation.committed().title == title {
            return false;
        }
        self.navigation.committed.title = title;
        true
    }

    /// Print buffered `console.*` output from the page's script runtime.
    pub(super) fn drain_console(&mut self) {
        for message in self.page.runtime_mut().take_console_messages() {
            eprintln!("[console.{}] {}", message.level.label(), message.text);
        }
    }

    /// Advance the page's virtual clock to real elapsed time and run every
    /// ready turn (timers, queued events, scripts).
    ///
    /// Returns whether any turn mutated the DOM plus per-task default-action
    /// results (`true` when the task's event was not `preventDefault()`-ed).
    /// Moves a loading document to `interactive` and dispatches
    /// `DOMContentLoaded` at the document, which bubbles. The event fires once per
    /// document, when its parser-blocking scripts have run. Returns whether the
    /// document changed while the handlers ran, or `None` if it was not fired.
    pub(super) fn fire_dom_content_loaded(&mut self) -> Option<bool> {
        if self.has_pending_script_batch()
            || self.page.runtime().document_ready_state() != DocumentReadyState::Loading
        {
            return None;
        }
        self.page
            .runtime_mut()
            .set_document_ready_state(DocumentReadyState::Interactive);
        let target = self.page.document().dom().document();
        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!("render-browser DOMContentLoaded dispatched");
        }
        let _ = self
            .page
            .queue_dom_event(PageDomEvent::new(target, "DOMContentLoaded").bubbles(true));
        Some(self.run_page_turns().0)
    }

    pub(super) fn admit_image_resources(&mut self, resources: Vec<ImageFetch>) -> Vec<ImageFetch> {
        let viewport = LazyImageViewport {
            geometry: &self.geometry,
            x: 0.0,
            y: self.scroll.offset_y(),
            width: self.viewport.width as f32,
            height: self.viewport.height as f32,
        };
        let accepted = (self.viewport == self.requested_viewport
            && self.style_batch.is_none()
            && self.pending_style_sheets.is_none()
            && self
                .fragments
                .as_ref()
                .is_some_and(|tree| tree.dom_revision == self.page.document().dom().revision()))
        .then_some(&viewport);
        let admission = admit_image_batch(
            resources,
            self.page.document().dom(),
            &self.computed_styles,
            accepted,
            true,
        );
        self.deferred_lazy_images = admission.deferred;
        self.deferred_lazy_layout = if accepted.is_some() && !self.deferred_lazy_images.is_empty() {
            self.fragments.as_ref().map(Arc::downgrade)
        } else {
            None
        };
        self.deferred_lazy_styles_generation = self.external_styles_generation;
        admission.resources
    }

    pub(super) fn deferred_lazy_image_reaches_viewport(&self) -> bool {
        !self.deferred_lazy_images.is_empty()
            && self.deferred_lazy_styles_generation == self.external_styles_generation
            && self.viewport == self.requested_viewport
            && self.fragments.as_ref().is_some_and(|tree| {
                tree.dom_revision == self.page.document().dom().revision()
                    && self
                        .deferred_lazy_layout
                        .as_ref()
                        .is_some_and(|layout| std::ptr::eq(layout.as_ptr(), Arc::as_ptr(tree)))
            })
            && self.deferred_lazy_images.iter().any(|image| {
                image.reaches_viewport(
                    0.0,
                    self.scroll.offset_y(),
                    self.viewport.width as f32,
                    self.viewport.height as f32,
                )
            })
    }

    fn images_block_document_load(&self) -> bool {
        let Some(pending) = self.pending_images.as_ref() else {
            return false;
        };
        let dom = self.page.document().dom();
        if pending
            .plan
            .resources
            .iter()
            .any(|resource| !render_browser::images::is_lazy_element(dom, &resource.key))
        {
            return true;
        }
        // A source added or made eager while lazy transfers are pending still
        // delays load. Existing unstarted offscreen lazy requests never do.
        if pending.plan.revision == dom.revision() {
            return false;
        }
        let plan = render_browser::images::plan_images_with_styles_and_context(
            self.page.document(),
            &self.computed_styles,
            &self.navigation.committed().target.history_url(),
            &self.images,
            render_core::image::ImageLimits::default(),
            render_core::image::ImageSelectionContext {
                viewport_width: self.viewport.width.max(1),
                viewport_height: self.viewport.height.max(1),
                device_pixel_ratio_milli: pending
                    .plan
                    .resources
                    .first()
                    .map_or(1_000, |resource| {
                        resource.key.selection_context.device_pixel_ratio_milli
                    }),
            },
        );
        plan.resources.iter().any(|resource| {
            !self.attempted_images.contains(&resource.key)
                && !render_browser::images::is_lazy_element(dom, &resource.key)
        })
    }

    /// Moves an interactive document to `complete` and dispatches `load` once
    /// nothing the document loaded is still in flight. The event targets the
    /// document and does not bubble, but it still reaches the window, as it always
    /// has here. Returns whether the document changed in the handlers, or `None`
    /// if the document was not ready for `load`.
    pub(super) fn fire_load_when_settled(&mut self) -> Option<bool> {
        if self.page.has_suspended_checkpoint()
            || self.has_pending_script_batch()
            || self.page.runtime().document_ready_state() != DocumentReadyState::Interactive
            || !self.styles_resolved
            || !self.scripts_resolved
            || self.held_scripts.is_some()
            || self.pending_scripts.is_some()
            || self.compiling_scripts.is_some()
            || self.pending_style_sheets.is_some()
            || self.pending_fonts.is_some()
            || self.images_block_document_load()
            || self.navigation.pending.is_some()
            || self.page.prepare_connected_frames()
        {
            return None;
        }
        self.page
            .runtime_mut()
            .set_document_ready_state(DocumentReadyState::Complete);
        let target = self.page.document().dom().document();
        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!("render-browser load dispatched");
        }
        let _ = self.page.queue_dom_event(PageDomEvent::new(target, "load"));
        let changed = self.run_page_turns().0;
        if let Ok(source) = std::env::var("RENDER_DEBUG_EVAL") {
            let _ = self.page.queue_script(source);
            let _ = self.run_page_turns();
        }
        Some(changed)
    }

    pub(super) fn queue_native_input(&mut self, event: PageDomEvent) -> Option<TaskId> {
        if self.native_input_task.is_some() {
            return None;
        }
        let task = self.page.queue_dom_event(event).ok()?;
        self.native_input_task = Some((task, None));
        Some(task)
    }

    pub(super) fn take_native_input_result(&mut self, task: TaskId) -> Option<bool> {
        let (tracked, result) = self.native_input_task?;
        if tracked != task {
            return None;
        }
        let result = result?;
        self.native_input_task = None;
        Some(result)
    }

    fn sync_geometry_interaction(&mut self) {
        if self
            .geometry_host
            .as_ref()
            .is_some_and(|host| host.update_interaction(&self.interaction))
        {
            self.page.runtime_mut().invalidate_element_geometry();
        }
    }

    pub(super) fn pump_native_aware(
        &mut self,
        now: Duration,
        turn_budget: usize,
        deadline: Option<Instant>,
    ) -> Result<PagePumpOutcome, PageError> {
        self.sync_geometry_interaction();
        if self
            .native_input_task
            .is_some_and(|(_, result)| result.is_some())
        {
            // Do not run subsequent event tasks ahead of an already resolved
            // default action; the app consumes this result before continuing.
            return Ok(PagePumpOutcome {
                executed_turns: 0,
                rendered_turns: 0,
                task_results: Vec::new(),
            });
        }
        let stop_after = self.native_input_task.map(|(task, _)| task);
        let batch = self.has_pending_script_batch();
        let result = if batch {
            self.page
                .advance_time_to(now)
                .and_then(|()| self.pump_script_batch(turn_budget, deadline))
        } else {
            self.page
                .pump_at_most_without_render_until_task(now, turn_budget, deadline, stop_after)
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                // A real pump error is different from a bounded yield. Mark
                // the watched event failed so the host cannot wait forever.
                if let Some((_, slot)) = &mut self.native_input_task {
                    *slot = Some(false);
                }
                return Err(error);
            }
        };
        if batch {
            if !self.has_pending_script_batch() {
                // The loading scan must continue even if all scripts only
                // installed listeners and never changed the DOM revision.
                self.scripts_resolved = false;
                self.dom_changed_in_turn = true;
            }
        } else {
            self.record_native_result(&outcome);
        }
        Ok(outcome)
    }

    fn record_native_result(&mut self, outcome: &PagePumpOutcome) {
        if let Some((tracked, slot)) = &mut self.native_input_task
            && let Some((_, result)) = outcome.task_results.iter().find(|(id, _)| id == tracked)
        {
            *slot = Some(match result {
                Ok(script) => matches!(script.value, JsValue::Boolean(true)),
                Err(error) => {
                    eprintln!("render-browser native input dispatch failed: {error}");
                    false
                }
            });
        }
    }

    pub(super) fn run_page_turns(
        &mut self,
    ) -> (bool, HashMap<render_core::event_loop::TaskId, bool>) {
        self.run_page_turns_with_budget(ACTIVE_PAGE_TURN_BUDGET)
    }

    /// Runs a same-document session-history traversal, then the turn its
    /// `popstate` handlers start, so their timers and microtasks settle before
    /// the caller repaints.
    pub(super) fn traverse_document_history(&mut self, url: &Url, state: Option<&str>) {
        self.page
            .runtime_mut()
            .set_history_position(self.history.current_index().get(), self.history.len());
        if let Err(error) = self.page.traverse_same_document(url, state) {
            eprintln!("render-browser popstate handler failed: {error}");
        }
        let _ = self.run_page_turns();
    }

    pub(super) fn run_page_turns_with_budget(
        &mut self,
        turn_budget: usize,
    ) -> (bool, HashMap<render_core::event_loop::TaskId, bool>) {
        self.sync_geometry_interaction();
        // `history.length` reflects the session list as of the turn's start.
        self.page
            .runtime_mut()
            .set_history_position(self.history.current_index().get(), self.history.len());
        let now = self.created_at.elapsed();
        let revision_before = if self.page.has_suspended_checkpoint() {
            self.dom_revision
        } else {
            self.page.document().dom().revision().as_u64()
        };
        let mut defaults = HashMap::new();
        let deadline = Instant::now() + PAGE_TURN_TIME_BUDGET;
        match self.pump_native_aware(now, turn_budget, Some(deadline)) {
            Ok(outcome) => {
                for (id, result) in outcome.task_results {
                    let default_allowed = match &result {
                        Ok(script) => matches!(script.value, JsValue::Boolean(true)),
                        // A throwing listener never prevents the default action.
                        Err(_) => true,
                    };
                    defaults.insert(id, default_allowed);
                }
            }
            Err(error) => eprintln!("render-browser page pump failed: {error}"),
        }
        self.drain_console();
        if self.page.has_suspended_checkpoint() {
            // Keep the published revision and pixels together. On resumption
            // compare to this revision, including changes from earlier slices.
            return (false, defaults);
        }
        self.dispatch_modulepreload_loads();
        let scroll_changed = self.apply_pending_scroll_requests();
        let revision_after = self.page.document().dom().revision().as_u64();
        self.dom_revision = revision_after;
        // Canvas pixels change outside the DOM revision; they are a repaint
        // reason of their own, exactly as they are in `Page::run_turn`.
        let canvas_changed = self.page.publish_canvas_changes();
        let changed = revision_after != revision_before || canvas_changed || scroll_changed;
        if changed {
            // Timers, event handlers and fetch callbacks may append scripts
            // long after the initial document scan completed.
            self.scripts_resolved = false;
            self.dom_changed_in_turn = true;
        }
        (changed, defaults)
    }

    /// Earliest wall-clock instant at which this page needs a wake-up.
    pub(super) fn next_wake_instant(&self) -> Option<Instant> {
        self.page
            .next_wake_deadline()
            .map(|deadline| self.created_at + deadline)
    }

    /// Whether the CSS animation clock or an active transition still needs
    /// frames at `now`.
    pub(super) fn has_active_timeline(&self, now: Duration) -> bool {
        self.transition_state
            .animations
            .active_at(now.as_secs_f32())
            .unwrap_or_else(|| {
                render_core::css::animation::any_animation_active(
                    self.computed_styles.values(),
                    now.as_secs_f32(),
                )
            })
            || self.transition_state.has_active()
            || self.page.has_active_web_animations()
    }

    /// Remember the sample time of a committed frame as well as pump time.
    /// A long script may span the whole remaining animation before the
    /// event loop gets another chance to observe it as active.
    pub(super) fn note_rendered_timeline(&mut self, sampled_at: Duration) {
        let active = self.has_active_timeline(sampled_at);
        self.timeline_was_active |= active;
    }

    /// Continue active timelines and guarantee a terminal render on the
    /// first pump at or beyond their end. Otherwise stopping the clock can
    /// leave a near-final interpolation displayed indefinitely; changing
    /// raster speed alone would then change a finite animation's last pixel.
    pub(super) fn timeline_frame_due(&mut self, now: Duration) -> (bool, bool) {
        let active = self.has_active_timeline(now);
        let was_active = std::mem::replace(&mut self.timeline_was_active, active);
        (active, active || was_active)
    }

    /// Releases module loaders that wait on a `<link rel=modulepreload>` load
    /// event. The loader's `import()` performs the transfer; the event only
    /// lifts the preload barrier, so no second fetch is issued here.
    fn dispatch_modulepreload_loads(&mut self) {
        let dom = self.page.document().dom();
        let mut pending = vec![dom.document()];
        let mut links = Vec::new();
        while let Some(node) = pending.pop() {
            if let Some(node_ref) = dom.node(node)
                && let render_core::dom::NodeKind::Element(element) = node_ref.kind()
                && element.local_name == "link"
                && element.attributes.iter().any(|attribute| {
                    attribute.local_name == "rel"
                        && attribute.value.split_ascii_whitespace().any(|token| {
                            token.eq_ignore_ascii_case("modulepreload")
                                || token.eq_ignore_ascii_case("preload")
                                || token.eq_ignore_ascii_case("stylesheet")
                        })
                })
                && !self.modulepreload_links.contains(&node)
            {
                links.push(node);
            }
            if let Some(children) = dom.children(node) {
                pending.extend(children.iter().copied());
            }
        }
        for node in links {
            self.modulepreload_links.insert(node);
            let _ = self.page.queue_dom_event(PageDomEvent::new(node, "load"));
        }
    }

    /// Whether the page still has script work that requires future turns.
    pub(super) fn has_pending_script_work(&self) -> bool {
        self.page.has_pending_immediate_work()
    }

    /// Whether a repaint was coalesced behind a render that has not reported a
    /// completion, so only the coordinator can still honour it.
    pub(super) const fn has_unresolved_render_request(&self) -> bool {
        self.render_dirty
    }
}

#[cfg(test)]
mod tests {
    use super::{DocumentReadyState, Duration, Instant, PageDomEvent, PageState, Url};
    use crate::page_source::home_source;
    use render_browser::scripts::{plan_classic_scripts, prepare_script_batch};
    use render_core::script::ScriptDiscoveryLimits;

    fn queued_batch(html: &str, external: bool) -> PageState {
        let mut source = home_source();
        source.html = html.into();
        let mut state = PageState::new(source);
        let base = Url::parse("https://example.test/").unwrap();
        let plan = plan_classic_scripts(
            state.page.document(),
            &base,
            ScriptDiscoveryLimits::default(),
        );
        let mut batch = prepare_script_batch(
            state.page.document(),
            &plan,
            Vec::new(),
            &render_core::js::RuntimeLimits::default(),
        );
        if external {
            // A compiled external script differs from the inline fixture by
            // its response URL. No transport is involved in this scheduler test.
            batch.scripts[0].final_url = Some(base.join("script.js").unwrap());
        }
        state.queue_script_batch(batch);
        state
    }

    #[test]
    fn committed_css_timeline_stops_hidden_loaders_but_keeps_real_terminal_frame() {
        use render_core::document::{DocumentBackends, DocumentRenderOptions, ExternalStyleSheets};
        use render_core::layout::SimpleTextMeasurer;
        use render_core::paint::{NoGlyphMasks, ReferenceTextShaper};
        let mut source = home_source();
        source.html = r"<!doctype html><style>
            #parent{display:none}#loader{animation:fade 1s linear infinite}
            #visible{width:20px;height:20px;background:red;animation:fade 1s linear forwards}
            @keyframes fade{from{opacity:0}to{opacity:1}}
            </style><div id=parent><div id=loader></div></div><div id=visible></div>"
            .into();
        let mut state = PageState::new(source);
        let mut document = state.page.document().clone();
        let base = Url::parse("https://example.test/").unwrap();
        let render = |document: &render_core::document::Document,
                      timeline: &mut render_core::css::transition::TransitionState,
                      time| {
            document.render_with_interaction_and_transitions(
                DocumentRenderOptions {
                    animation_time: time,
                    ..DocumentRenderOptions::default()
                },
                DocumentBackends {
                    text_measurer: &SimpleTextMeasurer,
                    text_shaper: &ReferenceTextShaper,
                    glyph_masks: &NoGlyphMasks,
                    font_face_installer: None,
                },
                &base,
                &ExternalStyleSheets::default(),
                &render_core::image::ImageResources::default(),
                &render_core::css::selector::InteractionState::default(),
                timeline,
            )
        };
        state.computed_styles = render(&document, &mut state.transition_state, 0.5).styles;
        assert_eq!(
            state.timeline_frame_due(Duration::from_millis(990)),
            (true, true)
        );
        assert_eq!(
            state.timeline_frame_due(Duration::from_millis(1017)),
            (false, true)
        );
        // The retained computed style still advertises the hidden infinite
        // loader. Reading those raw names was the permanent animation wake.
        assert!(render_core::css::animation::any_animation_active(
            state.computed_styles.values(),
            10.0
        ));
        assert_eq!(
            state.timeline_frame_due(Duration::from_secs(10)),
            (false, false)
        );

        let parent = document
            .dom()
            .nodes()
            .find_map(|(node, _)| {
                (document.dom().attribute(node, "id").ok().flatten() == Some("parent"))
                    .then_some(node)
            })
            .unwrap();
        document
            .dom_mut()
            .set_attribute(parent, "style", "display:block")
            .unwrap();
        state.computed_styles = render(&document, &mut state.transition_state, 11.0).styles;
        assert_eq!(
            state.timeline_frame_due(Duration::from_secs(11)),
            (true, true)
        );
        assert_eq!(
            state.timeline_frame_due(Duration::from_secs(30)),
            (true, true)
        );
    }

    #[test]
    fn finite_css_timeline_requests_one_final_sample_after_crossing_end() {
        let mut state = PageState::new(home_source());
        let mut style = render_core::css::computed::ComputedStyle::default();
        style.set_animated_property("animation-name", "shadow");
        style.set_animated_property("animation-duration", "1s");
        style.set_animated_property("animation-fill-mode", "forwards");
        let owner = state.page.document().dom().document();
        state.computed_styles.insert(owner, style);
        assert_eq!(
            state.timeline_frame_due(Duration::from_millis(990)),
            (true, true)
        );
        // The next event-loop turn is after the animation has ended. This
        // render must still sample the terminal value rather than freeze .99.
        assert_eq!(
            state.timeline_frame_due(Duration::from_millis(1017)),
            (false, true)
        );
        assert_eq!(
            state.timeline_frame_due(Duration::from_millis(1033)),
            (false, false)
        );
        assert_eq!(
            state.timeline_frame_due(Duration::from_secs(2)),
            (false, false)
        );
        // Even if a long JS task prevents *any* active pump, an already
        // presented intermediate frame still owes the terminal sample.
        state.note_rendered_timeline(Duration::from_millis(500));
        assert_eq!(
            state.timeline_frame_due(Duration::from_secs(2)),
            (false, true)
        );
        assert_eq!(
            state.timeline_frame_due(Duration::from_secs(3)),
            (false, false)
        );
    }

    #[test]
    fn script_batch_yield_preserves_order_load_and_ready_state() {
        let mut state = queued_batch(
            "<title>initial</title><script id=first>
               var log = document.readyState;
               document.getElementById('first').addEventListener('load', function() {
                   log += 'L';
                   queueMicrotask(function() { log += 'M'; });
               });
               document.addEventListener('DOMContentLoaded', function() {
                   document.title = log + ':' + document.readyState;
               });
               queueMicrotask(function() { log += 'A'; });
               Promise.resolve().then(function() { log += 'B'; });
               throw new Error('reported once');
             </script><script>log += 'C';</script>",
            true,
        );
        for _ in 0..5 {
            assert!(state.has_pending_script_batch());
            let _ = state
                .pump_native_aware(Duration::ZERO, 4, Some(Instant::now()))
                .unwrap();
            assert_eq!(state.fire_dom_content_loaded(), None);
            assert_eq!(
                state.page.runtime().document_ready_state(),
                DocumentReadyState::Loading
            );
        }
        // The final load callback's own microtask is still in flight.
        assert!(state.page.has_suspended_checkpoint());
        let last = state.pump_native_aware(Duration::ZERO, 4, None).unwrap();
        assert_eq!(last.executed_turns, 1);
        assert_eq!(state.script_runtime_errors, 1);
        assert!(!state.has_pending_script_batch());
        assert!(state.dom_changed_in_turn);
        assert!(state.fire_dom_content_loaded().is_some());
        assert_eq!(
            state.page.document_title().as_deref(),
            Some("loadingABCLM:interactive")
        );
        assert_eq!(state.fire_dom_content_loaded(), None);
    }

    #[test]
    fn script_batch_error_and_navigation_clear_the_right_barriers() {
        let mut state = queued_batch(
            "<title>initial</title><script id=bad>var = ;</script><script>document.title = 'after';</script>",
            false,
        );
        assert_eq!(state.script_load_errors, 1);
        assert_eq!(state.script_events.len(), 1);
        state.page.runtime_mut().collect_garbage();
        let turn = state.pump_native_aware(Duration::ZERO, 1, None).unwrap();
        assert_eq!(turn.executed_turns, 1);
        assert!(state.script_events.is_empty());
        assert!(state.has_pending_script_batch());
        assert_eq!(state.fire_dom_content_loaded(), None);
        state.set_source(home_source());
        assert!(!state.has_pending_script_batch());
        assert!(!state.has_pending_script_work());
        assert!(state.fire_dom_content_loaded().is_some());
    }

    #[test]
    fn script_batch_stops_at_native_default_and_releases_before_unrelated_tasks() {
        let mut state = queued_batch(
            "<script>
                document.addEventListener('click', function(e) { e.preventDefault(); });
                document.addEventListener('DOMContentLoaded', function() {});
             </script>",
            true,
        );
        let target = state.page.document().dom().document();
        let watched = state
            .queue_native_input(PageDomEvent::new(target, "click").cancelable(true))
            .unwrap();
        let through_click = state.pump_native_aware(Duration::ZERO, 8, None).unwrap();
        assert_eq!(through_click.executed_turns, 2);
        assert_eq!(state.script_events.len(), 1);
        assert_eq!(state.take_native_input_result(watched), Some(false));
        let later = state.page.queue_script("42;").unwrap();
        let load = state.pump_native_aware(Duration::ZERO, 8, None).unwrap();
        assert_eq!(load.executed_turns, 1);
        assert!(!state.has_pending_script_batch());
        assert!(state.dom_changed_in_turn);
        assert_eq!(state.page.event_loop().ready_task_count(), 1);
        let after = state.pump_native_aware(Duration::ZERO, 1, None).unwrap();
        assert_eq!(after.task_results[0].0, later);
    }

    #[test]
    fn checkpoint_yield_defers_native_default_until_the_watched_task_finishes() {
        let mut state = PageState::new(home_source());
        state
            .page
            .queue_script(
                "document.addEventListener('click', function(e) {
                e.preventDefault();
                Promise.resolve().then(function() { document.title = 'checkpoint done'; });
            });",
            )
            .unwrap();
        state.pump_native_aware(Duration::ZERO, 1, None).unwrap();
        let target = state.page.document().dom().document();
        let watched = state
            .queue_native_input(PageDomEvent::new(target, "click").cancelable(true))
            .unwrap();
        let later = state
            .page
            .queue_script("document.title = 'later';")
            .unwrap();

        let slice = state
            .pump_native_aware(Duration::ZERO, 4, Some(Instant::now()))
            .unwrap();
        assert_eq!(
            slice.task_results,
            [] as [(
                render_core::event_loop::TaskId,
                Result<render_core::js::ScriptOutcome, render_core::js::JsError>
            ); 0]
        );
        assert_eq!(state.take_native_input_result(watched), None);
        assert!(state.page.has_suspended_checkpoint());
        assert!(state.has_pending_script_work());

        let resumed = state.pump_native_aware(Duration::ZERO, 4, None).unwrap();
        assert_eq!(resumed.task_results.len(), 1);
        assert_eq!(resumed.task_results[0].0, watched);
        assert_eq!(
            state.page.document_title().as_deref(),
            Some("checkpoint done")
        );
        let held = state.pump_native_aware(Duration::ZERO, 4, None).unwrap();
        assert_eq!(held.executed_turns, 0);
        assert_eq!(state.take_native_input_result(watched), Some(false));
        let next = state.pump_native_aware(Duration::ZERO, 4, None).unwrap();
        assert_eq!(next.task_results[0].0, later);
    }
}
