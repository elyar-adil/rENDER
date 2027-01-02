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
    InlineSvgDiscovery, Namespace, NodeId, NodeKind, attribute_value, discover_with_selector,
    legacy_raster_size, normalized_device_scale, rasterise, svg_geometry,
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

// Stage diagnostics only. Never use these categories to select or skip a
// raster: absence of a reachable box is not a visibility determination.
const MAX_FIXED_SIZE_DIAGNOSTIC_OWNERS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AxisKind {
    Missing,
    Auto,
    IntrinsicKeyword,
    ZeroOrNonpositive,
    Pixels,
    PhysicalNonPx,
    Percentage,
    Calculation,
    FontRelative,
    ViewportRelative,
    ContainerRelative,
}

fn axis_kind(value: Option<&TypedPropertyValue>) -> AxisKind {
    let Some(TypedPropertyValue::Size(size)) = value else {
        return AxisKind::Missing;
    };
    match size {
        Size::Auto => AxisKind::Auto,
        Size::LengthPercentage(LengthPercentage::Zero) => AxisKind::ZeroOrNonpositive,
        Size::LengthPercentage(LengthPercentage::Percentage(value)) => {
            if value.is_finite() && *value > 0.0 {
                AxisKind::Percentage
            } else {
                AxisKind::ZeroOrNonpositive
            }
        }
        Size::LengthPercentage(LengthPercentage::Calculation(_)) => AxisKind::Calculation,
        Size::LengthPercentage(LengthPercentage::Length(length)) => {
            if !length.value.is_finite() || length.value <= 0.0 {
                return AxisKind::ZeroOrNonpositive;
            }
            match length.unit {
                LengthUnit::Px => AxisKind::Pixels,
                LengthUnit::Cm
                | LengthUnit::Mm
                | LengthUnit::Q
                | LengthUnit::In
                | LengthUnit::Pt
                | LengthUnit::Pc => AxisKind::PhysicalNonPx,
                LengthUnit::Em
                | LengthUnit::Ex
                | LengthUnit::Cap
                | LengthUnit::Ch
                | LengthUnit::Ic
                | LengthUnit::Rem
                | LengthUnit::Lh
                | LengthUnit::Rlh => AxisKind::FontRelative,
                LengthUnit::Cqw
                | LengthUnit::Cqh
                | LengthUnit::Cqi
                | LengthUnit::Cqb
                | LengthUnit::Cqmin
                | LengthUnit::Cqmax => AxisKind::ContainerRelative,
                LengthUnit::Vw
                | LengthUnit::Vh
                | LengthUnit::Vi
                | LengthUnit::Vb
                | LengthUnit::Vmin
                | LengthUnit::Vmax
                | LengthUnit::Svw
                | LengthUnit::Svh
                | LengthUnit::Svi
                | LengthUnit::Svb
                | LengthUnit::Svmin
                | LengthUnit::Svmax
                | LengthUnit::Lvw
                | LengthUnit::Lvh
                | LengthUnit::Lvi
                | LengthUnit::Lvb
                | LengthUnit::Lvmin
                | LengthUnit::Lvmax
                | LengthUnit::Dvw
                | LengthUnit::Dvh
                | LengthUnit::Dvi
                | LengthUnit::Dvb
                | LengthUnit::Dvmin
                | LengthUnit::Dvmax => AxisKind::ViewportRelative,
            }
        }
        Size::MinContent | Size::MaxContent | Size::Stretch | Size::FitContent(_) => {
            AxisKind::IntrinsicKeyword
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AxisSignature {
    width: AxisKind,
    height: AxisKind,
    width_hint: bool,
    height_hint: bool,
}

fn axis_signature(style: &ComputedStyle) -> AxisSignature {
    AxisSignature {
        width: axis_kind(style.typed("width")),
        height: axis_kind(style.typed("height")),
        width_hint: style.dimension_has_presentational_hint("width"),
        height_hint: style.dimension_has_presentational_hint("height"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BoxStatus {
    NoReachableBox,
    AmbiguousBoxes,
    InvalidOrNonpositive,
    Positive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    Unknown,
    No,
    Yes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ContentGeometry {
    status: BoxStatus,
    device_aligned: Check,
    viewbox_aspect: Check,
    legacy_aspect: Check,
    theoretical_fourfold_pixel_saving: Check,
}

impl ContentGeometry {
    fn status(status: BoxStatus) -> Self {
        Self {
            status,
            device_aligned: Check::Unknown,
            viewbox_aspect: Check::Unknown,
            legacy_aspect: Check::Unknown,
            theoretical_fourfold_pixel_saving: Check::Unknown,
        }
    }
}

fn check(value: bool) -> Check {
    if value { Check::Yes } else { Check::No }
}

fn content_geometry(
    rect: PhysicalRect,
    scale: f32,
    viewbox: Option<(f32, f32)>,
    legacy: Option<(u32, u32)>,
) -> ContentGeometry {
    if ![
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    ]
    .into_iter()
    .all(f32::is_finite)
        || rect.size.width <= 0.0
        || rect.size.height <= 0.0
    {
        return ContentGeometry::status(BoxStatus::InvalidOrNonpositive);
    }
    let (x, y, w, h) = (
        rect.origin.x * scale,
        rect.origin.y * scale,
        rect.size.width * scale,
        rect.size.height * scale,
    );
    let aligned = [x, y, w, h]
        .into_iter()
        .all(|value| value.is_finite() && value.fract() == 0.0)
        && w >= 1.0
        && h >= 1.0;
    let mut result = ContentGeometry::status(BoxStatus::Positive);
    result.device_aligned = check(aligned);
    if let Some((vw, vh)) = viewbox {
        result.viewbox_aspect = check(
            f64::from(rect.size.width) * f64::from(vh)
                == f64::from(rect.size.height) * f64::from(vw),
        );
    }
    if let Some((lw, lh)) = legacy {
        result.legacy_aspect = check(
            f64::from(rect.size.width) * f64::from(lh)
                == f64::from(rect.size.height) * f64::from(lw),
        );
        // This is pixel-count arithmetic only. It says nothing about the
        // other necessary eligibility, identity, clip, transform or budget checks.
        if aligned {
            result.theoretical_fourfold_pixel_saving =
                check(f64::from(w) * f64::from(h) * 4.0 <= f64::from(lw) * f64::from(lh));
        }
    }
    result
}

#[derive(Default)]
pub(crate) struct FixedSizeDiagnostics {
    signatures: BTreeMap<AxisSignature, usize>,
    owners: BTreeMap<NodeId, AxisSignature>,
    omitted: usize,
}

impl FixedSizeDiagnostics {
    fn record(&mut self, owner: NodeId, style: &ComputedStyle) {
        let signature = axis_signature(style);
        *self.signatures.entry(signature).or_default() += 1;
        if self.owners.len() < MAX_FIXED_SIZE_DIAGNOSTIC_OWNERS {
            self.owners.insert(owner, signature);
        } else {
            self.omitted += 1;
        }
    }

    fn geometry_counts(
        &self,
        dom: &Dom,
        layout: &LayoutOutput,
        device_scale: f32,
        scroll_offset: PhysicalPoint,
    ) -> BTreeMap<(AxisSignature, ContentGeometry), usize> {
        if self.owners.is_empty() {
            return BTreeMap::new();
        }
        let scale = normalized_device_scale(device_scale);
        let scroll = layout.fragments.clamp_scroll_offset(scroll_offset);
        let mut boxes = BTreeMap::<NodeId, Option<PhysicalRect>>::new();
        for fragment in layout.fragments.reachable_fragments() {
            if let (Some(owner), FragmentKind::Box(geometry)) = (fragment.source, &fragment.kind)
                && self.owners.contains_key(&owner)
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
        let mut counts = BTreeMap::new();
        for (&owner, &signature) in &self.owners {
            let geometry = match boxes.get(&owner) {
                None => ContentGeometry::status(BoxStatus::NoReachableBox),
                Some(None) => ContentGeometry::status(BoxStatus::AmbiguousBoxes),
                Some(Some(rect)) => {
                    // Only parse an unambiguous four-number viewBox for these
                    // comparison metrics. Unknown remains unknown.
                    let viewbox = dom
                        .node(owner)
                        .and_then(|node| super::node_element(node.kind()))
                        .and_then(|element| {
                            let raw = attribute_value(element, "viewBox")?;
                            let mut numbers = raw
                                .split(|c: char| c == ',' || c.is_whitespace())
                                .filter(|token| !token.is_empty())
                                .map(str::parse::<f32>);
                            let parsed = [
                                numbers.next()?.ok()?,
                                numbers.next()?.ok()?,
                                numbers.next()?.ok()?,
                                numbers.next()?.ok()?,
                            ];
                            if numbers.next().is_some()
                                || parsed.iter().any(|v| !v.is_finite())
                                || parsed[2] <= 0.0
                                || parsed[3] <= 0.0
                            {
                                return None;
                            }
                            let legacy_view = svg_geometry(element).view_box?;
                            if [legacy_view.0, legacy_view.1, legacy_view.2, legacy_view.3]
                                != parsed
                            {
                                return None;
                            }
                            Some(((parsed[2], parsed[3]), legacy_raster_size(element, scale)))
                        });
                    content_geometry(
                        *rect,
                        scale,
                        viewbox.map(|(view, _)| view),
                        viewbox.map(|(_, legacy)| legacy),
                    )
                }
            };
            *counts.entry((signature, geometry)).or_default() += 1;
        }
        counts
    }

    /// Only aggregate typed labels and counts. IDs, raw styles, geometry
    /// coordinates, source markup and URLs are never emitted.
    pub(crate) fn report(
        &self,
        dom: &Dom,
        layout: &LayoutOutput,
        device_scale: f32,
        scroll_offset: PhysicalPoint,
    ) {
        let counts = self.geometry_counts(dom, layout, device_scale, scroll_offset);
        eprintln!(
            "stage inline-svg-fixed-size-types: total={} signatures={:?}",
            self.signatures.values().sum::<usize>(),
            self.signatures,
        );
        eprintln!(
            "stage inline-svg-fixed-size-content: sampled={} omitted={} categories={counts:?}",
            self.owners.len(),
            self.omitted,
        );
    }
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

    fn natural_image_aspect_ratio(&self, node: NodeId) -> Option<f32> {
        self.base?.natural_image_aspect_ratio(node)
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
    #[cfg(test)]
    pub(crate) fn discover(
        dom: &Dom,
        styles: &BTreeMap<NodeId, ComputedStyle>,
        base: Option<&ImageResources>,
        limits: ImageLimits,
        current_color: impl Fn(NodeId) -> Color,
        device_scale: f32,
    ) -> Discovery {
        Self::discover_with_size_diagnostics(
            dom,
            styles,
            base,
            limits,
            current_color,
            device_scale,
            None,
        )
    }

    pub(crate) fn discover_with_size_diagnostics(
        dom: &Dom,
        styles: &BTreeMap<NodeId, ComputedStyle>,
        base: Option<&ImageResources>,
        limits: ImageLimits,
        current_color: impl Fn(NodeId) -> Color,
        device_scale: f32,
        mut fixed_size_diagnostics: Option<&mut FixedSizeDiagnostics>,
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
        let ready = discover_with_selector(dom, limits, current_color, scale, |owner, element| {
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
                    if let Some(report) = fixed_size_diagnostics.as_deref_mut()
                        && reason == "fixed_size"
                        && let Some(style) = styles.get(&owner)
                    {
                        report.record(owner, style);
                    }
                    true
                }
            }
        });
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

    /// Only the already decoded legacy owners; pending used-size icons
    /// must retain their existing sizing/eligibility path.
    pub(crate) fn ready_discovery(&self) -> &InlineSvgDiscovery {
        &self.ready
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

#[cfg(test)]
mod fixed_size_diagnostic_tests {
    use super::*;
    use crate::css::properties::parse_typed_property;
    use crate::document::{Document, DocumentRenderOptions};

    #[test]
    fn fixed_size_axis_categories_are_typed_and_bounded() {
        for (css, expected) in [
            ("auto", AxisKind::Auto),
            ("min-content", AxisKind::IntrinsicKeyword),
            ("0", AxisKind::ZeroOrNonpositive),
            ("12px", AxisKind::Pixels),
            ("2cm", AxisKind::PhysicalNonPx),
            ("50%", AxisKind::Percentage),
            ("calc(2em + 3px)", AxisKind::Calculation),
            ("2em", AxisKind::FontRelative),
            ("2rem", AxisKind::FontRelative),
            ("2dvw", AxisKind::ViewportRelative),
            ("2cqw", AxisKind::ContainerRelative),
        ] {
            let value = parse_typed_property("width", css).unwrap().unwrap();
            assert_eq!(axis_kind(Some(&value)), expected, "{css}");
        }
        assert_eq!(axis_kind(None), AxisKind::Missing);
        let style = ComputedStyle::default();
        let mut report = FixedSizeDiagnostics::default();
        for owner in 0..=MAX_FIXED_SIZE_DIAGNOSTIC_OWNERS {
            report.record(NodeId::from_u64(u64::try_from(owner).unwrap()), &style);
        }
        assert_eq!(report.owners.len(), MAX_FIXED_SIZE_DIAGNOSTIC_OWNERS);
        assert_eq!(report.omitted, 1);
        assert_eq!(
            report.signatures.values().sum::<usize>(),
            MAX_FIXED_SIZE_DIAGNOSTIC_OWNERS + 1
        );
    }

    #[test]
    fn fixed_size_content_categories_are_dpr_sensitive_and_not_eligibility() {
        let rect = PhysicalRect::new(0.5, 1.0, 24.0, 16.0);
        let first = content_geometry(rect, 1.0, Some((240.0, 160.0)), Some((240, 160)));
        assert_eq!(first.status, BoxStatus::Positive);
        assert_eq!(first.device_aligned, Check::No);
        assert_eq!(first.viewbox_aspect, Check::Yes);
        assert_eq!(first.legacy_aspect, Check::Yes);
        assert_eq!(first.theoretical_fourfold_pixel_saving, Check::Unknown);
        let second = content_geometry(rect, 2.0, Some((240.0, 160.0)), Some((480, 320)));
        assert_eq!(second.device_aligned, Check::Yes);
        assert_eq!(second.theoretical_fourfold_pixel_saving, Check::Yes);
        let mismatch = content_geometry(rect, 2.0, Some((240.0, 100.0)), Some((480, 200)));
        assert_eq!(mismatch.viewbox_aspect, Check::No);
        assert_eq!(mismatch.legacy_aspect, Check::No);
        // Pixel savings alone cannot establish eligibility.
        assert_eq!(mismatch.theoretical_fourfold_pixel_saving, Check::Yes);
        assert_eq!(
            content_geometry(PhysicalRect::new(0.0, 0.0, 0.0, 24.0), 1.0, None, None).status,
            BoxStatus::InvalidOrNonpositive,
        );
    }

    #[test]
    fn fixed_size_report_observes_actual_final_boxes_without_changing_discovery() {
        let doc = Document::parse(
            r#"<!doctype html><style>body{margin:0}section{width:120px}svg{display:block}</style>
            <section><svg viewBox="0 0 240 160" style="width:50%;height:auto"><path d="M0 0H240V160H0Z"/></svg></section>
            <svg viewBox="0 0 240 160" style="display:none;width:auto;height:auto"><path d="M0 0H240V160H0Z"/></svg>
            <svg viewBox="0 0 96 64" style="width:2em;height:auto"><path d="M0 0H96V64H0Z"/></svg>
            <svg viewBox="0 0 96 64" style="width:auto"><path d="M0 0H96V64H0Z"/></svg>"#,
        );
        for scale in [1.0, 2.0] {
            let output = doc.render_reference(DocumentRenderOptions {
                device_scale: scale,
                ..DocumentRenderOptions::default()
            });
            let limits = ImageLimits::default();
            let before = RasterPlan::discover(
                doc.dom(),
                &output.styles,
                None,
                limits,
                |_| Color::BLACK,
                scale,
            );
            let mut report = FixedSizeDiagnostics::default();
            let after = RasterPlan::discover_with_size_diagnostics(
                doc.dom(),
                &output.styles,
                None,
                limits,
                |_| Color::BLACK,
                scale,
                Some(&mut report),
            );
            let (Discovery::Ready(before), Discovery::Ready(after)) = (before, after) else {
                panic!("generic fixed-size rejection fixture must remain wholly legacy");
            };
            assert_eq!(before, after);
            assert_eq!(after.resources.len(), 4);
            assert_eq!(report.signatures.values().sum::<usize>(), 4);
            assert_eq!(report.owners.len(), 4);
            assert_eq!(report.omitted, 0);
            assert_eq!(
                report.signatures.get(&AxisSignature {
                    width: AxisKind::Percentage,
                    height: AxisKind::Auto,
                    width_hint: false,
                    height_hint: false,
                }),
                Some(&1),
            );
            assert_eq!(
                report.signatures.get(&AxisSignature {
                    width: AxisKind::Auto,
                    height: AxisKind::Pixels,
                    width_hint: false,
                    height_hint: true,
                }),
                Some(&1),
            );
            let counts =
                report.geometry_counts(doc.dom(), &output.layout, scale, PhysicalPoint::default());
            assert_eq!(counts.values().sum::<usize>(), 4);
            assert_eq!(
                counts
                    .iter()
                    .filter(|((_, geometry), _)| geometry.status == BoxStatus::NoReachableBox)
                    .map(|(_, count)| count)
                    .sum::<usize>(),
                1
            );
            assert_eq!(
                counts
                    .iter()
                    .filter(|((_, geometry), _)| geometry.status == BoxStatus::Positive)
                    .map(|(_, count)| count)
                    .sum::<usize>(),
                3
            );
        }
    }
}
