//! Native browser shell for the self-owned Rust rendering pipeline.
#![allow(clippy::cast_precision_loss)]
use crate::UserEvent;
use crate::frame::surface_to_softbuffer;
use crate::frame::viewport_dimension;
use render_browser::font_backend::SystemFontBackend;
use render_browser::font_faces::DocumentFontLoader;
use render_browser::font_faces::FontFetchPlan;
use render_browser::font_faces::SystemFontFaceInstaller;
use render_browser::resources::StylesheetFetchPlan;
use render_browser::resources::StylesheetResourceDiagnostic;
use render_browser::resources::apply_stylesheet_batch_prepared;
use render_browser::resources::apply_stylesheet_batch_rematched_prepared;
use render_browser::resources::plan_external_style_sheets;
use render_browser::worker::RenderCancellation;
use render_browser::worker::RenderFailure;
use render_browser::worker::RenderJob;
use render_browser::worker::RenderWorker;
use render_browser::worker::RenderWorkerOptions;
use render_core::css::cascade::media_query_list_matches;
use render_core::css::computed::ComputedStyle;
use render_core::css::computed::ComputedValue;
use render_core::css::selector::MatchContext;
use render_core::css::selector::{HoverDependencies, InteractionState};
use render_core::css::stylesheet::StyleSheet;
use render_core::css::transition::{TransitionEvent, TransitionState};
use render_core::document::Document;
use render_core::document::DocumentBackends;
use render_core::document::DocumentRenderOptions;
use render_core::document::DocumentRenderOutput;
use render_core::document::ExternalStyleSheets;
use render_core::document::FrameDocuments;
use render_core::document::RetainedLayout;
use render_core::dom::Dom;
use render_core::dom::NodeId;
use render_core::image::ImageResources;
use render_core::js::ElementRect;
use render_core::layout::FragmentKind;
use render_core::layout::FragmentTree;
use render_core::layout::PhysicalPoint;
use render_core::layout::PhysicalSize;
use render_core::paint::Color;
use render_core::paint::CompositorCache;
use render_core::paint::CpuRasterizer;
use render_core::paint::DisplayCommand;
use render_core::paint::DisplayList;
use render_core::paint::GlyphMaskProvider;
use render_core::paint::PaintScene;
use render_core::paint::RasterControl;
use render_core::paint::RasterRequest;
use render_core::paint::RetainedFrame;
use render_net::FetchResult;
use render_net::Url;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::sync::Arc;
use winit::dpi::PhysicalSize as WindowSize;
use winit::event_loop::EventLoopProxy;

// Keep one reusable raw surface for the active tab, with a byte budget.
// The previous 2M-pixel cap excluded a normal 1180x690 CSS viewport at
// 2x. 16 MiB fits that surface (12.42 MiB) while bounding the retained
// surface and its temporary damage replay copy to 32 MiB combined.
const RETAINED_SURFACE_BYTE_BUDGET: u64 = 16 * 1024 * 1024;

fn can_retain_surface(width: u32, height: u32) -> bool {
    width != 0
        && height != 0
        && u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(std::mem::size_of::<Color>() as u64))
            .is_some_and(|bytes| bytes <= RETAINED_SURFACE_BYTE_BUDGET)
}

#[derive(Clone, Debug)]
pub(super) enum PageRenderPayload {
    Full(Box<FullPageRenderPayload>),
    Provisional(Box<render_browser::pipeline::NavigationPreview>),
    RetainedRaster {
        scene: Arc<PaintScene>,
        images: ImageResources,
        raster_background: Color,
        content_height: f32,
        viewport_height: f32,
    },
}

#[derive(Clone, Debug)]
pub(super) struct FullPageRenderPayload {
    pub(super) previous_compositor: Option<Arc<CompositorCache>>,
    pub(super) previous_layout: Option<Arc<RetainedLayout>>,
    pub(super) retained_raster: Option<Arc<RetainedFrame>>,
    pub(super) retain_raster: bool,
    pub(super) document: Document,
    pub(super) base_url: Url,
    /// Per-navigation identity, used to key the webfont character cache
    /// independently of a tab's DOM revision (which restarts at 1 on load).
    pub(super) document_serial: u64,
    pub(super) external_style_sheets: ExternalStyleSheets,
    pub(super) style_batch: Option<(
        StylesheetFetchPlan,
        Vec<FetchResult>,
        render_browser::pipeline::PreparedResources,
    )>,
    /// Fetched webfont bodies waiting to be decoded by the render worker.
    pub(super) font_resources: Arc<HashMap<Url, Arc<[u8]>>>,
    pub(super) discover_external_styles: bool,
    pub(super) images: ImageResources,
    pub(super) interaction: InteractionState,
    /// CSS transition targets and active transitions for this document.
    pub(super) transition_state: TransitionState,
    /// The iframe documents the page's runtime currently displays. The
    /// document clone above contains their roots in the same arena; this map
    /// is what tells the renderer which root belongs to which frame.
    pub(super) frame_documents: FrameDocuments,
    pub(super) element_scroll_offsets: render_core::js::ElementScrollOffsets,
}

/// A completed stylesheet transfer's event, deferred until the frame that
/// applies the sheet is committed so the event observes the new CSSOM.
#[derive(Clone, Copy, Debug)]
pub(super) struct StylesheetLoadEvent {
    pub(super) owner: NodeId,
    pub(super) loaded: bool,
}

#[derive(Debug)]
pub(super) struct PageRenderFrame {
    pub(super) retained_layout: Option<Arc<RetainedLayout>>,
    pub(super) layout_reused: bool,
    pub(super) style_reused_roots: Option<usize>,
    pub(super) retained_raster: Option<Arc<RetainedFrame>>,
    pub(super) retained_raster_tiles: Option<usize>,
    pub(super) frame: Vec<u32>,
    /// Physical dimensions of `frame`, as presented.
    pub(super) viewport: WindowSize<u32>,
    /// The CSS-pixel layout snapshot this frame was painted from. Retained
    /// raster frames carry `None`, so the tab keeps the previous tree.
    pub(super) fragments: Option<Arc<FragmentTree>>,
    pub(super) display_list: Option<Arc<DisplayList>>,
    pub(super) paint_scene: Option<Arc<PaintScene>>,
    /// Exact image ID table used to build the returned scene, including live media.
    pub(super) paint_images: Option<ImageResources>,
    /// A fresh retained compositor for a full render.
    pub(super) compositor: Option<Arc<CompositorCache>>,
    pub(super) raster_background: Color,
    pub(super) content_height: f32,
    pub(super) viewport_height: f32,
    pub(super) applied_style_sheets: Option<ExternalStyleSheets>,
    pub(super) style_plan: Option<StylesheetFetchPlan>,
    pub(super) style_diagnostics: Vec<StylesheetResourceDiagnostic>,
    /// `load`/`error` events for the stylesheet batch this frame applied.
    pub(super) style_events: Vec<StylesheetLoadEvent>,
    /// Webfont URLs the next render needs to fetch.
    pub(super) font_plan: Option<FontFetchPlan>,
    /// Font URLs whose bodies this render decoded and installed.
    pub(super) installed_fonts: Vec<Url>,
    pub(super) computed_styles: Option<BTreeMap<render_core::dom::NodeId, ComputedStyle>>,
    pub(super) hover_dependencies: Option<HoverDependencies>,
    pub(super) geometry: Option<BTreeMap<u64, ElementRect>>,
    pub(super) nested_hit_clips: Option<BTreeMap<u64, ElementRect>>,
    pub(super) geometry_metrics: Option<BTreeMap<u64, render_core::js::ElementMetrics>>,
    pub(super) geometry_projection: Option<Arc<dyn render_core::js::ViewportGeometryProjection>>,
    pub(super) geometry_fonts: Option<Arc<DocumentFontLoader>>,
    pub(super) document_revision: u64,
    /// Updated transition state, returned on a full render.
    pub(super) transition_state: Option<TransitionState>,
    pub(super) transition_events: Vec<TransitionEvent>,
}

