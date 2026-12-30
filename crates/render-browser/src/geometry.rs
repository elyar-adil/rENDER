//! Synchronous CSSOM geometry reads share the document renderer's layout phase.
//! Layout runs only on a dirty read; a fresh committed frame installs identical
//! metrics without a second cascade or raster. Native render workers and this
//! resolver keep separate mutable document font tables.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use render_core::css::selector::InteractionState;
use render_core::css::transition::TransitionState;
use render_core::document::{
    DocumentBackends, DocumentRenderOptions, ExternalStyleSheets, RetainedCssomCascade,
    computed_document_styles_for_cssom_cached, element_metrics_from_layout,
    layout_document_geometry_cached,
};
use render_core::dom::{Dom, DomRevision, MutationKind};
use render_core::html::QuirksMode;
use render_core::image::ImageResources;
use render_core::js::{ElementRect, GeometryHost, GeometrySnapshot};
use render_core::layout::PhysicalSize;
use render_net::Url;

use crate::font_backend::SystemFontBackend;
use crate::font_faces::{DocumentFontLoader, SystemFontFaceInstaller};

pub struct GeometryContext {
    pub quirks_mode: QuirksMode,
    pub base_url: Url,
    pub styles: ExternalStyleSheets,
    pub images: ImageResources,
    pub interaction: InteractionState,
    pub transitions: TransitionState,
    pub options: DocumentRenderOptions,
    pub document_started: Instant,
    pub font_loader: Arc<DocumentFontLoader>,
}

struct Resolver {
    fonts: Arc<SystemFontBackend>,
    context: GeometryContext,
    last_trace: DomRevision,
    cssom_cache: Option<RetainedCssomCascade>,
}

#[derive(Clone)]
pub struct GeometryHandle(Rc<RefCell<Resolver>>);

impl std::fmt::Debug for GeometryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GeometryHandle { .. }")
    }
}

impl GeometryHandle {
    #[must_use]
    pub fn new(fonts: Arc<SystemFontBackend>, context: GeometryContext) -> Self {
        Self(Rc::new(RefCell::new(Resolver {
            fonts,
            context,
            last_trace: DomRevision::default(),
            cssom_cache: None,
        })))
    }

    pub fn update(&self, context: GeometryContext) {
        let mut resolver = self.0.borrow_mut();
        resolver.context = context;
        resolver.cssom_cache = None;
    }

    /// Image decode can unblock an onload handler before the background
    /// renderer commits its new frame. Read the actual current image store.
    pub fn update_images(&self, images: ImageResources) {
        let mut resolver = self.0.borrow_mut();
        resolver.context.images = images;
        resolver.cssom_cache = None;
    }

    /// Interaction-dependent selector changes can invalidate layout even at
    /// the same DOM revision. Only mark the snapshot dirty if state changed.
    #[must_use]
    pub fn update_interaction(&self, interaction: &InteractionState) -> bool {
        let mut resolver = self.0.borrow_mut();
        if &resolver.context.interaction == interaction {
            return false;
        }
        resolver.context.interaction = interaction.clone();
        resolver.cssom_cache = None;
        true
    }
}

impl GeometryHost for GeometryHandle {
    fn styles(
        &mut self,
        dom: &Dom,
        viewport: ElementRect,
        device_pixel_ratio: f64,
    ) -> Option<
        std::collections::BTreeMap<
            render_core::dom::NodeId,
            render_core::css::computed::ComputedStyle,
        >,
    > {
        let timing = std::env::var_os("RENDER_GEOMETRY_TIMING")
            .is_some()
            .then(Instant::now);
        let mut resolver = self.0.borrow_mut();
        let mut cache = std::mem::take(&mut resolver.cssom_cache);
        let context = &resolver.context;
        let options = cssom_options(context, viewport, device_pixel_ratio);
        let installer = SystemFontFaceInstaller {
            backend: &resolver.fonts,
            loader: &context.font_loader,
        };
        let mut transitions = context.transitions.clone();
        let styles = computed_document_styles_for_cssom_cached(
            dom,
            dom.document(),
            context.quirks_mode,
            options,
            DocumentBackends {
                text_measurer: resolver.fonts.as_ref(),
                text_shaper: resolver.fonts.as_ref(),
                glyph_masks: resolver.fonts.as_ref(),
                font_face_installer: Some(&installer),
            },
            Some(&context.base_url),
            &context.styles,
            &context.images,
            &context.interaction,
            &mut transitions,
            &mut cache,
        );
        resolver.cssom_cache = cache;
        if let Some(started) = timing {
            eprintln!(
                "style-sync revision={} elements={} elapsed_us={}",
                dom.revision().as_u64(),
                styles.len(),
                started.elapsed().as_micros()
            );
        }
        Some(styles)
    }

