//! Defer a narrowly eligible icon's raster until its final content box is known.
//!
//! The current layout seam consumes the legacy raster dimensions; those stay
//! unchanged in this metadata-only provider. Physical raster dimensions are
//! decided separately, after layout. This is not an intrinsic-sizing rewrite.

#![allow(
    clippy::float_cmp,
    reason = "exact integer device alignment and equal aspect ratios are required; approximate comparisons would admit changed viewport mapping"
)]

use std::collections::BTreeMap;

use render_layout::{
    FragmentKind, ImageResourceProvider, LayoutOutput, PhysicalPoint, PhysicalRect,
};

use super::{
    Dom, ElementData, ImageLimits, ImageResources, ImageSelectionContext, InlineSvgDiagnosticCode,
    InlineSvgDiscovery, Namespace, NodeId, NodeKind, SvgRasterCache, attribute_value,
    discover_with_selector_cached, legacy_raster_size, normalized_device_scale, rasterise,
    svg_geometry,
};
use crate::css::computed::ComputedStyle;
use crate::css::properties::{LengthPercentage, LengthUnit, Size, TypedPropertyValue};
use crate::paint::Color;

#[derive(Clone, Copy)]
struct Deferred {
    legacy: (u32, u32),
    css: (f32, f32),
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct UsedSizeStats {
    pub icons: u64,
    pub legacy_pixels: u64,
    pub actual_pixels: u64,
}

#[cfg(test)]
thread_local! {
    static FORCE_LEGACY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Only the test binary may select the old implementation for an independent
// comparison. No production environment switch or user-facing behavior.
#[cfg(test)]
pub(crate) fn with_legacy_for_test<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCE_LEGACY.with(|value| value.set(self.0));
        }
    }
    let previous = FORCE_LEGACY.with(|value| value.replace(true));
    let _restore = Restore(previous);
    run()
}

pub(crate) enum Discovery {
    Ready(InlineSvgDiscovery),
    Deferred(RasterPlan),
    RetryLegacy,
}

pub(crate) struct RasterPlan {
    ready: InlineSvgDiscovery,
    pending: BTreeMap<NodeId, Deferred>,
    order: BTreeMap<NodeId, usize>,
    dimensions: BTreeMap<NodeId, (u32, u32)>,
}

pub(crate) struct LayoutImages<'a> {
    dimensions: &'a BTreeMap<NodeId, (u32, u32)>,
    base: Option<&'a ImageResources>,
}

impl ImageResourceProvider for LayoutImages<'_> {
    fn intrinsic_size_for_node(&self, node: NodeId) -> Option<(u32, u32)> {
        self.dimensions.get(&node).copied().or_else(|| {
            self.base
                .and_then(|base| base.intrinsic_size_for_node(node))
        })
    }
}

fn absolute_px(style: &ComputedStyle, property: &str) -> Option<f32> {
    match style.typed(property)? {
        TypedPropertyValue::Size(Size::LengthPercentage(LengthPercentage::Length(length)))
            if length.unit == LengthUnit::Px && length.value.is_finite() && length.value > 0.0 =>
        {
            Some(length.value)
        }
        _ => None,
    }
}

fn style_is(style: &ComputedStyle, property: &str, allowed: &[&str]) -> bool {
    style
        .get(property)
        .is_none_or(|value| allowed.contains(&value.css_text()))
}

fn plain_paint_ancestry(
    dom: &Dom,
    owner: NodeId,
    styles: &BTreeMap<NodeId, ComputedStyle>,
) -> bool {
    let mut ancestor = Some(owner);
    let mut depth = 0;
    while let Some(node) = ancestor {
        depth += 1;
        if depth > 64 {
            // Keep the eligibility walk bounded on deeply nested documents.
            return false;
        }
        if let Some(style) = styles.get(&node) {
            for (property, allowed) in [
                ("transform", &["none"][..]),
                ("translate", &["none"][..]),
                ("rotate", &["none"][..]),
                ("scale", &["none"][..]),
                ("perspective", &["none"][..]),
                ("zoom", &["normal", "1", "100%"][..]),
                ("filter", &["none"][..]),
                ("backdrop-filter", &["none"][..]),
                ("clip-path", &["none"][..]),
                ("mask-image", &["none"][..]),
                ("animation-name", &["none"][..]),
                ("animation-duration", &["0s"][..]),
                ("transition-duration", &["0s"][..]),
                ("transition-property", &["none", "all"][..]),
                ("position", &["static", "relative", "absolute"][..]),
            ] {
                if !style_is(style, property, allowed) {
                    return false;
                }
            }
            if !style_is(style, "visibility", &["visible"]) || !style_is(style, "opacity", &["1"]) {
                return false;
            }
        }
        let Some(entry) = dom.node(node) else {
            return false;
        };
        // Shadow host / slot paint ancestry is not necessarily DOM ancestry.
        if matches!(entry.kind(), NodeKind::ShadowRoot(_))
            || matches!(entry.kind(), NodeKind::Element(element)
                if element.shadow_root.is_some() || (node != owner && element.namespace == Namespace::Svg))
        {
            return false;
        }
        ancestor = entry.parent();
    }
    true
}