pub(super) type PageRenderWorker = RenderWorker<PageRenderPayload, PageRenderFrame>;

pub(super) struct BrowserRasterControl<'a> {
    pub(super) cancellation: &'a RenderCancellation,
}

impl RasterControl for BrowserRasterControl<'_> {
    fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

pub(super) fn start_render_worker(
    fonts: Arc<SystemFontBackend>,
    proxy: EventLoopProxy<UserEvent>,
) -> Result<PageRenderWorker, render_browser::worker::RenderWorkerStartError> {
    // One loader per worker, so the document's decoded faces survive a
    // re-render but stop being reachable when the next document installs its
    // own table.
    let font_loader = DocumentFontLoader::new();
    RenderWorker::start(
        RenderWorkerOptions::default(),
        move |job, cancellation| process_page_render(job, cancellation, &fonts, &font_loader),
        move || {
            let _event_loop_closed = proxy.send_event(UserEvent::RenderReady);
        },
    )
}

#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    reason = "millisecond timeline positions are converted to f32 seconds for CSS animation sampling"
)]
pub(super) fn process_page_render(
    job: RenderJob<PageRenderPayload>,
    cancellation: &RenderCancellation,
    fonts: &SystemFontBackend,
    font_loader: &DocumentFontLoader,
) -> Result<PageRenderFrame, RenderFailure> {
    cancellation.check()?;
    match job.payload {
        PageRenderPayload::Full(full) => {
            let FullPageRenderPayload {
                previous_compositor,
                previous_layout,
                retained_raster,
                retain_raster,
                document,
                base_url,
                document_serial,
                external_style_sheets,
                style_batch,
                font_resources,
                discover_external_styles,
                images,
                interaction,
                transition_state,
                frame_documents,
                element_scroll_offsets,
            } = *full;
            cancellation.check()?;
            // §3.2's font download timer belongs to the document, not the
            // process. Starting it at zero for a new navigation is what keeps a
            // `fallback`/`optional` face from inheriting the previous page's
            // elapsed time. Repeating the key within one document is a no-op.
            font_loader.begin_document((job.identity.tab_id, document_serial));
            let installed_fonts = font_loader.install_fetched_map(&font_resources);
            let (style_sheets, applied_style_sheets, style_events, style_diagnostics) =
                if let Some((plan, results, prepared)) = style_batch {
                    // Page scripts mutate the DOM while a large stylesheet is
                    // in flight, so the plan's revision routinely lags the
                    // snapshot. Re-plan against the snapshot (which already
                    // contains those mutations) and re-match the fetched CSS
                    // by URL instead of discarding it: this frame then renders
                    // styled, and the coordinator's next cycle covers any
                    // brand-new links.
                    let application = if plan.revision == document.dom().revision() {
                        apply_stylesheet_batch_prepared(&document, &plan, results, &prepared)
                    } else {
                        let fresh = plan_external_style_sheets(
                            &document,
                            &base_url,
                            DocumentRenderOptions::default().document_limits,
                        );
                        apply_stylesheet_batch_rematched_prepared(&fresh, &plan, results, &prepared)
                    };
                    // A follow-up batch contains only newly discovered links.
                    // Keep earlier sheets whose owner and URL still exist in
                    // this snapshot, while dropping detached or retargeted
                    // links. Replacing the whole map here made a dynamic CSS
                    // load strip every stylesheet fetched at startup.
                    let merged = merge_current_style_sheets(
                        &document,
                        &base_url,
                        &external_style_sheets,
                        &application.style_sheets,
                    );
                    let mut events = Vec::with_capacity(
                        application
                            .loaded
                            .len()
                            .saturating_add(application.failed.len()),
                    );
                    events.extend(application.loaded.iter().map(|loaded| StylesheetLoadEvent {
                        owner: loaded.key.owner,
                        loaded: true,
                    }));
                    events.extend(application.failed.iter().map(|key| StylesheetLoadEvent {
                        owner: key.owner,
                        loaded: false,
                    }));
                    (
                        merged.clone(),
                        Some(merged),
                        events,
                        application.diagnostics,
                    )
                } else {
                    (external_style_sheets, None, Vec::new(), Vec::new())
                };
            cancellation.check()?;
            let style_plan = discover_external_styles.then(|| {
                plan_external_style_sheets(
                    &document,
                    &base_url,
                    DocumentRenderOptions::default().document_limits,
                )
            });
            cancellation.check()?;
            // The app's animation clock supplies this frame's timeline position.
            // RENDER_ANIMATION_TIME_MS remains an explicit probe override for
            // tests that want a fixed instant.
            let animation_time = env::var("RENDER_ANIMATION_TIME_MS")
                .ok()
                .and_then(|value| value.parse::<f32>().ok())
                .map_or(
                    job.identity.animation_time_millis as f32 / 1000.0,
                    |milliseconds| milliseconds / 1000.0,
                );
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!("render-browser animation time={animation_time:.3}s");
            }
            let device_scale =
                if job.identity.device_scale.is_finite() && job.identity.device_scale > 0.0 {
                    job.identity.device_scale
                } else {
                    1.0
                };
            let mut options = DocumentRenderOptions {
                animation_time,
                retain_paint_images: true,
                device_scale,
                color_scheme: if job.identity.dark_mode {
                    render_core::css::selector::ColorScheme::Dark
                } else {
                    render_core::css::selector::ColorScheme::Light
                },
                ..DocumentRenderOptions::default()
            };
            // Identity dimensions are CSS pixels. Layout and the returned
            // display list stay in that space; the document pipeline scales
            // only the copy it hands to the rasterizer.
            options.layout.viewport = PhysicalSize {
                width: viewport_dimension(job.identity.viewport.width),
                height: viewport_dimension(job.identity.viewport.height),
            };
            options.scroll_offset = PhysicalPoint {
                x: job.identity.scroll_offset.x,
                y: job.identity.scroll_offset.y,
            };
            let raster_background = options.raster_background;
            let mut transition_state = transition_state;
            let font_installer = SystemFontFaceInstaller {
                backend: fonts,
                loader: font_loader,
            };
            let mask_epoch_before = fonts.retained_mask_epoch();
            let mut output = document
                .render_with_nested_scroll_retained(
                    options,
                    DocumentBackends {
                        text_measurer: fonts,
                        text_shaper: fonts,
                        glyph_masks: fonts,
                        font_face_installer: Some(&font_installer),
                    },
                    &base_url,
                    &style_sheets,
                    &images,
                    &interaction,
                    &mut transition_state,
                    &frame_documents,
                    &element_scroll_offsets,
                    retained_raster.as_deref(),
                    previous_layout.as_deref(),
                    retain_raster,
                    &BrowserRasterControl { cancellation },
                )
                .map_err(|_| RenderFailure::Cancelled)?;
            cancellation.check()?;
            let layout_reused = output.stage_timings.retained_layout;
            let style_reused_roots = output.stage_timings.retained_style_roots;
            let retained_layout =
                if layout_reused && style_reused_roots.is_none_or(|roots| roots == 0) {
                    previous_layout
                } else if retain_raster {
                    RetainedLayout::capture(&mut output, options).map(Arc::new)
                } else {
                    None
                };
            if env::var_os("RENDER_STAGE_TIMING").is_some() && layout_reused {
                eprintln!(
                    "NATIVE_RETAINED_LAYOUT style_us={} formatting_us={} layout_us={} reuse_check_us={}",
                    output.stage_timings.style,
                    output.stage_timings.formatting,
                    output.stage_timings.layout,
                    output.stage_timings.layout_reuse_check
                );
            }
            if env::var_os("RENDER_STAGE_TIMING").is_some()
                && let Some(roots) = style_reused_roots
            {
                eprintln!(
                    "NATIVE_RETAINED_STYLE roots={roots} total_styles={} cascade_match_us={}",
                    output.styles.len(),
                    output.stage_timings.style_match
                );
            }
            // §4.8.1: only families the computed styles name and characters the
            // document contains make the plan. The loader has the rules from the
            // install hook that just ran, so this is the current stylesheet set.
            let font_plan = if font_loader.has_pending_network() {
                let families = used_font_families(&output.styles);
                let characters = font_loader
                    .document_characters((job.identity.tab_id, document_serial), document.dom());
                let urls =
                    font_loader.plan_fetches(families.iter().map(String::as_str), &characters);
                (!urls.is_empty()).then(|| FontFetchPlan::new(urls))
            } else {
                None
            };
            let viewport = WindowSize::new(
                output.raster.surface.width(),
                output.raster.surface.height(),
            );
            let content_height = output.layout.fragments.scrollable_content_size.height;
            let viewport_height = output.layout.fragments.viewport.height;
            let geometry_metrics =
                render_core::document::element_metrics_from_layout(&output.layout.fragments);
            let geometry_projection = render_core::document::viewport_geometry_projection(
                document.dom(),
                &output.formatting,
                &output.styles,
                &output.layout.fragments,
            );
            let mut geometry: BTreeMap<_, _> = geometry_metrics
                .iter()
                .map(|(&node, metrics)| (node, metrics.border))
                .collect();
            let mut nested_hit_clips = BTreeMap::new();
            if let Some(projection) = &geometry_projection {
                let viewport = ElementRect {
                    width: output.layout.fragments.viewport.width,
                    height: output.layout.fragments.viewport.height,
                    ..ElementRect::default()
                };
                for (node, projected) in
                    projection.project_with_scroll(viewport, &element_scroll_offsets)
                {
                    if let Some(clip) = projected.hit_clip {
                        geometry.insert(node, projected.border);
                        nested_hit_clips.insert(node, clip);
                    }
                }
            }
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!(
                    "render-browser render stylesheets={} computed_styles={} fragments={} diagnostics={{document:{}, style:{}, layout:{}, display:{}, raster:{}}}",
                    style_sheets.len(),
                    output.styles.len(),
                    output.layout.fragments.iter().count(),
                    output.diagnostics.document.len(),
                    output.diagnostics.style_sheets.len(),
                    output.diagnostics.layout.len(),
                    output.diagnostics.display_list.len(),
                    output.diagnostics.raster.len(),
                );
                let report = frame_style_report(
                    &document,
                    &output,
                    &style_sheets,
                    &base_url,
                    output.layout.fragments.viewport,
                    &interaction,
                );
                eprintln!(
                    "render-browser frame breakdown display_items={} content_height={} kinds={:?} display_none={} vanished={} zero_size_boxes={}",
                    report.display_items,
                    report.content_height,
                    report.item_kinds,
                    report.display_none,
                    report.vanished,
                    report.zero_size_boxes,
                );
                for line in &report.display_none_causes {
                    eprintln!("render-browser {line}");
                }
                for line in &report.vanished_causes {
                    eprintln!("render-browser {line}");
                }
                for (node, style) in output.styles.iter().take(16) {
                    eprintln!(
                        "render-browser style node={:?} display={:?} width={:?} height={:?} properties={}",
                        node,
                        style
                            .get("display")
                            .map(render_core::css::computed::ComputedValue::css_text),
                        style
                            .get("width")
                            .map(render_core::css::computed::ComputedValue::css_text),
                        style
                            .get("height")
                            .map(render_core::css::computed::ComputedValue::css_text),
                        style.property_count(),
                    );
                }
                let dom = document.dom();
                let mut pending = vec![dom.document()];
                while let Some(node) = pending.pop() {
                    if let Some(render_core::dom::NodeKind::Element(element)) =
                        dom.node(node).map(render_core::dom::Node::kind)
                        && element.local_name == "img"
                        && let Some(loaded) = images.get_for_node(node)
                    {
                        let fragments = output
                            .layout
                            .fragments
                            .iter()
                            .filter(|fragment| fragment.source == Some(node))
                            .map(|fragment| fragment.rect)
                            .collect::<Vec<_>>();
                        let opacity = output.styles.get(&node).and_then(|style| {
                            style
                                .get("opacity")
                                .map(render_core::css::computed::ComputedValue::css_text)
                        });
                        eprintln!(
                            "render-browser loaded img node={node:?} resource={:?} fragments={fragments:?} opacity={opacity:?}",
                            loaded.id
                        );
                    }
                    pending.extend(dom.children(node).unwrap_or_default().iter().copied());
                }
            }
            // The returned list is the CSS-pixel one the shell keeps for hit
            // testing and script geometry. The retained paint scene and
            // compositor are physical device buffers, so they receive the
            // scaled copy.
            let shared_direct = output.take_direct_damage_scene(mask_epoch_before);
            let shared_physical = output.physical_paint_scene.take();
            let display_list = if (device_scale - 1.0).abs() <= f32::EPSILON {
                if let Some(scene) = &shared_physical {
                    scene.shared_display_list()
                } else {
                    Arc::new(output.display.list)
                }
            } else {
                Arc::new(output.display.list)
            };
            let paint_scene = shared_physical.unwrap_or_else(|| {
                let physical = if (device_scale - 1.0).abs() > f32::EPSILON {
                    Arc::new(display_list.scaled(device_scale))
                } else {
                    Arc::clone(&display_list)
                };
                Arc::new(PaintScene::from_shared_display_list(physical))
            });
            let paint_display_list = paint_scene.shared_display_list();
            let paint_images = output.augmented_paint_images.as_ref().unwrap_or(&images);
            let glyph_epoch = fonts
                .retained_mask_epoch()
                .filter(|epoch| Some(*epoch) == mask_epoch_before);
            let reused_compositor = previous_compositor.filter(|cache| {
                cache.matches_immutable_scene(
                    &paint_display_list,
                    raster_background,
                    paint_images,
                    glyph_epoch,
                )
            });
            if reused_compositor.is_some() && env::var_os("RENDER_STAGE_TIMING").is_some() {
                eprintln!("NATIVE_RETAINED_COMPOSITOR exact_immutable_scene=true");
            }
            let compositor = reused_compositor.or_else(|| {
                CompositorCache::from_display_list(
                    Arc::clone(&paint_display_list),
                    raster_background,
                )
                .map(|cache| Arc::new(cache.with_reuse_sources(paint_images, glyph_epoch)))
            });
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                match &compositor {
                    Some(cache) => eprintln!(
                        "render-browser compositor retained layers={}",
                        cache.layer_count()
                    ),
                    None => eprintln!(
                        "render-browser compositor fallback: the scene uses a command the retained path cannot replay"
                    ),
                }
            }
            let frame = surface_to_softbuffer(&output.raster.surface);
            let retained_origin = PhysicalPoint {
                x: output.paint_viewport_origin.x * device_scale,
                y: output.paint_viewport_origin.y * device_scale,
            };
            let retained_raster = if retain_raster
                && can_retain_surface(
                    output.raster.surface.width(),
                    output.raster.surface.height(),
                )
                && output.raster.diagnostics.is_empty()
            {
                let accepted_glyph_epoch = fonts
                    .retained_mask_epoch()
                    .filter(|epoch| Some(*epoch) == mask_epoch_before);
                shared_direct
                    .filter(|_| accepted_glyph_epoch == mask_epoch_before)
                    .or_else(|| {
                        paint_scene
                            .direct_damage_scene_with_glyphs(retained_origin, accepted_glyph_epoch)
                    })
                    .and_then(|scene| {
                        RetainedFrame::from_complete_raster(
                            scene,
                            retained_origin,
                            raster_background,
                            output.raster,
                        )
                        .map(Arc::new)
                    })
            } else {
                None
            };
            let retained_raster_tiles = output.stage_timings.retained_raster_tiles;
            if env::var_os("RENDER_STAGE_TIMING").is_some()
                && let Some(tiles) = retained_raster_tiles
            {
                eprintln!(
                    "NATIVE_RETAINED_DAMAGE tiles={tiles} raster_us={}",
                    output.stage_timings.raster
                );
            }
            let fragments = Arc::new(output.layout.fragments);
            Ok(PageRenderFrame {
                retained_layout,
                layout_reused,
                style_reused_roots,
                retained_raster,
                retained_raster_tiles,
                frame,
                viewport,
                fragments: Some(fragments),
                display_list: Some(display_list),
                paint_scene: Some(paint_scene),
                paint_images: Some(output.augmented_paint_images.unwrap_or(images)),
                compositor,
                raster_background,
                content_height,
                viewport_height,
                applied_style_sheets,
                style_plan,
                style_diagnostics,
                style_events,
                font_plan,
                installed_fonts,
                computed_styles: Some(output.styles),
                hover_dependencies: Some(output.hover_dependencies),
                geometry: Some(geometry),
                nested_hit_clips: Some(nested_hit_clips),
                geometry_metrics: Some(geometry_metrics),
                geometry_projection,
                geometry_fonts: Some(Arc::new(font_loader.fork_document_table())),
                document_revision: output.revision.as_u64(),
                transition_state: Some(transition_state),
                transition_events: output.transition_events,
            })
        }
        PageRenderPayload::Provisional(preview) => {
            // Do not touch the live document font loader, compositor,
            // geometry, or CSSOM. Only pixels can cross this boundary.
            let mut options = DocumentRenderOptions {
                device_scale: job.identity.device_scale,
                color_scheme: if job.identity.dark_mode {
                    render_core::css::selector::ColorScheme::Dark
                } else {
                    render_core::css::selector::ColorScheme::Light
                },
                ..DocumentRenderOptions::default()
            };
            options.layout.viewport = PhysicalSize {
                width: viewport_dimension(job.identity.viewport.width),
                height: viewport_dimension(job.identity.viewport.height),
            };
            let output = preview
                .document
                .render_with_external_style_sheets_and_images(
                    options,
                    DocumentBackends {
                        text_measurer: fonts,
                        text_shaper: fonts,
                        glyph_masks: fonts,
                        font_face_installer: None,
                    },
                    &preview.url,
                    &preview.sheets,
                    &preview.images,
                );
            cancellation.check()?;
            if env::var_os("RENDER_STAGE_TIMING").is_some() {
                let stages = &output.stage_timings;
                eprintln!(
                    "STREAM_PROVISIONAL_STAGE_US css={} style={} formatting={} layout={} display={} raster={} total={}",
                    stages.collect_sheets,
                    stages.style,
                    stages.formatting,
                    stages.layout,
                    stages.display,
                    stages.raster,
                    stages.total,
                );
            }
            let raster = output.raster;
            Ok(PageRenderFrame {
                retained_layout: None,
                layout_reused: false,
                style_reused_roots: None,
                retained_raster: None,
                retained_raster_tiles: None,
                viewport: WindowSize::new(raster.surface.width(), raster.surface.height()),
                frame: surface_to_softbuffer(&raster.surface),
                fragments: None,
                display_list: None,
                paint_scene: None,
                paint_images: None,
                compositor: None,
                raster_background: options.raster_background,
                content_height: 0.0,
                viewport_height: 0.0,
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
                document_revision: 0,
                transition_state: None,
                transition_events: Vec::new(),
            })
        }
        PageRenderPayload::RetainedRaster {
            scene,
            images,
            raster_background,
            content_height,
            viewport_height,
        } => {
            let device_scale =
                if job.identity.device_scale.is_finite() && job.identity.device_scale > 0.0 {
                    job.identity.device_scale
                } else {
                    1.0
                };
            let request = RasterRequest::new(&scene, raster_background, fonts)
                .with_images(&images)
                .with_viewport_origin(PhysicalPoint {
                    // The retained scene is physical; identity scroll is CSS.
                    x: job.identity.scroll_offset.x * device_scale,
                    y: job.identity.scroll_offset.y * device_scale,
                });
            let raster = CpuRasterizer
                .rasterize_request(request, &BrowserRasterControl { cancellation })
                .map_err(|_| RenderFailure::Cancelled)?;
            Ok(PageRenderFrame {
                retained_layout: None,
                layout_reused: false,
                style_reused_roots: None,
                retained_raster: None,
                retained_raster_tiles: None,
                viewport: WindowSize::new(raster.surface.width(), raster.surface.height()),
                frame: surface_to_softbuffer(&raster.surface),
                fragments: None,
                display_list: None,
                paint_scene: None,
                paint_images: None,
                compositor: None,
                raster_background,
                content_height,
                viewport_height,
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
    }
}

/// Every distinct `font-family` value the frame's computed styles name.
///
/// Passing the values through rather than parsing them here is deliberate:
/// `plan_fetches` already implements §5.1's caseless comparison and §4.2's
/// quoting rules, so there is one parser for the family list.
fn used_font_families(styles: &BTreeMap<NodeId, ComputedStyle>) -> Vec<String> {
    styles
        .values()
        .filter_map(|style| {
            style
                .get("font-family")
                .map(|value| value.css_text().to_owned())
        })
        .collect()
}

/// Retains only sheets linked by the current DOM, preferring the newest
/// parsed response when a link was fetched again.
pub(super) fn merge_current_style_sheets(
    document: &Document,
    base_url: &Url,
    existing: &ExternalStyleSheets,
    incoming: &ExternalStyleSheets,
) -> ExternalStyleSheets {
    let current = plan_external_style_sheets(
        document,
        base_url,
        DocumentRenderOptions::default().document_limits,
    );
    let mut merged = ExternalStyleSheets::default();
    for resource in &current.resources {
        let key = &resource.key;
        // Copy the whole entry, not just the parsed rules: the `@font-face`
        // rules and their base URL have to survive the merge or a fetched
        // stylesheet removes the document's webfonts on the frame that
        // installs it.
        if !merged.insert_cloned_from(key.clone(), incoming) {
            let _ = merged.insert_cloned_from(key.clone(), existing);
        }
    }
    merged
}

/// How many elements a frame painted, and where the rest went.
pub(super) struct FrameStyleReport {
    pub(super) display_items: usize,
    pub(super) content_height: f32,
    pub(super) item_kinds: BTreeMap<&'static str, usize>,
    pub(super) display_none: usize,
    /// Elements whose computed `display` is not `none` yet which produced no
    /// layout box at all.
    pub(super) vanished: usize,
    pub(super) zero_size_boxes: usize,
    pub(super) display_none_causes: Vec<String>,
    pub(super) vanished_causes: Vec<String>,
}

/// Number of `display:none` nodes and vanished elements named per frame.
const CAUSE_SAMPLE_LIMIT: usize = 12;

/// Explains, for one frame, why elements are missing from the display list.
///
/// A styled frame must never paint *fewer* items than the unstyled frame that
/// preceded it, so a drop has to be attributable. Counting `display: none` is
/// not enough on its own: the useful question is which declaration decided it
/// and at which cascade origin, because a sheet that landed on the wrong owner
/// or a stale revision produces a broad, silent collapse. `vanished` covers the
/// complementary failure where an element kept its `display` value but never
/// produced a box.
fn frame_style_report(
    document: &Document,
    output: &DocumentRenderOutput,
    style_sheets: &ExternalStyleSheets,
    base_url: &Url,
    viewport: PhysicalSize,
    interaction: &InteractionState,
) -> FrameStyleReport {
    let dom = document.dom();
    let mut item_kinds = BTreeMap::new();
    for item in output.display.list.items() {
        *item_kinds
            .entry(display_command_name(&item.command))
            .or_insert(0) += 1;
    }
    let mut box_sources = HashSet::new();
    let mut zero_size_boxes = 0_usize;
    for fragment in output.layout.fragments.iter() {
        if let Some(source) = fragment.source {
            box_sources.insert(source);
        }
        if matches!(&fragment.kind, FragmentKind::Box(_))
            && fragment.rect.size.width <= 0.0
            && fragment.rect.size.height <= 0.0
        {
            zero_size_boxes += 1;
        }
    }
    let mut display_none_nodes = Vec::new();
    let mut vanished_nodes = Vec::new();
    for (node, style) in &output.styles {
        let display = style
            .get("display")
            .map_or("block", ComputedValue::css_text);
        if display == "none" {
            display_none_nodes.push(*node);
        } else if !matches!(
            display,
            "inline" | "contents" | "table-row-group" | "table-row"
        ) && !box_sources.contains(node)
        {
            // An inline box has no fragment of its own, so only block-level and
            // atomic boxes are required to appear here. One of these missing
            // is a genuine collapse.
            vanished_nodes.push(*node);
        }
    }
    let sheets = ordered_applied_sheets(document, style_sheets, base_url);
    let context = match_context(document, viewport, interaction);
    let describe = |label: &str, nodes: &[NodeId]| -> Vec<String> {
        nodes
            .iter()
            .take(CAUSE_SAMPLE_LIMIT)
            .map(|node| {
                format!(
                    "{label} node {node:?} {} display-declaration={}",
                    describe_node(dom, *node),
                    display_declaration(dom, *node, &sheets, &context)
                )
            })
            .collect()
    };
    FrameStyleReport {
        display_items: output.display.list.items().len(),
        content_height: output.layout.fragments.scrollable_content_size.height,
        item_kinds,
        display_none: display_none_nodes.len(),
        vanished: vanished_nodes.len(),
        zero_size_boxes,
        display_none_causes: describe("display-none", &display_none_nodes),
        vanished_causes: describe("vanished", &vanished_nodes),
    }
}

const fn display_command_name(command: &DisplayCommand) -> &'static str {
    match command {
        DisplayCommand::SolidRect { .. } => "solid",
        DisplayCommand::Border(_) => "border",
        DisplayCommand::BoxShadow(_) => "shadow",
        DisplayCommand::PushClip(_) => "push-clip",
        DisplayCommand::PopClip => "pop-clip",
        DisplayCommand::PushTransform(_) => "push-transform",
        DisplayCommand::PopTransform => "pop-transform",
        DisplayCommand::GlyphRun(_) => "glyph",
        DisplayCommand::TextDecoration(_) => "decoration",
        DisplayCommand::TextShadow(_) => "text-shadow",
        DisplayCommand::ListMarker(_) => "list-marker",
        DisplayCommand::Image(_) => "image",
        DisplayCommand::LinearGradient(_) => "linear-gradient",
        DisplayCommand::RadialGradient(_) => "radial-gradient",
        DisplayCommand::ConicGradient(_) => "conic-gradient",
        DisplayCommand::PushStackingContext(_) => "push-stack",
        DisplayCommand::PopStackingContext => "pop-stack",
        DisplayCommand::PushSticky(_) => "push-sticky",
        DisplayCommand::PopSticky => "pop-sticky",
    }
}

