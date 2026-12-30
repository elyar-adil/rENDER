//! Browser-level, headless loading policy for HTML images.
//!
//! Discovery and decoding live in `render-core`; this adapter only maps an
//! ordered `render-net` batch to validated decoded resources. It does not
//! perform GUI work and it never disables TLS verification.

use std::collections::BTreeMap;
use std::sync::Arc;

use render_core::css::computed::ComputedStyle;
use render_core::document::Document;
use render_core::dom::{Dom, DomRevision, NodeId, NodeKind};
use render_core::image::{
    DecodedImage, ImageDiscoveryDiagnostic, ImageDiscoveryDiagnosticCode, ImageFormat, ImageLimits,
    ImageResourceKey, ImageResources, ImageSelectionContext, ImageSource, decode_image,
    discover_images_with_styles_and_context, image_key_is_current, sniff_image_format,
};
use render_core::js::ElementRect;
use render_core::paint::ImageResourceId;
use render_net::{FetchRequest, FetchResponse, FetchResult, Url};

pub const IMAGE_ACCEPT: &str = "image/avif,image/webp,image/png,image/jpeg,image/gif,*/*;q=0.1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageFetch {
    pub source_order: usize,
    pub key: ImageResourceKey,
    pub request: FetchRequest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageFetchPlan {
    pub revision: DomRevision,
    pub document_url: Url,
    pub resources: Vec<ImageFetch>,
    pub diagnostics: Vec<ImageResourceDiagnostic>,
}