fn contains_url(value: &str) -> bool {
    value
        .as_bytes()
        .windows(4)
        .any(|bytes| bytes.eq_ignore_ascii_case(b"url("))
}

fn simple_path_attributes(element: &ElementData) -> bool {
    element.attributes.iter().all(|attribute| {
        attribute.namespace.is_none()
            && matches!(
                attribute.local_name.as_str(),
                "d" | "fill"
                    | "fill-rule"
                    | "stroke"
                    | "stroke-width"
                    | "stroke-linecap"
                    | "stroke-linejoin"
                    | "stroke-miterlimit"
            )
            && (!matches!(attribute.local_name.as_str(), "fill" | "stroke")
                || !contains_url(&attribute.value))
    })
}

fn simple_root(dom: &Dom, owner: NodeId, element: &ElementData) -> bool {
    if !element.attributes.iter().all(|attribute| {
        (attribute.namespace.is_none()
            || (attribute.local_name == "xmlns"
                && attribute.namespace.as_deref() == Some("http://www.w3.org/2000/xmlns/")))
            && matches!(
                attribute.local_name.as_str(),
                "viewBox"
                    | "width"
                    | "height"
                    | "id"
                    | "class"
                    | "role"
                    | "aria-hidden"
                    | "focusable"
                    | "xmlns"
                    | "fill"
                    | "stroke"
            )
            && (!matches!(attribute.local_name.as_str(), "fill" | "stroke")
                || !contains_url(&attribute.value))
    }) {
        return false;
    }
    // The first scoped path is deliberately just an outer SVG with direct
    // path shapes. No filter, use, nested viewport, text or external resource.
    dom.node(owner).is_some_and(|root| {
        root.children().iter().all(|child| {
            dom.node(*child).is_some_and(|node| match node.kind() {
                NodeKind::Element(path) => {
                    path.namespace == Namespace::Svg
                        && path.local_name == "path"
                        && node.children().is_empty()
                        && simple_path_attributes(path)
                }
                NodeKind::Text(text) => text.trim().is_empty(),
                NodeKind::Comment(_) => true,
                _ => false,
            })
        })
    })
}

fn pixel_count((width, height): (u32, u32)) -> u64 {
    u64::from(width) * u64::from(height)
}

fn legacy_dimensions_valid(size: (u32, u32), limits: ImageLimits) -> bool {
    super::super::enforce_dimensions(size.0, size.1, limits).is_ok()
}