    fn layout(
        &mut self,
        dom: &Dom,
        viewport: ElementRect,
        device_pixel_ratio: f64,
    ) -> GeometrySnapshot {
        let timing = std::env::var_os("RENDER_GEOMETRY_TIMING")
            .is_some()
            .then(Instant::now);
        let mut resolver = self.0.borrow_mut();
        if timing.is_some() {
            let previous = std::mem::replace(&mut resolver.last_trace, dom.revision());
            if let Ok(changes) = dom.mutations_since(previous) {
                let mut summary = std::collections::BTreeMap::new();
                for change in &changes.records {
                    let kind = match &change.kind {
                        MutationKind::Attribute { local_name, .. } => match local_name.as_str() {
                            "id" | "class" | "style" | "src" | "width" | "height" | "hidden" => {
                                local_name.as_str()
                            }
                            _ => "attribute",
                        },
                        MutationKind::ChildList { .. } => "children",
                        MutationKind::CharacterData { .. } => "text",
                        MutationKind::InputStateChanged { .. } => "input",
                        MutationKind::ShadowRootAttached { .. } => "shadow",
                    };
                    *summary.entry(kind).or_insert(0usize) += 1;
                }
                eprintln!(
                    "geometry-diff revision={} count={} summary={summary:?}",
                    dom.revision().as_u64(),
                    changes.records.len()
                );
            }
        }
        let mut cache = std::mem::take(&mut resolver.cssom_cache);
        let context = &resolver.context;
        let options = cssom_options(context, viewport, device_pixel_ratio);
        let installer = SystemFontFaceInstaller {
            backend: &resolver.fonts,
            loader: &context.font_loader,
        };
        // A read must not consume transition events owned by the next full
        // render. Sample from its last committed transition state instead.
        let mut transitions = context.transitions.clone();
        let layout = layout_document_geometry_cached(
            dom,
            dom.document(),
            context.quirks_mode,
            options,
            DocumentBackends {
                text_measurer: resolver.fonts.as_ref(),
                text_shaper: resolver.fonts.as_ref(),
                glyph_masks: resolver.fonts.as_ref(),
                font_face_installer: Some(&installer),
            },
            Some(&context.base_url),
            &context.styles,
            &context.images,
            &context.interaction,
            &mut transitions,
            &mut cache,
        );
        resolver.cssom_cache = cache;
        let metrics = element_metrics_from_layout(&layout.layout.fragments);
        if let Some(started) = timing {
            eprintln!(
                "geometry-sync revision={} boxes={} elapsed_us={}",
                dom.revision().as_u64(),
                metrics.len(),
                started.elapsed().as_micros()
            );
        }
        GeometrySnapshot {
            metrics,
            projection: layout.projection,
            styles: layout.styles,
        }
    }
}

fn cssom_options(
    context: &GeometryContext,
    viewport: ElementRect,
    device_pixel_ratio: f64,
) -> DocumentRenderOptions {
    let mut options = context.options;
    options.layout.viewport = PhysicalSize {
        width: viewport.width,
        height: viewport.height,
    };
    // The browser publishes its native f32 device scale to the runtime
    // as a JS number (f64); pass it back in the renderer's actual type.
    #[allow(clippy::cast_possible_truncation)]
    let device_scale = device_pixel_ratio as f32;
    options.device_scale = device_scale;
    options.animation_time = context.document_started.elapsed().as_secs_f32();
    options
}
