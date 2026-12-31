//! Bounded document favicon discovery and decoding for the browser chrome.
//! Icons are UI-only resources; they never enter the document paint tree.
use std::collections::HashSet;
use std::sync::Arc;

use render_core::dom::{Dom, Namespace, NodeKind};
use render_core::image::{ImageFormat, ImageLimits, decode_image, sniff_image_format};
use render_core::paint::Color;
use render_net::{FetchResponse, Url};

pub const FAVICON_ACCEPT: &str = "image/png,image/x-icon,image/vnd.microsoft.icon,image/svg+xml,image/webp,image/*;q=0.8,*/*;q=0.1";
pub const MAX_FAVICON_BYTES: usize = 256 * 1024;
const MAX_ICON_REFERENCES: usize = 8;
const MAX_ICON_URL_BYTES: usize = 64 * 1024;
const MAX_DISCOVERY_NODES: usize = 8_192;
const TARGET_ICON_SIZE: u32 = 32;
const MAX_RETAINED_SIZE: u32 = 64;

/// Small, immutable straight-alpha pixel buffer shared by tab model clones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Favicon {
    width: u32,
    height: u32,
    pixels: Arc<[Color]>,
}

impl Favicon {
    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[must_use]
    pub fn pixels(&self) -> &[Color] {
        &self.pixels
    }

    /// Construct a checked UI icon (also used by the chrome raster tests).
    #[must_use]
    pub fn from_pixels(width: u32, height: u32, pixels: Vec<Color>) -> Option<Self> {
        if width == 0
            || height == 0
            || width > MAX_RETAINED_SIZE
            || height > MAX_RETAINED_SIZE
            || pixels.len() != width as usize * height as usize
        {
            return None;
        }
        Some(Self {
            width,
            height,
            pixels: pixels.into(),
        })
    }
}

fn allowed_url(document: &Url, url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https" | "data")
        && url.username().is_empty()
        && url.password().is_none()
        && !(document.scheme() == "https" && url.scheme() == "http")
        && url.as_str().len() <= MAX_ICON_URL_BYTES
}

fn url_reference(document: &Url, base: &Url, href: &str) -> Option<Url> {
    let href = href.trim();
    if href.is_empty() || href.len() > MAX_ICON_URL_BYTES {
        return None;
    }
    let mut url = base.join(href).ok()?;
    url.set_fragment(None);
    allowed_url(document, &url).then_some(url)
}

/// Prefer a sufficiently large square icon. Unknown sizes are reasonable
/// fallbacks; explicit unsuitable/asymmetric sizes rank lower. A later
/// equally suitable declaration wins, as specified by HTML icon selection.
fn size_score(sizes: Option<&str>) -> u32 {
    let Some(sizes) = sizes else { return 96 };
    let mut best = None;
    for token in sizes.split_ascii_whitespace() {
        if token.eq_ignore_ascii_case("any") {
            return 0;
        }
        let Some((width, height)) = token.split_once(['x', 'X']) else {
            continue;
        };
        let (Ok(width), Ok(height)) = (width.parse::<u32>(), height.parse::<u32>()) else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        let side = width.min(height);
        let score = side.abs_diff(TARGET_ICON_SIZE).min(512)
            + if side < TARGET_ICON_SIZE { 32 } else { 0 }
            + width.abs_diff(height).min(128);
        best = Some(best.map_or(score, |old: u32| old.min(score)));
    }
    best.unwrap_or(96)
}

/// Discover the real HTML `link[rel~=icon]` candidates. The root fallback is
/// derived from the committed document origin, not an attacker-controlled
/// base element, and is attempted only after explicit supported candidates.
#[must_use]
pub fn discover_favicons(dom: &Dom, document: &Url, fallback: bool) -> Vec<Url> {
    // Standard rel=icon metadata resides in the head. Avoid rescanning a
    // massive dynamic body on every ordinary DOM mutation.
    let head = dom.children(dom.document()).unwrap_or_default().iter().find_map(|html| {
        let NodeKind::Element(element) = dom.node(*html)?.kind() else { return None };
        (element.namespace == Namespace::Html && element.local_name == "html").then_some(())?;
        dom.children(*html)?.iter().copied().find(|node| {
            dom.node(*node).is_some_and(|data| matches!(data.kind(), NodeKind::Element(e) if e.namespace == Namespace::Html && e.local_name == "head"))
        })
    });
    let mut pending = vec![head.unwrap_or_else(|| dom.document())];
    let mut base = None;
    let mut references = Vec::new();
    let mut visited = 0;
    while let Some(node) = pending.pop() {
        if visited >= MAX_DISCOVERY_NODES {
            break;
        }
        visited += 1;
        if let Some(data) = dom.node(node)
            && let NodeKind::Element(element) = data.kind()
            && element.namespace == Namespace::Html
        {
            if matches!(element.local_name.as_str(), "template" | "iframe") {
                continue;
            }
            let attr = |name| dom.attribute(node, name).ok().flatten();
            if element.local_name == "base"
                && base.is_none()
                && let Some(href) = attr("href")
                && let Ok(url) = document.join(href)
                && !matches!(url.scheme(), "data" | "javascript")
            {
                base = Some(url);
            }
            if element.local_name == "link"
                && attr("rel").is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("icon"))
                })
                && let Some(href) = attr("href")
                && !href.trim().is_empty()
                && href.len() <= MAX_ICON_URL_BYTES
            {
                let type_hint = attr("type")
                    .and_then(|t| t.split(';').next())
                    .map(str::trim)
                    .filter(|t| !t.is_empty());
                if type_hint.is_none_or(|kind| ImageFormat::from_media_type(kind).is_some()) {
                    references.push((size_score(attr("sizes")), visited, href));
                }
            }
        }
        if let Some(children) = dom.children(node) {
            // Never enqueue an unbounded array of sibling nodes.
            let room = MAX_DISCOVERY_NODES.saturating_sub(visited + pending.len());
            pending.extend(children.iter().take(room).rev().copied());
        }
    }
    references.sort_by_key(|(score, order, _)| (*score, std::cmp::Reverse(*order)));
    let base = base.as_ref().unwrap_or(document);
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for (_, _, href) in references {
        if result.len() >= MAX_ICON_REFERENCES {
            break;
        }
        if let Some(url) = url_reference(document, base, href)
            && seen.insert(url.clone())
        {
            result.push(url);
        }
    }
    if fallback
        && matches!(document.scheme(), "http" | "https")
        && let Some(url) = url_reference(document, document, "/favicon.ico")
        && seen.insert(url.clone())
    {
        result.push(url);
    }
    result
}

