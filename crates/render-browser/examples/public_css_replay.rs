//! Diagnostic-only static document/style replay. No Page, JS runtime, HTTP
//! transport, media or image loader: the only inputs are a trusted bundle
//! manifest and its bounded, previously inspected HTML/CSS bytes.
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use render_browser::font_backend::SystemFontBackend;
use render_browser::headless::write_surface_png;
use render_browser::resources::{apply_stylesheet_batch, plan_external_style_sheets};
use render_core::document::{Document, DocumentBackends, DocumentLimits, DocumentRenderOptions};
use render_core::dom::{Dom, NodeId, NodeKind};
use render_core::html::{HtmlDecodeOptions, decode_html_document_bytes};
use render_core::layout::{FragmentKind, LayoutOptions, PhysicalPoint, PhysicalSize};
use render_net::{ContentType, FetchError, FetchResponse, HttpStatus, Url};

const DOCUMENT_LIMIT: usize = 4 * 1024 * 1024;
const CSS_LIMIT: usize = 1024 * 1024;
const CSS_TOTAL_LIMIT: usize = 6 * 1024 * 1024;
const ELEMENT_LIMIT: usize = 20_000;

fn bounded_file(root: &Path, name: &str, limit: usize) -> Result<Vec<u8>, String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err("invalid bundle filename".into());
    }
    let path = root.join(name);
    let metadata = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > limit as u64 {
        return Err("bundle file missing, symlink, nonfile or too large".into());
    }
    fs::read(path).map_err(|error| error.to_string())
}

fn element_paths(dom: &Dom) -> Result<HashMap<NodeId, String>, String> {
    let mut result = HashMap::new();
    let mut todo = vec![(dom.document(), String::new())];
    while let Some((node, path)) = todo.pop() {
        let mut index = 0usize;
        for child in dom.children(node).unwrap_or_default() {
            if matches!(
                dom.node(*child).map(render_core::dom::Node::kind),
                Some(NodeKind::Element(_))
            ) {
                let child_path = format!("{path}/{index}");
                index += 1;
                if child_path.len() > 512 || result.len() >= ELEMENT_LIMIT {
                    return Err("replay exceeds element/path-depth bound".into());
                }
                result.insert(*child, child_path.clone());
                todo.push((*child, child_path));
            }
        }
    }
    Ok(result)
}

fn tag_hash(name: &str) -> u32 {
    name.bytes().fold(2_166_136_261, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    })
}

// Emit only closed diagnostic categories, never source strings, selectors,
// arbitrary properties, URL text or parser messages from public documents.
fn increment(counts: &mut BTreeMap<String, usize>, key: impl Into<String>) {
    *counts.entry(key.into()).or_default() += 1;
}

fn message_bucket(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("unsupported")
        || lower.contains("not implemented")
        || lower.contains("not supported")
    {
        "unsupported"
    } else if lower.contains("limit") || lower.contains("too many") || lower.contains("too deep") {
        "limit"
    } else if lower.contains("unresolved") || lower.contains("missing") {
        "unresolved"
    } else if lower.contains("invalid")
        || lower.contains("expected")
        || lower.contains("unexpected")
    {
        "syntax_or_invalid_value"
    } else {
        "other"
    }
}

fn property_bucket(property: Option<&str>) -> &'static str {
    match property.unwrap_or_default() {
        "display" | "visibility" | "content-visibility" => "display",
        "position" | "top" | "right" | "bottom" | "left" | "inset" | "z-index" => "position",
        "width" | "height" | "min-width" | "max-width" | "min-height" | "max-height"
        | "aspect-ratio" | "box-sizing" => "sizing",
        "overflow" | "overflow-x" | "overflow-y" | "clip-path" => "overflow_and_clip",
        p if p.starts_with("grid") => "grid",
        p if p.starts_with("flex")
            || p.starts_with("align-")
            || p.starts_with("justify-")
            || p == "gap"
            || p.ends_with("-gap") =>
        {
            "flex_alignment_gap"
        }
        p if p.starts_with("font")
            || p.starts_with("text-")
            || p == "line-height"
            || p == "white-space"
            || p == "word-break"
            || p == "writing-mode" =>
        {
            "typography"
        }
        p if p.starts_with("padding") || p.starts_with("margin") || p.starts_with("border") => {
            "spacing_border"
        }
        p if p.starts_with("transform")
            || p.starts_with("animation")
            || p.starts_with("transition") =>
        {
            "transform_animation"
        }
        p if p.starts_with("--") => "custom",
        _ => "other",
    }
}

#[derive(Clone, Copy)]
struct Rect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    rects: u32,
    tag: u32,
}

impl Rect {
    fn union(&mut self, other: Self) {
        self.left = self.left.min(other.left);
        self.top = self.top.min(other.top);
        self.right = self.right.max(other.right);
        self.bottom = self.bottom.max(other.bottom);
        self.rects = self.rects.saturating_add(other.rects);
    }
}