fn eligible(
    dom: &Dom,
    owner: NodeId,
    element: &ElementData,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    limits: ImageLimits,
    scale: f32,
) -> Result<Deferred, &'static str> {
    if scale < 1.0 {
        return Err("scale");
    }
    let style = styles.get(&owner).ok_or("style")?;
    let css = (
        absolute_px(style, "width").ok_or("fixed_size")?,
        absolute_px(style, "height").ok_or("fixed_size")?,
    );
    if !style_is(style, "object-fit", &["fill"]) {
        return Err("object_fit");
    }
    let raw_viewbox = attribute_value(element, "viewBox").ok_or("viewbox")?;
    let mut values = raw_viewbox
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty());
    let mut parsed = [0.0_f32; 4];
    for number in &mut parsed {
        let token = values.next().ok_or("viewbox")?;
        let raw = token.parse::<f32>().map_err(|_| "viewbox")?;
        let legacy = super::svg_length(token).ok_or("viewbox")?;
        if raw != legacy {
            return Err("viewbox");
        }
        *number = raw;
    }
    if values.next().is_some() || parsed.iter().any(|number| !number.is_finite()) {
        return Err("viewbox");
    }
    let (vx, vy, vw, vh) = svg_geometry(element).view_box.ok_or("viewbox")?;
    if [vx, vy, vw, vh] != parsed || vw <= 0.0 || vh <= 0.0 {
        return Err("viewbox");
    }
    if f64::from(css.0) * f64::from(vh) != f64::from(css.1) * f64::from(vw) {
        return Err("aspect");
    }
    let legacy = legacy_raster_size(element, scale);
    if !legacy_dimensions_valid(legacy, limits) {
        return Err("legacy_dimensions");
    }
    // Cheap preflight; the final box still decides whether the target qualifies.
    let target = physical_target(
        PhysicalRect::new(0.0, 0.0, css.0, css.1),
        css,
        scale,
        legacy,
    )
    .ok_or("physical_target")?;
    if pixel_count(target).saturating_mul(4) > pixel_count(legacy) {
        return Err("insufficient_savings");
    }
    if !simple_root(dom, owner, element) {
        return Err("markup");
    }
    if !plain_paint_ancestry(dom, owner, styles) {
        return Err("paint_ancestry");
    }
    Ok(Deferred { legacy, css })
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "integer physical target is finite, positive and bounded by actual legacy dimensions before the cast"
)]
fn physical_target(
    rect: PhysicalRect,
    css: (f32, f32),
    scale: f32,
    legacy: (u32, u32),
) -> Option<(u32, u32)> {
    if rect.size.width != css.0 || rect.size.height != css.1 {
        return None;
    }
    let (x, y, width, height) = (
        rect.origin.x * scale,
        rect.origin.y * scale,
        rect.size.width * scale,
        rect.size.height * scale,
    );
    if [x, y, width, height]
        .iter()
        .any(|v| !v.is_finite() || v.fract() != 0.0)
        || width < 1.0
        || height < 1.0
        || f64::from(width) > f64::from(legacy.0)
        || f64::from(height) > f64::from(legacy.1)
    {
        return None;
    }
    let target = (width as u32, height as u32);
    // Both old and new rasters must map the same viewport aspect. This excludes
    // legacy attr/viewBox mismatches and all preserveAspectRatio ambiguities.
    (u64::from(target.0) * u64::from(legacy.1) == u64::from(target.1) * u64::from(legacy.0))
        .then_some(target)
}

impl RasterPlan {
    pub(crate) fn discover(
        dom: &Dom,
        styles: &BTreeMap<NodeId, ComputedStyle>,
        base: Option<&ImageResources>,
        limits: ImageLimits,
        current_color: impl Fn(NodeId) -> Color,
        device_scale: f32,
    ) -> Discovery {
        Self::discover_with_previous(dom, styles, base, limits, current_color, device_scale, None)
    }

    pub(crate) fn discover_with_previous(
        dom: &Dom,
        styles: &BTreeMap<NodeId, ComputedStyle>,
        base: Option<&ImageResources>,
        limits: ImageLimits,
        current_color: impl Fn(NodeId) -> Color,
        device_scale: f32,
        previous: Option<&SvgRasterCache>,
    ) -> Discovery {
        #[cfg(test)]
        if FORCE_LEGACY.with(std::cell::Cell::get) {
            return Discovery::Ready(super::discover_inline_svgs_with_colors_at_scale(
                dom,
                limits,
                current_color,
                device_scale,
            ));
        }
        let scale = normalized_device_scale(device_scale);
        let mut order = BTreeMap::new();
        let mut pending = BTreeMap::new();
        let stage_timing = std::env::var_os("RENDER_STAGE_TIMING").is_some();
        let mut rejections = BTreeMap::<&'static str, usize>::new();
        let ready = discover_with_selector_cached(
            dom,
            limits,
            current_color,
            scale,
            |owner, element| {
                let ordinal = order.len();
                order.insert(owner, ordinal);
                match eligible(dom, owner, element, styles, limits, scale) {
                    Ok(deferred) => {
                        pending.insert(owner, deferred);
                        false
                    }
                    Err(reason) => {
                        if stage_timing {
                            *rejections.entry(reason).or_default() += 1;
                        }
                        true
                    }
                }
            },
            previous,
        );
        if stage_timing {
            eprintln!(
                "stage inline-svg-plan: roots={} eligible={} legacy_rasters={} legacy_diagnostics={} rejected={rejections:?}",
                order.len(),
                pending.len(),
                ready.resources.len(),
                ready.diagnostics.len()
            );
        }
        if pending.is_empty() {
            if stage_timing {
                eprintln!("stage inline-svg-plan-result: no_eligible");
            }
            return Discovery::Ready(ready);
        }
        match Self::checked(ready, pending, order, base, limits) {
            Ok(plan) => {
                if stage_timing {
                    eprintln!("stage inline-svg-plan-result: deferred");
                }
                Discovery::Deferred(plan)
            }
            Err(reason) => {
                if stage_timing {
                    eprintln!("stage inline-svg-plan-result: retry_legacy reason={reason}");
                }
                Discovery::RetryLegacy
            }
        }
    }