impl ImageFetchPlan {
    #[must_use]
    pub fn requests(&self) -> Vec<FetchRequest> {
        self.resources
            .iter()
            .map(|resource| resource.request.clone())
            .collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageDiagnosticSeverity {
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageResourceDiagnosticCode {
    Discovery(ImageDiscoveryDiagnosticCode),
    StaleSource,
    MissingBatchResult,
    ExtraBatchResult,
    Transport,
    UnexpectedResponseUrl,
    HttpStatus,
    MissingContentType,
    UnsupportedContentType,
    ContentTypeMismatch,
    Decode,
    Store,
    PlaceholderFallback,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageResourceDiagnostic {
    pub owner: Option<NodeId>,
    pub source_order: Option<usize>,
    pub requested_url: Option<Url>,
    pub severity: ImageDiagnosticSeverity,
    pub code: ImageResourceDiagnosticCode,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedImageMetadata {
    pub source_order: usize,
    pub owner: NodeId,
    pub source: ImageSource,
    pub requested_url: Url,
    pub final_url: Url,
    pub resource_id: ImageResourceId,
    pub format: ImageFormat,
    pub encoded_bytes: usize,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageBatchApplication {
    pub plan_revision: DomRevision,
    pub applied_revision: DomRevision,
    pub loaded: Vec<LoadedImageMetadata>,
    pub diagnostics: Vec<ImageResourceDiagnostic>,
}

#[must_use]
pub fn plan_images(document: &Document, document_url: &Url, limits: ImageLimits) -> ImageFetchPlan {
    plan_images_with_styles(
        document,
        &BTreeMap::new(),
        document_url,
        &ImageResources::default(),
        limits,
    )
}

#[must_use]
pub fn plan_images_with_styles(
    document: &Document,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    document_url: &Url,
    loaded: &ImageResources,
    limits: ImageLimits,
) -> ImageFetchPlan {
    plan_images_with_styles_and_context(
        document,
        styles,
        document_url,
        loaded,
        limits,
        ImageSelectionContext::default(),
    )
}

#[must_use]
pub fn plan_images_with_styles_and_context(
    document: &Document,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    document_url: &Url,
    loaded: &ImageResources,
    limits: ImageLimits,
    context: ImageSelectionContext,
) -> ImageFetchPlan {
    let discovery = discover_images_with_styles_and_context(
        document.dom(),
        styles,
        document_url,
        limits,
        context,
    );
    let diagnostics = discovery
        .diagnostics
        .into_iter()
        .map(discovery_diagnostic)
        .collect();
    let resources = discovery
        .resources
        .into_iter()
        .filter(|image| {
            let existing = loaded.get_for_node_url(image.key.owner, &image.key.requested_url);
            if image.key.source == ImageSource::CssBackground
                && existing.is_some_and(|loaded| loaded.key.source == ImageSource::CssBackground)
            {
                // A resource already decoded at this URL may have been
                // referenced by a different CSS layer spelling earlier.
                !loaded.has_css_background_layers(&image.key)
            } else {
                existing.is_none()
            }
        })
        .map(|image| ImageFetch {
            source_order: image.source_order,
            request: FetchRequest::get(image.key.requested_url.clone()).with_accept(IMAGE_ACCEPT),
            key: image.key,
        })
        .collect();
    ImageFetchPlan {
        revision: discovery.revision,
        document_url: document_url.clone(),
        resources,
        diagnostics,
    }
}

/// A conservative prefetch distance in CSS pixels. Lazy loading is a
/// scheduling hint, not image eviction or a change to resource selection.
const LAZY_IMAGE_MARGIN: f32 = 1_250.0;

/// Accepted document-space border geometry and root scroll viewport.
pub struct LazyImageViewport<'a> {
    pub geometry: &'a BTreeMap<u64, ElementRect>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[must_use]
pub fn is_lazy_element(dom: &Dom, key: &ImageResourceKey) -> bool {
    key.source == ImageSource::Element
        && dom.is_connected(key.owner)
        && dom
            .attribute(key.owner, "loading")
            .ok()
            .flatten()
            .is_some_and(|value| value.eq_ignore_ascii_case("lazy"))
}

// Root document coordinates cannot prove visibility inside a transformed,
// fixed, sticky or nested scrolling/clipping containing block. Keep those
// cases on the old fetch path; don't silently strand an image.
fn root_geometry_is_usable(
    dom: &Dom,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    mut node: NodeId,
) -> bool {
    loop {
        if let Some(NodeKind::Element(element)) = dom.node(node).map(render_core::dom::Node::kind) {
            let Some(style) = styles.get(&node) else {
                return false;
            };
            let value = |name: &str| {
                style
                    .get(name)
                    .map(render_core::css::computed::ComputedValue::css_text)
            };
            if !matches!(value("position"), Some("static" | "relative"))
                || value("transform").is_some_and(|v| v != "none")
            {
                return false;
            }
            // Root/body overflow participates in the root viewport.
            if !matches!(element.local_name.as_str(), "html" | "body")
                && ["overflow-x", "overflow-y"]
                    .iter()
                    .any(|name| value(name).is_some_and(|v| v != "visible"))
            {
                return false;
            }
        }
        let Some(parent) = dom.parent(node) else {
            // A shadow or other separately rooted tree has no proven root
            // document-space visibility in this narrow scheduling path.
            return node == dom.document();
        };
        node = parent;
    }
}

/// Conservative deferred root-geometry range. Only these accepted rectangles
/// can trigger additional native planning during a wheel scroll.
#[derive(Clone, Copy, Debug)]
pub struct DeferredLazyImage {
    rect: ElementRect,
}

impl DeferredLazyImage {
    #[must_use]
    pub fn reaches_viewport(&self, x: f32, y: f32, width: f32, height: f32) -> bool {
        self.rect.x + self.rect.width >= x - LAZY_IMAGE_MARGIN
            && self.rect.y + self.rect.height >= y - LAZY_IMAGE_MARGIN
            && self.rect.x <= x + width + LAZY_IMAGE_MARGIN
            && self.rect.y <= y + height + LAZY_IMAGE_MARGIN
    }
}

enum LazyAdmission {
    Ready,
    WaitForLayout,
    Far(DeferredLazyImage),
}

fn lazy_admission(
    dom: &Dom,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    key: &ImageResourceKey,
    viewport: Option<&LazyImageViewport<'_>>,
) -> LazyAdmission {
    // Delay explicit connected lazy images until the first accepted layout
    // (or the fresh layout after a mutation) can classify their position.
    let Some(viewport) = viewport else {
        return LazyAdmission::WaitForLayout;
    };
    // If accepted layout cannot establish usable root geometry, preserve
    // eager admission for that case, rather than permanently skip content.
    let Some(rect) = viewport.geometry.get(&key.owner.as_u64()) else {
        return LazyAdmission::Ready;
    };
    if !root_geometry_is_usable(dom, styles, key.owner)
        || ![
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            viewport.x,
            viewport.y,
            viewport.width,
            viewport.height,
        ]
        .iter()
        .all(|v| v.is_finite())
        || rect.width <= 0.0
        || rect.height <= 0.0
    {
        return LazyAdmission::Ready;
    }
    let deferred = DeferredLazyImage { rect: *rect };
    if deferred.reaches_viewport(viewport.x, viewport.y, viewport.width, viewport.height) {
        LazyAdmission::Ready
    } else {
        LazyAdmission::Far(deferred)
    }
}

/// The admitted requests and accepted offscreen-lazy rectangles. The latter
/// are scheduling metadata, not decoded image ownership.
pub struct ImageBatchAdmission {
    pub resources: Vec<ImageFetch>,
    pub deferred: Vec<DeferredLazyImage>,
}

/// Admit a batch without discarding deferred resource identities. The caller
/// marks only the returned requests attempted; future accepted geometry or a
/// source/loading mutation can promote a previously deferred request.
/// Eager resources keep their input ordering and take precedence over lazy
/// ones so an unrelated near-viewport lazy image cannot delay eager loading.
#[must_use]
pub fn admit_image_batch(
    resources: Vec<ImageFetch>,
    dom: &Dom,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    viewport: Option<&LazyImageViewport<'_>>,
    allow_lazy: bool,
) -> ImageBatchAdmission {
    let mut eager = Vec::new();
    let mut lazy = Vec::new();
    let mut deferred = Vec::new();
    for resource in resources {
        if is_lazy_element(dom, &resource.key) {
            match lazy_admission(dom, styles, &resource.key, viewport) {
                LazyAdmission::Ready if allow_lazy => lazy.push(resource),
                LazyAdmission::Far(rect) => deferred.push(rect),
                LazyAdmission::Ready | LazyAdmission::WaitForLayout => {}
            }
        } else {
            eager.push(resource);
        }
    }
    ImageBatchAdmission {
        resources: if eager.is_empty() { lazy } else { eager },
        deferred,
    }
}

/// Apply an input-ordered batch. Unrelated DOM mutations do not invalidate the
/// plan, but an `img` whose current `src`/base no longer resolves to its planned
/// URL rejects that response as stale.
#[must_use]
pub fn apply_image_batch(
    document: &Document,
    plan: &ImageFetchPlan,
    results: Vec<FetchResult>,
    images: &mut ImageResources,
    limits: ImageLimits,
) -> ImageBatchApplication {
    apply_image_batch_prepared(
        document,
        plan,
        results,
        images,
        limits,
        &crate::pipeline::PreparedResources::default(),
    )
}

/// Use the same stale-source and MIME gates for pixels decoded ahead of layout.
#[must_use]
pub fn apply_image_batch_prepared(
    document: &Document,
    plan: &ImageFetchPlan,
    results: Vec<FetchResult>,
    images: &mut ImageResources,
    limits: ImageLimits,
    prepared: &crate::pipeline::PreparedResources,
) -> ImageBatchApplication {
    let mut application = ImageBatchApplication {
        plan_revision: plan.revision,
        applied_revision: document.dom().revision(),
        loaded: Vec::new(),
        diagnostics: plan.diagnostics.clone(),
    };
    let result_count = results.len();
    for (resource, result) in plan.resources.iter().zip(results) {
        if !image_key_is_current(document.dom(), &plan.document_url, &resource.key) {
            application.diagnostics.push(resource_diagnostic(
                resource,
                ImageDiagnosticSeverity::Warning,
                ImageResourceDiagnosticCode::StaleSource,
                "image response ignored because img src or document base changed".to_owned(),
            ));
            continue;
        }
        match result {
            Ok(response) => apply_response(
                resource,
                response,
                images,
                limits,
                &mut application,
                prepared,
            ),
            Err(error) => application.diagnostics.push(resource_diagnostic(
                resource,
                ImageDiagnosticSeverity::Error,
                ImageResourceDiagnosticCode::Transport,
                format!("image transfer failed: {error}"),
            )),
        }
    }
    for resource in plan.resources.iter().skip(result_count) {
        application.diagnostics.push(resource_diagnostic(
            resource,
            ImageDiagnosticSeverity::Error,
            ImageResourceDiagnosticCode::MissingBatchResult,
            "ordered image batch did not return a result for this request".to_owned(),
        ));
    }
    if result_count > plan.resources.len() {
        application.diagnostics.push(ImageResourceDiagnostic {
            owner: None,
            source_order: None,
            requested_url: None,
            severity: ImageDiagnosticSeverity::Error,
            code: ImageResourceDiagnosticCode::ExtraBatchResult,
            message: format!(
                "ordered image batch returned {} extra result(s)",
                result_count - plan.resources.len()
            ),
        });
    }
    application
}

/// Immutable, fully validated image product. No document or image store is
/// accessed by the decoding phase, so it can run independently of the UI.
struct DecodedResponse {
    final_url: Url,
    format: ImageFormat,
    encoded_bytes: usize,
    image: Arc<DecodedImage>,
}

/// One result prepared off the document thread. Its source key is carried
/// with the pixels and must be checked again against the live document.
pub struct PreparedImageResult {
    resource: ImageFetch,
    decoded: Option<DecodedResponse>,
    diagnostics: Vec<ImageResourceDiagnostic>,
}

/// Validate and decode one settled response without accessing document state.
#[must_use]
pub fn prepare_image_result(
    resource: ImageFetch,
    result: FetchResult,
    limits: ImageLimits,
    prepared: &crate::pipeline::PreparedResources,
) -> PreparedImageResult {
    let mut diagnostics = Vec::new();
    let decoded = match result {
        Ok(response) => decode_response(&resource, response, limits, &mut diagnostics, prepared),
        Err(error) => {
            diagnostics.push(resource_diagnostic(
                &resource,
                ImageDiagnosticSeverity::Error,
                ImageResourceDiagnosticCode::Transport,
                format!("image transfer failed: {error}"),
            ));
            None
        }
    };
    PreparedImageResult {
        resource,
        decoded,
        diagnostics,
    }
}

/// Admit prepared pixels only after the current source is independently
/// revalidated. A stale result never changes the live image or fires errors.
#[must_use]
pub fn apply_prepared_image_result(
    document: &Document,
    plan: &ImageFetchPlan,
    result: PreparedImageResult,
    images: &mut ImageResources,
    limits: ImageLimits,
) -> ImageBatchApplication {
    let mut application = ImageBatchApplication {
        plan_revision: plan.revision,
        applied_revision: document.dom().revision(),
        loaded: Vec::new(),
        diagnostics: Vec::new(),
    };
    let PreparedImageResult {
        resource,
        decoded,
        diagnostics,
    } = result;
    if !image_key_is_current(document.dom(), &plan.document_url, &resource.key) {
        application.diagnostics.push(resource_diagnostic(
            &resource,
            ImageDiagnosticSeverity::Warning,
            ImageResourceDiagnosticCode::StaleSource,
            "image response ignored because img src or document base changed".to_owned(),
        ));
        return application;
    }
    application.diagnostics = diagnostics;
    if let Some(decoded) = decoded {
        store_decoded_response(&resource, decoded, images, limits, &mut application);
    }
    application
}

fn apply_response(
    resource: &ImageFetch,
    response: FetchResponse,
    images: &mut ImageResources,
    limits: ImageLimits,
    application: &mut ImageBatchApplication,
    prepared: &crate::pipeline::PreparedResources,
) {
    let Some(decoded) = decode_response(
        resource,
        response,
        limits,
        &mut application.diagnostics,
        prepared,
    ) else {
        return;
    };
    store_decoded_response(resource, decoded, images, limits, application);
}

#[allow(
    clippy::too_many_lines,
    reason = "one response walks status, format, fallback and decode in order"
)]
fn decode_response(
    resource: &ImageFetch,
    response: FetchResponse,
    limits: ImageLimits,
    diagnostics: &mut Vec<ImageResourceDiagnostic>,
    prepared: &crate::pipeline::PreparedResources,
) -> Option<DecodedResponse> {
    if response.requested_url != resource.key.requested_url {
        diagnostics.push(resource_diagnostic(
            resource,
            ImageDiagnosticSeverity::Error,
            ImageResourceDiagnosticCode::UnexpectedResponseUrl,
            format!(
                "batch response was for {}, expected {}",
                response.requested_url, resource.key.requested_url
            ),
        ));
        return None;
    }
    if !response.status.is_success() {
        diagnostics.push(resource_diagnostic(
            resource,
            ImageDiagnosticSeverity::Error,
            ImageResourceDiagnosticCode::HttpStatus,
            format!(
                "image server returned HTTP status {}",
                response.status.as_u16()
            ),
        ));
        return None;
    }
    let sniffed_format = sniff_image_format(&response.body);
    let declared_format = response
        .content_type
        .as_ref()
        .and_then(|content_type| ImageFormat::from_media_type(&content_type.media_type));
    let declared_supported = declared_format.is_some();
    // Tracking beacons and soft-404 endpoints are routinely referenced from
    // `<img>` but return HTML, an empty body, or another non-image payload.
    // A browser renders those as a failed/empty image, not as a hard page
    // error. Keep the pixels empty and surface a warning instead.
    if sniffed_format.is_none()
        && declared_format != Some(ImageFormat::Svg)
        && !looks_like_svg(&response.body)
        && response.body.len() <= 4096
    {
        return decode_placeholder(
            resource,
            response.final_url,
            declared_format.unwrap_or(ImageFormat::Png),
            1,
            1,
            diagnostics,
            "image response has no supported signature; inserted a transparent placeholder",
        );
    }
    let format = resolve_image_format(
        resource,
        response.content_type.as_ref(),
        sniffed_format,
        diagnostics,
    )?;
    if format != ImageFormat::Svg && sniffed_format != Some(format) {
        // Bytes contradicting a *supported* declared type stay a hard error
        // (corrupted transfer, wrong asset). An unsupported declared type
        // already fell back to the sniffed format above; the bytes are the
        // only source of truth at that point.
        if declared_supported {
            diagnostics.push(resource_diagnostic(
                resource,
                ImageDiagnosticSeverity::Error,
                ImageResourceDiagnosticCode::ContentTypeMismatch,
                format!(
                    "image bytes do not match declared content type '{}'",
                    response
                        .content_type
                        .as_ref()
                        .map_or("unknown", |content_type| content_type.media_type.as_str())
                ),
            ));
            return None;
        }
    }
    let decoded = match prepared.take_image(&response, format, limits).map_or_else(
        || decode_image(&response.body, format, limits).map(Arc::new),
        Ok,
    ) {
        Ok(decoded) => decoded,
        Err(error) => {
            // Bing and other sites probe AVIF support with a tiny, truncated
            // data: AVIF whose header is valid but whose frame data is not.
            // Decoders disagree on it; treating it as a transparent image is
            // the same visual result as a browser that reports AVIF support.
            if format == ImageFormat::Avif
                && is_tiny_avif_probe(resource, &response.body)
                && let Some((width, height)) = avif_probe_size(&response.body)
            {
                return decode_placeholder(
                    resource,
                    response.final_url,
                    format,
                    width,
                    height,
                    diagnostics,
                    "truncated AVIF capability probe; inserted a transparent placeholder",
                );
            }
            diagnostics.push(resource_diagnostic(
                resource,
                ImageDiagnosticSeverity::Error,
                ImageResourceDiagnosticCode::Decode,
                error.to_string(),
            ));
            return None;
        }
    };
    Some(DecodedResponse {
        final_url: response.final_url,
        format,
        encoded_bytes: response.body.len(),
        image: decoded,
    })
}

fn store_decoded_response(
    resource: &ImageFetch,
    decoded: DecodedResponse,
    images: &mut ImageResources,
    limits: ImageLimits,
    application: &mut ImageBatchApplication,
) {
    let (width, height) = decoded.image.intrinsic_size();
    match images.insert_shared(resource.key.clone(), decoded.image, limits) {
        Ok(resource_id) => application.loaded.push(LoadedImageMetadata {
            source_order: resource.source_order,
            owner: resource.key.owner,
            source: resource.key.source,
            requested_url: resource.key.requested_url.clone(),
            final_url: decoded.final_url,
            resource_id,
            format: decoded.format,
            encoded_bytes: decoded.encoded_bytes,
            width,
            height,
        }),
        Err(error) => application.diagnostics.push(resource_diagnostic(
            resource,
            ImageDiagnosticSeverity::Error,
            ImageResourceDiagnosticCode::Store,
            error.to_string(),
        )),
    }
}

/// `true` when `bytes` contains an SVG root in the first kilobyte.
fn looks_like_svg(bytes: &[u8]) -> bool {
    bytes
        .windows(4)
        .take(1024)
        .any(|window| window.eq_ignore_ascii_case(b"<svg"))
}

fn is_tiny_avif_probe(resource: &ImageFetch, bytes: &[u8]) -> bool {
    bytes.len() <= 4096
        && resource
            .key
            .requested_url
            .as_str()
            .starts_with("data:image/avif")
}

/// The `ispe` box's width/height, when it names a probe-sized image.
fn avif_probe_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let marker = bytes.windows(4).position(|window| window == b"ispe")?;
    let width = u32::from_be_bytes(bytes.get(marker + 8..marker + 12)?.try_into().ok()?);
    let height = u32::from_be_bytes(bytes.get(marker + 12..marker + 16)?.try_into().ok()?);
    (1..=4).contains(&width).then_some(())?;
    (1..=4).contains(&height).then_some(())?;
    Some((width, height))
}

fn decode_placeholder(
    resource: &ImageFetch,
    final_url: Url,
    format: ImageFormat,
    width: u32,
    height: u32,
    diagnostics: &mut Vec<ImageResourceDiagnostic>,
    message: &str,
) -> Option<DecodedResponse> {
    diagnostics.push(resource_diagnostic(
        resource,
        ImageDiagnosticSeverity::Warning,
        ImageResourceDiagnosticCode::PlaceholderFallback,
        message.to_owned(),
    ));
    let bytes = vec![0_u8; width as usize * height as usize * 4];
    let decoded = DecodedImage::from_rgba8(width, height, &bytes).ok()?;
    Some(DecodedResponse {
        final_url,
        format,
        encoded_bytes: 0,
        image: Arc::new(decoded),
    })
}

fn resolve_image_format(
    resource: &ImageFetch,
    content_type: Option<&render_net::ContentType>,
    sniffed_format: Option<ImageFormat>,
    diagnostics: &mut Vec<ImageResourceDiagnostic>,
) -> Option<ImageFormat> {
    let Some(content_type) = content_type else {
        let Some(sniffed_format) = sniffed_format else {
            if resource
                .key
                .requested_url
                .path()
                .to_ascii_lowercase()
                .ends_with(".svg")
            {
                return Some(ImageFormat::Svg);
            }
            diagnostics.push(resource_diagnostic(
                resource,
                ImageDiagnosticSeverity::Error,
                ImageResourceDiagnosticCode::MissingContentType,
                "image response omitted Content-Type and has no supported image signature"
                    .to_owned(),
            ));
            return None;
        };
        diagnostics.push(resource_diagnostic(
            resource,
            ImageDiagnosticSeverity::Warning,
            ImageResourceDiagnosticCode::MissingContentType,
            format!(
                "image response omitted Content-Type; using sniffed '{}'",
                sniffed_format.media_type()
            ),
        ));
        return Some(sniffed_format);
    };
    if let Some(declared_format) = ImageFormat::from_media_type(&content_type.media_type) {
        // Bytes beat a supported-but-wrong label. Browsers decode the actual
        // container; rejecting a valid PNG because a CDN labelled it JPEG
        // leaves a hole in the page (hao123's feed backgrounds are one real
        // case). The mismatch is still reported, but as a warning.
        if let Some(sniffed_format) = sniffed_format
            && sniffed_format != declared_format
        {
            diagnostics.push(resource_diagnostic(
                resource,
                ImageDiagnosticSeverity::Warning,
                ImageResourceDiagnosticCode::ContentTypeMismatch,
                format!(
                    "image response declared '{}' but the bytes are '{}'; using the sniffed format",
                    content_type.media_type,
                    sniffed_format.media_type()
                ),
            ));
            return Some(sniffed_format);
        }
        return Some(declared_format);
    }
    if is_generic_binary_media_type(&content_type.media_type)
        && let Some(sniffed_format) = sniffed_format
    {
        diagnostics.push(resource_diagnostic(
            resource,
            ImageDiagnosticSeverity::Warning,
            ImageResourceDiagnosticCode::UnsupportedContentType,
            format!(
                "image response declared generic content type '{}'; using sniffed '{}'",
                content_type.media_type,
                sniffed_format.media_type()
            ),
        ));
        return Some(sniffed_format);
    }
    // A declared-but-unsupported content type with a valid image signature
    // (common CDNs label SVG/PNG URLs inconsistently) decodes by content:
    // browsers honor the actual bytes over a wrong label.
    if let Some(sniffed_format) = sniffed_format {
        diagnostics.push(resource_diagnostic(
            resource,
            ImageDiagnosticSeverity::Warning,
            ImageResourceDiagnosticCode::UnsupportedContentType,
            format!(
                "image response declared unsupported content type '{}'; using sniffed '{}'",
                content_type.media_type,
                sniffed_format.media_type()
            ),
        ));
        return Some(sniffed_format);
    }
    diagnostics.push(resource_diagnostic(
        resource,
        ImageDiagnosticSeverity::Error,
        ImageResourceDiagnosticCode::UnsupportedContentType,
        format!(
            "image response has unsupported content type '{}'",
            content_type.media_type
        ),
    ));
    None
}

fn is_generic_binary_media_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "application/octet-stream" | "binary/octet-stream"
    )
}

fn discovery_diagnostic(diagnostic: ImageDiscoveryDiagnostic) -> ImageResourceDiagnostic {
    let severity = match diagnostic.code {
        ImageDiscoveryDiagnosticCode::SrcsetUnsupported
        | ImageDiscoveryDiagnosticCode::MissingSource
        | ImageDiscoveryDiagnosticCode::EmptySource => ImageDiagnosticSeverity::Warning,
        ImageDiscoveryDiagnosticCode::NodeLimit
        | ImageDiscoveryDiagnosticCode::ResourceLimit
        | ImageDiscoveryDiagnosticCode::UrlBytesLimit
        | ImageDiscoveryDiagnosticCode::InvalidBaseUrl
        | ImageDiscoveryDiagnosticCode::InvalidSourceUrl
        | ImageDiscoveryDiagnosticCode::UnsupportedScheme => ImageDiagnosticSeverity::Error,
    };
    ImageResourceDiagnostic {
        owner: diagnostic.node,
        source_order: None,
        requested_url: None,
        severity,
        code: ImageResourceDiagnosticCode::Discovery(diagnostic.code),
        message: diagnostic.message,
    }
}

fn resource_diagnostic(
    resource: &ImageFetch,
    severity: ImageDiagnosticSeverity,
    code: ImageResourceDiagnosticCode,
    message: String,
) -> ImageResourceDiagnostic {
    ImageResourceDiagnostic {
        owner: Some(resource.key.owner),
        source_order: Some(resource.source_order),
        requested_url: Some(resource.key.requested_url.clone()),
        severity,
        code,
        message,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use render_core::document::Document;
    use render_core::image::{ImageLimits, ImageResources};
    use render_net::{BatchOptions, CancelToken, FetchConfig, HttpTransport, Url};

    use super::{
        IMAGE_ACCEPT, ImageDiagnosticSeverity, ImageResourceDiagnosticCode, apply_image_batch,
        plan_images,
    };

    // Valid 1 x 1 RGBA PNG generated once for the local transport fixtures.
    const AVIF_PROBE: &str = "AAAAIGZ0eXBhdmlmAAAAAGF2aWZtaWYxbWlhZk1BMUIAAADybWV0YQAAAAAAAAAoaGRscgAAAAAAAAAAcGljdAAAAAAAAAAAAAAAAGxpYmF2aWYAAAAADnBpdG0AAAAAAAEAAAAeaWxvYwAAAABEAAABAAEAAAABAAABGgAAAB0AAAAoaWluZgAAAAAAAQAAABppbmZlAgAAAAABAABhdjAxQ29sb3IAAAAAamlwcnAAAABLaXBjbwAAABRpc3BlAAAAAAAAAAIAAAACAAAAEHBpeGkAAAAAAwgICAAAAAxhdjFDgQ0MAAAAABNjb2xybmNseAACAAIAAYAAAAAXaXBtYQAAAAAAAAABAAEEAQKDBAAAACVtZGF0EgAKCBgANogQEAwgMg8f8D///8WfhwB8+ErK";

    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    #[test]
    fn background_planner_reuses_loaded_layers_and_refreshes_new_aliases() {
        use render_core::document::DocumentRenderOptions;
        use render_core::image::DecodedImage;
        use render_core::paint::Color;

        let mut document = Document::parse(
            "<!doctype html><div id=box style='background-image:url(a.png),url(b.png)'></div>",
        );
        let url = Url::parse("https://example.test/page.html").unwrap();
        let limits = ImageLimits::default();
        let mut loaded = ImageResources::default();
        let build_plan = |document: &Document, loaded: &ImageResources| {
            let initial = document.render_reference(DocumentRenderOptions::default());
            super::plan_images_with_styles(document, &initial.styles, &url, loaded, limits)
        };
        let plan = build_plan(&document, &loaded);
        assert_eq!(plan.resources.len(), 2);
        let owner = plan.resources[0].key.owner;
        for resource in plan.resources {
            let decoded = DecodedImage::from_pixels(1, 1, vec![Color::BLACK]).unwrap();
            loaded.insert(resource.key, decoded, limits).unwrap();
        }
        assert!(build_plan(&document, &loaded).is_empty());

        // Reordering distinct layers does not invalidate either bitmap.
        document
            .dom_mut()
            .set_attribute(owner, "style", "background-image:url(b.png),url(a.png)")
            .unwrap();
        assert!(build_plan(&document, &loaded).is_empty());

        // A new layer spelling resolves to the same URL, but the old
        // resource's snapshot does not yet cover it.
        document
            .dom_mut()
            .set_attribute(owner, "style", "background-image:url(a.png),url(./a.png)")
            .unwrap();
        let new_plan = build_plan(&document, &loaded);
        assert_eq!(new_plan.resources.len(), 1);
        assert_eq!(
            new_plan.resources[0].key.requested_url.as_str(),
            "https://example.test/a.png"
        );
        assert_eq!(
            new_plan.resources[0].key.source_snapshot,
            "url(a.png), url(./a.png)"
        );
        let decoded = DecodedImage::from_pixels(1, 1, vec![Color::BLACK]).unwrap();
        loaded
            .insert(new_plan.resources[0].key.clone(), decoded, limits)
            .unwrap();
        assert!(build_plan(&document, &loaded).is_empty());

        // Deleting or reordering aliases uses the same stored bitmap.
        document
            .dom_mut()
            .set_attribute(owner, "style", "background-image:url(./a.png)")
            .unwrap();
        assert!(build_plan(&document, &loaded).is_empty());
    }

    #[test]
    fn local_parallel_batch_loads_decodes_and_indexes_images() {
        let (base, server) = serve(2, Some("image/png"), PNG);
        let document = Document::parse("<base href='/assets/'><img src='a.png'><img src='b.png'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        assert_eq!(plan.resources.len(), 2);
        assert!(
            plan.resources
                .iter()
                .all(|resource| resource.request.accept.as_deref() == Some(IMAGE_ACCEPT))
        );
        let transport = transport();
        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );
        server.join().expect("server thread");

        assert_eq!(
            application.loaded.len(),
            2,
            "diagnostics: {:?}",
            application.diagnostics
        );
        assert_eq!(application.diagnostics, []);
        assert_eq!(images.len(), 2);
        assert!(application.loaded.iter().all(|loaded| {
            loaded.width == 1 && loaded.height == 1 && images.get(loaded.resource_id).is_some()
        }));
    }

    #[test]
    fn changed_src_rejects_the_completed_response_as_stale() {
        let (base, server) = serve(1, Some("image/png"), PNG);
        let mut document = Document::parse("<img src='old.png'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        let response = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        server.join().expect("server thread");
        document
            .dom_mut()
            .set_attribute(plan.resources[0].key.owner, "src", "new.png")
            .unwrap();

        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            response,
            &mut images,
            ImageLimits::default(),
        );
        assert!(images.is_empty());
        assert!(
            application
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == ImageResourceDiagnosticCode::StaleSource })
        );
    }