fn main() -> Result<(), String> {
    // Deep real documents need the same stack budget as render-headless.
    std::thread::Builder::new()
        .name("public-css-replay".into())
        .stack_size(512 * 1024 * 1024)
        .spawn(run)
        .map_err(|error| error.to_string())?
        .join()
        .map_err(|_| "static renderer panicked".to_owned())?
}

#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
fn run() -> Result<(), String> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [root, output, width, height, scroll] = args.as_slice() else {
        return Err("usage: public_css_replay BUNDLE OUTPUT_PNG WIDTH HEIGHT SCROLL_Y".into());
    };
    let root = Path::new(root);
    let width = width.parse::<u32>().map_err(|error| error.to_string())?;
    let height = height.parse::<u32>().map_err(|error| error.to_string())?;
    let scroll = scroll.parse::<u32>().map_err(|error| error.to_string())?;
    if !(240..=1920).contains(&width) || !(240..=1200).contains(&height) || scroll > 10_000 {
        return Err("viewport/scroll out of bounded diagnostic range".into());
    }
    let manifest = String::from_utf8(bounded_file(root, "manifest.tsv", 64 * 1024)?)
        .map_err(|error| error.to_string())?;
    let mut lines = manifest.lines();
    // Generated only by the trusted prefetcher; no paths from site HTML.
    let fields = lines
        .next()
        .ok_or("missing document manifest")?
        .split('\t')
        .collect::<Vec<_>>();
    let [document_url, charset] = fields.as_slice() else {
        return Err("invalid document manifest".into());
    };
    let url = Url::parse(document_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https"
        || url.fragment().is_some()
        || url.query().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("invalid replay document URL".into());
    }
    let transport_encoding_label = (!charset.is_empty()).then(|| (*charset).to_owned());
    let bytes = bounded_file(root, "document.html", DOCUMENT_LIMIT)?;
    let decoded = decode_html_document_bytes(
        &bytes,
        &HtmlDecodeOptions {
            transport_encoding_label,
            ..HtmlDecodeOptions::default()
        },
    )
    .map_err(|error| error.to_string())?;
    let document = Document::parse_with_scripting(&decoded.text, false);
    let paths = element_paths(document.dom())?;
    let mut assets = HashMap::new();
    let mut total = 0usize;
    for (i, line) in lines.enumerate() {
        let fields = line.split('\t').collect::<Vec<_>>();
        let [asset_url, charset, filename] = fields.as_slice() else {
            return Err("invalid css manifest record".into());
        };
        if i >= 12 || *filename != format!("style-{i:02}.css") {
            return Err("invalid stylesheet slot".into());
        }
        let asset_url = Url::parse(asset_url).map_err(|error| error.to_string())?;
        if asset_url.scheme() != "https"
            || asset_url.query().is_some()
            || asset_url.fragment().is_some()
            || !asset_url.username().is_empty()
            || asset_url.password().is_some()
            || Path::new(asset_url.path())
                .extension()
                .is_none_or(|ext| ext != "css")
        {
            return Err("invalid stylesheet URL".into());
        }
        let bytes = bounded_file(root, filename, CSS_LIMIT)?;
        total += bytes.len();
        if total > CSS_TOTAL_LIMIT
            || assets
                .insert(asset_url, (bytes, (*charset).to_owned()))
                .is_some()
        {
            return Err("duplicate or oversized stylesheet bundle".into());
        }
    }
    let plan = plan_external_style_sheets(&document, &url, DocumentLimits::default());
    let results = plan
        .resources
        .iter()
        .map(|entry| {
            let requested = &entry.request.url;
            let Some((bytes, charset)) = assets.get(requested) else {
                return Err(FetchError::Protocol(
                    "offline replay: CSS not captured".into(),
                ));
            };
            Ok(FetchResponse {
                requested_url: requested.clone(),
                final_url: requested.clone(),
                redirect_chain: vec![requested.clone()],
                redirects: Vec::new(),
                status: HttpStatus::from_u16(200),
                headers: Vec::new(),
                content_type: Some(ContentType {
                    media_type: "text/css".into(),
                    charset: (!charset.is_empty()).then(|| charset.clone()),
                }),
                body: bytes.clone(),
            })
        })
        .collect();
    let applied = apply_stylesheet_batch(&document, &plan, results);
    let fonts = SystemFontBackend::load().map_err(|error| error.to_string())?;
    let backends = DocumentBackends {
        text_measurer: &fonts,
        text_shaper: &fonts,
        glyph_masks: &fonts,
        // Never install web fonts. Only identical container system fonts.
        font_face_installer: None,
    };
    let options = DocumentRenderOptions {
        layout: LayoutOptions {
            viewport: PhysicalSize {
                width: width as f32,
                height: height as f32,
            },
            ..LayoutOptions::default()
        },
        scroll_offset: PhysicalPoint {
            x: 0.0,
            y: scroll as f32,
        },
        device_scale: 1.0,
        scripting_enabled: false,
        ..DocumentRenderOptions::default()
    };
    let rendered =
        document.render_with_external_style_sheets(options, backends, &url, &applied.style_sheets);
    write_surface_png(&rendered.raster.surface, Path::new(output))
        .map_err(|error| error.to_string())?;
    let mut geometry: BTreeMap<&str, Rect> = BTreeMap::new();
    let mut text_fragments = 0usize;
    let mut text_boxes: BTreeMap<&str, usize> = BTreeMap::new();
    for fragment in rendered.layout.fragments.iter() {
        let FragmentKind::Box(box_geometry) = &fragment.kind else {
            text_fragments += 1;
            if let Some(path) = fragment
                .source
                .and_then(|node| document.dom().parent(node))
                .and_then(|node| paths.get(&node))
            {
                *text_boxes.entry(path.as_str()).or_default() += 1;
            }
            continue;
        };
        let Some(node) = fragment.source else {
            continue;
        };
        let Some(path) = paths.get(&node) else {
            continue;
        };
        let Some(NodeKind::Element(element)) =
            document.dom().node(node).map(render_core::dom::Node::kind)
        else {
            continue;
        };
        let rect = box_geometry.border_rect();
        let candidate = Rect {
            left: rect.origin.x,
            top: rect.origin.y,
            right: rect.origin.x + rect.size.width,
            bottom: rect.origin.y + rect.size.height,
            rects: 1,
            tag: tag_hash(&element.local_name),
        };
        if [
            candidate.left,
            candidate.top,
            candidate.right,
            candidate.bottom,
        ]
        .iter()
        .all(|n| n.is_finite())
        {
            geometry
                .entry(path.as_str())
                .and_modify(|r| r.union(candidate))
                .or_insert(candidate);
        }
    }
    let mut issue_counts: BTreeMap<String, usize> = BTreeMap::new();
    for error in document.html_errors() {
        increment(&mut issue_counts, format!("html.{:?}", error.code));
    }
    for issue in &applied.diagnostics {
        increment(&mut issue_counts, format!("external_css.{:?}", issue.code));
    }
    for issue in &rendered.diagnostics.document {
        increment(&mut issue_counts, format!("document.{:?}", issue.code));
    }
    for issue in &rendered.diagnostics.style_sheets {
        increment(
            &mut issue_counts,
            format!("css.{}", message_bucket(&issue.diagnostic.message)),
        );
    }
    for issue in &rendered.diagnostics.computed_styles {
        increment(
            &mut issue_counts,
            format!(
                "computed.{}.{}",
                property_bucket(issue.diagnostic.property.as_deref()),
                message_bucket(&issue.diagnostic.message)
            ),
        );
    }
    for issue in &rendered.diagnostics.formatting {
        increment(&mut issue_counts, format!("formatting.{:?}", issue.code));
    }
    for issue in &rendered.diagnostics.layout {
        increment(&mut issue_counts, format!("layout.{:?}", issue.code));
    }
    for issue in &rendered.diagnostics.display_list {
        increment(&mut issue_counts, format!("display.{:?}", issue.code));
    }
    for issue in &rendered.diagnostics.raster {
        increment(&mut issue_counts, format!("raster.{:?}", issue.code));
    }
    for issue in &rendered.diagnostics.inline_svg {
        increment(&mut issue_counts, format!("svg.{:?}", issue.code));
    }
    let max_scroll = rendered.layout.fragments.max_scroll_offset();
    let mut json = format!(
        "{{\"elements\":{},\"html_errors\":{},\"css_slots\":{},\"css_loaded\":{},\"css_failed\":{},\"style_diagnostics\":{},\"formatting_diagnostics\":{},\"layout_diagnostics\":{},\"display_diagnostics\":{},\"raster_diagnostics\":{},\"text_fragments\":{},\"scroll_max\":[{:.3},{:.3}],\"scroll_actual\":{:.3},\"geometry\":{{",
        paths.len(),
        document.html_errors().len(),
        plan.resources.len(),
        applied.loaded.len(),
        applied.failed.len(),
        rendered.diagnostics.style_sheets.len(),
        rendered.diagnostics.formatting.len(),
        rendered.diagnostics.layout.len(),
        rendered.diagnostics.display_list.len(),
        rendered.diagnostics.raster.len(),
        text_fragments,
        max_scroll.x,
        max_scroll.y,
        rendered.paint_viewport_origin.y
    );
    for (i, (path, rect)) in geometry.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        // Paths are exclusively slash and decimal child ordinals.
        let _ = write!(
            json,
            "\"{path}\":[{:.3},{:.3},{:.3},{:.3},{},{}]",
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            rect.rects,
            rect.tag
        );
    }
    json.push_str("},\"text_boxes\":{");
    for (i, (path, count)) in text_boxes.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        let _ = write!(json, "\"{path}\":{count}");
    }
    json.push_str("},\"issue_counts\":{");
    for (i, (code, count)) in issue_counts.iter().enumerate() {
        if i > 0 {
            json.push(',');
        }
        // Every key is a fixed enum label or a fixed sanitized category.
        let _ = write!(json, "\"{code}\":{count}");
    }
    json.push_str("}}");
    println!("{json}");
    Ok(())
}