    fn checked(
        ready: InlineSvgDiscovery,
        pending: BTreeMap<NodeId, Deferred>,
        order: BTreeMap<NodeId, usize>,
        base: Option<&ImageResources>,
        limits: ImageLimits,
    ) -> Result<Self, &'static str> {
        if order
            .keys()
            .any(|owner| base.is_some_and(|base| base.get_for_node(*owner).is_some()))
        {
            return Err("base_owner_overlap");
        }
        let mut dimensions = BTreeMap::new();
        let mut bytes = base.map_or(0, ImageResources::decoded_bytes);
        for raster in &ready.resources {
            dimensions.insert(raster.owner, raster.image.intrinsic_size());
            bytes = bytes
                .checked_add(raster.image.decoded_bytes())
                .ok_or("byte_overflow")?;
        }
        // A successfully decoded legacy raster may carry documented fallback
        // warnings. Keep them in their original order, without rejecting clean
        // deferred siblings. Missing/failed roots and global errors are still
        // unsafe, and deferred roots must not contribute their own warnings.
        if ready.diagnostics.iter().any(|diag| {
            !matches!(
                diag.code,
                InlineSvgDiagnosticCode::UnsupportedFilter
                    | InlineSvgDiagnosticCode::UnsupportedReference
                    | InlineSvgDiagnosticCode::UnsupportedAttribute
            ) || diag.node.is_none_or(|owner| {
                !dimensions.contains_key(&owner) || pending.contains_key(&owner)
            })
        }) {
            return Err("unsafe_legacy_diagnostic");
        }
        for (&owner, deferred) in &pending {
            dimensions.insert(owner, deferred.legacy);
            let count = usize::try_from(pixel_count(deferred.legacy))
                .ok()
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or("byte_overflow")?;
            bytes = bytes.checked_add(count).ok_or("byte_overflow")?;
        }
        if dimensions.len() != order.len() {
            return Err("missing_dimensions");
        }
        if bytes > limits.max_total_decoded_bytes {
            return Err("byte_budget");
        }
        if base
            .map_or(0, ImageResources::len)
            .checked_add(order.len())
            .ok_or("resource_overflow")?
            > limits.max_resources
        {
            return Err("resource_budget");
        }
        Ok(Self {
            ready,
            pending,
            order,
            dimensions,
        })
    }

    pub(crate) fn layout_images<'a>(
        &'a self,
        base: Option<&'a ImageResources>,
    ) -> LayoutImages<'a> {
        LayoutImages {
            dimensions: &self.dimensions,
            base,
        }
    }

    pub(crate) fn finish(
        mut self,
        dom: &Dom,
        layout: &LayoutOutput,
        limits: ImageLimits,
        color: impl Fn(NodeId) -> Color,
        scale: f32,
        scroll_offset: PhysicalPoint,
    ) -> Option<(InlineSvgDiscovery, UsedSizeStats)> {
        if !layout.diagnostics.is_empty() {
            return None;
        }
        let scale = normalized_device_scale(scale);
        let scroll = layout.fragments.clamp_scroll_offset(scroll_offset);
        let mut boxes = BTreeMap::<NodeId, Option<PhysicalRect>>::new();
        for fragment in layout.fragments.reachable_fragments() {
            if let (Some(owner), FragmentKind::Box(geometry)) = (fragment.source, &fragment.kind)
                && self.pending.contains_key(&owner)
            {
                let mut content = geometry.content_rect;
                content.origin.x -= scroll.x;
                content.origin.y -= scroll.y;
                boxes
                    .entry(owner)
                    .and_modify(|rect| *rect = None)
                    .or_insert(Some(content));
            }
        }
        let mut stats = UsedSizeStats::default();
        for (owner, deferred) in self.pending {
            let element = super::node_element(dom.node(owner)?.kind())?;
            // Hidden, multiply fragmented, fractional, resized or otherwise
            // ambiguous boxes keep the original raster. No hidden SVG skip.
            let target = boxes
                .get(&owner)
                .copied()
                .flatten()
                .and_then(|rect| physical_target(rect, deferred.css, scale, deferred.legacy))
                .filter(|target| {
                    pixel_count(*target).saturating_mul(4) <= pixel_count(deferred.legacy)
                });
            let (raster, warnings) = rasterise(
                dom,
                owner,
                element,
                color(owner),
                limits,
                ImageSelectionContext::default(),
                scale,
                target,
            )
            .ok()?;
            if !warnings.is_empty() {
                return None;
            }
            if let Some(target) = target {
                stats.icons += 1;
                stats.legacy_pixels += pixel_count(deferred.legacy);
                stats.actual_pixels += pixel_count(target);
            }
            self.ready.resources.push(raster);
        }
        self.ready
            .resources
            .sort_by_key(|raster| self.order[&raster.owner]);
        Some((self.ready, stats))
    }
}