    #[test]
    fn content_type_mismatch_decodes_by_the_sniffed_signature() {
        // A valid PNG labelled image/jpeg is a routine CDN mistake. Browsers
        // decode the bytes; failing closed leaves a hole in the page.
        let (base, server) = serve(1, Some("image/jpeg"), PNG);
        let document = Document::parse("<img src='not-a-jpeg.jpg'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        server.join().expect("server thread");
        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );
        assert_eq!(
            application.loaded.len(),
            1,
            "diagnostics: {:?}",
            application.diagnostics
        );
        assert_eq!(images.len(), 1);
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ImageResourceDiagnosticCode::ContentTypeMismatch
                && diagnostic.severity == ImageDiagnosticSeverity::Warning
        }));
    }

    #[test]
    fn unsupported_declared_type_with_valid_signature_decodes_by_content() {
        // A PNG payload labeled image/svg+xml (CDN mislabeling): the sniffed
        // signature wins over the unsupported declared type.
        let (base, server) = serve(1, Some("image/svg+xml"), PNG);
        let document = Document::parse("<img src='mislabeled.png'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        server.join().expect("server thread");

        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );

        assert_eq!(application.loaded.len(), 1, "mislabeled PNG decodes");
        assert_eq!(images.len(), 1);
    }

    #[test]
    fn missing_content_type_uses_a_supported_image_signature() {
        let (base, server) = serve(1, None, PNG);
        let document = Document::parse("<img src='image'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        server.join().expect("server thread");

        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );

        assert_eq!(application.loaded.len(), 1);
        assert_eq!(images.len(), 1);
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ImageResourceDiagnosticCode::MissingContentType
                && diagnostic.severity == super::ImageDiagnosticSeverity::Warning
        }));
    }

    #[test]
    fn data_url_image_loads_through_the_normal_decode_pipeline() {
        let document = Document::parse(
            "<img src='data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=='>",
        );
        let base = Url::parse("https://example.test/").unwrap();
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );

        assert_eq!(application.loaded.len(), 1, "{application:?}");
        assert_eq!(application.diagnostics, []);
        assert_eq!(images.len(), 1);
    }

    #[test]
    fn a_non_image_response_used_as_an_image_becomes_a_transparent_placeholder() {
        let (base, server) = serve(1, Some("text/html"), b"<html>not an image</html>");
        let document = Document::parse("<img src='beacon'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        server.join().expect("server thread");
        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );
        assert_eq!(application.loaded.len(), 1);
        assert_eq!(images.len(), 1);
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ImageResourceDiagnosticCode::PlaceholderFallback
                && diagnostic.severity == super::ImageDiagnosticSeverity::Warning
        }));
        assert!(
            !application
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.severity == super::ImageDiagnosticSeverity::Error)
        );
    }

    #[test]
    fn a_truncated_avif_probe_falls_back_to_a_transparent_placeholder() {
        let document = Document::parse(&format!("<img src='data:image/avif;base64,{AVIF_PROBE}'>"));
        let base = Url::parse("https://example.test/").unwrap();
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );
        assert_eq!(application.loaded.len(), 1);
        assert_eq!(images.len(), 1);
        assert!(application.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ImageResourceDiagnosticCode::PlaceholderFallback
                && diagnostic.severity == super::ImageDiagnosticSeverity::Warning
        }));
    }

    fn transport() -> HttpTransport {
        HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        })
    }

    fn serve(
        expected_connections: usize,
        content_type: Option<&'static str>,
        body: &'static [u8],
    ) -> (Url, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let address = listener.local_addr().expect("local address");
        let server = thread::spawn(move || {
            let mut children = Vec::new();
            for _ in 0..expected_connections {
                let (stream, _) = listener.accept().expect("accept request");
                children.push(thread::spawn(move || serve_one(stream, content_type, body)));
            }
            for child in children {
                child.join().expect("serve request");
            }
        });
        (
            Url::parse(&format!("http://{address}/index.html")).unwrap(),
            server,
        )
    }

    fn serve_one(mut stream: TcpStream, content_type: Option<&str>, body: &[u8]) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).expect("read request");
            if count == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..count]);
        }
        let content_type =
            content_type.map_or_else(String::new, |value| format!("Content-Type: {value}\r\n"));
        let headers = format!(
            "HTTP/1.1 200 OK\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).expect("write headers");
        stream.write_all(body).expect("write body");
    }
    #[test]
    fn svg_content_type_decodes_through_the_normal_pipeline() {
        const SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="12"><rect x="1" y="1" width="10" height="10" fill="#ff6600"/></svg>"##;
        let (base, server) = serve(1, Some("image/svg+xml"), SVG);
        let document = Document::parse("<img src='icon.svg'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        server.join().expect("server thread");

        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );
        assert_eq!(application.loaded.len(), 1, "svg decodes");
        assert_eq!(images.len(), 1);
    }

    #[test]
    fn svg_url_without_content_type_decodes_by_extension() {
        const SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><circle cx="4" cy="4" r="3" fill="#06c"/></svg>"##;
        let (base, server) = serve(1, None, SVG);
        let document = Document::parse("<img src='arrow.svg'>");
        let plan = plan_images(&document, &base, ImageLimits::default());
        let results = transport().fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        server.join().expect("server thread");

        let mut images = ImageResources::default();
        let application = apply_image_batch(
            &document,
            &plan,
            results,
            &mut images,
            ImageLimits::default(),
        );
        assert_eq!(application.loaded.len(), 1, "extension-sniffed svg decodes");
        assert_eq!(images.len(), 1);
    }
}