/// Applied sheets in DOM source order, so a reported declaration can name the
/// link it came from.
pub(super) fn ordered_applied_sheets<'a>(
    document: &Document,
    style_sheets: &'a ExternalStyleSheets,
    base_url: &Url,
) -> Vec<(String, &'a StyleSheet)> {
    let plan = plan_external_style_sheets(
        document,
        base_url,
        DocumentRenderOptions::default().document_limits,
    );
    plan.resources
        .iter()
        .filter_map(|resource| {
            style_sheets
                .get(&resource.key)
                .map(|sheet| (resource.key.requested_url.as_str().to_owned(), sheet))
        })
        .collect()
}

pub(super) fn match_context(
    document: &Document,
    viewport: PhysicalSize,
    interaction: &InteractionState,
) -> MatchContext {
    MatchContext {
        quirks_mode: document.quirks_mode() == render_core::html::QuirksMode::Quirks,
        focused: interaction.focused,
        focus_visible: interaction.focus_visible,
        target: interaction.target,
        hovered: interaction.hovered.clone(),
        active: interaction.active.clone(),
        viewport_width: Some(viewport.width),
        viewport_height: Some(viewport.height),
        // Scope, pseudo-element and visited state stay pipeline-owned. The
        // default keeps future context fields non-breaking here.
        ..MatchContext::default()
    }
}