#[must_use]
pub fn valid_favicon_response(document: &Url, requested: &Url, response: &FetchResponse) -> bool {
    response.status.is_success()
        && response.requested_url == *requested
        && allowed_url(document, &response.final_url)
        && response.body.len() <= MAX_FAVICON_BYTES
        && !response.body.is_empty()
}

/// Decode only genuine supported image bytes, within much smaller limits than
/// ordinary page images, and retain at most 64x64 chrome pixels.
#[must_use]
pub fn decode_favicon(response: &FetchResponse) -> Option<Favicon> {
    if response.body.is_empty() || response.body.len() > MAX_FAVICON_BYTES {
        return None;
    }
    let format = sniff_image_format(&response.body).or_else(|| {
        response.content_type.as_ref().and_then(|kind| {
            (ImageFormat::from_media_type(&kind.media_type) == Some(ImageFormat::Svg))
                .then_some(ImageFormat::Svg)
        })
    })?;
    let limits = ImageLimits {
        max_encoded_bytes: MAX_FAVICON_BYTES,
        max_width: 512,
        max_height: 512,
        max_pixels: 512 * 512,
        max_decoded_bytes: 512 * 512 * 4,
        max_total_decoded_bytes: 512 * 512 * 4,
        ..ImageLimits::default()
    };
    let decoded = decode_image(&response.body, format, limits).ok()?;
    let (width, height) = decoded.intrinsic_size();
    let largest = width.max(height);
    if width == 0 || height == 0 {
        return None;
    }
    let out_width = if largest > MAX_RETAINED_SIZE {
        (width * MAX_RETAINED_SIZE / largest).max(1)
    } else {
        width
    };
    let out_height = if largest > MAX_RETAINED_SIZE {
        (height * MAX_RETAINED_SIZE / largest).max(1)
    } else {
        height
    };
    let mut pixels = Vec::with_capacity((out_width * out_height) as usize);
    // Box-resample large icons with premultiplied alpha, without causing
    // colored fringes around transparent silhouettes.
    for y in 0..out_height {
        for x in 0..out_width {
            let left = x * width / out_width;
            let right = ((x + 1) * width / out_width).max(left + 1);
            let top = y * height / out_height;
            let bottom = ((y + 1) * height / out_height).max(top + 1);
            let mut sums = [0_u64; 4];
            let count = u64::from((right - left) * (bottom - top));
            for sy in top..bottom {
                for sx in left..right {
                    let color = decoded.pixels()[(sy * width + sx) as usize];
                    let alpha = u64::from(color.alpha);
                    sums[0] += u64::from(color.red) * alpha;
                    sums[1] += u64::from(color.green) * alpha;
                    sums[2] += u64::from(color.blue) * alpha;
                    sums[3] += alpha;
                }
            }
            if sums[3] == 0 {
                pixels.push(Color::TRANSPARENT);
            } else {
                let rgb = |index: usize| {
                    u8::try_from((sums[index] + sums[3] / 2) / sums[3]).unwrap_or(255)
                };
                let alpha = u8::try_from((sums[3] + count / 2) / count).unwrap_or(255);
                pixels.push(Color::rgba(rgb(0), rgb(1), rgb(2), alpha));
            }
        }
    }
    Favicon::from_pixels(out_width, out_height, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_core::document::Document;

    #[test]
    fn discovers_case_insensitive_icon_tokens_sizes_base_and_safe_origin_fallback() {
        let doc = Document::parse(
            r#"<html><head><base href="https://assets.example/icons/"><link rel="apple-touch-icon" href="touch.png"><link rel="shortcut ICON" href="tiny.png" sizes="16x16"><link rel="icon" href="best.png" sizes="32x32"><link rel="icon" href="later.png" sizes="32X32"><link rel="icon" href="http://unsafe.example/bad.png"><link rel="icon" href="javascript:bad()"><link rel="icon" href="https://user:secret@assets.example/hidden.png"><link rel="icon" href="bad.txt" type="text/html"></head></html>"#,
        );
        let url = Url::parse("https://page.example/path/a").unwrap();
        let icons = discover_favicons(doc.dom(), &url, true);
        let names: Vec<_> = icons.iter().map(Url::as_str).collect();
        assert_eq!(
            names,
            [
                "https://assets.example/icons/later.png",
                "https://assets.example/icons/best.png",
                "https://assets.example/icons/tiny.png",
                "https://page.example/favicon.ico",
            ]
        );
    }

    #[test]
    fn fallback_is_not_created_for_internal_or_non_network_documents() {
        let doc = Document::parse("<title>test</title>");
        let url = Url::parse("file:///tmp/example.html").unwrap();
        assert_eq!(discover_favicons(doc.dom(), &url, true), Vec::<Url>::new());
        let url = Url::parse("https://page.example/path").unwrap();
        assert_eq!(discover_favicons(doc.dom(), &url, false), Vec::<Url>::new());
    }
}