pub(super) fn describe_node(dom: &Dom, node: NodeId) -> String {
    let mut out = String::new();
    if let Some(render_core::dom::NodeKind::Element(element)) =
        dom.node(node).map(render_core::dom::Node::kind)
    {
        out.push('<');
        out.push_str(&element.local_name);
        out.push('>');
    } else {
        out.push_str("non-element");
    }
    for attribute in ["id", "class"] {
        if let Ok(Some(value)) = dom.attribute(node, attribute) {
            out.push(' ');
            out.push_str(attribute);
            out.push_str("=\"");
            out.push_str(value);
            out.push('"');
        }
    }
    out
}

/// Cascade rank of one `display` declaration, with the report line it wins with.
type DisplayRank = (bool, (u32, u32, u32), u64, String);

pub(super) fn display_declaration(
    dom: &Dom,
    node: NodeId,
    sheets: &[(String, &StyleSheet)],
    context: &MatchContext,
) -> String {
    let mut best: Option<DisplayRank> = None;
    for (url, sheet) in sheets {
        for rule in &sheet.rules {
            if !rule
                .media
                .iter()
                .all(|query| media_query_list_matches(query, context))
            {
                continue;
            }
            if !render_core::css::selector::matches_selector_list(
                dom,
                node,
                &rule.selectors,
                context,
            ) {
                continue;
            }
            for declaration in &rule.declarations {
                if !declaration.name.eq_ignore_ascii_case("display") {
                    continue;
                }
                let specificity = rule.selectors.max_specificity();
                let rank = (
                    declaration.important,
                    (specificity.ids, specificity.classes, specificity.types),
                    rule.source_order,
                    format!(
                        "{url} rule#{} media={:?} !{} => display: {}",
                        rule.source_order,
                        rule.media,
                        if declaration.important {
                            "important"
                        } else {
                            "normal"
                        },
                        declaration.value.trim()
                    ),
                );
                if best.as_ref().is_none_or(|current| rank > *current) {
                    best = Some(rank);
                }
            }
        }
    }
    best.map_or_else(
        || "no matching author declaration (user-agent origin or inherited)".to_owned(),
        |(_, _, _, text)| text,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use render_browser::font_backend::SystemFontBackend;
    use render_browser::font_faces::DocumentFontLoader;
    use render_browser::worker::{
        RenderCancellation, RenderIdentity, RenderJob, RenderOffset, RenderViewport,
    };
    use render_core::css::selector::InteractionState;
    use render_core::css::transition::TransitionState;
    use render_core::document::{Document, ExternalStyleSheets};
    use render_core::dom::NodeId;
    use render_core::image::ImageResources;
    use render_core::paint::DisplayCommand;
    use render_net::Url;

    use super::{FullPageRenderPayload, PageRenderPayload, process_page_render};

    fn find_fixture_node(document: &Document, id: &str) -> NodeId {
        let dom = document.dom();
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            if dom.attribute(node, "id").ok().flatten() == Some(id) {
                return node;
            }
            pending.extend(dom.children(node).unwrap_or_default().iter().copied());
        }
        panic!("fixture id not found: {id}");
    }

    fn scroll_fixture_document() -> Document {
        use std::fmt::Write as _;
        let mut html = String::from(
            "<!doctype html><style>*{box-sizing:border-box}html,body{margin:0;background:white} article{height:108px;margin:0;padding:8px;background:#e8f0f7;border:1px solid #b8cadd}.bar{height:62px;width:390px;background:linear-gradient(33deg,#b8c8d9,#496581)}article:hover{cursor:pointer} img{float:right;width:80px;height:60px} #row0.changed:hover{background:rgb(150,20,30)}</style><main>",
        );
        for n in 0..48 {
            let class = if n == 0 { "changed" } else { "neutral" };
            write!(
                &mut html,
                "<article id=row{n} class={class}><img id=img{n} src='file:///neutral-scroll-image.png' width=80 height=60><div class=bar></div></article>"
            )
            .unwrap();
        }
        html.push_str("</main>");
        Document::parse(&html)
    }

    fn scroll_fixture_images(document: &Document) -> ImageResources {
        use render_core::image::{
            DecodedImage, ImageLimits, ImageResourceKey, ImageSelectionContext, ImageSource,
        };
        use render_core::paint::Color;
        let pixels = (0_u8..24)
            .flat_map(|y| (0_u8..32).map(move |x| Color::rgb(20 + x * 5, 40 + y * 6, 128)))
            .collect();
        let shared = Arc::new(DecodedImage::from_pixels(32, 24, pixels).unwrap());
        let mut images = ImageResources::default();
        for n in 0..48 {
            images
                .insert_shared(
                    ImageResourceKey {
                        owner: find_fixture_node(document, &format!("img{n}")),
                        requested_url: Url::parse("file:///neutral-scroll-image.png").unwrap(),
                        source_snapshot: "file:///neutral-scroll-image.png".into(),
                        source: ImageSource::Element,
                        selection_context: ImageSelectionContext {
                            viewport_width: 640,
                            viewport_height: 480,
                            device_pixel_ratio_milli: 2000,
                        },
                    },
                    Arc::clone(&shared),
                    ImageLimits::default(),
                )
                .unwrap();
        }
        images
    }

    fn scroll_fixture_payload(
        document: &Document,
        images: &ImageResources,
    ) -> FullPageRenderPayload {
        FullPageRenderPayload {
            previous_compositor: None,
            previous_layout: None,
            retained_raster: None,
            retain_raster: true,
            document: document.clone(),
            base_url: Url::parse("file:///neutral-scroll-fixture.html").unwrap(),
            document_serial: 21,
            external_style_sheets: ExternalStyleSheets::default(),
            style_batch: None,
            font_resources: Arc::new(HashMap::new()),
            discover_external_styles: false,
            images: images.clone(),
            interaction: InteractionState::default(),
            transition_state: TransitionState::default(),
            frame_documents: BTreeMap::default(),
            element_scroll_offsets: BTreeMap::default(),
        }
    }

    fn scroll_actual_worker(
        worker: &render_browser::compositor::CompositorWorker,
        frame: &super::PageRenderFrame,
        identity: RenderIdentity,
    ) -> render_browser::compositor::CompositorFrame {
        use render_browser::compositor::CompositorScroll;
        use std::time::{Duration, Instant};
        worker
            .submit(RenderJob {
                identity,
                source_snapshot: Arc::from("actual immutable scroll fixture"),
                payload: CompositorScroll {
                    compositor: frame.compositor.clone(),
                    exact_scene: frame
                        .paint_scene
                        .as_ref()
                        .map(|scene| (Arc::clone(scene), frame.raster_background)),
                    images: frame.paint_images.clone().unwrap(),
                    content_height: frame.content_height,
                    viewport_height: frame.viewport_height,
                },
            })
            .expect("actual dedicated scroll job");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let results = worker.drain_latest();
            if let Some(completion) = results.into_iter().next() {
                assert_eq!(completion.identity, identity);
                return completion.result.expect("actual worker frame");
            }
            assert!(Instant::now() < deadline, "scroll worker timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Render real authored CSS through the full worker, change :hover to
    /// an equivalent paint result, then compare the dedicated scroll worker
    /// with the old rebuild-on-full-frame path and full raw raster reference.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one actual worker oracle compares all scroll frames, full raw reference and real hover paint"
    )]
    fn exact_noop_hover_keeps_warm_scroll_bands_and_real_paint_change_invalidates() {
        use render_core::layout::PhysicalPoint;
        use render_core::paint::{CpuRasterizer, NoRasterCancellation, RasterRequest};
        let document = scroll_fixture_document();
        let images = scroll_fixture_images(&document);
        let fonts = Arc::new(SystemFontBackend::load().unwrap());
        let loader = DocumentFontLoader::new();
        let worker =
            render_browser::compositor::start_compositor_worker(Arc::clone(&fonts), || {}).unwrap();
        let identity = RenderIdentity {
            tab_id: 101,
            generation: 1,
            document_serial: 21,
            dom_revision: document.dom().revision().as_u64(),
            element_scroll_generation: 0,
            viewport: RenderViewport {
                width: 640,
                height: 480,
            },
            scroll_offset: RenderOffset { x: 0.0, y: 0.0 },
            device_scale: 2.0,
            external_styles_generation: 0,
            animation_time_millis: 0,
            dark_mode: false,
        };
        let render = |identity, payload| {
            process_page_render(
                RenderJob {
                    identity,
                    source_snapshot: Arc::from("actual immutable scene"),
                    payload: PageRenderPayload::Full(Box::new(payload)),
                },
                &RenderCancellation::default(),
                &fonts,
                &loader,
            )
            .unwrap()
        };
        let warm = render(identity, scroll_fixture_payload(&document, &images));
        let mut accepted = render(identity, scroll_fixture_payload(&document, &images));
        // Ensure the app's font table has been established before checking reuse.
        assert_eq!(warm.frame, accepted.frame);
        assert!(
            accepted
                .display_list
                .as_ref()
                .unwrap()
                .items()
                .iter()
                .any(|item| matches!(item.command, DisplayCommand::Image(_))),
            "actual image paint commands"
        );
        let cache = accepted
            .compositor
            .clone()
            .expect("compositable actual page");
        let cold_worker = scroll_actual_worker(&worker, &accepted, identity);
        assert!(cache.stats().bands_rasterized > 0);
        assert_eq!(cold_worker.surface.width(), 1280);
        let mut cold_bands = 0;
        for (n, offset) in [24.0, 48.0, 72.0, 96.0, 120.0, 144.0, 168.0, 192.0]
            .into_iter()
            .enumerate()
        {
            let now = RenderIdentity {
                generation: (n as u64) * 2 + 2,
                scroll_offset: RenderOffset { x: 0.0, y: offset },
                ..identity
            };
            let mut payload = scroll_fixture_payload(&document, &images);
            let hover_node = find_fixture_node(&document, if n % 2 == 0 { "row1" } else { "row2" });
            payload.interaction.hovered.insert(hover_node);
            let fresh = render(now, payload.clone());
            payload.previous_compositor = accepted.compositor.clone();
            let retained = render(now, payload);
            let retained_cache = retained
                .compositor
                .as_ref()
                .expect("compositor still accepted");
            assert!(
                Arc::ptr_eq(retained_cache, &cache),
                "same exact layer cache"
            );
            assert_eq!(fresh.frame, retained.frame, "full native pixels");
            assert_eq!(fresh.geometry, retained.geometry, "full native geometry");
            let fresh_cache = fresh.compositor.as_ref().unwrap();
            assert!(!Arc::ptr_eq(fresh_cache, retained_cache), "cold control");
            let next = RenderIdentity {
                generation: now.generation + 1,
                ..now
            };
            let (new, old) = if n % 2 == 0 {
                (
                    scroll_actual_worker(&worker, &retained, now),
                    scroll_actual_worker(&worker, &fresh, next),
                )
            } else {
                let old = scroll_actual_worker(&worker, &fresh, now);
                (scroll_actual_worker(&worker, &retained, next), old)
            };
            assert!(old.surface == new.surface, "dedicated worker raw pixels");
            let reference = CpuRasterizer
                .rasterize_request(
                    RasterRequest::new(
                        retained.paint_scene.as_ref().unwrap(),
                        retained.raster_background,
                        fonts.as_ref(),
                    )
                    .with_images(retained.paint_images.as_ref().unwrap())
                    .with_viewport_origin(PhysicalPoint {
                        x: 0.0,
                        y: offset * identity.device_scale,
                    }),
                    &NoRasterCancellation,
                )
                .unwrap();
            assert!(new.surface == reference.surface, "full raster raw pixels");
            let bands = fresh_cache.stats().bands_rasterized;
            cold_bands += bands;
            eprintln!(
                "NATIVE_IMMUTABLE_SCROLL offset={offset} rebuilt_us={} reused_us={} rebuilt_bands={bands} cumulative_reused_bands={}",
                old.render_time.as_micros(),
                new.render_time.as_micros(),
                cache.stats().bands_rasterized
            );
            accepted = retained;
        }
        assert!(
            cache.stats().bands_rasterized < cold_bands,
            "actual saved band rasterization"
        );
        let mut payload = scroll_fixture_payload(&document, &images);
        payload.previous_compositor = accepted.compositor.clone();
        payload
            .interaction
            .hovered
            .insert(find_fixture_node(&document, "row0"));
        let changed = render(identity, payload);
        assert!(!Arc::ptr_eq(changed.compositor.as_ref().unwrap(), &cache));
        assert_ne!(
            warm.frame, changed.frame,
            "real :hover paint is not suppressed"
        );
        worker.shutdown();
    }

    /// The shell-level contract: identity and layout are CSS pixels, the
    /// presented surface and every raster coordinate are physical.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one complete worker frame verifies CSS geometry, device pixels and retained rendering"
    )]
    fn a_two_x_full_frame_lays_out_in_css_pixels_and_rasters_at_device_size() {
        let fonts = SystemFontBackend::load().expect("system fonts load");
        let loader = DocumentFontLoader::new();
        let document = Document::parse(
            "<!doctype html><style>html, body { margin: 0 }\
             @media (min-width: 2000px) { body { background: rgb(255, 0, 0) } }\
             </style><p style='font: 14px monospace'>Hello</p>",
        );
        let identity = RenderIdentity {
            tab_id: 1,
            generation: 1,
            document_serial: 1,
            dom_revision: 1,
            element_scroll_generation: 0,
            viewport: RenderViewport {
                width: 1_180,
                height: 684,
            },
            scroll_offset: RenderOffset { x: 0.0, y: 0.0 },
            device_scale: 2.0,
            external_styles_generation: 0,
            animation_time_millis: 0,
            dark_mode: false,
        };
        let payload = PageRenderPayload::Full(Box::new(FullPageRenderPayload {
            previous_compositor: None,
            previous_layout: None,
            retained_raster: None,
            retain_raster: false,
            document,
            base_url: Url::parse("https://example.test/viewport.html").expect("base URL"),
            document_serial: 1,
            external_style_sheets: ExternalStyleSheets::default(),
            style_batch: None,
            font_resources: Arc::new(HashMap::new()),
            discover_external_styles: false,
            images: ImageResources::default(),
            interaction: InteractionState::default(),
            transition_state: TransitionState::default(),
            frame_documents: BTreeMap::default(),
            element_scroll_offsets: BTreeMap::default(),
        }));
        let frame = process_page_render(
            RenderJob {
                identity,
                source_snapshot: Arc::from("fixture"),
                payload,
            },
            &RenderCancellation::default(),
            &fonts,
            &loader,
        )
        .expect("the fixture renders");

        assert_eq!(
            (frame.viewport.width, frame.viewport.height),
            (2_360, 1_368)
        );
        assert_eq!(frame.frame.len(), 2_360 * 1_368);
        assert!(
            (frame.viewport_height - 684.0).abs() < f32::EPSILON,
            "scroll metrics stay CSS"
        );
        let display = frame.display_list.as_ref().expect("logical display list");
        assert_eq!(
            (display.viewport.width, display.viewport.height),
            (1_180.0, 684.0),
            "hit testing and script geometry consume the CSS-pixel list"
        );
        let runs = display
            .items()
            .iter()
            .filter_map(|item| match &item.command {
                DisplayCommand::GlyphRun(run) => Some(run),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(!runs.is_empty(), "the fixture paints text");
        assert!(
            runs.iter()
                .all(|run| (run.font_size - 14.0).abs() < f32::EPSILON),
            "the retained list keeps the CSS font size"
        );
        assert!(
            runs[0]
                .glyphs
                .iter()
                .all(|glyph| glyph.position.x < 1_180.0 && glyph.position.y < 684.0),
            "glyph positions in the retained list are CSS pixels"
        );
        assert!(
            frame
                .geometry
                .as_ref()
                .expect("element geometry")
                .values()
                .all(|rect| rect.x < 1_180.0 && rect.y < 684.0),
            "ElementRects exposed to script are CSS pixels"
        );
        assert!(
            frame.frame.iter().any(|pixel| *pixel != 0x00ff_ffff),
            "the physical surface contains the painted text"
        );
    }
    /// Drive the real native worker at deterministic animation sample times,
    /// comparing each retained frame against a fresh complete raster.  The
    /// CSS animation itself (not a sequence of scripted style mutations)
    /// changes the blur, spread, offset, hue, and alpha.
    #[test]
    fn native_shadow_keyframes_reuse_layout_and_match_full_raster() {
        check_native_shadow_keyframes(true);
    }

    #[test]
    fn native_shadow_keyframes_restore_unsampled_style_when_animation_ends() {
        check_native_shadow_keyframes(false);
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the native oracle covers stable samples, animation end and real DOM invalidation"
    )]
    fn check_native_shadow_keyframes(keeps_fill: bool) {
        let fonts = SystemFontBackend::load().expect("system fonts");
        let loader = DocumentFontLoader::new();
        let html = r"<!doctype html><style>
            html,body{margin:0;background:white}
            .card{position:absolute;width:100px;height:50px;background:#eee;border-radius:8px;overflow:hidden}
            #moving{left:30px;top:40px;animation:shadow 1s linear both}
            #static{left:440px;top:270px;box-shadow:2px 4px 8px rgba(0,0,0,.2)}
            @keyframes shadow {
              from{box-shadow:1px 2px 4px 0px rgba(10,20,30,.15)}
              to{box-shadow:6px 8px 16px 3px rgba(30,40,60,.5)}
            }
            </style><div class=card id=moving>Moving</div><div class=card id=static>Static</div>";
        let document = if keeps_fill {
            Document::parse(html)
        } else {
            Document::parse(&html.replace(
                "animation:shadow 1s linear both",
                "box-shadow:1px 2px 4px 0px rgba(10,20,30,.15);animation:shadow 1s linear",
            ))
        };
        let base_identity = RenderIdentity {
            tab_id: 1,
            generation: 1,
            document_serial: 1,
            dom_revision: 1,
            element_scroll_generation: 0,
            viewport: RenderViewport {
                width: 640,
                height: 400,
            },
            scroll_offset: RenderOffset { x: 0.0, y: 0.0 },
            device_scale: 2.0,
            external_styles_generation: 0,
            animation_time_millis: 0,
            dark_mode: false,
        };
        let make_payload = || FullPageRenderPayload {
            previous_compositor: None,
            previous_layout: None,
            retained_raster: None,
            retain_raster: true,
            document: document.clone(),
            base_url: Url::parse("https://example.test/shadow-animation.html").unwrap(),
            document_serial: 1,
            external_style_sheets: ExternalStyleSheets::default(),
            style_batch: None,
            font_resources: Arc::new(HashMap::new()),
            discover_external_styles: false,
            images: ImageResources::default(),
            interaction: InteractionState::default(),
            transition_state: TransitionState::default(),
            frame_documents: BTreeMap::default(),
            element_scroll_offsets: BTreeMap::default(),
        };
        let render = |identity, payload| {
            process_page_render(
                RenderJob {
                    identity,
                    source_snapshot: Arc::from("shadow-animation"),
                    payload: PageRenderPayload::Full(Box::new(payload)),
                },
                &RenderCancellation::default(),
                &fonts,
                &loader,
            )
            .expect("frame")
        };
        // Warm the font publication and capture a stable initial retained scene.
        let first = render(base_identity, make_payload());
        let mut warm = make_payload();
        warm.previous_layout = first.retained_layout.clone();
        let mut previous = render(base_identity, warm);
        assert!(
            previous.retained_raster.is_some(),
            "initial shadow scene retained"
        );
        let initial = previous.frame.clone();
        for (i, time) in [250, 500, 750, 1000].into_iter().enumerate() {
            let identity = RenderIdentity {
                animation_time_millis: time,
                generation: u64::try_from(i).unwrap() + 2,
                ..base_identity
            };
            let mut full_payload = make_payload();
            full_payload.retain_raster = false;
            let full = render(identity, full_payload);
            let mut retained_payload = make_payload();
            retained_payload.previous_layout = previous.retained_layout.clone();
            retained_payload.retained_raster = previous.retained_raster.clone();
            let partial = render(identity, retained_payload);
            assert_ne!(partial.frame, previous.frame, "animation actually advanced");
            assert_eq!(
                partial.frame, full.frame,
                "exact native CSS sample at {time}ms"
            );
            assert_eq!(partial.geometry, full.geometry, "sample geometry");
            assert!(partial.layout_reused, "shadow animation must not relayout");
            assert_eq!(
                partial.style_reused_roots,
                Some(0),
                "unchanged keyframe sample can reuse the unanimated cascade"
            );
            assert!(
                partial
                    .retained_raster_tiles
                    .is_some_and(|tiles| tiles > 0 && tiles < 100),
                "only changed shadow tiles should render at {time}ms"
            );
            if !keeps_fill && time == 1000 {
                assert_eq!(
                    partial.frame, initial,
                    "no-fill keyframe restores base style"
                );
            }
            previous = partial;
        }
        let mut changed = make_payload();
        let node = changed
            .document
            .dom()
            .nodes()
            .find_map(|(id, _)| {
                (changed.document.dom().attribute(id, "id").ok().flatten() == Some("static"))
                    .then_some(id)
            })
            .expect("static card");
        changed
            .document
            .dom_mut()
            .set_attribute(node, "style", "width:130px;background:red")
            .unwrap();
        let identity = RenderIdentity {
            generation: 7,
            dom_revision: 2,
            animation_time_millis: 1001,
            ..base_identity
        };
        let mut full_payload = changed.clone();
        full_payload.retain_raster = false;
        let full = render(identity, full_payload);
        changed.previous_layout = previous.retained_layout;
        changed.retained_raster = previous.retained_raster;
        let actual = render(identity, changed);
        assert_ne!(actual.frame, previous.frame);
        assert_eq!(
            actual.frame, full.frame,
            "mutation must not reuse stale animation styles"
        );
        assert_eq!(actual.geometry, full.geometry);
        assert!(
            actual.style_reused_roots.is_none(),
            "DOM mutation invalidates animation proof"
        );
    }
    #[test]
    #[ignore = "paired native-worker performance measurement; run both fresh-process arms"]
    #[allow(
        clippy::too_many_lines,
        reason = "the benchmark assembles the same full worker inputs in each arm"
    )]
    fn native_shadow_animation_feed_performance() {
        use std::fmt::Write as _;
        let arm = std::env::var("RENDER_SHADOW_ANIMATION_FEED_ARM").expect("full or retained");
        assert!(matches!(arm.as_str(), "full" | "retained"));
        let fonts = SystemFontBackend::load().expect("system fonts");
        let loader = DocumentFontLoader::new();
        let mut html = r"<!doctype html><meta charset=utf-8><style>
            html,body{margin:0;background:#e9edf3;min-height:1400px}
            .card{position:absolute;width:260px;height:122px;background:#fff;border-radius:12px;
              overflow:hidden;font:16px sans-serif;color:#29384d;box-shadow:1px 3px 12px rgba(0,0,0,.16)}
            .card h2{margin:9px 14px;font-size:18px}.card p{margin:7px 14px;line-height:23px}
            #card5{animation:shadow 1s linear both}
            @keyframes shadow {
              from{box-shadow:1px 3px 12px rgba(0,0,0,.16)}
              to{box-shadow:6px 8px 19px 3px rgba(30,40,60,.5)}
            }</style>".to_owned();
        for n in 0..32 {
            let x = 18 + (n % 4) * 292;
            let y = 18 + (n / 4) * 156;
            write!(html, "<article class=card id=card{n} style='left:{x}px;top:{y}px'><h2>News item {n}</h2><p>真实网页卡片 · repeated text<br>Overflow and shadow coverage</p></article>").unwrap();
        }
        let document = Document::parse(&html);
        let base_identity = RenderIdentity {
            tab_id: 1,
            generation: 1,
            document_serial: 1,
            dom_revision: 1,
            element_scroll_generation: 0,
            viewport: RenderViewport {
                width: 1180,
                height: 690,
            },
            scroll_offset: RenderOffset { x: 0.0, y: 0.0 },
            device_scale: 2.0,
            external_styles_generation: 0,
            animation_time_millis: 0,
            dark_mode: false,
        };
        let make_payload = || FullPageRenderPayload {
            previous_compositor: None,
            previous_layout: None,
            retained_raster: None,
            retain_raster: true,
            document: document.clone(),
            base_url: Url::parse("https://example.test/feed-animation.html").unwrap(),
            document_serial: 1,
            external_style_sheets: ExternalStyleSheets::default(),
            style_batch: None,
            font_resources: Arc::new(HashMap::new()),
            discover_external_styles: false,
            images: ImageResources::default(),
            interaction: InteractionState::default(),
            transition_state: TransitionState::default(),
            frame_documents: BTreeMap::default(),
            element_scroll_offsets: BTreeMap::default(),
        };
        let render = |identity, payload| {
            process_page_render(
                RenderJob {
                    identity,
                    source_snapshot: Arc::from("animation-feed"),
                    payload: PageRenderPayload::Full(Box::new(payload)),
                },
                &RenderCancellation::default(),
                &fonts,
                &loader,
            )
            .expect("native frame")
        };
        let first = render(base_identity, make_payload());
        let mut warm = make_payload();
        warm.previous_layout = first.retained_layout.clone();
        let mut previous = render(base_identity, warm);
        assert!(previous.retained_raster.is_some());
        for (n, time) in [125, 250, 375, 500, 625, 750].into_iter().enumerate() {
            let identity = RenderIdentity {
                animation_time_millis: time,
                generation: u64::try_from(n).unwrap() + 2,
                ..base_identity
            };
            let mut payload = make_payload();
            if arm == "retained" {
                payload.previous_layout = previous.retained_layout.clone();
                payload.retained_raster = previous.retained_raster.clone();
            } else {
                payload.retain_raster = false;
            }
            let start = std::time::Instant::now();
            let frame = render(identity, payload);
            let elapsed = start.elapsed();
            assert_ne!(frame.frame, previous.frame);
            assert_eq!(frame.frame.len(), 3_256_800);
            if arm == "retained" {
                assert!(frame.layout_reused);
                assert_eq!(frame.style_reused_roots, Some(0));
                assert!(
                    frame
                        .retained_raster_tiles
                        .is_some_and(|tiles| tiles > 0 && tiles < 100)
                );
            } else {
                assert!(frame.retained_raster_tiles.is_none());
            }
            let hash = frame
                .frame
                .iter()
                .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &pixel| {
                    (hash ^ u64::from(pixel)).wrapping_mul(0x100_0000_01b3)
                });
            eprintln!(
                "NATIVE_KEYFRAME_FEED arm={arm} frame={n} elapsed_us={} pixels={} hash={hash:016x}",
                elapsed.as_micros(),
                frame.frame.len()
            );
            previous = frame;
        }
    }
}

#[cfg(test)]
#[test]
fn retained_surface_budget_admits_retina_and_rejects_4k_and_overflow() {
    assert!(can_retain_surface(2360, 1380));
    assert!(can_retain_surface(2048, 2048));
    assert!(!can_retain_surface(2048, 2049));
    assert!(!can_retain_surface(3840, 2160));
    assert!(!can_retain_surface(u32::MAX, u32::MAX));
    assert!(!can_retain_surface(0, 1));
}
