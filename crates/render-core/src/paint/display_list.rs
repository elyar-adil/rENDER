//! Immutable retained display-list model and incremental diffing.

use crate::css::color::{ColorSpace, HueMethod, PreparedColorInterpolation, SpaceColor};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::css::computed::{ComputedStyle, ComputedValue};
use crate::css::container::ContainerContext;
use crate::css::length::{LengthContext, resolve_length_expr};
use crate::css::properties::{
    BorderStyle, CssColor, Display, DisplayInside, DisplayOutside, Float, IndividualTranslate,
    LengthPercentage, LengthResolutionContext, ObjectFit, Overflow, Position, Size,
    TransformFunction, TransformList, TransformOrigin, TypedPropertyValue, Visibility,
    parse_typed_property,
};
use crate::dom::{Dom, DomRevision, Namespace, NodeId, NodeKind};
use crate::image::svg::parse_css_path_contours;
use crate::image::{ImageResources, background_layers};
use crate::layout::{
    EdgeSizes, FontRequest, FormattingNodeId, FormattingNodeKind, FormattingTree, Fragment,
    FragmentId, FragmentKind, FragmentTree, PhysicalPoint, PhysicalRect, PhysicalSize,
    StickyConstraint, TextSpacing, is_word_separator, nominal_face,
};

use super::checkbox::CheckboxVisual;
use super::color::{Color, SystemPalette};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform2D {
    pub scale_x: f32,
    pub skew_x: f32,
    pub skew_y: f32,
    pub scale_y: f32,
    pub translate_x: f32,
    pub translate_y: f32,
}

impl Default for Transform2D {
    fn default() -> Self {
        Self {
            scale_x: 1.0,
            skew_x: 0.0,
            skew_y: 0.0,
            scale_y: 1.0,
            translate_x: 0.0,
            translate_y: 0.0,
        }
    }
}

impl Transform2D {
    /// Maps a point through the affine matrix
    /// `[[scale_x, skew_x, translate_x], [skew_y, scale_y, translate_y]]`.
    #[must_use]
    pub fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.scale_x * x + self.skew_x * y + self.translate_x,
            self.skew_y * x + self.scale_y * y + self.translate_y,
        )
    }

    #[must_use]
    #[allow(clippy::float_cmp)] // identity is an exact bit-pattern property
    pub fn is_identity(&self) -> bool {
        self.scale_x == 1.0
            && self.skew_x == 0.0
            && self.skew_y == 0.0
            && self.scale_y == 1.0
            && self.translate_x == 0.0
            && self.translate_y == 0.0
    }

    /// True when the matrix reduces to a pure translation, which the
    /// rasterizer can apply as a paint offset without an offscreen pass.
    #[must_use]
    #[allow(clippy::float_cmp)] // exact unit coefficients, not measured values
    pub fn is_translation(&self) -> bool {
        self.scale_x == 1.0 && self.skew_x == 0.0 && self.skew_y == 0.0 && self.scale_y == 1.0
    }

    #[must_use]
    pub fn translation(&self) -> (f32, f32) {
        (self.translate_x, self.translate_y)
    }

    /// Composes two matrices with `applied_first` mapping points before
    /// `self` (i.e. `self �?applied_first`).
    #[must_use]
    pub fn then(&self, applied_first: &Self) -> Self {
        Self {
            scale_x: self.scale_x * applied_first.scale_x + self.skew_x * applied_first.skew_y,
            skew_x: self.scale_x * applied_first.skew_x + self.skew_x * applied_first.scale_y,
            skew_y: self.skew_y * applied_first.scale_x + self.scale_y * applied_first.skew_y,
            scale_y: self.skew_y * applied_first.skew_x + self.scale_y * applied_first.scale_y,
            translate_x: self.scale_x * applied_first.translate_x
                + self.skew_x * applied_first.translate_y
                + self.translate_x,
            translate_y: self.skew_y * applied_first.translate_x
                + self.scale_y * applied_first.translate_y
                + self.translate_y,
        }
    }

    /// Inverts the affine matrix; returns `None` when it is singular.
    #[must_use]
    pub fn inverse(&self) -> Option<Self> {
        let determinant = self.scale_x * self.scale_y - self.skew_x * self.skew_y;
        if determinant == 0.0 {
            return None;
        }
        let inverse = 1.0 / determinant;
        Some(Self {
            scale_x: self.scale_y * inverse,
            skew_x: -self.skew_x * inverse,
            skew_y: -self.skew_y * inverse,
            scale_y: self.scale_x * inverse,
            translate_x: (self.skew_x * self.translate_y - self.scale_y * self.translate_x)
                * inverse,
            translate_y: (self.skew_y * self.translate_x - self.scale_x * self.translate_y)
                * inverse,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CornerRadii {
    pub top_left: f32,
    pub top_right: f32,
    pub bottom_right: f32,
    pub bottom_left: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompositingReason {
    Root,
    Opacity,
    Transform,
    Isolation,
    Filter,
    Clip,
    Containment,
}

/// One function in a CSS `filter` list, in source order.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterOperation {
    Blur(f32),
    Brightness(f32),
    Grayscale(f32),
    Invert(f32),
    Saturate(f32),
    DropShadow {
        offset_x: f32,
        offset_y: f32,
        blur: f32,
        color: Color,
    },
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct FilterEffect {
    pub operations: Vec<FilterOperation>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StackingContext {
    pub opacity: f32,
    pub transform: Transform2D,
    pub blend_mode: BlendMode,
    pub isolated: bool,
    pub reason: CompositingReason,
    pub filter: Option<FilterEffect>,
    /// CSS `mask-image`: a gradient or fetched raster used as an alpha mask.
    pub mask: Option<MaskLayer>,
}

/// A resolved `mask-image` layer.
#[derive(Clone, Debug, PartialEq)]
pub enum MaskImage {
    Linear(LinearGradient),
    Radial(RadialGradient),
    Conic(ConicGradient),
    Raster {
        resource: ImageResourceId,
        destination: PhysicalRect,
    },
}

/// One `mask-image` layer with its tile geometry.
///
/// `tile` is the document-space rectangle of one mask image tile, `clip` is
/// the element's border box, and the repeat flags describe how the tile is
/// repeated inside the clip.
#[derive(Clone, Debug, PartialEq)]
pub struct MaskLayer {
    pub image: MaskImage,
    pub tile: PhysicalRect,
    pub clip: PhysicalRect,
    pub repeat_x: bool,
    pub repeat_y: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipFillRule {
    NonZero,
    EvenOdd,
}

const MAX_CLIP_POLYGON_POINTS: usize = 24;

#[allow(
    clippy::large_enum_variant,
    reason = "a fixed 32-point polygon keeps ClipShape Copy for the clip stack"
)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClipShape {
    Rect(PhysicalRect),
    RoundedRect {
        rect: PhysicalRect,
        radii: CornerRadii,
    },
    Circle {
        center: PhysicalPoint,
        radius: f32,
    },
    Ellipse {
        center: PhysicalPoint,
        radii: PhysicalSize,
    },
    Polygon {
        points: [PhysicalPoint; MAX_CLIP_POLYGON_POINTS],
        count: u8,
        fill_rule: ClipFillRule,
    },
}

impl ClipShape {
    /// Build a polygon clip from up to [`MAX_CLIP_POLYGON_POINTS`] points.
    pub(crate) fn polygon(
        points: impl IntoIterator<Item = PhysicalPoint>,
        fill_rule: ClipFillRule,
    ) -> Self {
        let mut array = [PhysicalPoint { x: 0.0, y: 0.0 }; MAX_CLIP_POLYGON_POINTS];
        let mut count = 0;
        for point in points {
            if count >= MAX_CLIP_POLYGON_POINTS {
                break;
            }
            array[count] = point;
            count += 1;
        }
        Self::Polygon {
            points: array,
            count: u8::try_from(count).unwrap_or(0),
            fill_rule,
        }
    }
}

/// Resolves a CSS `clip-path: url(#id)` reference to a device-space clip
/// shape. The element's reference box is already selected by paint.
pub trait ClipPathResolver {
    fn resolve_clip_path(
        &self,
        node: NodeId,
        reference_box: PhysicalRect,
        id: &str,
    ) -> Option<ClipShape>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorderPaint {
    pub rect: PhysicalRect,
    pub widths: EdgeSizes,
    pub colors: [Color; 4],
    pub styles: [BorderStyle; 4],
    pub radii: CornerRadii,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxShadowPaint {
    pub rect: PhysicalRect,
    pub offset: PhysicalPoint,
    pub blur_radius: f32,
    pub spread_radius: f32,
    pub color: Color,
    pub inset: bool,
    pub radii: CornerRadii,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FontInstanceId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphInstance {
    pub glyph: GlyphId,
    pub position: PhysicalPoint,
    pub advance: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlyphRun {
    pub font: FontInstanceId,
    pub font_size: f32,
    pub color: Color,
    pub glyphs: Vec<GlyphInstance>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextDecorationLine {
    Underline,
    Overline,
    LineThrough,
}

/// Stroke pattern of a text decoration line (CSS Text Decoration Level 3 §3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextDecorationStyle {
    Solid,
    Double,
    Dotted,
    Dashed,
    Wavy,
}

/// One text decoration line over a run of text.
///
/// Geometry is resolved where the style is known, not per pixel: `rect` is the
/// run's horizontal extent with `rect.origin.y` set to the line's top edge in
/// document space and `rect.size.height` set to the stroke thickness. The
/// rasterizer turns `line`, `style`, and `thickness` into the individual stroke
/// rectangles, so a dashed or wavy run stays a single retained item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextDecoration {
    pub rect: PhysicalRect,
    pub color: Color,
    pub line: TextDecorationLine,
    pub style: TextDecorationStyle,
    pub thickness: f32,
}

/// Parameters of one `text-shadow` layer.
///
/// A shadow item is emitted immediately before the glyph run it describes and
/// names it through `run`, so the rasterizer reuses that run's glyph geometry
/// instead of storing a second copy of it. The shadow paints behind the
/// glyphs (CSS Text Decoration Level 3 §4.2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextShadowPaint {
    /// `DisplayItemId::fragment_hint` of the glyph run this shadow belongs to.
    pub run: u32,
    pub font: FontInstanceId,
    pub font_size: f32,
    pub offset: PhysicalPoint,
    /// Blur radius; zero paints an unblurred copy of the glyph outlines.
    pub blur_radius: f32,
    pub color: Color,
}

/// Bullet shape of a list marker (CSS Lists Level 3 §3.1). Ordered markers are
/// text and paint as an ordinary glyph run instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListMarkerShape {
    Square,
    Disc,
    Circle,
}

/// The bullet painted beside a `display: list-item` box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListMarkerPaint {
    pub rect: PhysicalRect,
    pub color: Color,
    pub shape: ListMarkerShape,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientStop {
    pub offset: f32,
    pub color: Color,
}

/// A used gradient segment retains both the interpolation space and the
/// optional transition hint. Preparation happens once, not per sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientSegment {
    color: PreparedColorInterpolation,
    hint: GradientHint,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum GradientHint {
    Linear,
    Power(f32),
    AtStart,
    AtEnd,
}

impl GradientHint {
    fn between(start: f32, end: f32, hint: Option<f32>) -> Self {
        let Some(hint) = hint else {
            return Self::Linear;
        };
        if hint <= start {
            Self::AtStart
        } else if hint >= end {
            Self::AtEnd
        } else {
            let fraction = (hint - start) / (end - start);
            if fraction.to_bits() == 0.5_f32.to_bits() {
                Self::Linear
            } else {
                Self::Power(0.5_f32.ln() / fraction.ln())
            }
        }
    }

    fn progress(self, value: f32) -> f32 {
        match self {
            Self::Linear => value,
            Self::Power(exponent) => value.powf(exponent),
            Self::AtStart => f32::from(value > 0.0),
            Self::AtEnd => f32::from(value >= 1.0),
        }
    }
}

impl GradientSegment {
    pub(super) fn sample(self, local: f32) -> crate::css::color::Rgba {
        let progress = self.hint.progress(local);
        self.color
            .sample(1.0 - progress, progress, 1.0)
            .to_rgba()
            .gamut_mapped()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinearGradient {
    pub rect: PhysicalRect,
    pub start: PhysicalPoint,
    pub end: PhysicalPoint,
    pub stops: Vec<GradientStop>,
    /// Prepared interpolation for nonlegacy/explicit colors and transition hints.
    pub interpolation: Option<Arc<Vec<GradientSegment>>>,
    /// `true` for `repeating-linear-gradient()`, whose stop list repeats
    /// infinitely in both directions along the gradient line.
    pub repeating: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RadialGradient {
    pub rect: PhysicalRect,
    pub center: PhysicalPoint,
    pub radius_x: f32,
    pub radius_y: f32,
    pub stops: Vec<GradientStop>,
    /// Prepared interpolation for nonlegacy/explicit colors and transition hints.
    pub interpolation: Option<Arc<Vec<GradientSegment>>>,
    /// `true` for `repeating-radial-gradient()`, whose stop list repeats
    /// infinitely away from the center.
    pub repeating: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConicGradient {
    pub rect: PhysicalRect,
    pub center: PhysicalPoint,
    /// Rotation of the 0% stop, clockwise from up, in radians.
    pub from_angle: f32,
    pub stops: Vec<GradientStop>,
    /// Prepared interpolation for nonlegacy/explicit colors and transition hints.
    pub interpolation: Option<Arc<Vec<GradientSegment>>>,
    /// `true` for `repeating-conic-gradient()`, whose stop list repeats
    /// around the center.
    pub repeating: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImageResourceId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImagePaint {
    pub resource: ImageResourceId,
    pub destination: PhysicalRect,
    pub source: PhysicalRect,
    pub interpolate: bool,
    /// The DOM revision whose pixels `resource` presents for a live surface
    /// (a nested document viewport), or `None` for an immutable decoded image.
    /// A child-only mutation does not change the parent DOM revision, so the
    /// display-list diff needs this to mark the iframe's dirty rectangle.
    pub content_revision: Option<DomRevision>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DisplayCommand {
    SolidRect {
        rect: PhysicalRect,
        color: Color,
    },
    Border(BorderPaint),
    BoxShadow(BoxShadowPaint),
    PushClip(ClipShape),
    PopClip,
    PushTransform(Transform2D),
    PopTransform,
    GlyphRun(GlyphRun),
    TextDecoration(TextDecoration),
    TextShadow(TextShadowPaint),
    ListMarker(ListMarkerPaint),
    Image(ImagePaint),
    LinearGradient(LinearGradient),
    RadialGradient(RadialGradient),
    ConicGradient(ConicGradient),
    PushStackingContext(StackingContext),
    PopStackingContext,
    /// Opens a CSS Positioned Layout §4.1 sticky scope. Everything up to the
    /// matching [`DisplayCommand::PopSticky`] is displaced by the constraint's
    /// sticky offset at the raster's scroll offset, so the list itself stays
    /// independent of scrolling.
    PushSticky(Box<StickyConstraint>),
    PopSticky,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PaintPhase {
    StackingContext,
    BoxShadow,
    Background,
    Border,
    Content,
    TextDecoration,
    Outline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayItemId {
    pub source: Option<NodeId>,
    pub fragment_hint: u32,
    pub phase: PaintPhase,
    pub ordinal: u32,
}

/// Coordinate space used when a retained item is composited into a viewport.
/// Keeping this on each item lets scrolling translate document content without
/// translating viewport-attached content. Sticky positioning can later switch
/// an item's resolved space/translation without changing raster surface size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PaintCoordinateSpace {
    #[default]
    Document,
    Viewport,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayItem {
    pub id: DisplayItemId,
    pub fragment: FragmentId,
    pub source: Option<NodeId>,
    /// Conservative paint bounds in `coordinate_space`. Every pixel the
    /// command or its effects can write lies inside this rectangle; the
    /// rasterizer uses it to limit offscreen-layer scans instead of walking
    /// the whole viewport.
    pub bounds: PhysicalRect,
    pub coordinate_space: PaintCoordinateSpace,
    pub command: DisplayCommand,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayList {
    pub dom_revision: DomRevision,
    pub viewport: PhysicalSize,
    pub(crate) items: Vec<DisplayItem>,
}

impl DisplayList {
    /// Builds a list from an explicit item sequence.
    ///
    /// Used by paint-scene tests and the scrolling compositor benchmark to
    /// construct a deterministic scene without running layout.
    #[must_use]
    pub fn from_items(
        dom_revision: DomRevision,
        viewport: PhysicalSize,
        items: Vec<DisplayItem>,
    ) -> Self {
        Self {
            dom_revision,
            viewport,
            items,
        }
    }

    #[must_use]
    pub fn items(&self) -> &[DisplayItem] {
        &self.items
    }

    /// Returns a copy of this list in device pixels.
    ///
    /// Layout and the display list stay in CSS pixels because script geometry,
    /// hit testing and media queries all use that space. Rasterization needs
    /// physical pixels, so this conversion is applied once, immediately before
    /// the rasterizer: every geometric field is multiplied by `scale`, and
    /// glyph runs carry the scaled font size so the mask provider rasterizes
    /// outlines at the device resolution instead of upsampling a CSS-pixel
    /// bitmap. [`ImagePaint::source`] stays in resource pixels; only the
    /// destination is geometric.
    #[must_use]
    pub fn scaled(&self, scale: f32) -> Self {
        if !scale.is_finite() || scale <= 0.0 {
            return self.clone();
        }
        Self {
            dom_revision: self.dom_revision,
            viewport: scaled_size(self.viewport, scale),
            items: self
                .items
                .iter()
                .map(|item| DisplayItem {
                    id: item.id,
                    fragment: item.fragment,
                    source: item.source,
                    bounds: scaled_rect(item.bounds, scale),
                    coordinate_space: item.coordinate_space,
                    command: scaled_command(&item.command, scale),
                })
                .collect(),
        }
    }

    #[must_use]
    pub fn diff(&self, previous: &Self) -> DisplayListDiff {
        if self.viewport != previous.viewport {
            return DisplayListDiff {
                from_revision: previous.dom_revision,
                to_revision: self.dom_revision,
                inserted: self.items.iter().map(|item| item.id).collect(),
                removed: previous.items.iter().map(|item| item.id).collect(),
                changed: Vec::new(),
                moved: Vec::new(),
                dirty_rects: vec![PhysicalRect::new(
                    0.0,
                    0.0,
                    self.viewport.width,
                    self.viewport.height,
                )],
                full_repaint: true,
            };
        }

        let old = previous
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.id, (index, item)))
            .collect::<BTreeMap<_, _>>();
        let new = self
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.id, (index, item)))
            .collect::<BTreeMap<_, _>>();
        let mut inserted = Vec::new();
        let mut removed = Vec::new();
        let mut changed = Vec::new();
        let mut moved = Vec::new();
        let mut dirty_rects = Vec::new();

        for (id, (index, item)) in &new {
            match old.get(id) {
                None => {
                    inserted.push(*id);
                    dirty_rects.push(item.bounds);
                }
                Some((old_index, old_item)) => {
                    if *item != *old_item {
                        changed.push(*id);
                        dirty_rects.push(old_item.bounds);
                        dirty_rects.push(item.bounds);
                    }
                    if index != old_index {
                        moved.push(*id);
                        dirty_rects.push(old_item.bounds);
                        dirty_rects.push(item.bounds);
                    }
                }
            }
        }
        for (id, (_, item)) in &old {
            if !new.contains_key(id) {
                removed.push(*id);
                dirty_rects.push(item.bounds);
            }
        }
        DisplayListDiff {
            from_revision: previous.dom_revision,
            to_revision: self.dom_revision,
            inserted,
            removed,
            changed,
            moved,
            dirty_rects,
            full_repaint: false,
        }
    }
}

const fn scaled_size(size: PhysicalSize, scale: f32) -> PhysicalSize {
    PhysicalSize {
        width: size.width * scale,
        height: size.height * scale,
    }
}

const fn scaled_point(point: PhysicalPoint, scale: f32) -> PhysicalPoint {
    PhysicalPoint {
        x: point.x * scale,
        y: point.y * scale,
    }
}

const fn scaled_rect(rect: PhysicalRect, scale: f32) -> PhysicalRect {
    PhysicalRect {
        origin: scaled_point(rect.origin, scale),
        size: scaled_size(rect.size, scale),
    }
}

const fn scaled_edges(edges: EdgeSizes, scale: f32) -> EdgeSizes {
    EdgeSizes {
        top: edges.top * scale,
        right: edges.right * scale,
        bottom: edges.bottom * scale,
        left: edges.left * scale,
    }
}

const fn scaled_radii(radii: CornerRadii, scale: f32) -> CornerRadii {
    CornerRadii {
        top_left: radii.top_left * scale,
        top_right: radii.top_right * scale,
        bottom_right: radii.bottom_right * scale,
        bottom_left: radii.bottom_left * scale,
    }
}

fn scaled_clip(shape: ClipShape, scale: f32) -> ClipShape {
    match shape {
        ClipShape::Rect(rect) => ClipShape::Rect(scaled_rect(rect, scale)),
        ClipShape::RoundedRect { rect, radii } => ClipShape::RoundedRect {
            rect: scaled_rect(rect, scale),
            radii: scaled_radii(radii, scale),
        },
        ClipShape::Circle { center, radius } => ClipShape::Circle {
            center: scaled_point(center, scale),
            radius: radius * scale,
        },
        ClipShape::Ellipse { center, radii } => ClipShape::Ellipse {
            center: scaled_point(center, scale),
            radii: scaled_size(radii, scale),
        },
        ClipShape::Polygon {
            points,
            count,
            fill_rule,
        } => {
            let mut scaled_points = [PhysicalPoint { x: 0.0, y: 0.0 }; MAX_CLIP_POLYGON_POINTS];
            for (scaled, point) in scaled_points.iter_mut().zip(points) {
                *scaled = scaled_point(point, scale);
            }
            ClipShape::Polygon {
                points: scaled_points,
                count,
                fill_rule,
            }
        }
    }
}

fn scaled_transform(transform: Transform2D, scale: f32) -> Transform2D {
    // Scale, skew and rotation are unitless directions; only the translation
    // is a device length.
    Transform2D {
        translate_x: transform.translate_x * scale,
        translate_y: transform.translate_y * scale,
        ..transform
    }
}

fn scaled_filter(filter: &FilterEffect, scale: f32) -> FilterEffect {
    FilterEffect {
        operations: filter
            .operations
            .iter()
            .map(|operation| match *operation {
                FilterOperation::Blur(radius) => FilterOperation::Blur(radius * scale),
                FilterOperation::DropShadow {
                    offset_x,
                    offset_y,
                    blur,
                    color,
                } => FilterOperation::DropShadow {
                    offset_x: offset_x * scale,
                    offset_y: offset_y * scale,
                    blur: blur * scale,
                    color,
                },
                FilterOperation::Brightness(value) => FilterOperation::Brightness(value),
                FilterOperation::Grayscale(value) => FilterOperation::Grayscale(value),
                FilterOperation::Invert(value) => FilterOperation::Invert(value),
                FilterOperation::Saturate(value) => FilterOperation::Saturate(value),
            })
            .collect(),
    }
}

fn scaled_gradient(gradient: &LinearGradient, scale: f32) -> LinearGradient {
    LinearGradient {
        rect: scaled_rect(gradient.rect, scale),
        start: scaled_point(gradient.start, scale),
        end: scaled_point(gradient.end, scale),
        // Stop offsets are fractions of the gradient line, not lengths.
        stops: gradient.stops.clone(),
        interpolation: gradient.interpolation.clone(),
        repeating: gradient.repeating,
    }
}

fn scaled_radial_gradient(gradient: &RadialGradient, scale: f32) -> RadialGradient {
    RadialGradient {
        rect: scaled_rect(gradient.rect, scale),
        center: scaled_point(gradient.center, scale),
        radius_x: gradient.radius_x * scale,
        radius_y: gradient.radius_y * scale,
        // Stop offsets are fractions of the gradient line, not lengths.
        stops: gradient.stops.clone(),
        interpolation: gradient.interpolation.clone(),
        repeating: gradient.repeating,
    }
}

fn scaled_conic_gradient(gradient: &ConicGradient, scale: f32) -> ConicGradient {
    ConicGradient {
        rect: scaled_rect(gradient.rect, scale),
        center: scaled_point(gradient.center, scale),
        from_angle: gradient.from_angle,
        // Stop offsets are fractions of the gradient line, not lengths.
        stops: gradient.stops.clone(),
        interpolation: gradient.interpolation.clone(),
        repeating: gradient.repeating,
    }
}

fn scaled_mask_image(image: &MaskImage, scale: f32) -> MaskImage {
    match image {
        MaskImage::Linear(gradient) => MaskImage::Linear(scaled_gradient(gradient, scale)),
        MaskImage::Radial(gradient) => MaskImage::Radial(scaled_radial_gradient(gradient, scale)),
        MaskImage::Conic(gradient) => MaskImage::Conic(scaled_conic_gradient(gradient, scale)),
        MaskImage::Raster {
            resource,
            destination,
        } => MaskImage::Raster {
            resource: *resource,
            destination: scaled_rect(*destination, scale),
        },
    }
}

fn scaled_mask_layer(layer: &MaskLayer, scale: f32) -> MaskLayer {
    MaskLayer {
        image: scaled_mask_image(&layer.image, scale),
        tile: scaled_rect(layer.tile, scale),
        clip: scaled_rect(layer.clip, scale),
        repeat_x: layer.repeat_x,
        repeat_y: layer.repeat_y,
    }
}

fn scaled_stacking_context(context: &StackingContext, scale: f32) -> StackingContext {
    StackingContext {
        opacity: context.opacity,
        transform: scaled_transform(context.transform, scale),
        blend_mode: context.blend_mode,
        isolated: context.isolated,
        reason: context.reason,
        filter: context
            .filter
            .as_ref()
            .map(|filter| scaled_filter(filter, scale)),
        mask: context
            .mask
            .as_ref()
            .map(|mask| scaled_mask_layer(mask, scale)),
    }
}

fn scaled_sticky(constraint: &StickyConstraint, scale: f32) -> StickyConstraint {
    let inset = |value: Option<f32>| value.map(|value| value * scale);
    StickyConstraint {
        margin_rect: scaled_rect(constraint.margin_rect, scale),
        containing_block: scaled_rect(constraint.containing_block, scale),
        insets: crate::layout::StickyInsets {
            top: inset(constraint.insets.top),
            right: inset(constraint.insets.right),
            bottom: inset(constraint.insets.bottom),
            left: inset(constraint.insets.left),
        },
        scrollport: scaled_size(constraint.scrollport, scale),
        scrollport_origin: scaled_point(constraint.scrollport_origin, scale),
        scroll_container: constraint.scroll_container,
    }
}

fn scaled_command(command: &DisplayCommand, scale: f32) -> DisplayCommand {
    match command {
        DisplayCommand::SolidRect { rect, color } => DisplayCommand::SolidRect {
            rect: scaled_rect(*rect, scale),
            color: *color,
        },
        DisplayCommand::Border(border) => DisplayCommand::Border(BorderPaint {
            rect: scaled_rect(border.rect, scale),
            widths: scaled_edges(border.widths, scale),
            colors: border.colors,
            styles: border.styles,
            radii: scaled_radii(border.radii, scale),
        }),
        DisplayCommand::BoxShadow(shadow) => DisplayCommand::BoxShadow(BoxShadowPaint {
            rect: scaled_rect(shadow.rect, scale),
            offset: scaled_point(shadow.offset, scale),
            blur_radius: shadow.blur_radius * scale,
            spread_radius: shadow.spread_radius * scale,
            color: shadow.color,
            inset: shadow.inset,
            radii: scaled_radii(shadow.radii, scale),
        }),
        DisplayCommand::PushClip(shape) => DisplayCommand::PushClip(scaled_clip(*shape, scale)),
        DisplayCommand::PopClip => DisplayCommand::PopClip,
        DisplayCommand::PushTransform(transform) => {
            DisplayCommand::PushTransform(scaled_transform(*transform, scale))
        }
        DisplayCommand::PopTransform => DisplayCommand::PopTransform,
        DisplayCommand::GlyphRun(run) => DisplayCommand::GlyphRun(GlyphRun {
            font: run.font,
            font_size: run.font_size * scale,
            color: run.color,
            glyphs: run
                .glyphs
                .iter()
                .map(|glyph| GlyphInstance {
                    glyph: glyph.glyph,
                    position: scaled_point(glyph.position, scale),
                    advance: glyph.advance * scale,
                })
                .collect(),
        }),
        DisplayCommand::TextDecoration(decoration) => {
            DisplayCommand::TextDecoration(TextDecoration {
                rect: scaled_rect(decoration.rect, scale),
                color: decoration.color,
                line: decoration.line,
                style: decoration.style,
                thickness: decoration.thickness * scale,
            })
        }
        DisplayCommand::TextShadow(shadow) => DisplayCommand::TextShadow(TextShadowPaint {
            run: shadow.run,
            font: shadow.font,
            font_size: shadow.font_size * scale,
            offset: scaled_point(shadow.offset, scale),
            blur_radius: shadow.blur_radius * scale,
            color: shadow.color,
        }),
        DisplayCommand::ListMarker(marker) => DisplayCommand::ListMarker(ListMarkerPaint {
            rect: scaled_rect(marker.rect, scale),
            color: marker.color,
            shape: marker.shape,
        }),
        DisplayCommand::Image(image) => DisplayCommand::Image(ImagePaint {
            resource: image.resource,
            destination: scaled_rect(image.destination, scale),
            // `source` is in decoded-image pixels, not layout units.
            source: image.source,
            interpolate: image.interpolate,
            content_revision: image.content_revision,
        }),
        DisplayCommand::LinearGradient(gradient) => {
            DisplayCommand::LinearGradient(scaled_gradient(gradient, scale))
        }
        DisplayCommand::RadialGradient(gradient) => {
            DisplayCommand::RadialGradient(scaled_radial_gradient(gradient, scale))
        }
        DisplayCommand::ConicGradient(gradient) => {
            DisplayCommand::ConicGradient(scaled_conic_gradient(gradient, scale))
        }
        DisplayCommand::PushStackingContext(context) => {
            DisplayCommand::PushStackingContext(scaled_stacking_context(context, scale))
        }
        DisplayCommand::PopStackingContext => DisplayCommand::PopStackingContext,
        DisplayCommand::PushSticky(constraint) => {
            DisplayCommand::PushSticky(Box::new(scaled_sticky(constraint, scale)))
        }
        DisplayCommand::PopSticky => DisplayCommand::PopSticky,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayListDiff {
    pub from_revision: DomRevision,
    pub to_revision: DomRevision,
    pub inserted: Vec<DisplayItemId>,
    pub removed: Vec<DisplayItemId>,
    pub changed: Vec<DisplayItemId>,
    pub moved: Vec<DisplayItemId>,
    pub dirty_rects: Vec<PhysicalRect>,
    pub full_repaint: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayListBuilderLimits {
    pub max_items: usize,
    pub max_glyphs: usize,
}

impl Default for DisplayListBuilderLimits {
    fn default() -> Self {
        Self {
            max_items: 4_000_000,
            max_glyphs: 64 * 1_024 * 1_024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct DisplayListBuilderOptions {
    pub palette: SystemPalette,
    pub limits: DisplayListBuilderLimits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayListDiagnosticCode {
    ItemLimit,
    GlyphLimit,
    MissingFragment,
    MissingStyle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayListDiagnostic {
    pub node: Option<NodeId>,
    pub code: DisplayListDiagnosticCode,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayListBuildOutput {
    pub list: DisplayList,
    pub diagnostics: Vec<DisplayListDiagnostic>,
}

/// Turns a run of text and a CSS Fonts 4 font request into positioned glyphs.
pub trait TextShaper: Sync {
    fn shape(&self, text: &str, font_size: f32, origin: PhysicalPoint, color: Color) -> GlyphRun;

    /// Shape `text` in the face `font` selects.
    ///
    /// The default body delegates to [`TextShaper::shape`], which is the whole
    /// of the axis-free contract: a shaper with one face and no table to select
    /// from has nothing to do with the request, and an implementor that has
    /// never heard of the font axis keeps compiling and keeps being correct for
    /// the requests it can satisfy. A backend that *does* have a face table
    /// overrides this, and that is the only reason bold and a second family are
    /// possible at all - the request is otherwise dropped one metre from the
    /// glyphs, which is the defect this method exists to close.
    ///
    /// `font` is the request the layout solver measured the run with, carried
    /// through on the fragment. Nothing re-reads the cascade here, so the face
    /// painted is the face measured.
    fn shape_font(
        &self,
        text: &str,
        _font: &FontRequest<'_>,
        font_size: f32,
        origin: PhysicalPoint,
        color: Color,
    ) -> GlyphRun {
        self.shape(text, font_size, origin, color)
    }

    /// Shape `text` with the CSS Text 3 §7 spacing the solver measured it with.
    ///
    /// `spacing` is the run's used `letter-spacing`/`word-spacing` and
    /// `leading_spacing` is the tracking the run inherited from the unit before
    /// it (zero at the start of a line). The default body shapes the run as
    /// usual and then moves each glyph by the spacing that precedes it, which
    /// is exact for every shaper whose glyphs are one per typographic character
    /// unit - the contract every backend in this engine implements. A backend
    /// that shapes clusters can override this and fold the spacing into its
    /// shaping pass instead.
    ///
    /// The advances are left as the face's own advances and the tracking is
    /// expressed in the distance between successive glyph positions, which is
    /// the geometry the rasterizer places each mask with. The run's fragment
    /// rect is already wide enough for those gaps, so the painted run ends
    /// exactly at the rect's end.
    #[allow(
        clippy::too_many_arguments,
        reason = "the signature mirrors `shape_font` plus the two CSS Text 3 §7 \
                  used values, and a wrapper struct would make the default body \
                  harder to read at every call site"
    )]
    fn shape_spaced(
        &self,
        text: &str,
        font: &FontRequest<'_>,
        font_size: f32,
        origin: PhysicalPoint,
        color: Color,
        spacing: TextSpacing,
        leading_spacing: f32,
    ) -> GlyphRun {
        let mut run = self.shape_font(text, font, font_size, origin, color);
        apply_run_spacing(&mut run, text, spacing, leading_spacing);
        run
    }
}

/// Move every glyph in `run` by the CSS Text 3 §7 spacing that precedes it.
///
/// Layout assigns each typographic character unit a box whose width is the
/// glyph's advance plus the spacing before that unit. The glyph sits at the end
/// of its box's leading gap, so glyph `i` moves by the sum of the gaps before
/// units `0..=i`. That places the last glyph's advance exactly at the end of
/// the measured run: no tracking is inserted after the final unit of a line
/// (§7.2), and the run rect was measured with the same rule.
///
/// Word spacing belongs to the separator unit that follows a word (§7.1), so
/// it is part of the gap before that separator, exactly where the layout's
/// per-unit measurement put it.
fn apply_run_spacing(run: &mut GlyphRun, text: &str, spacing: TextSpacing, leading_spacing: f32) {
    let mut characters = text.chars().peekable();
    let mut shift = leading_spacing;
    for glyph in &mut run.glyphs {
        glyph.position.x += shift;
        // The gap before the *next* glyph is determined by the next character:
        // tracking before every unit after the first, plus word spacing when
        // that unit is a word separator. Gaps accumulate because the shaper's
        // own positions are a running sum of glyph advances.
        characters.next();
        shift += match characters.peek() {
            Some(character) => {
                spacing.letter_spacing
                    + if is_word_separator(*character) {
                        spacing.word_spacing
                    } else {
                        0.0
                    }
            }
            None => 0.0,
        };
    }
}

/// The deterministic, font-free shaper the reference path paints with.
///
/// It is the mirror image of `render_layout`'s `SimpleTextMeasurer`: both resolve
/// `font` through [`nominal_face`] and both take their advances from the same
/// nominal table, so a reference-path line box is exactly as wide as the glyph
/// run that is later painted into it. There is no letterform here - the
/// reference raster emits no glyph masks at all - so the run's
/// [`FontInstanceId`] names the single nominal face it has no outlines for.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReferenceTextShaper;

impl TextShaper for ReferenceTextShaper {
    fn shape(&self, text: &str, font_size: f32, origin: PhysicalPoint, color: Color) -> GlyphRun {
        self.shape_font(text, &FontRequest::initial(), font_size, origin, color)
    }

    fn shape_font(
        &self,
        text: &str,
        font: &FontRequest<'_>,
        font_size: f32,
        origin: PhysicalPoint,
        color: Color,
    ) -> GlyphRun {
        let face = nominal_face(font);
        let mut x = origin.x;
        let glyphs = text
            .chars()
            .map(|character| {
                let advance = face.advance_em(character) * font_size;
                let glyph = GlyphInstance {
                    glyph: GlyphId(character as u32),
                    position: PhysicalPoint { x, y: origin.y },
                    advance,
                };
                x += advance;
                glyph
            })
            .collect();
        GlyphRun {
            font: FontInstanceId(0),
            font_size,
            color,
            glyphs,
        }
    }
}

#[must_use]
pub fn build_display_list(
    fragments: &FragmentTree,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: DisplayListBuilderOptions,
    shaper: &dyn TextShaper,
) -> DisplayListBuildOutput {
    build_display_list_with_images(fragments, formatting, styles, options, shaper, None)
}

#[must_use]
pub fn build_display_list_with_images(
    fragments: &FragmentTree,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: DisplayListBuilderOptions,
    shaper: &dyn TextShaper,
    images: Option<&ImageResources>,
) -> DisplayListBuildOutput {
    build_display_list_with_images_and_clip_paths(
        fragments, formatting, styles, options, shaper, images, None,
    )
}

#[must_use]
pub fn build_display_list_with_images_and_clip_paths(
    fragments: &FragmentTree,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: DisplayListBuilderOptions,
    shaper: &dyn TextShaper,
    images: Option<&ImageResources>,
    clip_path_resolver: Option<&dyn ClipPathResolver>,
) -> DisplayListBuildOutput {
    build_display_list_with_images_clip_paths_and_containers(
        None,
        fragments,
        formatting,
        styles,
        options,
        shaper,
        images,
        clip_path_resolver,
        None,
    )
}

/// Build a display list with the DOM and query-container geometry available.
///
/// The DOM and container context are only needed by container-relative units
/// in `transform`/`transform-origin`; every other length on the display list
/// was resolved by layout. Keeping them optional preserves the embedder API:
/// a caller with no container units passes `None` and gets the small-viewport
/// fallback CSS Containment 3 §5.1 defines.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_display_list_with_images_clip_paths_and_containers(
    dom: Option<&Dom>,
    fragments: &FragmentTree,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: DisplayListBuilderOptions,
    shaper: &dyn TextShaper,
    images: Option<&ImageResources>,
    clip_path_resolver: Option<&dyn ClipPathResolver>,
    containers: Option<&ContainerContext>,
) -> DisplayListBuildOutput {
    build_display_list_with_nested_scroll(
        dom,
        fragments,
        formatting,
        styles,
        options,
        shaper,
        images,
        clip_path_resolver,
        containers,
        &render_js::ElementScrollOffsets::new(),
    )
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_display_list_with_nested_scroll(
    dom: Option<&Dom>,
    fragments: &FragmentTree,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: DisplayListBuilderOptions,
    shaper: &dyn TextShaper,
    images: Option<&ImageResources>,
    clip_path_resolver: Option<&dyn ClipPathResolver>,
    containers: Option<&ContainerContext>,
    element_scroll_offsets: &render_js::ElementScrollOffsets,
) -> DisplayListBuildOutput {
    let mut parents = vec![None; fragments.iter().count()];
    for fragment in fragments.iter() {
        for child in &fragment.children {
            if let Some(slot) = parents.get_mut(child.as_u32() as usize) {
                *slot = Some(fragment.id);
            }
        }
    }
    // Text decoration propagation and list-marker resolution both walk
    // formatting ancestors, and `FormattingTree` only stores child links. A
    // flat arena-indexed parent table answers those walks in one step.
    let mut formatting_parents = vec![None; formatting.iter().count()];
    for node in formatting.iter() {
        for child in &node.children {
            if let Some(slot) = formatting_parents.get_mut(child.as_u32() as usize) {
                *slot = Some(node.id);
            }
        }
    }
    let mut builder = Builder {
        dom,
        fragments,
        formatting,
        styles,
        options,
        shaper,
        images,
        clip_path_resolver,
        containers,
        element_scroll_offsets,
        parents,
        formatting_parents,
        items: Vec::new(),
        diagnostics: Vec::new(),
        ordinals: BTreeMap::new(),
        glyphs: 0,
        limit_reported: false,
        deferred_positioned: Vec::new(),
        deferred_sequence: 0,
        float_prepainted_backgrounds: BTreeSet::new(),
        debug_stacking: std::env::var_os("RENDER_DEBUG_STACKING").is_some(),
        canvas_body: None,
    };
    builder.paint_canvas();
    builder.paint_fragment(fragments.root(), PaintCoordinateSpace::Document, true);
    builder.paint_deferred_positioned();
    DisplayListBuildOutput {
        list: DisplayList {
            dom_revision: fragments.dom_revision,
            viewport: fragments.viewport,
            items: builder.items,
        },
        diagnostics: builder.diagnostics,
    }
}

struct Builder<'a> {
    /// Body whose background color was propagated to the HTML canvas.
    canvas_body: Option<NodeId>,
    dom: Option<&'a Dom>,
    fragments: &'a FragmentTree,
    formatting: &'a FormattingTree,
    styles: &'a BTreeMap<NodeId, ComputedStyle>,
    options: DisplayListBuilderOptions,
    shaper: &'a dyn TextShaper,
    images: Option<&'a ImageResources>,
    clip_path_resolver: Option<&'a dyn ClipPathResolver>,
    /// Query-container geometry from the layout that produced `fragments`,
    /// used only for container-relative transform lengths.
    containers: Option<&'a ContainerContext>,
    element_scroll_offsets: &'a render_js::ElementScrollOffsets,
    parents: Vec<Option<FragmentId>>,
    formatting_parents: Vec<Option<FormattingNodeId>>,
    items: Vec<DisplayItem>,
    diagnostics: Vec<DisplayListDiagnostic>,
    ordinals: BTreeMap<(Option<NodeId>, PaintPhase), u32>,
    glyphs: usize,
    limit_reported: bool,
    /// Positioned boxes whose stacking context is the root: they paint after
    /// all in-flow content, in z-index order (CSS 2.1 Appendix E step 8/9).
    deferred_positioned: Vec<(i32, usize, FragmentId, PaintCoordinateSpace)>,
    deferred_sequence: usize,
    /// Ordinary block backgrounds already emitted before enclosing floats,
    /// as required by CSS 2.1 Appendix E steps 4 and 5. A separate line pass
    /// still visits the box content in source order.
    float_prepainted_backgrounds: BTreeSet<FragmentId>,
    debug_stacking: bool,
}

impl<'a> Builder<'a> {
    #[allow(
        clippy::too_many_lines,
        reason = "one fragment's paint phases read as one sequence"
    )]
    fn paint_fragment(
        &mut self,
        id: FragmentId,
        parent_space: PaintCoordinateSpace,
        hoist_positioned: bool,
    ) {
        // The fragment tree and the computed styles outlive the builder, so the
        // fragment and its style are borrowed for `'a` rather than cloned: a
        // computed style is a few hundred heap values, and every fragment used to
        // pay for a copy of its own.
        let fragments = self.fragments;
        let Some(fragment) = fragments.get(id) else {
            self.diagnostics.push(DisplayListDiagnostic {
                node: None,
                code: DisplayListDiagnosticCode::MissingFragment,
                message: "display list referenced an unknown fragment".to_owned(),
            });
            return;
        };
        let style = self.style_for(fragment);
        let fixed = matches!(
            style.and_then(|s| s.typed("position")),
            Some(TypedPropertyValue::Position(Position::Fixed))
        );
        let coordinate_space = fragment_coordinate_space(
            style,
            parent_space,
            fixed && self.fixed_is_viewport(fragment.source),
        );
        let current_color = self.current_color(style);
        let palette = self.palette_for(style);
        // Text and anonymous line boxes borrow a style for typography. An
        // ancestor box with the same style source already groups their pixels.
        // Keep the effect on inline text when there is no such painted box.
        let owns_box = self.owns_principal_box(fragment);
        let effect_style = style.filter(|_| owns_box || !self.grouped_by_parent(fragment));
        let opacity = fragment_opacity(effect_style);
        // Transforms are anchored to the border box: percentages in the
        // transform list and the default transform-origin resolve against
        // it (CSS Transforms Level 1 §4). Text fragments have no border
        // box, so their fragment rect stands in.
        let border_rect = match &fragment.kind {
            FragmentKind::Box(geometry) => geometry.border_rect(),
            FragmentKind::Text(_) => fragment.rect,
        };
        // A transform belongs to the element's principal box, not to every
        // fragment whose style resolves back to that element. Text runs and
        // anonymous line boxes inherit the style source, and applying the
        // matrix again for each of them multiplies the same flip several
        // times: a column-reverse `scaleY(-1)` list then paints mirrored or
        // outside its box because the parity is wrong. Only a box fragment
        // owned by an element applies the element's transform.
        let transform = if owns_box {
            self.fragment_transform(style, border_rect, fragment.source)
        } else {
            None
        };
        let hidden = matches!(
            style.and_then(|style| style.typed("visibility")),
            Some(TypedPropertyValue::Visibility(
                Visibility::Hidden | Visibility::Collapse
            ))
        );
        // The sticky scope encloses the stacking context, so a transform on a
        // sticky box pivots around the box where it is painted. Scroll never
        // reaches the builder, so the displacement is resolved at raster time.
        let sticky = fragments.sticky_constraint(id).copied();
        if let Some(constraint) = sticky {
            self.push_scope(
                fragment,
                coordinate_space,
                DisplayCommand::PushSticky(Box::new(constraint)),
            );
        }
        // A transform groups the whole fragment �?background, shadow, text,
        // image, overflow clip and children �?behind one affine matrix the
        // same way opacity groups it behind an alpha. When both apply, a
        // single stacking context carries them so rasterization only pays
        // for one offscreen group.
        let clip_reference_rect = clip_reference_rect(
            effect_style,
            match &fragment.kind {
                FragmentKind::Box(geometry) => Some(geometry),
                FragmentKind::Text(_) => None,
            },
            border_rect,
        );
        let font_size = effect_style.map_or(16.0, style_font_size);
        let clip_path = clip_path_shape(
            effect_style,
            clip_reference_rect,
            font_size,
            self.fragments.viewport,
            self.clip_path_resolver,
            fragment.source,
        );
        let filter = css_filter(
            effect_style,
            font_size,
            self.fragments.viewport,
            current_color,
        );
        let mask = css_mask_image(
            effect_style,
            border_rect,
            palette,
            current_color,
            font_size,
            self.fragments.viewport,
            self.images,
            fragment.source,
        );
        let stacking_context = fragment_stacking_context(
            opacity,
            transform,
            clip_path.is_some(),
            filter,
            mask,
            containment_stacking_context(effect_style),
        );
        if let Some(context) = stacking_context.clone() {
            self.push_scope(
                fragment,
                coordinate_space,
                DisplayCommand::PushStackingContext(context),
            );
        }

        if let Some(shape) = clip_path {
            self.push(
                fragment,
                PaintPhase::Background,
                clip_shape_rect(shape),
                coordinate_space,
                DisplayCommand::PushClip(shape),
            );
        }
        if !hidden {
            match &fragment.kind {
                FragmentKind::Box(geometry) => {
                    // An anonymous box has no element of its own and borrows
                    // its formatting node's style so inherited properties reach
                    // its inline content. Its non-inherited box decorations
                    // belong to the principal box that already paints them; an
                    // inline-block's anonymous inline box would otherwise paint
                    // the same background and border a second time at the
                    // padding box, over the element's top border.
                    if owns_box {
                        if !self.float_prepainted_backgrounds.remove(&id) {
                            self.paint_box(
                                fragment,
                                geometry,
                                style,
                                current_color,
                                coordinate_space,
                            );
                        }
                        self.paint_image(fragment, geometry, style, coordinate_space);
                    }
                }
                FragmentKind::Text(text) => {
                    self.paint_text(fragment, text, style, current_color, coordinate_space);
                }
            }
        }
        // An anonymous block has no element and no box of its own; the layout
        // tree gives it its style source so inheritable properties reach its
        // inline content. Non-inherited properties such as `overflow` must
        // not come from that source, and clipping to the wrapper's line box
        // would crop absolutely positioned descendants that are only *statically*
        // placed inside it (a transformed button beside a form field is the
        // common case). The real ancestor with `overflow` still clips them.
        // CSS Overflow 3 viewport propagation gives root/body overflow a
        // used value of visible on the element. The viewport already clips
        // the raster output. A padding-box clip on a zero-height body would
        // otherwise erase out-of-flow children visible in the viewport.
        // Explicit paint containment remains independent.
        let overflow_propagated = fragments
            .scrollport(id)
            .is_some_and(|port| port.overflow_propagated);
        let overflow_clip = match (&fragment.kind, style) {
            (FragmentKind::Box(geometry), Some(style)) if owns_box => {
                let mut clip_geometry = (*geometry).clone();
                clip_geometry.content_rect =
                    self.recovered_content_rect(fragment, geometry, Some(style));
                let gutter = fragments
                    .scrollport(id)
                    .map_or_else(Default::default, |port| port.gutter);
                if let Some(shape) = overflow_clip_shape(
                    &clip_geometry,
                    style,
                    overflow_propagated,
                    gutter,
                    fragments.scrollport(id).and_then(|port| port.paint_clip),
                ) {
                    let rect = clip_shape_rect(shape);
                    self.push(
                        fragment,
                        PaintPhase::Content,
                        rect,
                        coordinate_space,
                        DisplayCommand::PushClip(shape),
                    );
                    Some(())
                } else {
                    None
                }
            }
            _ => None,
        };
        // In-flow children paint in document order. Positioned boxes belong to
        // the nearest stacking context and paint after its in-flow content in
        // z-index order (CSS 2.1 Appendix E): a fixed/z-indexed header must be
        // able to sit above a later in-flow block, and a dropdown must sit
        // above following content. At the root, defer them until the whole
        // in-flow tree has painted; inside a stacking context (opacity,
        // transform), paint them locally after its in-flow children.
        let nested_translation = fragment.source.and_then(|source| {
            let (x, y) = self.element_scroll_offsets.get(&source).copied()?;
            let max = fragments.scrollport(id)?.max_programmatic_offset();
            let (x, y) = (x.clamp(0.0, max.x), y.clamp(0.0, max.y));
            (x != 0.0 || y != 0.0).then_some(Transform2D {
                translate_x: -x,
                translate_y: -y,
                ..Transform2D::default()
            })
        });
        if let Some(transform) = nested_translation {
            // Existing stacking translation is actually rasterized and retained;
            // raw PushTransform is only a represented (unsupported) command.
            if let Some(context) =
                fragment_stacking_context(1.0, Some(transform), false, None, None, false)
            {
                self.push_scope(
                    fragment,
                    coordinate_space,
                    DisplayCommand::PushStackingContext(context),
                );
            }
        }
        let child_hoist =
            hoist_positioned && stacking_context.is_none() && nested_translation.is_none();
        // CSS 2.1 Appendix E: negative-z-index positioned descendants paint
        // after the stacking context's own background but before its in-flow
        // content. A generated `::after` pill (`z-index:-10`) belongs behind
        // the element's text, not on top of it.
        let mut negative_positioned: Vec<(i32, FragmentId)> = Vec::new();
        let mut positioned_children = Vec::new();
        for child in fragment.children.iter().copied() {
            let (positioned, hoistable, z_index) = self.fragment_paint_priority(child);
            if positioned {
                positioned_children.push((child, hoistable, z_index));
            }
            if positioned && z_index < 0 {
                negative_positioned.push((z_index, child));
            }
        }
        // Keep layout's tree order on ties. Fragment ids reflect allocation
        // order, which puts out-of-flow boxes after their in-flow siblings.
        negative_positioned.sort_by_key(|(z_index, _)| *z_index);
        for (_, child) in negative_positioned {
            self.paint_fragment(child, coordinate_space, false);
        }
        // CSS 2.1 Appendix E paints normal block backgrounds before
        // non-positioned floats; their inline content paints afterwards.
        // With full-width ordinary boxes beside a float, traversing each
        // subtree atomically in source order covers that float with a
        // following block's background. Prepaint the plain shared-context
        // backgrounds inside the current clip and keep content in tree order.
        // Effect/clip/positioning boundaries are never split here.
        if fragment
            .children
            .iter()
            .copied()
            .any(|child| self.is_static_float(child))
        {
            for child in fragment.children.iter().copied() {
                self.prepaint_plain_float_context_backgrounds(child, coordinate_space);
            }
        }
        let mut local_positioned: Vec<(i32, FragmentId)> = Vec::new();
        let mut positioned = positioned_children.into_iter().peekable();
        for child in fragment.children.iter().copied() {
            if let Some((_, hoistable, z_index)) = positioned.next_if(|(id, _, _)| *id == child) {
                if z_index < 0 {
                    // Already painted ahead of the in-flow content.
                    continue;
                }
                if child_hoist && hoistable {
                    let sequence = self.deferred_sequence;
                    self.deferred_sequence = self.deferred_sequence.saturating_add(1);
                    self.deferred_positioned
                        .push((z_index, sequence, child, coordinate_space));
                } else {
                    local_positioned.push((z_index, child));
                }
                continue;
            }
            self.paint_fragment(child, coordinate_space, child_hoist);
        }
        local_positioned.sort_by_key(|(z_index, _)| *z_index);
        for (_, child) in local_positioned {
            self.paint_fragment(child, coordinate_space, false);
        }
        if nested_translation.is_some() {
            self.push_scope(
                fragment,
                coordinate_space,
                DisplayCommand::PopStackingContext,
            );
        }
        if overflow_clip.is_some() {
            self.push(
                fragment,
                PaintPhase::Content,
                fragment.rect,
                coordinate_space,
                DisplayCommand::PopClip,
            );
        }
        // A classic scrollbar belongs to the scrolling box, not its
        // translated content. Paint after the overflow clip closes, but
        // inside its enclosing transform/opacity/filter/clip-path group.
        if !hidden
            && owns_box
            && let Some(style) = style
        {
            self.paint_inner_scrollbars(fragment, style, coordinate_space);
        }
        if let Some(shape) = clip_path {
            self.push(
                fragment,
                PaintPhase::Background,
                clip_shape_rect(shape),
                coordinate_space,
                DisplayCommand::PopClip,
            );
        }
        if stacking_context.is_some() {
            self.push_scope(
                fragment,
                coordinate_space,
                DisplayCommand::PopStackingContext,
            );
        }
        if sticky.is_some() {
            self.push_scope(fragment, coordinate_space, DisplayCommand::PopSticky);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the scrollbar axes, corner and their shared paint geometry are resolved together"
    )]
    fn paint_inner_scrollbars(
        &mut self,
        fragment: &Fragment,
        style: &ComputedStyle,
        coordinate_space: PaintCoordinateSpace,
    ) {
        use crate::layout::ScrollAxisMode;
        use render_css::properties::ScrollbarColor;
        let Some(port) = self.fragments.scrollport(fragment.id).copied() else {
            return;
        };
        if port.overflow_propagated
            || (port.gutter.horizontal() == 0.0 && port.gutter.vertical() == 0.0)
        {
            return;
        }
        let forced = |name| {
            matches!(
                style.typed(name),
                Some(TypedPropertyValue::Overflow(Overflow::Scroll))
            )
        };
        let active_x = port.gutter.bottom > 0.0
            && port.x_mode == ScrollAxisMode::User
            && (forced("overflow-x") || port.scrollable.width > port.clip.size.width);
        let active_y = port.gutter.horizontal() > 0.0
            && port.y_mode == ScrollAxisMode::User
            && (forced("overflow-y") || port.scrollable.height > port.clip.size.height);
        if !active_x && !active_y {
            // Stable but inactive space is painted as ordinary box padding.
            return;
        }
        let palette = self.palette_for(Some(style));
        let current = self.current_color(Some(style));
        let (thumb_color, track_color) = match style.typed("scrollbar-color") {
            Some(TypedPropertyValue::ScrollbarColor(ScrollbarColor::Colors(thumb, track))) => (
                palette.resolve(thumb.clone(), current),
                palette.resolve(track.clone(), current),
            ),
            _ if palette.dark => (Color::rgb(160, 160, 160), Color::rgb(44, 44, 44)),
            _ => (Color::rgb(139, 139, 139), Color::rgb(252, 252, 252)),
        };
        let rtl = style
            .get("direction")
            .is_some_and(|value| value.css_text().eq_ignore_ascii_case("rtl"));
        let vertical_width = if rtl {
            port.gutter.left
        } else {
            port.gutter.right
        };
        let vertical_x = if rtl {
            port.clip.origin.x - vertical_width
        } else {
            port.clip.right()
        };
        let horizontal_y = port.clip.bottom();
        let offsets = fragment
            .source
            .and_then(|source| self.element_scroll_offsets.get(&source))
            .copied()
            .unwrap_or_default();
        let solid = |builder: &mut Self, rect: PhysicalRect, color: Color| {
            if rect.size.width > 0.0 && rect.size.height > 0.0 && color.alpha > 0 {
                builder.push(
                    fragment,
                    PaintPhase::Content,
                    rect,
                    coordinate_space,
                    DisplayCommand::SolidRect { rect, color },
                );
            }
        };
        let paint_axis = |builder: &mut Self,
                          rect: PhysicalRect,
                          horizontal: bool,
                          extent: f32,
                          client: f32,
                          offset: f32| {
            solid(builder, rect, track_color);
            // The UA may choose scrollbar appearance. Use the actual range:
            // leave a forced empty track inactive rather than invent motion.
            if extent <= client || client <= 0.0 {
                return;
            }
            let (length, breadth) = if horizontal {
                (rect.size.width, rect.size.height)
            } else {
                (rect.size.height, rect.size.width)
            };
            let inset = (breadth * 0.2).min(2.0);
            let available = (length - 2.0 * inset).max(0.0);
            let thumb_length = (available * client / extent)
                .max((2.0 * breadth).min(available))
                .min(available);
            let position =
                inset + (available - thumb_length) * (offset / (extent - client)).clamp(0.0, 1.0);
            let thumb = if horizontal {
                PhysicalRect::new(
                    rect.origin.x + position,
                    rect.origin.y + inset,
                    thumb_length,
                    (breadth - 2.0 * inset).max(0.0),
                )
            } else {
                PhysicalRect::new(
                    rect.origin.x + inset,
                    rect.origin.y + position,
                    (breadth - 2.0 * inset).max(0.0),
                    thumb_length,
                )
            };
            // Use an ordinary solid thumb in the current reference renderer,
            // avoiding a fake native widget or a claim of platform-specific
            // theme equivalence. Shape and dragging are separate UI work.
            solid(builder, thumb, thumb_color);
        };
        if active_y && vertical_width > 0.0 {
            paint_axis(
                self,
                PhysicalRect::new(
                    vertical_x,
                    port.clip.origin.y,
                    vertical_width,
                    port.clip.size.height,
                ),
                false,
                port.scrollable.height,
                port.clip.size.height,
                offsets.1,
            );
        }
        if active_x {
            paint_axis(
                self,
                PhysicalRect::new(
                    port.clip.origin.x,
                    horizontal_y,
                    port.clip.size.width,
                    port.gutter.bottom,
                ),
                true,
                port.scrollable.width,
                port.clip.size.width,
                offsets.0,
            );
        }
        if active_x && active_y && vertical_width > 0.0 {
            solid(
                self,
                PhysicalRect::new(vertical_x, horizontal_y, vertical_width, port.gutter.bottom),
                track_color,
            );
        }
    }

    fn is_static_float(&self, id: FragmentId) -> bool {
        let Some(fragment) = self.fragments.get(id) else {
            return false;
        };
        if fragment.source.is_none() || !matches!(fragment.kind, FragmentKind::Box(_)) {
            return false;
        }
        let style = self
            .formatting
            .get(fragment.formatting_node)
            .and_then(|node| node.style_source)
            .and_then(|source| self.styles.get(&source));
        matches!(
            style.and_then(|style| style.typed("float")),
            Some(TypedPropertyValue::Float(
                Float::Left | Float::Right | Float::InlineStart | Float::InlineEnd
            ))
        ) && !matches!(style.and_then(|style| style.typed("position")),
                Some(TypedPropertyValue::Position(value)) if *value != Position::Static)
    }

    fn prepaint_plain_float_context_backgrounds(
        &mut self,
        root: FragmentId,
        coordinate_space: PaintCoordinateSpace,
    ) {
        // Iterative traversal does not add another unbounded recursion level
        // to deep ordinary block wrappers. Stop at independent paint scope
        // boundaries: they must be painted atomically by the regular pass.
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            let Some(fragment) = self.fragments.get(id) else {
                continue;
            };
            let FragmentKind::Box(geometry) = &fragment.kind else {
                continue;
            };
            if fragment.source.is_none() || self.is_static_float(id) {
                continue;
            }
            let Some(style) = self.style_for(fragment) else {
                continue;
            };
            let plain_block = matches!(
                style.typed("display"),
                Some(TypedPropertyValue::Display(Display::Normal {
                    outside: DisplayOutside::Block,
                    inside: DisplayInside::Flow,
                    ..
                }))
            );
            let independently_grouped = matches!(style.typed("position"), Some(TypedPropertyValue::Position(value))
                    if *value != Position::Static)
                || fragment_opacity(Some(style)) < 1.0
                || containment_stacking_context(Some(style))
                || self.fragments.scrollport(id).is_some()
                || self.fragments.sticky_constraint(id).is_some()
                || [
                    "transform",
                    "translate",
                    "rotate",
                    "scale",
                    "filter",
                    "backdrop-filter",
                    "clip-path",
                    "mask-image",
                    "mix-blend-mode",
                ]
                .into_iter()
                .any(|name| {
                    style.get(name).is_some_and(|value| {
                        let css = value.css_text();
                        !matches!(css, "none" | "normal")
                    })
                });
            if !plain_block || independently_grouped {
                continue;
            }
            let hidden = matches!(
                style.typed("visibility"),
                Some(TypedPropertyValue::Visibility(
                    Visibility::Hidden | Visibility::Collapse
                ))
            );
            if !hidden && self.float_prepainted_backgrounds.insert(id) {
                self.paint_box(
                    fragment,
                    geometry,
                    Some(style),
                    self.current_color(Some(style)),
                    coordinate_space,
                );
            }
            pending.extend(fragment.children.iter().rev().copied());
        }
    }

    /// Emits a scope command (stacking context or sticky) for `fragment`.
    fn push_scope(
        &mut self,
        fragment: &Fragment,
        coordinate_space: PaintCoordinateSpace,
        command: DisplayCommand,
    ) {
        self.push(
            fragment,
            PaintPhase::StackingContext,
            fragment.rect,
            coordinate_space,
            command,
        );
    }

    /// Resolves the fragment's `transform` property into the affine matrix
    /// paint applies around the border box (CSS Transforms Level 1 §4–�?).
    ///
    /// Percentages inside `translate()` resolve against the border-box width
    /// or height, the same per-axis basis CSS uses. Font-relative units use
    /// the element's computed font size (stored as absolute pixels by the
    /// computed-value stage) with the 16px engine default as fallback;
    /// layout's already-resolved used lengths are not visible to paint, so
    /// the list is re-resolved from the style here. Returns `None` when no
    /// transform applies or the result is the identity, keeping the command
    /// stream of untransformed fragments unchanged.
    fn fragment_transform(
        &self,
        style: Option<&ComputedStyle>,
        border_rect: PhysicalRect,
        node: Option<NodeId>,
    ) -> Option<Transform2D> {
        used_fragment_transform(
            style?,
            border_rect,
            self.fragments.viewport,
            node,
            self.dom,
            self.containers,
        )
    }

    /// The palette for an element's used color scheme.
    ///
    /// `color-scheme: normal` keeps the UA default. An explicit support
    /// list resolves against the page preference (CSS Color Adjustment 1
    /// §2.3). System colors and `light-dark()` both read this palette.
    fn palette_for(&self, style: Option<&ComputedStyle>) -> SystemPalette {
        let preferred_dark = self.options.palette.dark;
        let used_dark = match style.and_then(|style| style.typed("color-scheme")) {
            Some(TypedPropertyValue::ColorScheme(value)) => value.used_dark(preferred_dark),
            _ => false,
        };
        self.options.palette.for_scheme(used_dark)
    }

    /// CSS Backgrounds §2.11 and CSS Color Adjustment §2.3. Paint the
    /// canvas before any root clips, transforms or opacity groups. Keeping
    /// this in the display list also preserves it on scroll replay.
    fn paint_canvas(&mut self) {
        let Some(dom) = self.dom else { return };
        let Some(view) = self.fragments.get(self.fragments.root()) else {
            return;
        };
        let Some(root) = view
            .children
            .iter()
            .find_map(|id| self.fragments.get(*id)?.source)
        else {
            return;
        };
        let is_html = |node, tag: &str| {
            matches!(dom.node(node).map(crate::dom::Node::kind), Some(NodeKind::Element(e))
                if e.namespace == Namespace::Html && e.local_name == tag)
        };
        if !is_html(root, "html") {
            return;
        }
        let Some(style) = self.styles.get(&root) else {
            return;
        };
        let palette = self.palette_for(Some(style));
        let rect = PhysicalRect::new(
            0.0,
            0.0,
            self.fragments.viewport.width,
            self.fragments.viewport.height,
        );
        let fill = |builder: &mut Self, color| {
            builder.push(
                view,
                PaintPhase::Background,
                rect,
                PaintCoordinateSpace::Viewport,
                DisplayCommand::SolidRect { rect, color },
            );
        };
        let can_propagate = |style: &ComputedStyle| {
            render_css::positioning::effective_containment(Some(style)).is_none()
                && !matches!(style.typed("background-image"), Some(TypedPropertyValue::BackgroundImage(s)) if s != "none")
        };
        let background = |s: &ComputedStyle, palette: SystemPalette| {
            typed_color(s, "background-color").map_or(Color::TRANSPARENT, |c| {
                palette.resolve(c, self.current_color(Some(s)))
            })
        };
        let body = if can_propagate(style) && background(style, palette).alpha == 0 {
            dom.children(root)
                .unwrap_or_default()
                .iter()
                .copied()
                .find(|id| is_html(*id, "body"))
                .and_then(|id| {
                    let s = self.styles.get(&id)?;
                    if !can_propagate(s)
                        || matches!(
                            s.typed("display"),
                            Some(TypedPropertyValue::Display(Display::Box(_)))
                        )
                    {
                        return None;
                    }
                    let color = background(s, self.palette_for(Some(s)));
                    (color.alpha > 0).then_some((id, color))
                })
        } else {
            None
        };
        if palette.dark && !matches!(body, Some((_, color)) if color.alpha == 255) {
            fill(self, palette.canvas);
        }
        if let Some((id, color)) = body {
            fill(self, color);
            self.canvas_body = Some(id);
        }
    }

    fn current_color(&self, style: Option<&ComputedStyle>) -> Color {
        let palette = self.palette_for(style);
        style
            .and_then(|style| typed_color(style, "color"))
            .map_or(palette.canvas_text, |color| {
                palette.resolve(color, palette.canvas_text)
            })
    }

    fn paint_box(
        &mut self,
        fragment: &Fragment,
        geometry: &crate::layout::BoxGeometry,
        style: Option<&ComputedStyle>,
        current_color: Color,
        coordinate_space: PaintCoordinateSpace,
    ) {
        let palette = self.palette_for(style);
        let (background_rect, background_space) =
            self.background_rect(fragment, geometry, coordinate_space);
        let radii = corner_radii(style, background_rect);
        for shadow in box_shadows(style, geometry.border_rect(), radii, current_color, palette) {
            let bounds = shadow_bounds(&shadow);
            self.push(
                fragment,
                PaintPhase::BoxShadow,
                bounds,
                coordinate_space,
                DisplayCommand::BoxShadow(shadow),
            );
        }
        if let (Some(dom), Some(node), Some(style)) = (self.dom, fragment.source, style)
            && let Some(visual) = CheckboxVisual::from_dom(dom, node, style, palette, current_color)
        {
            visual.paint(geometry.border_rect(), |phase, bounds, command| {
                self.push(fragment, phase, bounds, coordinate_space, command);
            });
            self.paint_list_marker(fragment, geometry, style, current_color, coordinate_space);
            return;
        }
        let rounded_background = has_corner_radius(radii);
        if rounded_background {
            self.push(
                fragment,
                PaintPhase::Background,
                background_rect,
                background_space,
                DisplayCommand::PushClip(ClipShape::RoundedRect {
                    rect: background_rect,
                    radii,
                }),
            );
        }
        if !(fragment.source.is_some() && fragment.source == self.canvas_body)
            && let Some(background) = style
                .and_then(|style| typed_color(style, "background-color"))
                .map(|color| palette.resolve(color, current_color))
            && background.alpha > 0
        {
            self.push(
                fragment,
                PaintPhase::Background,
                background_rect,
                background_space,
                DisplayCommand::SolidRect {
                    rect: background_rect,
                    color: background,
                },
            );
        }
        self.paint_background_image(fragment, geometry, style, current_color, coordinate_space);
        if rounded_background {
            self.push(
                fragment,
                PaintPhase::Background,
                background_rect,
                background_space,
                DisplayCommand::PopClip,
            );
        }
        let border = border_paint(style, geometry, current_color, palette);
        if border.widths.horizontal() > 0.0 || border.widths.vertical() > 0.0 {
            self.push(
                fragment,
                PaintPhase::Border,
                geometry.border_rect(),
                coordinate_space,
                DisplayCommand::Border(border),
            );
        }
        if let Some(style) = style {
            self.paint_list_marker(fragment, geometry, style, current_color, coordinate_space);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn paint_background_image(
        &mut self,
        fragment: &Fragment,
        geometry: &crate::layout::BoxGeometry,
        style: Option<&ComputedStyle>,
        current_color: Color,
        coordinate_space: PaintCoordinateSpace,
    ) {
        let Some(style) = style else { return };
        let Some(TypedPropertyValue::BackgroundImage(snapshot)) = style.typed("background-image")
        else {
            return;
        };
        // The default background-origin is the padding box, while the
        // default background-clip is the border box. Keep those spaces
        // separate so transparent borders can reveal the background image.
        let positioning_area = geometry.padding_rect();
        let painting_area = geometry.border_rect();
        if positioning_area.size.width <= 0.0
            || positioning_area.size.height <= 0.0
            || painting_area.size.width <= 0.0
            || painting_area.size.height <= 0.0
        {
            return;
        }
        // CSS Backgrounds 3 §3.1: the first specified layer is closest to
        // the viewer. Paint back-to-front, keeping the original index even
        // for a none, unsupported image or pending URL. Other background
        // longhands cycle their lists to match the image-layer count.
        if snapshot.eq_ignore_ascii_case("none") {
            return;
        }
        let sizes = background_layers(
            style
                .get("background-size")
                .map_or("auto", ComputedValue::css_text),
        );
        let positions = background_layers(
            style
                .get("background-position")
                .map_or("0% 0%", ComputedValue::css_text),
        );
        let repeats = background_layers(
            style
                .get("background-repeat")
                .map_or("repeat", ComputedValue::css_text),
        );
        let positions_x = style
            .get("background-position-x")
            .map(|value| background_layers(value.css_text()));
        let positions_y = style
            .get("background-position-y")
            .map(|value| background_layers(value.css_text()));
        for (index, layer) in background_layers(snapshot).into_iter().enumerate().rev() {
            // Preserve the established gradient geometry and clip treatment,
            // but interleave gradients with bitmap layers in CSS order.
            let area = if index == 0 {
                positioning_area
            } else {
                painting_area
            };
            if let Some(gradient) = parse_background_gradient(
                layer,
                area,
                self.palette_for(Some(style)),
                current_color,
                style_font_size(style),
                self.fragments.viewport,
            ) {
                let border_radii = corner_radii(Some(style), painting_area);
                let clip = if index == 0 {
                    let padding_radii = inset_corner_radii(
                        border_radii,
                        geometry.border.top,
                        geometry.border.right,
                        geometry.border.bottom,
                        geometry.border.left,
                    );
                    background_clip_shape(positioning_area, padding_radii)
                } else {
                    background_clip_shape(painting_area, border_radii)
                };
                let bounds = gradient.rect();
                self.push(
                    fragment,
                    PaintPhase::Background,
                    painting_area,
                    coordinate_space,
                    DisplayCommand::PushClip(clip),
                );
                self.push(
                    fragment,
                    PaintPhase::Background,
                    bounds,
                    coordinate_space,
                    gradient.into_command(),
                );
                self.push(
                    fragment,
                    PaintPhase::Background,
                    painting_area,
                    coordinate_space,
                    DisplayCommand::PopClip,
                );
                continue;
            }
            let Some(loaded) = fragment.source.and_then(|node| {
                self.images
                    .and_then(|images| images.get_css_background(node, layer))
            }) else {
                continue;
            };
            let (width, height) = loaded.image.intrinsic_size();
            self.paint_background_bitmap_layer(
                fragment,
                positioning_area,
                painting_area,
                coordinate_space,
                loaded.id,
                width,
                height,
                sizes[index % sizes.len()],
                positions[index % positions.len()],
                positions_x
                    .as_ref()
                    .map(|values| values[index % values.len()]),
                positions_y
                    .as_ref()
                    .map(|values| values[index % values.len()]),
                repeats[index % repeats.len()],
                style_font_size(style),
            );
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn paint_background_bitmap_layer(
        &mut self,
        fragment: &Fragment,
        positioning_area: PhysicalRect,
        painting_area: PhysicalRect,
        coordinate_space: PaintCoordinateSpace,
        resource: ImageResourceId,
        width: u32,
        height: u32,
        size: &str,
        position: &str,
        position_x: Option<&str>,
        position_y: Option<&str>,
        repeat: &str,
        font_size: f32,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let intrinsic_width = image_dimension_to_f32(width);
        let intrinsic_height = image_dimension_to_f32(height);
        let (paint_width, paint_height, source) = if size.eq_ignore_ascii_case("cover") {
            let scale = (positioning_area.size.width / intrinsic_width)
                .max(positioning_area.size.height / intrinsic_height);
            let source_width = positioning_area.size.width / scale;
            let source_height = positioning_area.size.height / scale;
            let (fraction_x, fraction_y) = background_position(
                position,
                position_x,
                position_y,
                positioning_area.size,
                PhysicalSize {
                    width: source_width,
                    height: source_height,
                },
                font_size,
                self.fragments.viewport,
            );
            let source_x = (intrinsic_width - source_width) * fraction_x;
            let source_y = (intrinsic_height - source_height) * fraction_y;
            (
                positioning_area.size.width,
                positioning_area.size.height,
                PhysicalRect::new(source_x, source_y, source_width, source_height),
            )
        } else if size.eq_ignore_ascii_case("contain") {
            let scale = (positioning_area.size.width / intrinsic_width)
                .min(positioning_area.size.height / intrinsic_height);
            (
                intrinsic_width * scale,
                intrinsic_height * scale,
                PhysicalRect::new(0.0, 0.0, intrinsic_width, intrinsic_height),
            )
        } else {
            let (paint_width, paint_height) = explicit_background_size(
                size,
                intrinsic_width,
                intrinsic_height,
                positioning_area.size,
                font_size,
                self.fragments.viewport,
            );
            (
                paint_width,
                paint_height,
                PhysicalRect::new(0.0, 0.0, intrinsic_width, intrinsic_height),
            )
        };
        if paint_width <= 0.0 || paint_height <= 0.0 {
            return;
        }
        let (offset_x, offset_y) = background_position(
            position,
            position_x,
            position_y,
            positioning_area.size,
            PhysicalSize {
                width: paint_width,
                height: paint_height,
            },
            font_size,
            self.fragments.viewport,
        );
        let origin_x = positioning_area.origin.x + offset_x;
        let origin_y = positioning_area.origin.y + offset_y;
        self.push(
            fragment,
            PaintPhase::Background,
            painting_area,
            coordinate_space,
            DisplayCommand::PushClip(ClipShape::Rect(painting_area)),
        );
        let (repeat_x, repeat_y) = background_repeat_axes(repeat);
        let start_x = if repeat_x {
            origin_x - ((origin_x - painting_area.origin.x) / paint_width).ceil() * paint_width
        } else {
            origin_x
        };
        let start_y = if repeat_y {
            origin_y - ((origin_y - painting_area.origin.y) / paint_height).ceil() * paint_height
        } else {
            origin_y
        };
        let end_x = if repeat_x {
            painting_area.origin.x + painting_area.size.width
        } else {
            start_x + paint_width
        };
        let end_y = if repeat_y {
            painting_area.origin.y + painting_area.size.height
        } else {
            start_y + paint_height
        };
        let mut y = start_y;
        let mut tiles = 0_usize;
        while y < end_y && tiles < 4_096 {
            let mut x = start_x;
            while x < end_x && tiles < 4_096 {
                let destination = PhysicalRect::new(x, y, paint_width, paint_height);
                self.push(
                    fragment,
                    PaintPhase::Background,
                    destination,
                    coordinate_space,
                    DisplayCommand::Image(ImagePaint {
                        resource,
                        destination,
                        source,
                        interpolate: true,
                        content_revision: None,
                    }),
                );
                tiles += 1;
                if !repeat_x {
                    break;
                }
                x += paint_width;
            }
            if !repeat_y {
                break;
            }
            y += paint_height;
        }
        self.push(
            fragment,
            PaintPhase::Background,
            painting_area,
            coordinate_space,
            DisplayCommand::PopClip,
        );
    }

    /// CSS paints the root element background over the whole canvas rather
    /// than clipping it to the root element's content-dependent border box.
    fn background_rect(
        &self,
        fragment: &Fragment,
        geometry: &crate::layout::BoxGeometry,
        coordinate_space: PaintCoordinateSpace,
    ) -> (PhysicalRect, PaintCoordinateSpace) {
        let is_document_root_box = self
            .fragments
            .get(self.fragments.root())
            .is_some_and(|root| root.children.contains(&fragment.id));
        if is_document_root_box {
            (
                PhysicalRect::new(
                    0.0,
                    0.0,
                    self.fragments.viewport.width,
                    self.fragments.viewport.height,
                ),
                PaintCoordinateSpace::Viewport,
            )
        } else {
            (geometry.border_rect(), coordinate_space)
        }
    }

    /// Paints one text run: its shadow, its glyphs, and its decoration lines.
    ///
    /// Order follows CSS Text Decoration Level 3 §4: the shadow paints first so
    /// it stays behind the glyphs, and the decoration lines follow the glyphs
    /// so an underline is not erased by the descenders it crosses.
    ///
    /// The font request is the one the solver measured the run with, carried on
    /// the fragment. Passing it here rather than re-reading `font-family`,
    /// `font-weight` and `font-style` off the computed style is what makes a
    /// measure/draw mismatch impossible rather than merely unlikely: there is
    /// one request per run, it is written once, and both halves of the pipeline
    /// are handed the same one.
    fn paint_text(
        &mut self,
        fragment: &Fragment,
        text: &crate::layout::TextFragmentData,
        style: Option<&ComputedStyle>,
        current_color: Color,
        coordinate_space: PaintCoordinateSpace,
    ) {
        let palette = self.palette_for(style);
        let run = self.shaper.shape_spaced(
            &text.text,
            &text.font.request(),
            text.font_size,
            PhysicalPoint {
                x: fragment.rect.origin.x,
                y: text.baseline,
            },
            current_color,
            text.spacing,
            text.leading_spacing,
        );
        self.glyphs = self.glyphs.saturating_add(run.glyphs.len());
        if self.glyphs > self.options.limits.max_glyphs {
            self.diagnostics.push(DisplayListDiagnostic {
                node: fragment.source,
                code: DisplayListDiagnosticCode::GlyphLimit,
                message: "display-list glyph limit exceeded".to_owned(),
            });
            return;
        }
        for layer in text_shadows(style, current_color, palette) {
            let shadow = TextShadowPaint {
                run: fragment.id.as_u32(),
                font: run.font,
                font_size: run.font_size,
                offset: layer.offset,
                blur_radius: layer.blur_radius,
                color: layer.color,
            };
            self.push(
                fragment,
                PaintPhase::TextDecoration,
                text_shadow_bounds(&shadow, fragment.rect),
                coordinate_space,
                DisplayCommand::TextShadow(shadow),
            );
        }
        // Resolved before the run is moved into its command so the shaping
        // result is not cloned for every line of text on the page.
        let decorations =
            self.text_decorations(fragment, text.font_size, text.baseline, current_color);
        self.push(
            fragment,
            PaintPhase::Content,
            fragment.rect,
            coordinate_space,
            DisplayCommand::GlyphRun(run),
        );
        for decoration in decorations {
            self.push(
                fragment,
                PaintPhase::TextDecoration,
                decoration.rect,
                coordinate_space,
                DisplayCommand::TextDecoration(decoration),
            );
        }
    }

    /// Resolves the decoration lines that apply to a text run.
    ///
    /// CSS propagates decorations to descendant inline boxes, so a
    /// `text-decoration: underline` on a block underlines every run inside it
    /// (CSS Text Decoration Level 3 §2). The cascade does not implement that
    /// propagation yet, so paint approximates it by walking formatting
    /// ancestors and taking the first decoration that specifies a line: for the
    /// common `a`, `u`, `abbr` and heading cases that is exact, but an
    /// intermediate inline that sets `text-decoration-line: none` does not yet
    /// switch the decoration back off. Moving this into render-css is the
    /// correct fix; the walk then disappears.
    ///
    /// Style, colour and thickness come from the run's own element rather than
    /// the ancestor that supplied the line, which is where the specification
    /// looks for them.
    fn text_decorations(
        &self,
        fragment: &Fragment,
        font_size: f32,
        baseline: f32,
        current_color: Color,
    ) -> Vec<TextDecoration> {
        let Some(lines) = self.inherited_text_decoration(fragment) else {
            return Vec::new();
        };
        let style = self
            .formatting
            .get(fragment.formatting_node)
            .and_then(|node| node.style_source)
            .and_then(|source| self.styles.get(&source));
        let color = style
            .and_then(|style| style.get("text-decoration-color"))
            .and_then(|value| parse_typed_property("color", &value.parseable_css()))
            .and_then(|value| match value {
                Ok(TypedPropertyValue::Color(color)) => Some(color),
                _ => None,
            })
            .map_or(current_color, |color| {
                self.palette_for(style).resolve(color, current_color)
            });
        let line_style = decoration_style(style);
        let thickness = decoration_thickness(style, font_size);
        lines
            .into_iter()
            .map(|line| TextDecoration {
                rect: decoration_rect(fragment.rect, line, baseline, font_size, thickness),
                color,
                line,
                style: line_style,
                thickness,
            })
            .collect()
    }

    /// Walks formatting ancestors for the first element that specifies a
    /// `text-decoration-line` other than `none`.
    fn inherited_text_decoration(&self, fragment: &Fragment) -> Option<DecorationLines> {
        let mut node = self
            .formatting
            .get(fragment.formatting_node)
            .map(|node| node.id);
        while let Some(current) = node {
            let source = self
                .formatting
                .get(current)
                .and_then(|node| node.style_source);
            if let Some(line) = source
                .and_then(|source| self.styles.get(&source))
                .and_then(decoration_lines_from_style)
            {
                return Some(line);
            }
            node = self.formatting_parent(current);
        }
        None
    }

    /// Paints the marker of a `display: list-item` box.
    ///
    /// Marker geometry is user-agent defined (CSS Lists Level 3 §3.1): the
    /// marker box sits outside the principal block box by default and is
    /// emitted as its own command so paint, not layout, owns its placement.
    /// `list-style-position: outside` puts the marker to the leading side of
    /// the content edge; `inside` puts it at the content origin, where the
    /// principal box's own text follows it.
    fn paint_list_marker(
        &mut self,
        fragment: &Fragment,
        geometry: &crate::layout::BoxGeometry,
        style: &ComputedStyle,
        current_color: Color,
        coordinate_space: PaintCoordinateSpace,
    ) {
        // The marker belongs to the list item's own principal box (CSS 2.1
        // §12.5). The anonymous block that wraps a list item's inline content
        // inherits the item's `display: list-item` through its style source,
        // so the test is on the box's own element: an anonymous box carries no
        // element, and an element whose `display` was changed away from
        // `list-item` generates no `::marker` at all.
        let Some(source) = fragment.source else {
            return;
        };
        if !self.styles.get(&source).is_some_and(is_list_item) {
            return;
        }
        let Some(marker) = self.list_style_type(fragment) else {
            return;
        };
        // The marker shares the list item's first-line baseline, which paint
        // only learns from the item's first text fragment.
        let Some(baseline) = self.first_line_baseline(fragment) else {
            return;
        };
        let font_size = style_font_size(style);
        let color = self.palette_for(Some(style)).resolve(
            typed_color(style, "color").unwrap_or(CssColor::CurrentColor),
            current_color,
        );
        let inside = self.list_style_position(fragment) == ListStylePosition::Inside;
        let gap = marker_gap(font_size);
        match marker {
            ListMarker::Bullet(shape) => {
                let size = bullet_size(font_size);
                let rect = PhysicalRect::new(
                    marker_origin_x(geometry.content_rect, gap, inside, size),
                    baseline - font_size * BULLET_ASCENT,
                    size,
                    size,
                );
                self.push(
                    fragment,
                    PaintPhase::Content,
                    rect,
                    coordinate_space,
                    DisplayCommand::ListMarker(ListMarkerPaint { rect, color, shape }),
                );
            }
            ListMarker::Ordered { ordinal, kind } => {
                // Ordered markers are text, so they shape and paint exactly like
                // any other run: only their origin differs from the item's.
                let text = format_list_marker(kind, ordinal);
                let run = self.shaper.shape(
                    &text,
                    font_size,
                    PhysicalPoint {
                        x: 0.0,
                        y: baseline,
                    },
                    color,
                );
                let width = run_advance(&run);
                let origin_x = marker_origin_x(geometry.content_rect, gap, inside, width);
                let run = offset_run(run, origin_x);
                let rect = PhysicalRect::new(
                    origin_x,
                    baseline - font_size * ASCENT_RATIO,
                    width,
                    font_size,
                );
                self.glyphs = self.glyphs.saturating_add(run.glyphs.len());
                self.push(
                    fragment,
                    PaintPhase::Content,
                    rect,
                    coordinate_space,
                    DisplayCommand::GlyphRun(run),
                );
            }
        }
    }

    /// The baseline of the first text fragment in a box's subtree, which is the
    /// first line box's baseline for ordinary flow content.
    fn first_line_baseline(&self, fragment: &Fragment) -> Option<f32> {
        self.first_text_baseline(fragment, 0)
    }

    fn first_text_baseline(&self, fragment: &Fragment, depth: u32) -> Option<f32> {
        if depth > MARKER_BASELINE_DEPTH {
            return None;
        }
        if let FragmentKind::Text(text) = &fragment.kind {
            return Some(text.baseline);
        }
        fragment.children.iter().find_map(|child| {
            self.fragments
                .get(*child)
                .and_then(|child| self.first_text_baseline(child, depth.saturating_add(1)))
        })
    }

    /// Resolves `list-style-type` for a list item, which CSS defines as an
    /// inherited property. Neither it nor `list-style-position` is a registered
    /// property yet, so the computed map only carries a value on elements that
    /// declare one themselves; paint therefore takes the value from the nearest
    /// formatting ancestor that specifies it, which is what inheritance would
    /// produce unless an intermediate element resets it. Registering both in
    /// render-css makes this walk redundant.
    fn list_style_type(&self, fragment: &Fragment) -> Option<ListMarker> {
        let kind = self.inherited_style_value(fragment, "list-style-type", ListStyleType::parse)?;
        let ordinal = self.list_item_ordinal(fragment);
        Some(match kind {
            ListStyleType::None => return None,
            ListStyleType::Bullet(shape) => ListMarker::Bullet(shape),
            ListStyleType::Ordered(kind) => ListMarker::Ordered { ordinal, kind },
        })
    }

    fn list_style_position(&self, fragment: &Fragment) -> ListStylePosition {
        self.inherited_style_value(fragment, "list-style-position", ListStylePosition::parse)
            .unwrap_or(ListStylePosition::Outside)
    }

    /// The one-based position of a list item among the list items that precede
    /// it in the same list, which is the value its marker renders.
    ///
    /// `start`, `reversed` and `value` on `ol`/`li` change the first and
    /// individual ordinals; those attributes are not visible to paint, which
    /// has no DOM, so they are not applied yet.
    fn list_item_ordinal(&self, fragment: &Fragment) -> u32 {
        let Some(node) = self.formatting.get(fragment.formatting_node) else {
            return 1;
        };
        let Some(parent) = self
            .formatting_parent(node.id)
            .and_then(|id| self.formatting.get(id))
        else {
            return 1;
        };
        let mut ordinal = 1;
        for sibling in &parent.children {
            if *sibling == node.id {
                break;
            }
            if self
                .formatting
                .get(*sibling)
                .and_then(|sibling| sibling.style_source)
                .and_then(|source| self.styles.get(&source))
                .is_some_and(is_list_item)
            {
                ordinal += 1;
            }
        }
        ordinal
    }

    /// Nearest specified value of a property that is inherited by CSS but not
    /// registered in the computed-value registry, searched from the run's own
    /// element outwards.
    fn inherited_style_value<T>(
        &self,
        fragment: &Fragment,
        property: &str,
        parse: impl Fn(&str) -> Option<T>,
    ) -> Option<T> {
        let mut node = Some(fragment.formatting_node);
        while let Some(current) = node {
            let style = self
                .formatting
                .get(current)
                .and_then(|node| node.style_source)
                .and_then(|source| self.styles.get(&source));
            if let Some(value) = style
                .and_then(|style| style.get(property))
                .and_then(|value| parse(value.css_text()))
            {
                return Some(value);
            }
            node = self.formatting_parent(current);
        }
        None
    }

    fn formatting_parent(&self, id: FormattingNodeId) -> Option<FormattingNodeId> {
        self.formatting_parents
            .get(id.as_u32() as usize)
            .copied()
            .flatten()
    }

    fn paint_image(
        &mut self,
        fragment: &Fragment,
        geometry: &crate::layout::BoxGeometry,
        style: Option<&ComputedStyle>,
        coordinate_space: PaintCoordinateSpace,
    ) {
        let Some(loaded) = fragment
            .source
            .and_then(|source| self.images.and_then(|images| images.get_for_node(source)))
        else {
            return;
        };
        let content = self.recovered_content_rect(fragment, geometry, style);
        let (width, height) = loaded.image.intrinsic_size();
        if width == 0 || height == 0 || content.size.width <= 0.0 || content.size.height <= 0.0 {
            return;
        }
        let mut destination = Self::object_fit_rect(
            content,
            image_dimension_to_f32(width),
            image_dimension_to_f32(height),
            style
                .and_then(|style| style.typed("object-fit"))
                .and_then(|value| match value {
                    TypedPropertyValue::ObjectFit(value) => Some(*value),
                    _ => None,
                })
                .unwrap_or(ObjectFit::Fill),
        );
        self.apply_object_position(fragment, style, content, &mut destination);
        // CSS Images content is clipped to the content-edge curve of replaced
        // boxes even when overflow is visible. Subtract both border and padding
        // from the outer corner radius; the ordinary rectangular path is kept
        // for the common zero-radius, exact-fill case.
        let radii = normalize_corner_radii(
            inset_corner_radii(
                corner_radii(style, geometry.border_rect()),
                geometry.border.top + geometry.padding.top,
                geometry.border.right + geometry.padding.right,
                geometry.border.bottom + geometry.padding.bottom,
                geometry.border.left + geometry.padding.left,
            ),
            content,
        );
        let clips = destination != content || has_corner_radius(radii);
        if clips {
            self.push(
                fragment,
                PaintPhase::Content,
                content,
                coordinate_space,
                DisplayCommand::PushClip(background_clip_shape(content, radii)),
            );
        }
        self.push(
            fragment,
            PaintPhase::Content,
            destination,
            coordinate_space,
            DisplayCommand::Image(ImagePaint {
                resource: loaded.id,
                destination,
                source: PhysicalRect::new(
                    0.0,
                    0.0,
                    image_dimension_to_f32(width),
                    image_dimension_to_f32(height),
                ),
                interpolate: true,
                content_revision: loaded.content_revision,
            }),
        );
        if clips {
            self.push(
                fragment,
                PaintPhase::Content,
                content,
                coordinate_space,
                DisplayCommand::PopClip,
            );
        }
    }

    fn apply_object_position(
        &self,
        fragment: &Fragment,
        style: Option<&ComputedStyle>,
        content: PhysicalRect,
        destination: &mut PhysicalRect,
    ) {
        let Some(style) = style else {
            return;
        };
        let Some(TypedPropertyValue::ObjectPosition(position)) = style.typed("object-position")
        else {
            return;
        };
        // Preserve the centered path for the common default. Explicit lengths
        // and percentages resolve against *signed* free space, including cover.
        if matches!((&position.0, &position.1), (LengthPercentage::Percentage(x), LengthPercentage::Percentage(y)) if x.to_bits() == 0.5_f32.to_bits() && y.to_bits() == 0.5_f32.to_bits())
        {
            return;
        }
        let resolve = |value, free| {
            resolve_transform_length(
                value,
                free,
                style,
                self.fragments.viewport,
                fragment.source,
                self.dom,
                self.containers,
            )
        };
        destination.origin.x =
            content.origin.x + resolve(&position.0, content.size.width - destination.size.width);
        destination.origin.y =
            content.origin.y + resolve(&position.1, content.size.height - destination.size.height);
    }

    /// Recovers a fragment's content box when layout collapsed a percentage
    /// dimension to zero.
    ///
    /// The block solver measures flow and positioned children against
    /// provisional zero-height containing rects, so percentage sizes in the
    /// `position:relative` + `padding-top` aspect-ratio wrapper pattern used
    /// by media cards (and in any statically wrapped chain below them) can
    /// collapse to a zero-height box before paint. CSS instead resolves those
    /// percentages against a real containing block: the padding box of the
    /// nearest positioned ancestor for absolutely positioned boxes and the
    /// content box of the containing block for in-flow boxes (CSS 2 §10.1).
    /// Paint restores that axis from the enclosing fragments so replaced
    /// content such as decoded card covers is not silently dropped. Only a
    /// bare percentage on the collapsed axis triggers recovery, so explicit
    /// zero sizes and auto-sized boxes keep their laid-out geometry.
    fn recovered_content_rect(
        &self,
        fragment: &Fragment,
        geometry: &crate::layout::BoxGeometry,
        style: Option<&ComputedStyle>,
    ) -> PhysicalRect {
        let mut content = geometry.content_rect;
        if content.size.width > 0.0 && content.size.height > 0.0 {
            return content;
        }
        let positioned = is_positioned(style);
        let mut ancestor = self.parent_box(fragment.id);
        while let Some(parent) = ancestor {
            let FragmentKind::Box(parent_geometry) = &parent.kind else {
                break;
            };
            let containing = if positioned {
                parent_geometry.client_rect(
                    self.fragments
                        .scrollport(parent.id)
                        .map_or_else(Default::default, |port| port.gutter),
                )
            } else {
                parent_geometry.content_rect
            };
            let mut recovered = false;
            if collapses_percentage_size(style, "width")
                && content.size.width <= 0.0
                && containing.size.width > 0.0
            {
                content.origin.x = containing.origin.x;
                content.size.width = containing.size.width;
                recovered = true;
            }
            if collapses_percentage_size(style, "height")
                && content.size.height <= 0.0
                && containing.size.height > 0.0
            {
                content.origin.y = containing.origin.y;
                content.size.height = containing.size.height;
                recovered = true;
            }
            // In-flow boxes take their basis from the containing block, so a
            // single level is enough. Absolutely positioned boxes skip static
            // wrappers until the nearest positioned ancestor (their CSS
            // containing block) is reached.
            if recovered
                || !positioned
                || is_positioned(parent.source.and_then(|source| self.styles.get(&source)))
            {
                break;
            }
            ancestor = self.parent_box(parent.id);
        }
        content
    }

    fn parent_box(&self, fragment_id: FragmentId) -> Option<&Fragment> {
        self.parents
            .get(fragment_id.as_u32() as usize)
            .and_then(|parent| self.fragments.get((*parent)?))
    }

    fn object_fit_rect(
        content: PhysicalRect,
        intrinsic_width: f32,
        intrinsic_height: f32,
        fit: ObjectFit,
    ) -> PhysicalRect {
        let contain_scale =
            (content.size.width / intrinsic_width).min(content.size.height / intrinsic_height);
        let cover_scale =
            (content.size.width / intrinsic_width).max(content.size.height / intrinsic_height);
        let scale = match fit {
            ObjectFit::Fill => return content,
            ObjectFit::Contain => contain_scale,
            ObjectFit::Cover => cover_scale,
            ObjectFit::None => 1.0,
            ObjectFit::ScaleDown => contain_scale.min(1.0),
        };
        let width = intrinsic_width * scale;
        let height = intrinsic_height * scale;
        PhysicalRect::new(
            content.origin.x + (content.size.width - width) / 2.0,
            content.origin.y + (content.size.height - height) / 2.0,
            width,
            height,
        )
    }

    /// Whether a fragment is positioned (so it belongs to a stacking context's
    /// positioned phase) and its own z-index (`auto` reads as 0).
    fn fragment_paint_priority(&mut self, id: FragmentId) -> (bool, bool, i32) {
        let Some(fragment) = self.fragments.get(id) else {
            return (false, false, 0);
        };
        let Some(style) = self.style_for(fragment) else {
            return (false, false, 0);
        };
        let position = style
            .get("position")
            .map_or("static", |value| value.css_text().trim());
        let positioned = !position.eq_ignore_ascii_case("static");
        if !positioned && !self.debug_stacking {
            return (false, false, 0);
        }
        let z_index = style
            .get("z-index")
            .and_then(|value| value.css_text().trim().parse::<i32>().ok())
            .unwrap_or(0);
        // Only fixed/absolute boxes with an explicit positive layer escape to
        // the root. Relative overlays and z-auto panels stay in their parent
        // (Bing's `tob_next` trend rail is an absolutely positioned, huge,
        // z-auto strip that must not float above the wallpaper).
        let hoistable = z_index > 0
            && (position.eq_ignore_ascii_case("fixed")
                || position.eq_ignore_ascii_case("absolute"));
        if self.debug_stacking {
            eprintln!(
                "stacking source={:?} y={} position={position} z={z_index} positioned={positioned} hoistable={hoistable}",
                fragment.source, fragment.rect.origin.y
            );
        }
        (positioned, hoistable, z_index)
    }

    /// Paints the positioned boxes deferred to the root stacking context.
    fn paint_deferred_positioned(&mut self) {
        let mut deferred = std::mem::take(&mut self.deferred_positioned);
        deferred.sort_by_key(|(z_index, sequence, _, _)| (*z_index, *sequence));
        for (_, _, fragment, space) in deferred {
            self.paint_fragment(fragment, space, false);
        }
    }

    /// Whether a fixed positioned box still resolves against the viewport.
    /// An ancestor with containment, a transform, or a filter establishes a
    /// fixed positioning containing block (CSS Position 3 §2.1), in which case
    /// the box scrolls with the document instead of staying viewport-attached.
    fn fixed_is_viewport(&self, source: Option<NodeId>) -> bool {
        fixed_is_viewport(self.dom, self.styles, source)
    }

    /// An empty generated pseudo-element has a real principal CSS box, even
    /// though layout deliberately gives it no DOM node. Do not confuse that
    /// box with an anonymous line wrapper that merely borrows its style.
    fn owns_principal_box(&self, fragment: &Fragment) -> bool {
        matches!(fragment.kind, FragmentKind::Box(_))
            && (fragment.source.is_some()
                || self
                    .formatting
                    .get(fragment.formatting_node)
                    .is_some_and(|node| {
                        node.style_source
                            .is_some_and(crate::css::pseudo::is_generated_style_source)
                            && matches!(
                                node.kind,
                                FormattingNodeKind::BlockContainer { .. }
                                    | FormattingNodeKind::AtomicInline { .. }
                            )
                    }))
    }

    fn grouped_by_parent(&self, fragment: &Fragment) -> bool {
        let Some(source) = self
            .formatting
            .get(fragment.formatting_node)
            .and_then(|node| node.style_source)
        else {
            return false;
        };
        let mut parent = self.parent_box(fragment.id);
        while let Some(ancestor) = parent {
            if let Some(owner) = ancestor.source {
                return owner == source;
            }
            if self.owns_principal_box(ancestor) {
                return self
                    .formatting
                    .get(ancestor.formatting_node)
                    .and_then(|node| node.style_source)
                    == Some(source);
            }
            parent = self.parent_box(ancestor.id);
        }
        false
    }

    fn style_for(&mut self, fragment: &Fragment) -> Option<&'a ComputedStyle> {
        let formatting = self.formatting;
        let styles = self.styles;
        let source = formatting
            .get(fragment.formatting_node)
            .and_then(|node| node.style_source);
        let style = source.and_then(|source| styles.get(&source));
        if source.is_some() && style.is_none() {
            self.diagnostics.push(DisplayListDiagnostic {
                node: source,
                code: DisplayListDiagnosticCode::MissingStyle,
                message: "fragment style source has no computed style".to_owned(),
            });
        }
        style
    }

    fn push(
        &mut self,
        fragment: &Fragment,
        phase: PaintPhase,
        bounds: PhysicalRect,
        coordinate_space: PaintCoordinateSpace,
        command: DisplayCommand,
    ) {
        if self.items.len() >= self.options.limits.max_items {
            if !self.limit_reported {
                self.limit_reported = true;
                self.diagnostics.push(DisplayListDiagnostic {
                    node: fragment.source,
                    code: DisplayListDiagnosticCode::ItemLimit,
                    message: "display-list item limit exceeded".to_owned(),
                });
            }
            return;
        }
        let ordinal = self.ordinals.entry((fragment.source, phase)).or_default();
        let id = DisplayItemId {
            source: fragment.source,
            fragment_hint: fragment.id.as_u32(),
            phase,
            ordinal: *ordinal,
        };
        *ordinal = ordinal.saturating_add(1);
        self.items.push(DisplayItem {
            id,
            fragment: fragment.id,
            source: fragment.source,
            bounds,
            coordinate_space,
            command,
        });
    }
}

fn overflow_clip_shape(
    geometry: &crate::layout::BoxGeometry,
    style: &ComputedStyle,
    overflow_propagated: bool,
    gutter: crate::layout::EdgeSizes,
    paint_clip: Option<PhysicalRect>,
) -> Option<ClipShape> {
    let clips_x = matches!(
        style.typed("overflow-x"),
        Some(TypedPropertyValue::Overflow(value))
            if !matches!(value, Overflow::Visible)
    );
    let clips_y = matches!(
        style.typed("overflow-y"),
        Some(TypedPropertyValue::Overflow(value))
            if !matches!(value, Overflow::Visible)
    );
    if (!overflow_propagated && (clips_x || clips_y)) || has_paint_containment(Some(style)) {
        let rect = paint_clip.unwrap_or_else(|| geometry.client_rect(gutter));
        let border = geometry.border_rect();
        let radii = if paint_clip.is_some() {
            let radii = super::raster::normalize_radii(corner_radii(Some(style), border), border);
            let top = border.origin.y - rect.origin.y;
            let right = rect.right() - border.right();
            let bottom = rect.bottom() - border.bottom();
            let left = border.origin.x - rect.origin.x;
            CornerRadii {
                top_left: outset_adjusted_radius(border.size, radii.top_left, top.min(left)),
                top_right: outset_adjusted_radius(border.size, radii.top_right, top.min(right)),
                bottom_right: outset_adjusted_radius(
                    border.size,
                    radii.bottom_right,
                    bottom.min(right),
                ),
                bottom_left: outset_adjusted_radius(
                    border.size,
                    radii.bottom_left,
                    bottom.min(left),
                ),
            }
        } else {
            // Preserve the existing ordinary clip arithmetic exactly.
            inset_corner_radii(
                corner_radii(Some(style), border),
                geometry.border.top + gutter.top,
                geometry.border.right + gutter.right,
                geometry.border.bottom + gutter.bottom,
                geometry.border.left + gutter.left,
            )
        };
        Some(if has_corner_radius(radii) {
            ClipShape::RoundedRect { rect, radii }
        } else {
            ClipShape::Rect(rect)
        })
    } else {
        None
    }
}

/// Parse the CSS `clip-path` basic-shape subset.
///
/// Percentages resolve against the element's border box. `url()` references
/// and `path()` are left for the SVG clipPath resolver; the common `inset()`,
/// `circle()`, `ellipse()` and `polygon()` forms are handled here.
fn css_filter(
    style: Option<&ComputedStyle>,
    font_size: f32,
    viewport: PhysicalSize,
    current_color: Color,
) -> Option<FilterEffect> {
    let text = style?.get("filter")?.css_text();
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut operations = Vec::new();
    for (name, argument) in filter_functions(trimmed) {
        match name.as_str() {
            "blur" => {
                let radius = resolve_clip_length(argument, 0.0, font_size, viewport)?;
                operations.push(FilterOperation::Blur(radius.max(0.0)));
            }
            "brightness" => operations.push(FilterOperation::Brightness(
                parse_filter_amount(argument, 1.0)?.max(0.0),
            )),
            "grayscale" => operations.push(FilterOperation::Grayscale(
                parse_filter_amount(argument, 1.0)?.clamp(0.0, 1.0),
            )),
            "invert" => operations.push(FilterOperation::Invert(
                parse_filter_amount(argument, 1.0)?.clamp(0.0, 1.0),
            )),
            "saturate" => operations.push(FilterOperation::Saturate(
                parse_filter_amount(argument, 1.0)?.max(0.0),
            )),
            "drop-shadow" => {
                operations.push(parse_drop_shadow(
                    argument,
                    font_size,
                    viewport,
                    current_color,
                )?);
            }
            _ => {}
        }
    }
    (!operations.is_empty()).then_some(FilterEffect { operations })
}

/// Split a filter list into `(name, argument)` pairs, respecting nested
/// parentheses and quoted strings so colour functions stay in one argument.
fn filter_functions(value: &str) -> Vec<(String, &str)> {
    let mut functions = Vec::new();
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && !bytes[index].is_ascii_alphabetic() {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'-')
        {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let name = value[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index] != b'(' {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        index += 1;
        let argument_start = index;
        let mut depth = 1_u32;
        let mut quote = None;
        while index < bytes.len() {
            let character = bytes[index] as char;
            match (quote, character) {
                (Some(expected), character) if character == expected => quote = None,
                (None, '\'' | '"') => quote = Some(character),
                (None, '(') => depth += 1,
                (None, ')') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            index += 1;
        }
        if depth != 0 {
            break;
        }
        functions.push((name, value[argument_start..index].trim()));
        index += 1;
    }
    functions
}

fn parse_filter_amount(value: &str, default: f32) -> Option<f32> {
    let value = value.trim();
    if value.is_empty() {
        return Some(default);
    }
    if let Some(percent) = value.strip_suffix('%') {
        return percent
            .trim()
            .parse::<f32>()
            .ok()
            .map(|value| value / 100.0);
    }
    value.parse::<f32>().ok().filter(|value| value.is_finite())
}

fn parse_drop_shadow(
    value: &str,
    font_size: f32,
    viewport: PhysicalSize,
    current_color: Color,
) -> Option<FilterOperation> {
    let mut lengths = Vec::new();
    let mut color = current_color;
    for token in clip_components(value) {
        if let Some(Ok(TypedPropertyValue::Color(parsed))) = parse_typed_property("color", token) {
            color = SystemPalette::default().resolve(parsed, current_color);
        } else {
            let length = resolve_clip_length(token, 0.0, font_size, viewport)?;
            lengths.push(length);
        }
    }
    let (Some(offset_x), Some(offset_y)) = (lengths.first().copied(), lengths.get(1).copied())
    else {
        return None;
    };
    Some(FilterOperation::DropShadow {
        offset_x,
        offset_y,
        blur: lengths.get(2).copied().unwrap_or(0.0).max(0.0),
        color,
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "one CSS mask source needs style, geometry, palette, viewport and image lookup"
)]
fn css_mask_image(
    style: Option<&ComputedStyle>,
    rect: PhysicalRect,
    palette: SystemPalette,
    current_color: Color,
    font_size: f32,
    viewport: PhysicalSize,
    images: Option<&ImageResources>,
    node: Option<NodeId>,
) -> Option<MaskLayer> {
    let style = style?;
    let text = style.get("mask-image")?.css_text();
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let (intrinsic_width, intrinsic_height, make_image) = if lower.starts_with("linear-gradient(")
        || lower.starts_with("repeating-linear-gradient(")
    {
        (
            rect.size.width,
            rect.size.height,
            MaskImageFactory::Linear(trimmed.to_owned()),
        )
    } else if lower.starts_with("radial-gradient(")
        || lower.starts_with("repeating-radial-gradient(")
    {
        (
            rect.size.width,
            rect.size.height,
            MaskImageFactory::Radial(trimmed.to_owned()),
        )
    } else if lower.starts_with("conic-gradient(") || lower.starts_with("repeating-conic-gradient(")
    {
        (
            rect.size.width,
            rect.size.height,
            MaskImageFactory::Conic(trimmed.to_owned()),
        )
    } else if lower.starts_with("url(") {
        let loaded = images
            .zip(node)
            .and_then(|(images, node)| images.get_css_mask(node, trimmed))?;
        let (width, height) = loaded.image.intrinsic_size();
        if width == 0 || height == 0 {
            return None;
        }
        (
            u32_to_f32_mask(width),
            u32_to_f32_mask(height),
            MaskImageFactory::Raster(loaded.id),
        )
    } else {
        return None;
    };

    let preserve_ratio = matches!(make_image, MaskImageFactory::Raster(_));
    let (tile_width, tile_height) = mask_tile_size(
        style,
        rect,
        intrinsic_width,
        intrinsic_height,
        preserve_ratio,
        font_size,
        viewport,
    );
    if tile_width <= 0.0 || tile_height <= 0.0 {
        return None;
    }
    let (position_x, position_y) =
        mask_position(style, rect, tile_width, tile_height, font_size, viewport);
    let tile = PhysicalRect::new(
        rect.origin.x + position_x,
        rect.origin.y + position_y,
        tile_width,
        tile_height,
    );
    let (repeat_x, repeat_y) = mask_repeat(style);
    let image = finish_mask_image(
        make_image,
        tile,
        palette,
        current_color,
        font_size,
        viewport,
    )?;
    Some(MaskLayer {
        image,
        tile,
        clip: rect,
        repeat_x,
        repeat_y,
    })
}

fn finish_mask_image(
    make_image: MaskImageFactory,
    tile: PhysicalRect,
    palette: SystemPalette,
    current_color: Color,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<MaskImage> {
    Some(match make_image {
        MaskImageFactory::Linear(value) => MaskImage::Linear(parse_linear_gradient(
            &value,
            tile,
            palette,
            current_color,
            font_size,
            viewport,
        )?),
        MaskImageFactory::Radial(value) => MaskImage::Radial(parse_radial_gradient(
            &value,
            tile,
            palette,
            current_color,
            font_size,
            viewport,
        )?),
        MaskImageFactory::Conic(value) => MaskImage::Conic(parse_conic_gradient(
            &value,
            tile,
            palette,
            current_color,
            font_size,
            viewport,
        )?),
        MaskImageFactory::Raster(resource) => MaskImage::Raster {
            resource,
            destination: tile,
        },
    })
}

enum MaskImageFactory {
    Linear(String),
    Radial(String),
    Conic(String),
    Raster(ImageResourceId),
}

#[allow(
    clippy::cast_precision_loss,
    reason = "decoded mask dimensions are bounded by image limits"
)]
fn u32_to_f32_mask(value: u32) -> f32 {
    value as f32
}

fn mask_tile_size(
    style: &ComputedStyle,
    rect: PhysicalRect,
    intrinsic_width: f32,
    intrinsic_height: f32,
    preserve_ratio: bool,
    font_size: f32,
    viewport: PhysicalSize,
) -> (f32, f32) {
    let size = style
        .get("mask-size")
        .map_or_else(|| "auto".to_owned(), |value| value.css_text().to_owned());
    let size = size.trim();
    if size.eq_ignore_ascii_case("cover") || size.eq_ignore_ascii_case("contain") {
        let scale_x = rect.size.width / intrinsic_width;
        let scale_y = rect.size.height / intrinsic_height;
        let scale = if size.eq_ignore_ascii_case("cover") {
            scale_x.max(scale_y)
        } else {
            scale_x.min(scale_y)
        };
        return (intrinsic_width * scale, intrinsic_height * scale);
    }
    let tokens = clip_components(size);
    let resolve = |index: usize, basis: f32, fallback: f32| -> f32 {
        let Some(value) = tokens.get(index) else {
            return fallback;
        };
        if value.eq_ignore_ascii_case("auto") {
            fallback
        } else {
            resolve_clip_length(value, basis, font_size, viewport).unwrap_or(fallback)
        }
    };
    let width = resolve(0, rect.size.width, intrinsic_width);
    let height = if tokens.len() > 1 {
        resolve(1, rect.size.height, intrinsic_height)
    } else if preserve_ratio && intrinsic_width > 0.0 {
        // One explicit size on a raster preserves the image's own ratio; a
        // gradient has no intrinsic ratio, so its height stays the area height.
        width * intrinsic_height / intrinsic_width
    } else {
        intrinsic_height
    };
    (width, height)
}

fn mask_position(
    style: &ComputedStyle,
    rect: PhysicalRect,
    tile_width: f32,
    tile_height: f32,
    font_size: f32,
    viewport: PhysicalSize,
) -> (f32, f32) {
    let text = style
        .get("mask-position")
        .map_or_else(|| "0% 0%".to_owned(), |value| value.css_text().to_owned());
    let tokens = clip_components(text.trim());
    let available_x = rect.size.width - tile_width;
    let available_y = rect.size.height - tile_height;
    let resolve = |token: &str, basis: f32, available: f32| -> f32 {
        match token.to_ascii_lowercase().as_str() {
            "left" | "top" => 0.0,
            "right" | "bottom" => available,
            "center" => available / 2.0,
            _ => {
                if let Some(percent) = token.trim().strip_suffix('%') {
                    percent
                        .trim()
                        .parse::<f32>()
                        .map_or(0.0, |value| value / 100.0 * available)
                } else {
                    resolve_clip_length(token, basis, font_size, viewport).unwrap_or(0.0)
                }
            }
        }
    };
    match tokens.as_slice() {
        [] => (0.0, 0.0),
        [single] => {
            if matches!(single.to_ascii_lowercase().as_str(), "top" | "bottom") {
                (
                    available_x / 2.0,
                    resolve(single, rect.size.height, available_y),
                )
            } else {
                (
                    resolve(single, rect.size.width, available_x),
                    available_y / 2.0,
                )
            }
        }
        [first, second, ..] => {
            if matches!(first.to_ascii_lowercase().as_str(), "top" | "bottom") {
                (
                    resolve(second, rect.size.width, available_x),
                    resolve(first, rect.size.height, available_y),
                )
            } else {
                (
                    resolve(first, rect.size.width, available_x),
                    resolve(second, rect.size.height, available_y),
                )
            }
        }
    }
}

fn mask_repeat(style: &ComputedStyle) -> (bool, bool) {
    let repeat = style
        .get("mask-repeat")
        .map_or_else(|| "repeat".to_owned(), |value| value.css_text().to_owned());
    let first = repeat
        .split_whitespace()
        .next()
        .unwrap_or("repeat")
        .to_ascii_lowercase();
    match first.as_str() {
        "no-repeat" => (false, false),
        "repeat-x" => (true, false),
        "repeat-y" => (false, true),
        _ => (true, true),
    }
}

fn clip_path_shape(
    style: Option<&ComputedStyle>,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
    resolver: Option<&dyn ClipPathResolver>,
    node: Option<NodeId>,
) -> Option<ClipShape> {
    let text = style?.get("clip-path")?.css_text();
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    let open = trimmed.find('(')?;
    let close = trimmed.rfind(')')?;
    if close <= open {
        return None;
    }
    let name = trimmed[..open].trim().to_ascii_lowercase();
    let inner = trimmed[open + 1..close].trim();
    match name.as_str() {
        "inset" => parse_inset_clip(inner, rect, font_size, viewport),
        "circle" => parse_circle_clip(inner, rect, font_size, viewport),
        "ellipse" => parse_ellipse_clip(inner, rect, font_size, viewport),
        "polygon" => Some(parse_polygon_clip(inner, rect, font_size, viewport)),
        "path" => parse_path_clip(inner, rect),
        "url" => {
            let resolver = resolver?;
            let node = node?;
            let id = inner
                .trim()
                .trim_matches(|character| character == '\"' || character == '\'')
                .trim_start_matches('#');
            resolver.resolve_clip_path(node, rect, id)
        }
        _ => None,
    }
}

fn clip_reference_rect(
    style: Option<&ComputedStyle>,
    geometry: Option<&crate::layout::BoxGeometry>,
    fallback: PhysicalRect,
) -> PhysicalRect {
    let Some(text) = style.and_then(|style| style.get("clip-path")) else {
        return fallback;
    };
    let keyword = text
        .css_text()
        .split_whitespace()
        .last()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some(geometry) = geometry else {
        return fallback;
    };
    match keyword.as_str() {
        "margin-box" => geometry.margin_rect(),
        "padding-box" => geometry.padding_rect(),
        "content-box" => geometry.content_rect,
        _ => fallback,
    }
}

fn parse_path_clip(inner: &str, rect: PhysicalRect) -> Option<ClipShape> {
    let (fill_rule, data) = if let Some(rest) = inner.strip_prefix("evenodd") {
        (ClipFillRule::EvenOdd, rest.trim_start_matches(',').trim())
    } else if let Some(rest) = inner.strip_prefix("nonzero") {
        (ClipFillRule::NonZero, rest.trim_start_matches(',').trim())
    } else {
        (ClipFillRule::NonZero, inner)
    };
    let data = data
        .trim()
        .trim_matches(|character| character == '\"' || character == '\'');
    let mut contours = parse_css_path_contours(data).into_iter();
    let points = contours.next()?;
    Some(ClipShape::polygon(
        points.into_iter().map(|(x, y)| PhysicalPoint {
            x: rect.origin.x + x,
            y: rect.origin.y + y,
        }),
        fill_rule,
    ))
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "clip-path lengths are device pixels, which are f32"
)]
fn resolve_clip_length(
    text: &str,
    basis: f32,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<f32> {
    let context = LengthContext {
        percentage_base: Some(f64::from(basis)),
        em_base: f64::from(font_size),
        rem_base: 16.0,
        viewport_width: f64::from(viewport.width),
        viewport_height: f64::from(viewport.height),
        ..LengthContext::default()
    };
    resolve_length_expr(text, &context)
        .ok()
        .map(|value| value as f32)
}

/// Split clip-path arguments at top-level whitespace or commas, keeping
/// `calc(...)` and `var(...)` expressions intact.
fn clip_components(text: &str) -> Vec<&str> {
    let mut components = Vec::new();
    let mut depth = 0_i32;
    let mut start = None;
    for (index, character) in text.char_indices() {
        match character {
            '(' => {
                depth += 1;
                start.get_or_insert(index);
            }
            ')' => {
                depth = (depth - 1).max(0);
            }
            _ if depth == 0 && (character.is_whitespace() || character == ',') => {
                if let Some(start) = start.take() {
                    components.push(&text[start..index]);
                }
            }
            _ => {
                start.get_or_insert(index);
            }
        }
    }
    if let Some(start) = start {
        components.push(&text[start..]);
    }
    components
}

fn split_at_clause(text: &str) -> (&str, &str) {
    let lower = text.to_ascii_lowercase();
    match lower.find(" at ") {
        Some(index) => (&text[..index], &text[index + 4..]),
        None => (text, ""),
    }
}

fn parse_center(
    text: &str,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
) -> PhysicalPoint {
    let mut parts = clip_components(text).into_iter();
    let x = parts
        .next()
        .and_then(|value| resolve_clip_length(value, rect.size.width, font_size, viewport))
        .unwrap_or(rect.size.width / 2.0);
    let y = parts
        .next()
        .and_then(|value| resolve_clip_length(value, rect.size.height, font_size, viewport))
        .unwrap_or(rect.size.height / 2.0);
    PhysicalPoint {
        x: rect.origin.x + x,
        y: rect.origin.y + y,
    }
}

fn parse_inset_clip(
    text: &str,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<ClipShape> {
    let lower = text.to_ascii_lowercase();
    let (outer, round) = match lower.find(" round ") {
        Some(index) => (&text[..index], Some(&text[index + 7..])),
        None => (text, None),
    };
    let parts = clip_components(outer);
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let resolve = |index: usize, basis: f32, fallback: &str| {
        resolve_clip_length(
            parts.get(index).copied().unwrap_or(fallback),
            basis,
            font_size,
            viewport,
        )
        .unwrap_or(0.0)
    };
    let top = resolve(0, rect.size.height, "0");
    let right = resolve(1, rect.size.width, parts[0]);
    let bottom = resolve(2, rect.size.height, parts[0]);
    let left = resolve(
        3,
        rect.size.width,
        parts.get(1).copied().unwrap_or(parts[0]),
    );
    let x = rect.origin.x + left;
    let y = rect.origin.y + top;
    let width = (rect.size.width - left - right).max(0.0);
    let height = (rect.size.height - top - bottom).max(0.0);
    if let Some(round) = round {
        let values: Vec<f32> = round
            .split_whitespace()
            .filter_map(|value| resolve_clip_length(value, width.min(height), font_size, viewport))
            .collect();
        let radii = match values.as_slice() {
            [all] => CornerRadii {
                top_left: *all,
                top_right: *all,
                bottom_right: *all,
                bottom_left: *all,
            },
            [first, second] => CornerRadii {
                top_left: *first,
                top_right: *second,
                bottom_right: *first,
                bottom_left: *second,
            },
            [first, second, third] => CornerRadii {
                top_left: *first,
                top_right: *second,
                bottom_right: *third,
                bottom_left: *second,
            },
            [first, second, third, fourth, ..] => CornerRadii {
                top_left: *first,
                top_right: *second,
                bottom_right: *third,
                bottom_left: *fourth,
            },
            [] => CornerRadii::default(),
        };
        if radii.top_left > 0.0
            || radii.top_right > 0.0
            || radii.bottom_right > 0.0
            || radii.bottom_left > 0.0
        {
            return Some(ClipShape::RoundedRect {
                rect: PhysicalRect::new(x, y, width, height),
                radii,
            });
        }
    }
    Some(ClipShape::Rect(PhysicalRect::new(x, y, width, height)))
}

fn parse_circle_clip(
    text: &str,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<ClipShape> {
    let (radius_text, center_text) = split_at_clause(text);
    let center = if center_text.is_empty() {
        PhysicalPoint {
            x: rect.origin.x + rect.size.width / 2.0,
            y: rect.origin.y + rect.size.height / 2.0,
        }
    } else {
        parse_center(center_text, rect, font_size, viewport)
    };
    let radius = if radius_text.trim().is_empty()
        || radius_text.trim().eq_ignore_ascii_case("closest-side")
    {
        rect.size.width.min(rect.size.height) / 2.0
    } else {
        resolve_clip_length(
            radius_text.trim(),
            rect.size.width.min(rect.size.height),
            font_size,
            viewport,
        )?
    };
    Some(ClipShape::Circle { center, radius })
}

fn parse_ellipse_clip(
    text: &str,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<ClipShape> {
    let (radii_text, center_text) = split_at_clause(text);
    let mut parts = clip_components(radii_text).into_iter();
    let rx = parts
        .next()
        .and_then(|value| resolve_clip_length(value, rect.size.width, font_size, viewport))?;
    let ry = parts
        .next()
        .and_then(|value| resolve_clip_length(value, rect.size.height, font_size, viewport))?;
    let center = if center_text.is_empty() {
        PhysicalPoint {
            x: rect.origin.x + rect.size.width / 2.0,
            y: rect.origin.y + rect.size.height / 2.0,
        }
    } else {
        parse_center(center_text, rect, font_size, viewport)
    };
    Some(ClipShape::Ellipse {
        center,
        radii: PhysicalSize {
            width: rx,
            height: ry,
        },
    })
}

fn parse_polygon_clip(
    text: &str,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
) -> ClipShape {
    let mut tokens = clip_components(text);
    let mut fill_rule = ClipFillRule::NonZero;
    if let Some(first) = tokens.first() {
        if first.eq_ignore_ascii_case("evenodd") {
            fill_rule = ClipFillRule::EvenOdd;
            tokens.remove(0);
        } else if first.eq_ignore_ascii_case("nonzero") {
            tokens.remove(0);
        }
    }
    let mut points = [PhysicalPoint { x: 0.0, y: 0.0 }; MAX_CLIP_POLYGON_POINTS];
    let mut count = 0_usize;
    for pair in tokens.chunks(2) {
        if pair.len() < 2 || count >= MAX_CLIP_POLYGON_POINTS {
            break;
        }
        let Some(x) = resolve_clip_length(pair[0], rect.size.width, font_size, viewport) else {
            continue;
        };
        let Some(y) = resolve_clip_length(pair[1], rect.size.height, font_size, viewport) else {
            continue;
        };
        points[count] = PhysicalPoint {
            x: rect.origin.x + x,
            y: rect.origin.y + y,
        };
        count += 1;
    }
    ClipShape::Polygon {
        points,
        count: u8::try_from(count).unwrap_or(0),
        fill_rule,
    }
}

fn clip_shape_rect(shape: ClipShape) -> PhysicalRect {
    match shape {
        ClipShape::Rect(rect) | ClipShape::RoundedRect { rect, .. } => rect,
        ClipShape::Circle { center, radius } => PhysicalRect::new(
            center.x - radius,
            center.y - radius,
            radius * 2.0,
            radius * 2.0,
        ),
        ClipShape::Ellipse { center, radii } => PhysicalRect::new(
            center.x - radii.width,
            center.y - radii.height,
            radii.width * 2.0,
            radii.height * 2.0,
        ),
        ClipShape::Polygon { points, count, .. } => {
            let count = usize::from(count);
            if count == 0 {
                PhysicalRect::new(0.0, 0.0, 0.0, 0.0)
            } else {
                let mut minimum = points[0];
                let mut maximum = points[0];
                for point in &points[1..count] {
                    minimum.x = minimum.x.min(point.x);
                    minimum.y = minimum.y.min(point.y);
                    maximum.x = maximum.x.max(point.x);
                    maximum.y = maximum.y.max(point.y);
                }
                PhysicalRect::new(
                    minimum.x,
                    minimum.y,
                    maximum.x - minimum.x,
                    maximum.y - minimum.y,
                )
            }
        }
    }
}

/// Whether the computed size is a bare percentage, the only basis the layout
/// solver can collapse to zero while measuring children.
fn collapses_percentage_size(style: Option<&ComputedStyle>, property: &str) -> bool {
    matches!(
        style.and_then(|style| style.typed(property)),
        Some(TypedPropertyValue::Size(Size::LengthPercentage(
            LengthPercentage::Percentage(_),
        )))
    )
}

fn is_positioned(style: Option<&ComputedStyle>) -> bool {
    matches!(
        style.and_then(|style| style.typed("position")),
        Some(TypedPropertyValue::Position(
            Position::Absolute | Position::Fixed
        ))
    )
}

fn has_corner_radius(radii: CornerRadii) -> bool {
    radii.top_left > 0.0
        || radii.top_right > 0.0
        || radii.bottom_right > 0.0
        || radii.bottom_left > 0.0
}

fn background_clip_shape(rect: PhysicalRect, radii: CornerRadii) -> ClipShape {
    if has_corner_radius(radii) {
        ClipShape::RoundedRect { rect, radii }
    } else {
        ClipShape::Rect(rect)
    }
}

/// Adjust a circular corner radius when extending or contracting a box edge.
/// The CSS Backgrounds and Borders corner-shaping rule preserves sharp corners
/// and interpolates small radii rather than treating every outset as a circle.
pub(super) fn outset_adjusted_radius(edge: PhysicalSize, radius: f32, outset: f32) -> f32 {
    if outset <= 0.0 {
        return (radius + outset).max(0.0);
    }
    if radius <= 0.0 {
        return 0.0;
    }
    let coverage = if edge.width > 0.0 && edge.height > 0.0 {
        2.0 * (radius / edge.width).min(radius / edge.height)
    } else {
        0.0
    };
    if radius > outset || coverage >= 1.0 {
        return radius + outset;
    }
    radius + outset * (1.0 - (1.0 - radius / outset).powi(3) * (1.0 - coverage.powi(3)))
}

fn inset_corner_radii(
    radii: CornerRadii,
    top: f32,
    right: f32,
    bottom: f32,
    left: f32,
) -> CornerRadii {
    CornerRadii {
        top_left: (radii.top_left - top.max(left)).max(0.0),
        top_right: (radii.top_right - top.max(right)).max(0.0),
        bottom_right: (radii.bottom_right - bottom.max(right)).max(0.0),
        bottom_left: (radii.bottom_left - bottom.max(left)).max(0.0),
    }
}

fn corner_radii(style: Option<&ComputedStyle>, rect: PhysicalRect) -> CornerRadii {
    let mut radii = style
        .and_then(|style| style.get("border-radius"))
        .and_then(|value| parse_corner_radii(value.css_text(), rect))
        .unwrap_or_default();
    for (property, slot) in [
        ("border-top-left-radius", &mut radii.top_left),
        ("border-top-right-radius", &mut radii.top_right),
        ("border-bottom-right-radius", &mut radii.bottom_right),
        ("border-bottom-left-radius", &mut radii.bottom_left),
    ] {
        if let Some(value) = style
            .and_then(|style| style.get(property))
            .and_then(|value| {
                parse_radius_value(
                    value.css_text().split_ascii_whitespace().next()?,
                    rect.size.width,
                )
            })
        {
            *slot = value;
        }
    }
    normalize_corner_radii(radii, rect)
}

fn parse_corner_radii(value: &str, rect: PhysicalRect) -> Option<CornerRadii> {
    let (horizontal, vertical) = value
        .split_once('/')
        .map_or((value, None), |(a, b)| (a, Some(b)));
    let horizontal = parse_radius_list(horizontal, rect.size.width)?;
    let vertical = match vertical {
        Some(value) => parse_radius_list(value, rect.size.height)?,
        None => horizontal,
    };
    Some(CornerRadii {
        top_left: f32::midpoint(horizontal[0], vertical[0]),
        top_right: f32::midpoint(horizontal[1], vertical[1]),
        bottom_right: f32::midpoint(horizontal[2], vertical[2]),
        bottom_left: f32::midpoint(horizontal[3], vertical[3]),
    })
}

fn parse_radius_list(value: &str, basis: f32) -> Option<[f32; 4]> {
    let values = value
        .split_ascii_whitespace()
        .filter_map(|value| parse_radius_value(value, basis))
        .collect::<Vec<_>>();
    let [first, second, third, fourth] = match values.as_slice() {
        [first] => [*first, *first, *first, *first],
        [first, second] => [*first, *second, *first, *second],
        [first, second, third] => [*first, *second, *third, *second],
        [first, second, third, fourth] => [*first, *second, *third, *fourth],
        _ => return None,
    };
    Some([first, second, third, fourth])
}

fn parse_radius_value(value: &str, basis: f32) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();
    if let Some(value) = value.strip_suffix('%') {
        return value
            .trim()
            .parse::<f32>()
            .ok()
            .map(|value| (value / 100.0 * basis).max(0.0));
    }
    value
        .strip_suffix("px")
        .unwrap_or(&value)
        .trim()
        .parse::<f32>()
        .ok()
        .map(|value| value.max(0.0))
}

fn normalize_corner_radii(mut radii: CornerRadii, rect: PhysicalRect) -> CornerRadii {
    let mut scale = 1.0_f32;
    for (sum, available) in [
        (radii.top_left + radii.top_right, rect.size.width),
        (radii.bottom_left + radii.bottom_right, rect.size.width),
        (radii.top_left + radii.bottom_left, rect.size.height),
        (radii.top_right + radii.bottom_right, rect.size.height),
    ] {
        if sum > available && sum > 0.0 {
            scale = scale.min(available / sum);
        }
    }
    radii.top_left *= scale;
    radii.top_right *= scale;
    radii.bottom_right *= scale;
    radii.bottom_left *= scale;
    let max_radius = (rect.size.width.min(rect.size.height) / 2.0).max(0.0);
    radii.top_left = radii.top_left.min(max_radius);
    radii.top_right = radii.top_right.min(max_radius);
    radii.bottom_right = radii.bottom_right.min(max_radius);
    radii.bottom_left = radii.bottom_left.min(max_radius);
    radii
}

fn box_shadows(
    style: Option<&ComputedStyle>,
    rect: PhysicalRect,
    radii: CornerRadii,
    current_color: Color,
    palette: SystemPalette,
) -> Vec<BoxShadowPaint> {
    let Some(value) = style.and_then(|style| style.get("box-shadow")) else {
        return Vec::new();
    };
    split_gradient_arguments(value.css_text())
        .into_iter()
        .filter_map(|shadow| parse_box_shadow(shadow, rect, radii, current_color, palette))
        .collect()
}

fn parse_box_shadow(
    value: &str,
    rect: PhysicalRect,
    radii: CornerRadii,
    current_color: Color,
    palette: SystemPalette,
) -> Option<BoxShadowPaint> {
    if value.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut inset = false;
    let mut color = None;
    let mut lengths = Vec::new();
    for token in split_css_whitespace(value) {
        if token.eq_ignore_ascii_case("inset") {
            inset = true;
        } else if color.is_none()
            && let Some(Ok(TypedPropertyValue::Color(value))) = parse_typed_property("color", token)
        {
            color = Some(palette.resolve(value, current_color));
        } else if let Some(length) = parse_shadow_length(token) {
            lengths.push(length);
        }
    }
    if lengths.len() < 2 {
        return None;
    }
    Some(BoxShadowPaint {
        rect,
        offset: PhysicalPoint {
            x: lengths[0],
            y: lengths[1],
        },
        blur_radius: lengths.get(2).copied().unwrap_or(0.0),
        spread_radius: lengths.get(3).copied().unwrap_or(0.0),
        color: color.unwrap_or(current_color),
        inset,
        radii,
    })
}

fn split_css_whitespace(value: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = None;
    let mut depth = 0_u32;
    for (index, character) in value.char_indices() {
        match character {
            '(' => depth = depth.saturating_add(1),
            ')' => depth = depth.saturating_sub(1),
            character if character.is_whitespace() && depth == 0 => {
                if let Some(start) = start.take() {
                    tokens.push(value[start..index].trim());
                }
            }
            _ if start.is_none() => start = Some(index),
            _ => {}
        }
    }
    if let Some(start) = start {
        tokens.push(value[start..].trim());
    }
    tokens
}

fn parse_shadow_length(value: &str) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();
    value
        .strip_suffix("px")
        .unwrap_or(&value)
        .parse::<f32>()
        .ok()
        .filter(|value| value.is_finite())
}

pub(super) fn shadow_bounds(shadow: &BoxShadowPaint) -> PhysicalRect {
    if shadow.inset {
        return shadow.rect;
    }
    let expansion = shadow.blur_radius.max(0.0) + shadow.spread_radius.max(0.0);
    PhysicalRect::new(
        shadow.rect.origin.x + shadow.offset.x - expansion,
        shadow.rect.origin.y + shadow.offset.y - expansion,
        shadow.rect.size.width + expansion * 2.0,
        shadow.rect.size.height + expansion * 2.0,
    )
}

/// A gradient layer resolved for `background-image`.
enum BackgroundGradient {
    Linear(LinearGradient),
    Radial(RadialGradient),
    Conic(ConicGradient),
}

impl BackgroundGradient {
    const fn rect(&self) -> PhysicalRect {
        match self {
            Self::Linear(gradient) => gradient.rect,
            Self::Radial(gradient) => gradient.rect,
            Self::Conic(gradient) => gradient.rect,
        }
    }

    fn into_command(self) -> DisplayCommand {
        match self {
            Self::Linear(gradient) => DisplayCommand::LinearGradient(gradient),
            Self::Radial(gradient) => DisplayCommand::RadialGradient(gradient),
            Self::Conic(gradient) => DisplayCommand::ConicGradient(gradient),
        }
    }
}

fn parse_background_gradient(
    value: &str,
    rect: PhysicalRect,
    palette: SystemPalette,
    current_color: Color,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<BackgroundGradient> {
    let lower = value.trim().to_ascii_lowercase();
    if lower.starts_with("linear-gradient(") || lower.starts_with("repeating-linear-gradient(") {
        parse_linear_gradient(value, rect, palette, current_color, font_size, viewport)
            .map(BackgroundGradient::Linear)
    } else if lower.starts_with("radial-gradient(")
        || lower.starts_with("repeating-radial-gradient(")
    {
        parse_radial_gradient(value, rect, palette, current_color, font_size, viewport)
            .map(BackgroundGradient::Radial)
    } else if lower.starts_with("conic-gradient(") || lower.starts_with("repeating-conic-gradient(")
    {
        parse_conic_gradient(value, rect, palette, current_color, font_size, viewport)
            .map(BackgroundGradient::Conic)
    } else {
        None
    }
}

type GradientInterpolationMethod = (ColorSpace, HueMethod);

/// Strip the top-level CSS Color interpolation method from a gradient
/// preamble. The method can appear before or after the geometry (CSS Images
/// 4); nested color functions are already indivisible tokens.
fn gradient_interpolation_preamble(
    text: &str,
) -> Option<(Cow<'_, str>, Option<GradientInterpolationMethod>)> {
    if !text
        .split_ascii_whitespace()
        .any(|token| token.eq_ignore_ascii_case("in"))
    {
        return Some((Cow::Borrowed(text), None));
    }
    let mut tokens = clip_components(text);
    let Some(index) = tokens
        .iter()
        .position(|token| token.eq_ignore_ascii_case("in"))
    else {
        return Some((Cow::Borrowed(text), None));
    };
    let space = ColorSpace::from_ident(tokens.get(index + 1)?)?;
    let mut end = index + 2;
    let mut hue = HueMethod::Shorter;
    if let Some(method) = tokens
        .get(end)
        .and_then(|token| HueMethod::from_ident(token))
    {
        if !space.is_polar()
            || !tokens
                .get(end + 1)
                .is_some_and(|token| token.eq_ignore_ascii_case("hue"))
        {
            return None;
        }
        hue = method;
        end += 2;
    }
    // The color interpolation method and geometry are independent grammar
    // components (||), not tokens that may split a position/shape clause.
    if index != 0 && end != tokens.len() {
        return None;
    }
    tokens.drain(index..end);
    if tokens.iter().any(|token| token.eq_ignore_ascii_case("in")) {
        return None;
    }
    Some((Cow::Owned(tokens.join(" ")), Some((space, hue))))
}

fn parse_linear_gradient(
    value: &str,
    rect: PhysicalRect,
    palette: SystemPalette,
    current_color: Color,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<LinearGradient> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    let repeating = if lower.starts_with("repeating-linear-gradient(") {
        true
    } else if lower.starts_with("linear-gradient(") {
        false
    } else {
        return None;
    };
    if !value.ends_with(')') {
        return None;
    }
    let open = value.find('(')?;
    let arguments = split_gradient_arguments(&value[open + 1..value.len() - 1]);
    if arguments.is_empty() {
        return None;
    }

    let (preamble, method) = gradient_interpolation_preamble(arguments[0])?;
    let (angle, first_stop) = if method.is_some() {
        (
            if preamble.trim().is_empty() {
                180.0
            } else {
                parse_gradient_direction(&preamble)?
            },
            1,
        )
    } else {
        parse_gradient_direction(arguments[0]).map_or((180.0, 0), |angle| (angle, 1))
    };
    // Cardinal CSS angles are exact axis directions. Using a trigonometric
    // approximation for 90/180/etc. produces a spurious diagonal and misses
    // the rasterizer's exact row/column reuse path on real gradients.
    let direction = match angle.rem_euclid(360.0) {
        0.0 => (0.0, -1.0),
        90.0 => (1.0, 0.0),
        180.0 => (0.0, 1.0),
        270.0 => (-1.0, 0.0),
        _ => {
            let radians = angle.to_radians();
            (radians.sin(), -radians.cos())
        }
    };
    let half_length = f32::midpoint(
        direction.0.abs() * rect.size.width,
        direction.1.abs() * rect.size.height,
    );
    let center = PhysicalPoint {
        x: rect.origin.x + rect.size.width / 2.0,
        y: rect.origin.y + rect.size.height / 2.0,
    };
    let (stops, interpolation) = parse_gradient_stops(
        &arguments[first_stop..],
        palette,
        current_color,
        GradientStopBasis::Length {
            basis: half_length * 2.0,
            font_size,
            viewport,
        },
        method,
    )?;
    Some(LinearGradient {
        rect,
        start: PhysicalPoint {
            x: center.x - direction.0 * half_length,
            y: center.y - direction.1 * half_length,
        },
        end: PhysicalPoint {
            x: center.x + direction.0 * half_length,
            y: center.y + direction.1 * half_length,
        },
        stops,
        interpolation,
        repeating,
    })
}

/// Parse the `radial-gradient()` and `repeating-radial-gradient()` subsets
/// used for CSS backgrounds and masks.
///
/// Supported: optional `circle`/`ellipse`, `closest-side`, `closest-corner`,
/// `farthest-side`, `farthest-corner`, one or two explicit radii, an optional
/// `at <position>`, and the standard colour-stop list.
#[allow(
    clippy::too_many_lines,
    reason = "the radial-gradient grammar is parsed in one readable sequence"
)]
fn parse_radial_gradient(
    value: &str,
    rect: PhysicalRect,
    palette: SystemPalette,
    current_color: Color,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<RadialGradient> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    let repeating = if lower.starts_with("repeating-radial-gradient(") {
        true
    } else if lower.starts_with("radial-gradient(") {
        false
    } else {
        return None;
    };
    if !value.ends_with(')') {
        return None;
    }
    let open = value.find('(')?;
    let arguments = split_gradient_arguments(&value[open + 1..value.len() - 1]);
    if arguments.is_empty() {
        return None;
    }

    let (preamble, method) = gradient_interpolation_preamble(arguments[0])?;
    let first = preamble.as_ref();
    let first_lower = first.to_ascii_lowercase();
    let (shape_tokens, position_text, first_stop) = if method.is_some() && first.trim().is_empty() {
        (Vec::new(), None, 1)
    } else if first_lower.starts_with("at ") {
        (Vec::new(), Some(first[3..].trim()), 1)
    } else if starts_with_gradient_color(first, palette, current_color) {
        (Vec::new(), None, 0)
    } else {
        let (before, after) = first
            .to_ascii_lowercase()
            .find(" at ")
            .map_or((first, None), |index| {
                (first[..index].trim(), Some(first[index + 4..].trim()))
            });
        (clip_components(before), after, 1)
    };

    let center = position_text.map_or(
        PhysicalPoint {
            x: rect.origin.x + rect.size.width / 2.0,
            y: rect.origin.y + rect.size.height / 2.0,
        },
        |text| {
            parse_mask_position(text, rect, font_size, viewport).unwrap_or(PhysicalPoint {
                x: rect.origin.x + rect.size.width / 2.0,
                y: rect.origin.y + rect.size.height / 2.0,
            })
        },
    );

    let mut shape = None;
    let mut keyword = None;
    let mut lengths = Vec::new();
    for token in shape_tokens {
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "circle" => shape = Some(true),
            "ellipse" => shape = Some(false),
            "closest-side" | "closest-corner" | "farthest-side" | "farthest-corner" => {
                keyword = Some(lower);
            }
            _ => {
                let basis = if lengths.is_empty() {
                    rect.size.width
                } else {
                    rect.size.height
                };
                lengths.push(resolve_clip_length(token, basis, font_size, viewport)?);
            }
        }
    }
    if shape.is_none() && !lengths.is_empty() {
        shape = Some(lengths.len() == 1);
    }
    let shape = shape.unwrap_or(false);

    let left = center.x - rect.origin.x;
    let right = rect.origin.x + rect.size.width - center.x;
    let top = center.y - rect.origin.y;
    let bottom = rect.origin.y + rect.size.height - center.y;
    let (radius_x, radius_y) = if lengths.is_empty() {
        match keyword.as_deref().unwrap_or("farthest-corner") {
            "closest-side" => {
                if shape {
                    let radius = left.min(right).min(top).min(bottom);
                    (radius, radius)
                } else {
                    (left.min(right), top.min(bottom))
                }
            }
            "farthest-side" => {
                if shape {
                    let radius = left.max(right).max(top).max(bottom);
                    (radius, radius)
                } else {
                    (left.max(right), top.max(bottom))
                }
            }
            "closest-corner" => {
                if shape {
                    let radius = left
                        .hypot(top)
                        .min(left.hypot(bottom))
                        .min(right.hypot(top))
                        .min(right.hypot(bottom));
                    (radius, radius)
                } else {
                    (left.min(right), top.min(bottom))
                }
            }
            _ => {
                if shape {
                    let radius = left
                        .hypot(top)
                        .max(left.hypot(bottom))
                        .max(right.hypot(top))
                        .max(right.hypot(bottom));
                    (radius, radius)
                } else {
                    (left.max(right), top.max(bottom))
                }
            }
        }
    } else if shape || lengths.len() == 1 {
        (lengths[0], lengths[0])
    } else {
        (lengths[0], lengths.get(1).copied().unwrap_or(lengths[0]))
    };
    if radius_x <= 0.0 || radius_y <= 0.0 {
        return None;
    }
    let (stops, interpolation) = parse_gradient_stops(
        &arguments[first_stop..],
        palette,
        current_color,
        GradientStopBasis::Length {
            basis: radius_x,
            font_size,
            viewport,
        },
        method,
    )?;
    Some(RadialGradient {
        rect,
        center,
        radius_x,
        radius_y,
        stops,
        interpolation,
        repeating,
    })
}

/// Parse the basic `conic-gradient()` and `repeating-conic-gradient()` forms.
///
/// Supported: an optional `from <angle>` and `at <position>` preamble, in that
/// order, followed by the standard colour-stop list. Conic stop positions may
/// be percentages or angles. Explicit CSS Color interpolation methods are
/// prepared with the color stops.
#[allow(
    clippy::too_many_lines,
    reason = "the conic-gradient grammar is parsed in one readable sequence"
)]
fn parse_conic_gradient(
    value: &str,
    rect: PhysicalRect,
    palette: SystemPalette,
    current_color: Color,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<ConicGradient> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    let repeating = if lower.starts_with("repeating-conic-gradient(") {
        true
    } else if lower.starts_with("conic-gradient(") {
        false
    } else {
        return None;
    };
    if !value.ends_with(')') {
        return None;
    }
    let open = value.find('(')?;
    let arguments = split_gradient_arguments(&value[open + 1..value.len() - 1]);
    if arguments.is_empty() {
        return None;
    }

    let (preamble, method) = gradient_interpolation_preamble(arguments[0])?;
    let (from_angle, center, first_stop) =
        if method.is_none() && starts_with_gradient_color(arguments[0], palette, current_color) {
            (0.0, gradient_center(rect), 0)
        } else {
            let (from_angle, center) = parse_conic_preamble(&preamble, rect, font_size, viewport)?;
            (from_angle, center, 1)
        };
    let (stops, interpolation) = parse_gradient_stops(
        &arguments[first_stop..],
        palette,
        current_color,
        GradientStopBasis::Angular,
        method,
    )?;

    Some(ConicGradient {
        rect,
        center,
        from_angle: from_angle.to_radians(),
        stops,
        interpolation,
        repeating,
    })
}

/// Resolve the optional `from <angle> ... at <position>` preamble of a conic
/// gradient. The color-interpolation clause is removed before this parser.
fn parse_conic_preamble(
    text: &str,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<(f32, PhysicalPoint)> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("at ") {
        let center = parse_mask_position(&text[3..], rect, font_size, viewport)?;
        return Some((0.0, center));
    }
    let (before, after) = split_at_clause(text);
    let mut from_angle = 0.0;
    let before = before.trim();
    if !before.is_empty() {
        let lower = before.to_ascii_lowercase();
        if lower.starts_with("from ") {
            from_angle = parse_gradient_angle(&before[5..])?;
        } else {
            return None;
        }
    }
    let center = if after.trim().is_empty() {
        gradient_center(rect)
    } else {
        parse_mask_position(after.trim(), rect, font_size, viewport)?
    };
    Some((from_angle, center))
}

fn gradient_center(rect: PhysicalRect) -> PhysicalPoint {
    PhysicalPoint {
        x: rect.origin.x + rect.size.width / 2.0,
        y: rect.origin.y + rect.size.height / 2.0,
    }
}

fn parse_mask_position(
    text: &str,
    rect: PhysicalRect,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<PhysicalPoint> {
    let tokens = clip_components(text);
    let (x, y) = match tokens.as_slice() {
        [] => (rect.size.width / 2.0, rect.size.height / 2.0),
        [single] => {
            let lower = single.to_ascii_lowercase();
            if matches!(lower.as_str(), "top" | "bottom") {
                (
                    rect.size.width / 2.0,
                    mask_position_value(single, rect.size.height, font_size, viewport)?,
                )
            } else {
                (
                    mask_position_value(single, rect.size.width, font_size, viewport)?,
                    rect.size.height / 2.0,
                )
            }
        }
        [first, second, ..] => {
            let first_lower = first.to_ascii_lowercase();
            let horizontal_first = !matches!(first_lower.as_str(), "top" | "bottom");
            if horizontal_first {
                (
                    mask_position_value(first, rect.size.width, font_size, viewport)?,
                    mask_position_value(second, rect.size.height, font_size, viewport)?,
                )
            } else {
                (
                    mask_position_value(second, rect.size.width, font_size, viewport)?,
                    mask_position_value(first, rect.size.height, font_size, viewport)?,
                )
            }
        }
    };
    Some(PhysicalPoint {
        x: rect.origin.x + x,
        y: rect.origin.y + y,
    })
}

fn mask_position_value(
    token: &str,
    basis: f32,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<f32> {
    match token.trim().to_ascii_lowercase().as_str() {
        "left" | "top" => Some(0.0),
        "center" => Some(basis / 2.0),
        "right" | "bottom" => Some(basis),
        _ => resolve_clip_length(token, basis, font_size, viewport),
    }
}

fn split_gradient_arguments(value: &str) -> Vec<&str> {
    let mut arguments = Vec::new();
    let mut start = 0;
    let mut depth = 0_u32;
    let mut quote = None;
    for (index, character) in value.char_indices() {
        match (quote, character) {
            (Some(expected), character) if character == expected => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None, '(') => depth = depth.saturating_add(1),
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                arguments.push(value[start..index].trim());
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    arguments.push(value[start..].trim());
    arguments
}

fn parse_gradient_direction(value: &str) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();
    if let Some(angle) = parse_gradient_angle(&value) {
        return Some(angle);
    }
    let value = value.strip_prefix("to ")?;
    let horizontal = if value.contains("right") {
        1.0
    } else if value.contains("left") {
        -1.0
    } else {
        0.0
    };
    let vertical = if value.contains("bottom") {
        1.0
    } else if value.contains("top") {
        -1.0
    } else {
        0.0
    };
    (horizontal != 0.0 || vertical != 0.0).then(|| {
        f32::atan2(horizontal, -vertical)
            .to_degrees()
            .rem_euclid(360.0)
    })
}

/// Parse a CSS angle into degrees. Unitless zero is accepted; every other
/// unitless number is invalid, matching the CSS angle grammar.
fn parse_gradient_angle(value: &str) -> Option<f32> {
    const UNITS: [(&str, f32); 4] = [
        ("deg", 1.0),
        ("grad", 0.9),
        ("rad", 180.0 / std::f32::consts::PI),
        ("turn", 360.0),
    ];
    let value = value.trim().to_ascii_lowercase();
    for (suffix, factor) in UNITS {
        if let Some(number) = value.strip_suffix(suffix) {
            let number = number.trim().parse::<f32>().ok()?;
            return number.is_finite().then_some(number * factor);
        }
    }
    let number = value.parse::<f32>().ok()?;
    (number.abs() <= f32::EPSILON).then_some(0.0)
}

/// A length stop is normalized against the actual used gradient line
/// (linear corner projection or radial ending-shape x radius).
#[derive(Clone, Copy)]
enum GradientStopBasis {
    Length {
        basis: f32,
        font_size: f32,
        viewport: PhysicalSize,
    },
    Angular,
}

impl GradientStopBasis {
    fn offset(self, text: &str) -> Option<f32> {
        let value = text.trim();
        if let Some(percent) = value.strip_suffix('%')
            && let Ok(percent) = percent.trim().parse::<f32>()
        {
            return percent.is_finite().then_some(percent / 100.0);
        }
        match self {
            Self::Angular => parse_gradient_angle(value).map(|degrees| degrees / 360.0),
            Self::Length {
                basis,
                font_size,
                viewport,
            } => {
                let length = resolve_clip_length(value, basis, font_size, viewport)?;
                if !length.is_finite() {
                    return None;
                }
                if basis > 0.0 {
                    Some(length / basis)
                } else {
                    Some(0.0)
                }
            }
        }
        .filter(|offset| offset.is_finite())
    }
}

#[derive(Clone, Copy)]
struct GradientColor {
    color: Color,
    source: SpaceColor,
    legacy: bool,
}

#[derive(Clone, Copy)]
struct GradientStopSpec {
    color: GradientColor,
    positions: [Option<f32>; 2],
}

fn starts_with_gradient_color(value: &str, palette: SystemPalette, current_color: Color) -> bool {
    clip_components(value.trim())
        .first()
        .is_some_and(|token| parse_gradient_color(token, palette, current_color).is_some())
}

/// A color-stop starts with a complete color followed by up to two
/// length-percentage (or angular) positions. Never discard invalid tokens.
fn parse_gradient_stop_spec(
    value: &str,
    palette: SystemPalette,
    current_color: Color,
    basis: GradientStopBasis,
) -> Option<GradientStopSpec> {
    let tokens = clip_components(value.trim());
    let color = parse_gradient_color(tokens.first()?, palette, current_color)?;
    if tokens.len() > 3 {
        return None;
    }
    let mut positions = [None; 2];
    for (index, token) in tokens.iter().skip(1).enumerate() {
        positions[index] = Some(basis.offset(token)?);
    }
    Some(GradientStopSpec { color, positions })
}

fn parse_gradient_color(
    text: &str,
    palette: SystemPalette,
    current_color: Color,
) -> Option<GradientColor> {
    let color = crate::css::properties::parse_interpolation_color(text)?;
    // CSS Color 4 §13.3: named/hex and RGB/HSL/HWB without missing
    // components are sRGB-interpolating; explicit color() and relative
    // colors, other spaces and color-mix() retain their computed space.
    let legacy_syntax = text.split_once('(').is_none_or(|(function, body)| {
        matches!(
            function.trim().to_ascii_lowercase().as_str(),
            "rgb" | "rgba" | "hsl" | "hsla" | "hwb"
        ) && !body
            .trim_start()
            .split_ascii_whitespace()
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case("from"))
    });
    let source = palette
        .for_scheme(palette.dark)
        .resolve_space(color, current_color);
    Some(GradientColor {
        color: super::color::rgba_to_color(source.to_rgba()),
        source,
        legacy: legacy_syntax && !source.has_missing(),
    })
}

type ParsedGradientStops = (Vec<GradientStop>, Option<Arc<Vec<GradientSegment>>>);

/// CSS Images 4 color-stop fixup includes transition hints in source order.
/// The used positions can be outside 0..1; clamping them would change the
/// visible interpolation and repeating period.
fn parse_gradient_stops(
    arguments: &[&str],
    palette: SystemPalette,
    current_color: Color,
    basis: GradientStopBasis,
    method: Option<GradientInterpolationMethod>,
) -> Option<ParsedGradientStops> {
    let mut entries: Vec<(Option<GradientColor>, Option<f32>)> = Vec::new();
    let mut all_legacy = true;
    let mut has_hint = false;
    let mut previous_was_color = false;
    for argument in arguments {
        if let Some(spec) = parse_gradient_stop_spec(argument, palette, current_color, basis) {
            all_legacy &= spec.color.legacy;
            let mut positioned = false;
            for position in spec.positions.iter().flatten() {
                entries.push((Some(spec.color), Some(*position)));
                positioned = true;
            }
            if !positioned {
                entries.push((Some(spec.color), None));
            }
            previous_was_color = true;
        } else if previous_was_color {
            // A single transition hint is permitted only between colors.
            let hint = basis.offset(argument)?;
            entries.push((None, Some(hint)));
            has_hint = true;
            previous_was_color = false;
        } else {
            return None;
        }
    }
    if entries.is_empty() || !previous_was_color {
        return None;
    }
    resolve_gradient_offsets(&mut entries);
    // Preserve the legacy device-pixel fast path for ordinary sRGB stops;
    // a modern color selects Oklab for the entire unqualified gradient.
    let method = method.or_else(|| {
        if !all_legacy {
            Some((ColorSpace::Oklab, HueMethod::Shorter))
        } else if has_hint
            || entries
                .iter()
                .filter_map(|(color, _)| *color)
                .any(|color| color.color.alpha != u8::MAX)
        {
            // Keep authored alpha and premultiplied interpolation in float
            // until the final coverage/source-over composition.
            Some((ColorSpace::Srgb, HueMethod::Shorter))
        } else {
            None
        }
    });
    let mut stops = Vec::with_capacity(entries.len());
    let mut segments = method.map(|_| Vec::with_capacity(entries.len().saturating_sub(1)));
    let mut previous: Option<(GradientColor, f32)> = None;
    let mut pending_hint = None;
    for (color, offset) in entries {
        let offset = offset?;
        let Some(color) = color else {
            pending_hint = Some(offset);
            continue;
        };
        if let (Some((left, start)), Some((space, hue)), Some(segments)) =
            (previous, method, segments.as_mut())
        {
            segments.push(GradientSegment {
                color: PreparedColorInterpolation::new(space, hue, left.source, color.source),
                hint: GradientHint::between(start, offset, pending_hint),
            });
        }
        stops.push(GradientStop {
            offset,
            color: color.color,
        });
        pending_hint = None;
        previous = Some((color, offset));
    }
    Some((stops, segments.map(Arc::new)))
}

#[allow(
    clippy::cast_precision_loss,
    reason = "gradient stop counts are bounded by display-list limits"
)]
fn resolve_gradient_offsets<T>(entries: &mut [(T, Option<f32>)]) {
    let last = entries.len() - 1;
    if entries[0].1.is_none() {
        entries[0].1 = Some(0.0);
    }
    if entries[last].1.is_none() {
        entries[last].1 = Some(1.0);
    }
    // A position below an earlier specified position collapses onto it.
    let mut maximum = f32::NEG_INFINITY;
    for (_, offset) in entries.iter_mut() {
        if let Some(value) = offset {
            let clamped = (*value).max(maximum);
            *value = clamped;
            maximum = clamped;
        }
    }
    // Runs of unspecified stops are evenly spaced between their neighbours.
    let mut index = 0;
    while index < entries.len() {
        if entries[index].1.is_some() {
            index += 1;
            continue;
        }
        let start = index;
        while index < entries.len() && entries[index].1.is_none() {
            index += 1;
        }
        let end = index;
        let before = entries[start - 1].1.unwrap_or(0.0);
        let after = entries[end].1.unwrap_or(1.0);
        let count = end - start;
        for (step, entry) in entries[start..end].iter_mut().enumerate() {
            let fraction = (step + 1) as f32 / (count + 1) as f32;
            entry.1 = Some(before + (after - before) * fraction);
        }
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "display-list geometry is f32 and decoded image dimensions are bounded by image limits"
)]
fn image_dimension_to_f32(value: u32) -> f32 {
    value as f32
}

fn background_repeat_axes(value: &str) -> (bool, bool) {
    let mut tokens = value.split_ascii_whitespace();
    match (tokens.next(), tokens.next()) {
        (Some("repeat-x"), None) => (true, false),
        (Some("repeat-y"), None) => (false, true),
        (Some(x), Some(y)) => (x == "repeat", y == "repeat"),
        (Some("repeat"), None) => (true, true),
        _ => (false, false),
    }
}

/// Resolve `<bg-size>` (CSS Backgrounds 3 §3.9) to the size the bitmap is
/// painted at. Percentages use the corresponding positioning-area dimension;
/// an `auto` axis keeps the image's intrinsic aspect ratio.
fn explicit_background_size(
    value: &str,
    intrinsic_width: f32,
    intrinsic_height: f32,
    area: PhysicalSize,
    font_size: f32,
    viewport: PhysicalSize,
) -> (f32, f32) {
    let tokens = clip_components(value);
    let width = tokens
        .first()
        .and_then(|token| background_size_component(token, area.width, font_size, viewport));
    let height = tokens
        .get(1)
        .and_then(|token| background_size_component(token, area.height, font_size, viewport));
    match (width, height) {
        (Some(width), Some(height)) => (width, height),
        (Some(width), None) if intrinsic_width > 0.0 => {
            (width, width * intrinsic_height / intrinsic_width)
        }
        (None, Some(height)) if intrinsic_height > 0.0 => {
            (height * intrinsic_width / intrinsic_height, height)
        }
        (None, Some(height)) => (intrinsic_width, height),
        _ => (intrinsic_width, intrinsic_height),
    }
}

fn background_size_component(
    token: &str,
    basis: f32,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<f32> {
    if token.trim().eq_ignore_ascii_case("auto") {
        None
    } else {
        resolve_clip_length(token, basis, font_size, viewport)
    }
}

/// Resolve `background-position` (CSS Backgrounds 3 §3.6) to offsets from the
/// positioning area's origin. Percentages and keyword alignment resolve
/// against the free space left by the painted image size; `<length>` values
/// are absolute. The non-standard `background-position-x`/`-y` longhands are
/// widely used to override one axis and take precedence when present.
#[allow(
    clippy::too_many_arguments,
    reason = "position, both longhand overrides, area, image size, font and viewport"
)]
fn background_position(
    value: &str,
    x_override: Option<&str>,
    y_override: Option<&str>,
    area: PhysicalSize,
    image: PhysicalSize,
    font_size: f32,
    viewport: PhysicalSize,
) -> (f32, f32) {
    let tokens = clip_components(value);
    let free_x = area.width - image.width;
    let free_y = area.height - image.height;
    let (mut x, mut y) = match tokens.as_slice() {
        [] => (0.0, 0.0),
        [single] => {
            if let Some(x) = background_position_axis(single, true, free_x, font_size, viewport) {
                (x, free_y / 2.0)
            } else if let Some(y) =
                background_position_axis(single, false, free_y, font_size, viewport)
            {
                (free_x / 2.0, y)
            } else {
                (0.0, 0.0)
            }
        }
        [first, second, ..] if is_vertical_position_keyword(first) => (
            background_position_axis(second, true, free_x, font_size, viewport)
                .unwrap_or(free_x / 2.0),
            background_position_axis(first, false, free_y, font_size, viewport).unwrap_or(0.0),
        ),
        [first, second, ..] => (
            background_position_axis(first, true, free_x, font_size, viewport).unwrap_or(0.0),
            background_position_axis(second, false, free_y, font_size, viewport)
                .unwrap_or(free_y / 2.0),
        ),
    };
    if let Some(token) = x_override
        && let Some(offset) = background_position_axis(token, true, free_x, font_size, viewport)
    {
        x = offset;
    }
    if let Some(token) = y_override
        && let Some(offset) = background_position_axis(token, false, free_y, font_size, viewport)
    {
        y = offset;
    }
    (x, y)
}

fn is_vertical_position_keyword(token: &str) -> bool {
    token.eq_ignore_ascii_case("top") || token.eq_ignore_ascii_case("bottom")
}

fn background_position_axis(
    token: &str,
    horizontal: bool,
    free_space: f32,
    font_size: f32,
    viewport: PhysicalSize,
) -> Option<f32> {
    let token = token.trim();
    if token.eq_ignore_ascii_case("left") {
        return horizontal.then_some(0.0);
    }
    if token.eq_ignore_ascii_case("right") {
        return horizontal.then_some(free_space);
    }
    if token.eq_ignore_ascii_case("top") {
        return (!horizontal).then_some(0.0);
    }
    if token.eq_ignore_ascii_case("bottom") {
        return (!horizontal).then_some(free_space);
    }
    if token.eq_ignore_ascii_case("center") {
        return Some(free_space / 2.0);
    }
    resolve_clip_length(token, free_space, font_size, viewport)
}

pub(crate) fn fragment_coordinate_space(
    style: Option<&ComputedStyle>,
    parent: PaintCoordinateSpace,
    fixed_relative_to_viewport: bool,
) -> PaintCoordinateSpace {
    match style.and_then(|style| style.typed("position")) {
        Some(TypedPropertyValue::Position(Position::Fixed)) if fixed_relative_to_viewport => {
            PaintCoordinateSpace::Viewport
        }
        _ => parent,
    }
}

/// Shared with CSSOM projection so transformed/contained fixed descendants
/// follow the same coordinate space as paint.
pub(crate) fn fixed_is_viewport(
    dom: Option<&Dom>,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    source: Option<NodeId>,
) -> bool {
    let (Some(dom), Some(source)) = (dom, source) else {
        return true;
    };
    let mut ancestor = dom.parent(source);
    while let Some(node) = ancestor {
        if establishes_fixed_containing_block(styles.get(&node)) {
            return false;
        }
        ancestor = dom.parent(node);
    }
    true
}

/// Whether a fixed positioned box still resolves against the viewport.
///
/// CSS Position 3 §2.1: an ancestor with layout/paint containment, a
/// transform, or a filter establishes a fixed positioning containing block, so
/// the box scrolls with that ancestor instead of staying viewport-attached.
fn establishes_fixed_containing_block(style: Option<&ComputedStyle>) -> bool {
    let containment = render_css::positioning::effective_containment(style);
    if containment.has_layout_containment() || containment.has_paint_containment() {
        return true;
    }
    let transform = matches!(
        style.and_then(|style| style.typed("transform")),
        Some(TypedPropertyValue::Transform(TransformList(functions))) if !functions.is_empty()
    );
    let filter = style
        .and_then(|style| style.get("filter"))
        .is_some_and(|value| {
            let text = value.css_text();
            let text = text.trim();
            !text.is_empty() && !text.eq_ignore_ascii_case("none")
        });
    let translate = matches!(
        style.and_then(|style| style.typed("translate")),
        Some(TypedPropertyValue::Translate(IndividualTranslate::Offset(
            ..
        )))
    );
    transform || translate || filter
}

/// The paint-side stacking-context requirement of `contain: layout|paint`
/// (CSS Containment 2 §3.3/§3.5). Size and style containment do not create
/// one.
fn containment_stacking_context(style: Option<&ComputedStyle>) -> bool {
    let containment = render_css::positioning::effective_containment(style);
    containment.has_layout_containment() || containment.has_paint_containment()
}

/// Whether the principal box clips its contents because of `contain: paint`.
fn has_paint_containment(style: Option<&ComputedStyle>) -> bool {
    render_css::positioning::effective_containment(style).has_paint_containment()
}

fn fragment_opacity(style: Option<&ComputedStyle>) -> f32 {
    style
        .and_then(|style| match style.typed("opacity") {
            Some(TypedPropertyValue::Opacity(value)) => Some(*value),
            _ => None,
        })
        .unwrap_or(1.0)
}

/// The stacking context grouping a fragment's whole subtree, if any: a
/// transform or a sub-unity opacity (or both) paints through one group, so
/// rasterization pays for a single offscreen composite per fragment.
fn fragment_stacking_context(
    opacity: f32,
    transform: Option<Transform2D>,
    clips: bool,
    filter: Option<FilterEffect>,
    mask: Option<MaskLayer>,
    containment: bool,
) -> Option<StackingContext> {
    let reason = if transform.is_some() {
        CompositingReason::Transform
    } else if opacity < 1.0 {
        CompositingReason::Opacity
    } else if filter.is_some() {
        CompositingReason::Filter
    } else if mask.is_some() || clips {
        CompositingReason::Clip
    } else if containment {
        CompositingReason::Containment
    } else {
        return None;
    };
    Some(StackingContext {
        opacity,
        transform: transform.unwrap_or_default(),
        blend_mode: BlendMode::Normal,
        isolated: true,
        reason,
        filter,
        mask,
    })
}

/// Used individual translation and transform list in CSS Transforms 2 order:
/// translate, then the transform list. (Individual rotate/scale are not yet
/// supported.) The list pivots around transform-origin, while a pure
/// translation is independent of that pivot. An explicit zero individual
/// translation still creates a stacking context.
#[allow(clippy::too_many_arguments)]
pub(crate) fn used_fragment_transform(
    style: &ComputedStyle,
    border_rect: PhysicalRect,
    viewport: PhysicalSize,
    node: Option<NodeId>,
    dom: Option<&Dom>,
    containers: Option<&ContainerContext>,
) -> Option<Transform2D> {
    let individual = match style.typed("translate") {
        Some(TypedPropertyValue::Translate(IndividualTranslate::Offset(x, y))) => {
            Some(Transform2D {
                translate_x: resolve_transform_length(
                    x,
                    border_rect.size.width,
                    style,
                    viewport,
                    node,
                    dom,
                    containers,
                ),
                translate_y: resolve_transform_length(
                    y,
                    border_rect.size.height,
                    style,
                    viewport,
                    node,
                    dom,
                    containers,
                ),
                ..Transform2D::default()
            })
        }
        _ => None,
    };
    let functions = match style.typed("transform") {
        Some(TypedPropertyValue::Transform(TransformList(functions))) => functions.as_slice(),
        _ => &[],
    };
    if functions.is_empty() {
        return individual;
    }
    // The first function is the outermost mapping: M = F1 × F2 × … × Fn.
    let mut matrix = Transform2D::default();
    for function in functions {
        matrix = matrix.then(&transform_function_matrix(
            function,
            border_rect,
            style,
            viewport,
            node,
            dom,
            containers,
        ));
    }
    // transform-origin re-bases the list around a fixed point:
    // T(origin) × M × T(−origin). It defaults to 50% 50% of the box, and
    // the pivot is in the same absolute paint space as the commands the
    // transform wraps: the border box's document origin plus the origin
    // resolved inside that box. Using the box-local origin alone makes a
    // `scaleY(-1)` on a box that is not at y=0 move the box instead of
    // mirroring it in place.
    let origin = style
        .typed("transform-origin")
        .and_then(|value| match value {
            TypedPropertyValue::TransformOrigin(origin) => Some(origin.clone()),
            _ => None,
        })
        .unwrap_or(TransformOrigin(
            LengthPercentage::Percentage(0.5),
            LengthPercentage::Percentage(0.5),
        ));
    let origin_x = border_rect.origin.x
        + resolve_transform_length(
            &origin.0,
            border_rect.size.width,
            style,
            viewport,
            node,
            dom,
            containers,
        );
    let origin_y = border_rect.origin.y
        + resolve_transform_length(
            &origin.1,
            border_rect.size.height,
            style,
            viewport,
            node,
            dom,
            containers,
        );
    let to_origin = Transform2D {
        translate_x: origin_x,
        translate_y: origin_y,
        ..Transform2D::default()
    };
    let from_origin = Transform2D {
        translate_x: -origin_x,
        translate_y: -origin_y,
        ..Transform2D::default()
    };
    matrix = to_origin.then(&matrix).then(&from_origin);
    let matrix = individual.map_or(matrix, |translation| translation.then(&matrix));
    if matrix.is_identity() && individual.is_none() {
        None
    } else {
        Some(matrix)
    }
}

/// Converts one transform list function into its 2D affine matrix.
///
/// `matrix(a, b, c, d, e, f)` uses the spec's argument order, which maps a
/// column-vector matrix `[[a, c, e], [b, d, f]]` onto the `Transform2D`
/// field layout; `rotate(θ)` is `matrix(cos θ, sin θ, −sin θ, cos θ, 0, 0)`,
/// clockwise in the y-down screen coordinate system; `skew(ax, ay)` is
/// `matrix(1, tan ay, tan ax, 1, 0, 0)`.
#[allow(clippy::many_single_char_names)] // matrix(a, b, c, d, e, f) spec names
fn transform_function_matrix(
    function: &TransformFunction,
    border_rect: PhysicalRect,
    style: &ComputedStyle,
    viewport: PhysicalSize,
    node: Option<NodeId>,
    dom: Option<&Dom>,
    containers: Option<&ContainerContext>,
) -> Transform2D {
    match function {
        TransformFunction::Matrix([a, b, c, d, e, f]) => Transform2D {
            scale_x: *a,
            skew_x: *c,
            skew_y: *b,
            scale_y: *d,
            translate_x: *e * style.effective_zoom(),
            translate_y: *f * style.effective_zoom(),
        },
        TransformFunction::Translate(x, y) => Transform2D {
            translate_x: resolve_transform_length(
                x,
                border_rect.size.width,
                style,
                viewport,
                node,
                dom,
                containers,
            ),
            translate_y: resolve_transform_length(
                y,
                border_rect.size.height,
                style,
                viewport,
                node,
                dom,
                containers,
            ),
            ..Transform2D::default()
        },
        TransformFunction::Scale(x, y) => Transform2D {
            scale_x: *x,
            scale_y: *y,
            ..Transform2D::default()
        },
        TransformFunction::Rotate(radians) => {
            let (sin, cos) = radians.sin_cos();
            Transform2D {
                scale_x: cos,
                skew_x: -sin,
                skew_y: sin,
                scale_y: cos,
                ..Transform2D::default()
            }
        }
        TransformFunction::Skew(ax, ay) => Transform2D {
            skew_x: ax.tan(),
            skew_y: ay.tan(),
            ..Transform2D::default()
        },
    }
}

/// Resolves one component of `translate()` or `transform-origin` against the
/// border-box dimension of its axis. Unresolvable components (a calc the
/// resolver rejects) fall back to zero rather than dropping the whole
/// transform, mirroring how paint tolerates degenerate lengths elsewhere.
fn resolve_transform_length(
    value: &LengthPercentage,
    basis: f32,
    style: &ComputedStyle,
    viewport: PhysicalSize,
    node: Option<NodeId>,
    dom: Option<&Dom>,
    containers: Option<&ContainerContext>,
) -> f32 {
    let mut context = LengthResolutionContext {
        percentage_basis: Some(basis),
        zoom: style.effective_zoom(),
        font_size: style_font_size(style) * style.effective_zoom(),
        root_font_size: style.root_font_size() * style.effective_zoom(),
        viewport_width: viewport.width,
        viewport_height: viewport.height,
        ..LengthResolutionContext::default()
    };
    if let (Some(containers), Some(dom), Some(node)) = (containers, dom, node) {
        containers.apply_container_sizes(dom, node, true, &mut context);
    }
    value.resolve(&context).unwrap_or(0.0)
}

/// Best-effort element font size for font-relative transform lengths. The
/// computed-value stage stores an absolute pixel size (CSS 2.1 §6.1.1), so
/// this is a cheap parse of the stored value; missing or unusual values fall
/// back to the 16px engine default that `LengthResolutionContext::default`
/// and the layout solver agree on.
fn style_font_size(style: &ComputedStyle) -> f32 {
    style
        .get("font-size")
        .map(ComputedValue::css_text)
        .and_then(|text| {
            text.trim()
                .strip_suffix("px")
                .unwrap_or(text.trim())
                .parse::<f32>()
                .ok()
        })
        .filter(|size| size.is_finite() && *size > 0.0)
        .unwrap_or(16.0)
}

fn typed_color(style: &ComputedStyle, property: &str) -> Option<CssColor> {
    match style.typed(property) {
        Some(TypedPropertyValue::Color(color)) => Some(color.clone()),
        _ => None,
    }
}

// --- text decorations -------------------------------------------------------

/// Distance from the baseline to the alphabetic top of the reference em box,
/// the same ratio the reference text measurer uses for ascent
/// (`render-layout`'s `SimpleTextMeasurer`). Line positions are measured from
/// it because paint has no font metrics beyond the computed font size.
const ASCENT_RATIO: f32 = 0.8;
/// A bullet's diameter, as a fraction of the font size.
const BULLET_RATIO: f32 = 0.25;
/// A bullet's top edge above the baseline, as a fraction of the font size.
const BULLET_ASCENT: f32 = 0.75;
/// The gap between an outside marker and the content edge, as a fraction of
/// the font size.
const MARKER_GAP_RATIO: f32 = 0.35;
/// The smallest marker and gap that stays visible at small font sizes.
const MARKER_MINIMUM: f32 = 2.0;
/// How far the marker baseline search descends from a list item's box. Inline
/// content is a handful of levels deep; the bound keeps a pathological tree
/// from turning marker placement into a full subtree walk.
const MARKER_BASELINE_DEPTH: u32 = 16;
/// An automatic decoration thickness, as a fraction of the font size
/// (CSS Text Decoration Level 3 §2: the used value is a UA-chosen length).
const DECORATION_THICKNESS_RATIO: f32 = 0.0625;
const DECORATION_THICKNESS_MINIMUM: f32 = 1.0;
/// Where an automatic decoration line sits relative to the baseline. CSS
/// leaves these to the user agent (CSS Text Decoration Level 3 §4.1); the
/// values below place the overline at the top of the em box, the underline
/// just below the baseline, and the line-through near the x-height.
const OVERLINE_OFFSET: f32 = -0.95;
const LINE_THROUGH_OFFSET: f32 = -0.28;
const UNDERLINE_OFFSET: f32 = 0.12;

type DecorationLines = Vec<TextDecorationLine>;

fn decoration_lines_from_style(style: &ComputedStyle) -> Option<DecorationLines> {
    let raw = style
        .get("text-decoration-line")
        .map(ComputedValue::css_text)
        .or_else(|| {
            // The `text-decoration` shorthand is not expanded by the cascade
            // yet (render-css), so a sheet that uses the shorthand stores the
            // whole declaration under its own name. Read the line component
            // out of it here rather than leaving real underlines unpainted;
            // once the shorthand expands, this fallback stops matching.
            style.get("text-decoration").map(ComputedValue::css_text)
        })?;
    let lines = decoration_lines(raw);
    (!lines.is_empty()).then_some(lines)
}

fn decoration_lines(value: &str) -> DecorationLines {
    let mut lines = Vec::new();
    for token in split_css_whitespace(value) {
        let line = if token.eq_ignore_ascii_case("underline") {
            TextDecorationLine::Underline
        } else if token.eq_ignore_ascii_case("overline") {
            TextDecorationLine::Overline
        } else if token.eq_ignore_ascii_case("line-through") {
            TextDecorationLine::LineThrough
        } else {
            continue;
        };
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

fn decoration_style(style: Option<&ComputedStyle>) -> TextDecorationStyle {
    let Some(style) = style else {
        return TextDecorationStyle::Solid;
    };
    let raw = style
        .get("text-decoration-style")
        .map(ComputedValue::css_text)
        .unwrap_or_default();
    if raw.trim().eq_ignore_ascii_case("double") {
        TextDecorationStyle::Double
    } else if raw.trim().eq_ignore_ascii_case("dotted") {
        TextDecorationStyle::Dotted
    } else if raw.trim().eq_ignore_ascii_case("dashed") {
        TextDecorationStyle::Dashed
    } else if raw.trim().eq_ignore_ascii_case("wavy") {
        TextDecorationStyle::Wavy
    } else {
        TextDecorationStyle::Solid
    }
}

/// The stroke thickness for a decoration line. `auto` picks a length from the
/// font size, which is what CSS leaves to the user agent (CSS Text
/// Decoration Level 3 §2); an explicit length is used as written, so
/// `text-decoration-thickness: 0` really does mean no stroke.
fn decoration_thickness(style: Option<&ComputedStyle>, font_size: f32) -> f32 {
    if let Some(value) = style
        .and_then(|style| style.get("text-decoration-thickness"))
        .map(ComputedValue::css_text)
        .and_then(|value| parse_shadow_length(value.trim()))
    {
        return value.max(0.0);
    }
    (font_size * DECORATION_THICKNESS_RATIO).max(DECORATION_THICKNESS_MINIMUM)
}

/// The stroke rectangle of one decoration line over a text run: the run's
/// horizontal extent, with the line's own top edge and thickness.
fn decoration_rect(
    run: PhysicalRect,
    line: TextDecorationLine,
    baseline: f32,
    font_size: f32,
    thickness: f32,
) -> PhysicalRect {
    let offset = match line {
        TextDecorationLine::Overline => OVERLINE_OFFSET,
        TextDecorationLine::LineThrough => LINE_THROUGH_OFFSET,
        TextDecorationLine::Underline => UNDERLINE_OFFSET,
    };
    PhysicalRect::new(
        run.origin.x,
        baseline + offset * font_size,
        run.size.width,
        thickness,
    )
}

/// `text-shadow` layers in paint order: the first layer paints furthest back
/// (CSS Text Decoration Level 3 §4.2).
fn text_shadows(
    style: Option<&ComputedStyle>,
    current_color: Color,
    palette: SystemPalette,
) -> Vec<ShadowLayer> {
    let Some(value) = style.and_then(|style| style.get("text-shadow")) else {
        return Vec::new();
    };
    let raw = value.css_text();
    if raw.trim().eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut layers = Vec::new();
    for layer in split_gradient_arguments(raw) {
        if let Some(shadow) = parse_text_shadow(layer, current_color, palette) {
            layers.push(shadow);
        }
    }
    layers
}

/// The offset, blur and colour of one `text-shadow` layer, before the run's
/// own font and geometry are attached.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ShadowLayer {
    offset: PhysicalPoint,
    blur_radius: f32,
    color: Color,
}

fn parse_text_shadow(
    value: &str,
    current_color: Color,
    palette: SystemPalette,
) -> Option<ShadowLayer> {
    let mut color = None;
    let mut lengths = Vec::new();
    for token in split_css_whitespace(value) {
        if color.is_none()
            && let Some(Ok(TypedPropertyValue::Color(parsed))) =
                parse_typed_property("color", token)
        {
            color = Some(palette.resolve(parsed, current_color));
        } else if let Some(length) = parse_shadow_length(token) {
            lengths.push(length);
        }
    }
    if lengths.len() < 2 {
        return None;
    }
    Some(ShadowLayer {
        offset: PhysicalPoint {
            x: lengths[0],
            y: lengths[1],
        },
        blur_radius: lengths.get(2).copied().unwrap_or(0.0).max(0.0),
        color: color.unwrap_or(current_color),
    })
}

/// The shadow's damage bounds: the run box displaced by the offset and grown
/// by the blur radius, which is where the rasterized shadow can reach.
fn text_shadow_bounds(shadow: &TextShadowPaint, run: PhysicalRect) -> PhysicalRect {
    let blur = shadow.blur_radius;
    PhysicalRect::new(
        run.origin.x + shadow.offset.x - blur,
        run.origin.y + shadow.offset.y - blur,
        run.size.width + blur * 2.0,
        run.size.height + blur * 2.0,
    )
}

// --- list markers -----------------------------------------------------------

/// The marker a list item renders, once `list-style-type` has been resolved
/// against the item's position in its list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListMarker {
    Bullet(ListMarkerShape),
    Ordered {
        ordinal: u32,
        kind: OrderedListStyle,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListStylePosition {
    Outside,
    Inside,
}

/// The `list-style-type` families this engine renders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListStyleType {
    None,
    Bullet(ListMarkerShape),
    Ordered(OrderedListStyle),
}

/// The ordered marker families named by CSS Lists Level 3 §3.1 that have a
/// direct textual form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderedListStyle {
    Decimal,
    DecimalLeadingZero,
    LowerAlpha,
    UpperAlpha,
    LowerLatin,
    UpperLatin,
    LowerRoman,
    UpperRoman,
}

impl ListStyleType {
    fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("none") {
            Some(Self::None)
        } else if value.eq_ignore_ascii_case("disc") {
            Some(Self::Bullet(ListMarkerShape::Disc))
        } else if value.eq_ignore_ascii_case("circle") {
            Some(Self::Bullet(ListMarkerShape::Circle))
        } else if value.eq_ignore_ascii_case("square") {
            Some(Self::Bullet(ListMarkerShape::Square))
        } else {
            OrderedListStyle::parse(value).map(Self::Ordered)
        }
    }
}

impl ListStylePosition {
    fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("inside") {
            Some(Self::Inside)
        } else if value.eq_ignore_ascii_case("outside") {
            Some(Self::Outside)
        } else {
            None
        }
    }
}

impl OrderedListStyle {
    fn parse(value: &str) -> Option<Self> {
        let kind = if value.eq_ignore_ascii_case("decimal") {
            Self::Decimal
        } else if value.eq_ignore_ascii_case("decimal-leading-zero") {
            Self::DecimalLeadingZero
        } else if value.eq_ignore_ascii_case("lower-alpha") {
            Self::LowerAlpha
        } else if value.eq_ignore_ascii_case("upper-alpha") {
            Self::UpperAlpha
        } else if value.eq_ignore_ascii_case("lower-latin") {
            Self::LowerLatin
        } else if value.eq_ignore_ascii_case("upper-latin") {
            Self::UpperLatin
        } else if value.eq_ignore_ascii_case("lower-roman") {
            Self::LowerRoman
        } else if value.eq_ignore_ascii_case("upper-roman") {
            Self::UpperRoman
        } else {
            return None;
        };
        Some(kind)
    }
}

/// True when the element generates a `::marker`, which CSS restricts to
/// `display: list-item` boxes.
fn is_list_item(style: &ComputedStyle) -> bool {
    matches!(
        style.typed("display"),
        Some(TypedPropertyValue::Display(Display::Normal {
            list_item: true,
            ..
        }))
    )
}

fn bullet_size(font_size: f32) -> f32 {
    (font_size * BULLET_RATIO).max(MARKER_MINIMUM)
}

fn marker_gap(font_size: f32) -> f32 {
    (font_size * MARKER_GAP_RATIO).max(MARKER_MINIMUM)
}

/// Where the marker box starts relative to the list item's content box.
/// `outside` places it before the content edge, separated by `gap`; `inside`
/// places it at the content origin so the item's own text follows it.
fn marker_origin_x(content: PhysicalRect, gap: f32, inside: bool, width: f32) -> f32 {
    if inside {
        content.origin.x
    } else {
        content.origin.x - gap - width
    }
}

/// Formats an ordinal in its ordered marker family. The `.` suffix is the
/// default `suff` of the UA counter styles.
fn format_list_marker(kind: OrderedListStyle, ordinal: u32) -> String {
    let text = match kind {
        OrderedListStyle::Decimal => ordinal.to_string(),
        OrderedListStyle::DecimalLeadingZero => format!("{ordinal:02}"),
        OrderedListStyle::LowerAlpha | OrderedListStyle::LowerLatin => {
            alphabetic_marker(ordinal, false)
        }
        OrderedListStyle::UpperAlpha | OrderedListStyle::UpperLatin => {
            alphabetic_marker(ordinal, true)
        }
        OrderedListStyle::LowerRoman => roman_marker(ordinal, false),
        OrderedListStyle::UpperRoman => roman_marker(ordinal, true),
    };
    format!("{text}.")
}

/// The alphabetic series of CSS Lists Level 3 §3.1: `a`..`z`, then `aa`..`zz`,
/// bijectively base-26.
///
/// The *Latin* series is specified as the Latin alphabet, which extends past
/// the 26 ASCII letters; only the ASCII part is implemented here, so the Latin
/// families render as their alphabetic counterparts. The Unicode extension is a
/// follow-up, not a silent difference: an ordinal past 26 already rolls over to
/// `aa`, which is where the two series agree.
fn alphabetic_marker(ordinal: u32, upper: bool) -> String {
    // CSS Lists 3 §3.1: the series repeats `a`..`z`, then `aa`..`zz`,
    // bijectively base-26, least significant letter first.
    if ordinal == 0 {
        return String::new();
    }
    let mut index = ordinal - 1;
    let mut letters: Vec<char> = Vec::new();
    while {
        letters.push((b'a' + u8::try_from(index % 26).unwrap_or(0)) as char);
        index /= 26;
        index > 0
    } {}
    let ordered = if upper {
        letters
            .into_iter()
            .map(|letter| letter.to_ascii_uppercase())
            .collect::<Vec<_>>()
    } else {
        letters
    };
    ordered.iter().rev().collect()
}

fn roman_marker(ordinal: u32, upper: bool) -> String {
    const VALUES: [(u32, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    // CSS Lists 3 §3.1 defines no roman representation past 3999; the
    // algorithm below produces empty text there, so the ordinal falls back to
    // its decimal form rather than an empty marker.
    if ordinal == 0 || ordinal > 3999 {
        return ordinal.to_string();
    }
    let mut remaining = ordinal;
    let mut text = String::new();
    for (value, symbol) in VALUES {
        while remaining >= value {
            text.push_str(symbol);
            remaining -= value;
        }
    }
    if upper {
        text.to_ascii_uppercase()
    } else {
        text
    }
}

/// The advance width a shaped run covers, which is the marker box width for an
/// ordered marker.
fn run_advance(run: &GlyphRun) -> f32 {
    run.glyphs.last().map_or(0.0, |glyph| {
        glyph.position.x + glyph.advance - glyphs_start(run)
    })
}

fn glyphs_start(run: &GlyphRun) -> f32 {
    run.glyphs.first().map_or(0.0, |glyph| glyph.position.x)
}

fn offset_run(run: GlyphRun, x: f32) -> GlyphRun {
    GlyphRun {
        glyphs: run
            .glyphs
            .into_iter()
            .map(|glyph| GlyphInstance {
                position: PhysicalPoint {
                    x: glyph.position.x + x,
                    ..glyph.position
                },
                ..glyph
            })
            .collect(),
        ..run
    }
}

fn border_paint(
    style: Option<&ComputedStyle>,
    geometry: &crate::layout::BoxGeometry,
    current_color: Color,
    palette: SystemPalette,
) -> BorderPaint {
    let style_at = |property, default| match style.and_then(|style| style.typed(property)) {
        Some(TypedPropertyValue::BorderStyle(value)) => *value,
        _ => default,
    };
    let color_at = |property| {
        style
            .and_then(|style| typed_color(style, property))
            .map_or(current_color, |color| palette.resolve(color, current_color))
    };
    BorderPaint {
        rect: geometry.border_rect(),
        widths: geometry.border,
        colors: [
            color_at("border-top-color"),
            color_at("border-right-color"),
            color_at("border-bottom-color"),
            color_at("border-left-color"),
        ],
        styles: [
            style_at("border-top-style", BorderStyle::None),
            style_at("border-right-style", BorderStyle::None),
            style_at("border-bottom-style", BorderStyle::None),
            style_at("border-left-style", BorderStyle::None),
        ],
        radii: corner_radii(style, geometry.border_rect()),
    }
}

#[cfg(test)]
mod tests {
    // Decoration, marker and shadow geometry is resolved from exact font-size
    // fractions, so the assertions below compare exact values on purpose.
    #![allow(
        clippy::float_cmp,
        reason = "geometry under test is computed from exact font-size fractions"
    )]
    use crate::css::cascade::{CascadeInput, CascadeOrigin};
    use crate::css::computed::{ComputationLimits, PropertyRegistry, compute_document_styles};
    use crate::css::properties::ObjectFit;
    use crate::css::selector::{MatchContext, parse_selector_list, select_all};
    use crate::css::stylesheet::parse_stylesheet;
    use crate::dom::{DomRevision, NodeId};
    use crate::html::{ParseOutput, parse_document};
    use crate::layout::{
        FormattingLimits, FragmentKind, LayoutOptions, PhysicalPoint, PhysicalRect, PhysicalSize,
        SimpleTextMeasurer, build_formatting_tree, layout_formatting_tree,
    };
    use crate::paint::{Color, CpuRasterizer, GlyphMask, GlyphMaskProvider};

    use super::{
        BorderPaint, BoxShadowPaint, Builder, ClipFillRule, ClipShape, CompositingReason,
        ConicGradient, CornerRadii, DisplayCommand, DisplayItem, DisplayItemId,
        DisplayList as PaintDisplayList, DisplayListBuildOutput, DisplayListBuilderOptions,
        FilterEffect, FilterOperation, GlyphId, GlyphInstance, GlyphRun, GradientStop, ImagePaint,
        ImageResourceId, LinearGradient, ListMarkerPaint, ListMarkerShape, MaskImage, MaskLayer,
        PaintCoordinateSpace, PaintPhase, RadialGradient, ReferenceTextShaper, StackingContext,
        SystemPalette, TextDecoration, TextDecorationLine, TextDecorationStyle, TextShadowPaint,
        TextShaper, Transform2D, build_display_list, build_display_list_with_images,
        build_display_list_with_images_clip_paths_and_containers, parse_conic_gradient,
        parse_linear_gradient, parse_radial_gradient,
    };
    use crate::layout::{EdgeSizes, FragmentId, StickyConstraint, StickyInsets};

    fn geometry() -> PhysicalRect {
        PhysicalRect::new(10.0, 20.0, 30.0, 40.0)
    }

    fn item(ordinal: u32, command: DisplayCommand) -> DisplayItem {
        DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: ordinal,
                phase: PaintPhase::Background,
                ordinal,
            },
            fragment: FragmentId::from_index(0),
            source: None,
            bounds: geometry(),
            coordinate_space: PaintCoordinateSpace::Document,
            command,
        }
    }

    /// Device conversion is one complete multiplication over the display list:
    /// a field missed here stays in CSS pixels and paints half-size, so this
    /// test names every geometric field rather than sampling one.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one assertion block per DisplayCommand variant documents the conversion contract"
    )]
    fn scaled_display_list_converts_every_geometric_command_field() {
        let stops = vec![GradientStop {
            offset: 0.25,
            color: Color::BLACK,
        }];
        let command = |command| item(0, command);
        let list = PaintDisplayList::from_items(
            DomRevision::default(),
            PhysicalSize {
                width: 100.0,
                height: 80.0,
            },
            vec![
                command(DisplayCommand::SolidRect {
                    rect: geometry(),
                    color: Color::BLACK,
                }),
                command(DisplayCommand::Border(BorderPaint {
                    rect: geometry(),
                    widths: EdgeSizes {
                        top: 1.0,
                        right: 2.0,
                        bottom: 3.0,
                        left: 4.0,
                    },
                    colors: [Color::BLACK; 4],
                    styles: [crate::css::properties::BorderStyle::Solid; 4],
                    radii: CornerRadii {
                        top_left: 1.0,
                        top_right: 2.0,
                        bottom_right: 3.0,
                        bottom_left: 4.0,
                    },
                })),
                command(DisplayCommand::BoxShadow(BoxShadowPaint {
                    rect: geometry(),
                    offset: PhysicalPoint { x: 2.0, y: 3.0 },
                    blur_radius: 4.0,
                    spread_radius: 5.0,
                    color: Color::BLACK,
                    inset: false,
                    radii: CornerRadii::default(),
                })),
                command(DisplayCommand::PushClip(ClipShape::RoundedRect {
                    rect: geometry(),
                    radii: CornerRadii {
                        top_left: 2.0,
                        top_right: 2.0,
                        bottom_right: 2.0,
                        bottom_left: 2.0,
                    },
                })),
                command(DisplayCommand::PushTransform(Transform2D {
                    scale_x: 2.0,
                    skew_x: 0.5,
                    skew_y: 0.25,
                    scale_y: 3.0,
                    translate_x: 10.0,
                    translate_y: 20.0,
                })),
                command(DisplayCommand::GlyphRun(GlyphRun {
                    font: super::FontInstanceId(7),
                    font_size: 14.0,
                    color: Color::BLACK,
                    glyphs: vec![GlyphInstance {
                        glyph: GlyphId(1),
                        position: PhysicalPoint { x: 10.0, y: 20.0 },
                        advance: 7.0,
                    }],
                })),
                command(DisplayCommand::TextDecoration(TextDecoration {
                    rect: geometry(),
                    color: Color::BLACK,
                    line: TextDecorationLine::Underline,
                    style: TextDecorationStyle::Solid,
                    thickness: 1.0,
                })),
                command(DisplayCommand::TextShadow(TextShadowPaint {
                    run: 1,
                    font: super::FontInstanceId(7),
                    font_size: 14.0,
                    offset: PhysicalPoint { x: 2.0, y: 3.0 },
                    blur_radius: 4.0,
                    color: Color::BLACK,
                })),
                command(DisplayCommand::ListMarker(ListMarkerPaint {
                    rect: geometry(),
                    color: Color::BLACK,
                    shape: ListMarkerShape::Disc,
                })),
                command(DisplayCommand::Image(ImagePaint {
                    resource: ImageResourceId(9),
                    destination: geometry(),
                    source: PhysicalRect::new(1.0, 2.0, 3.0, 4.0),
                    interpolate: true,
                    content_revision: None,
                })),
                command(DisplayCommand::LinearGradient(LinearGradient {
                    rect: geometry(),
                    start: PhysicalPoint { x: 1.0, y: 2.0 },
                    end: PhysicalPoint { x: 3.0, y: 4.0 },
                    stops: stops.clone(),
                    interpolation: None,
                    repeating: false,
                })),
                command(DisplayCommand::RadialGradient(RadialGradient {
                    rect: geometry(),
                    center: PhysicalPoint { x: 1.0, y: 2.0 },
                    radius_x: 3.0,
                    radius_y: 4.0,
                    stops: stops.clone(),
                    interpolation: None,
                    repeating: false,
                })),
                command(DisplayCommand::ConicGradient(ConicGradient {
                    rect: geometry(),
                    center: PhysicalPoint { x: 1.0, y: 2.0 },
                    from_angle: 0.5,
                    stops: stops.clone(),
                    interpolation: None,
                    repeating: false,
                })),
                command(DisplayCommand::PushStackingContext(StackingContext {
                    opacity: 0.5,
                    transform: Transform2D {
                        translate_x: 7.0,
                        translate_y: 9.0,
                        ..Transform2D::default()
                    },
                    blend_mode: super::BlendMode::Normal,
                    isolated: false,
                    reason: CompositingReason::Opacity,
                    filter: Some(FilterEffect {
                        operations: vec![
                            FilterOperation::Blur(3.0),
                            FilterOperation::DropShadow {
                                offset_x: 2.0,
                                offset_y: 1.0,
                                blur: 5.0,
                                color: Color::BLACK,
                            },
                        ],
                    }),
                    mask: Some(MaskLayer {
                        image: MaskImage::Raster {
                            resource: ImageResourceId(4),
                            destination: geometry(),
                        },
                        tile: geometry(),
                        clip: geometry(),
                        repeat_x: true,
                        repeat_y: false,
                    }),
                })),
                command(DisplayCommand::PushSticky(Box::new(StickyConstraint {
                    margin_rect: geometry(),
                    containing_block: PhysicalRect::new(0.0, 0.0, 100.0, 200.0),
                    insets: StickyInsets {
                        top: Some(10.0),
                        right: None,
                        bottom: Some(20.0),
                        left: Some(30.0),
                    },
                    scrollport: PhysicalSize {
                        width: 100.0,
                        height: 200.0,
                    },
                    scrollport_origin: PhysicalPoint { x: 5.0, y: 6.0 },
                    scroll_container: None,
                }))),
            ],
        );
        let scaled = list.scaled(2.0);
        assert_eq!(
            scaled.viewport,
            PhysicalSize {
                width: 200.0,
                height: 160.0
            }
        );
        assert_eq!(
            scaled.items()[0].bounds,
            PhysicalRect::new(20.0, 40.0, 60.0, 80.0)
        );
        let rect = PhysicalRect::new(20.0, 40.0, 60.0, 80.0);
        match &scaled.items()[0].command {
            DisplayCommand::SolidRect { rect, .. } => assert_eq!(*rect, rect_value(20.0, 40.0)),
            other => panic!("expected a solid rect, got {other:?}"),
        }
        match &scaled.items()[1].command {
            DisplayCommand::Border(border) => {
                assert_eq!(border.rect, rect);
                assert_eq!(
                    border.widths,
                    EdgeSizes {
                        top: 2.0,
                        right: 4.0,
                        bottom: 6.0,
                        left: 8.0
                    }
                );
                assert_eq!(border.radii.top_left, 2.0);
                assert_eq!(border.radii.bottom_left, 8.0);
            }
            other => panic!("expected a border, got {other:?}"),
        }
        match &scaled.items()[2].command {
            DisplayCommand::BoxShadow(shadow) => {
                assert_eq!(shadow.rect, rect);
                assert_eq!(shadow.offset, PhysicalPoint { x: 4.0, y: 6.0 });
                assert_eq!(shadow.blur_radius, 8.0);
                assert_eq!(shadow.spread_radius, 10.0);
            }
            other => panic!("expected a box shadow, got {other:?}"),
        }
        match &scaled.items()[3].command {
            DisplayCommand::PushClip(ClipShape::RoundedRect {
                rect: clip_rect,
                radii,
            }) => {
                assert_eq!(*clip_rect, rect);
                assert_eq!(radii.top_left, 4.0);
            }
            other => panic!("expected a rounded clip, got {other:?}"),
        }
        match &scaled.items()[4].command {
            DisplayCommand::PushTransform(transform) => {
                assert_eq!(transform.scale_x, 2.0);
                assert_eq!(transform.skew_x, 0.5);
                assert_eq!(transform.translate_x, 20.0);
                assert_eq!(transform.translate_y, 40.0);
            }
            other => panic!("expected a transform, got {other:?}"),
        }
        match &scaled.items()[5].command {
            DisplayCommand::GlyphRun(run) => {
                assert_eq!(run.font_size, 28.0);
                assert_eq!(run.glyphs[0].position, PhysicalPoint { x: 20.0, y: 40.0 });
                assert_eq!(run.glyphs[0].advance, 14.0);
            }
            other => panic!("expected glyphs, got {other:?}"),
        }
        match &scaled.items()[6].command {
            DisplayCommand::TextDecoration(decoration) => {
                assert_eq!(decoration.rect, rect);
                assert_eq!(decoration.thickness, 2.0);
            }
            other => panic!("expected a decoration, got {other:?}"),
        }
        match &scaled.items()[7].command {
            DisplayCommand::TextShadow(shadow) => {
                assert_eq!(shadow.font_size, 28.0);
                assert_eq!(shadow.offset, PhysicalPoint { x: 4.0, y: 6.0 });
                assert_eq!(shadow.blur_radius, 8.0);
            }
            other => panic!("expected a text shadow, got {other:?}"),
        }
        match &scaled.items()[8].command {
            DisplayCommand::ListMarker(marker) => assert_eq!(marker.rect, rect),
            other => panic!("expected a marker, got {other:?}"),
        }
        match &scaled.items()[9].command {
            DisplayCommand::Image(image) => {
                assert_eq!(image.destination, rect);
                assert_eq!(
                    image.source,
                    PhysicalRect::new(1.0, 2.0, 3.0, 4.0),
                    "source coordinates are decoded-image pixels"
                );
            }
            other => panic!("expected an image, got {other:?}"),
        }
        for index in 10..=12 {
            match &scaled.items()[index].command {
                DisplayCommand::LinearGradient(gradient) => {
                    assert_eq!(gradient.rect, rect);
                    assert_eq!(gradient.start, PhysicalPoint { x: 2.0, y: 4.0 });
                    assert_eq!(gradient.end, PhysicalPoint { x: 6.0, y: 8.0 });
                }
                DisplayCommand::RadialGradient(gradient) => {
                    assert_eq!(gradient.rect, rect);
                    assert_eq!(gradient.center, PhysicalPoint { x: 2.0, y: 4.0 });
                    assert_eq!(gradient.radius_x, 6.0);
                    assert_eq!(gradient.radius_y, 8.0);
                }
                DisplayCommand::ConicGradient(gradient) => {
                    assert_eq!(gradient.rect, rect);
                    assert_eq!(gradient.center, PhysicalPoint { x: 2.0, y: 4.0 });
                    assert_eq!(gradient.from_angle, 0.5);
                }
                other => panic!("expected a gradient, got {other:?}"),
            }
        }
        match &scaled.items()[13].command {
            DisplayCommand::PushStackingContext(context) => {
                assert_eq!(context.transform.translate_x, 14.0);
                assert_eq!(context.transform.translate_y, 18.0);
                let filter = context.filter.as_ref().expect("filter survives scaling");
                assert_eq!(filter.operations[0], FilterOperation::Blur(6.0));
                assert_eq!(
                    filter.operations[1],
                    FilterOperation::DropShadow {
                        offset_x: 4.0,
                        offset_y: 2.0,
                        blur: 10.0,
                        color: Color::BLACK,
                    }
                );
                let mask = context.mask.as_ref().expect("mask survives scaling");
                assert_eq!(mask.tile, rect);
                match &mask.image {
                    MaskImage::Raster { destination, .. } => assert_eq!(*destination, rect),
                    other => panic!("expected a raster mask, got {other:?}"),
                }
            }
            other => panic!("expected a stacking context, got {other:?}"),
        }
        match &scaled.items()[14].command {
            DisplayCommand::PushSticky(sticky) => {
                assert_eq!(sticky.margin_rect, rect);
                assert_eq!(
                    sticky.containing_block,
                    PhysicalRect::new(0.0, 0.0, 200.0, 400.0)
                );
                assert_eq!(sticky.insets.top, Some(20.0));
                assert_eq!(sticky.insets.bottom, Some(40.0));
                assert_eq!(sticky.insets.left, Some(60.0));
                assert_eq!(
                    sticky.scrollport,
                    PhysicalSize {
                        width: 200.0,
                        height: 400.0
                    }
                );
                assert_eq!(sticky.scrollport_origin, PhysicalPoint { x: 10.0, y: 12.0 });
            }
            other => panic!("expected a sticky scope, got {other:?}"),
        }
        assert_eq!(list.scaled(f32::NAN).viewport, list.viewport);
    }

    fn rect_value(x: f32, y: f32) -> PhysicalRect {
        PhysicalRect::new(x, y, 60.0, 80.0)
    }

    struct SizedGlyphMasks {
        requested: std::sync::Mutex<Vec<f32>>,
    }

    impl GlyphMaskProvider for SizedGlyphMasks {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the fixture font sizes are positive integers"
        )]
        fn mask(
            &self,
            _font: super::FontInstanceId,
            _glyph: GlyphId,
            font_size: f32,
        ) -> Option<GlyphMask> {
            self.requested.lock().expect("request log").push(font_size);
            let size = font_size.round().max(1.0) as u32;
            Some(GlyphMask {
                width: size,
                height: size,
                left: 0,
                top: i32::try_from(size).expect("glyph mask is small"),
                coverage: vec![255; size as usize * size as usize],
            })
        }
    }

    fn glyph_list(font_size: f32, viewport: PhysicalSize) -> PaintDisplayList {
        PaintDisplayList::from_items(
            DomRevision::default(),
            viewport,
            vec![item(
                0,
                DisplayCommand::GlyphRun(GlyphRun {
                    font: super::FontInstanceId(0),
                    font_size,
                    color: Color::BLACK,
                    glyphs: vec![GlyphInstance {
                        glyph: GlyphId(65),
                        position: PhysicalPoint {
                            x: 0.0,
                            y: font_size,
                        },
                        advance: font_size * 0.5,
                    }],
                }),
            )]
            .into_iter()
            .map(|mut item| {
                item.bounds = PhysicalRect::new(0.0, 0.0, viewport.width, viewport.height);
                item
            })
            .collect(),
        )
    }

    fn ink_bbox(surface: &crate::paint::Surface) -> (u32, u32) {
        let mut width = 0;
        let mut height = 0;
        for y in 0..surface.height() {
            for x in 0..surface.width() {
                if surface.pixel(x, y) == Some(Color::BLACK) {
                    width = width.max(x + 1);
                    height = height.max(y + 1);
                }
            }
        }
        (width, height)
    }

    /// A high-DPI raster must request glyph masks at the scaled font size. If
    /// only the destination rectangle were doubled, the mask would stay 14px
    /// and the rasterizer would upscale a CSS-resolution bitmap.
    #[test]
    fn device_scale_rasterizes_text_at_the_scaled_font_size() {
        let masks = SizedGlyphMasks {
            requested: std::sync::Mutex::new(Vec::new()),
        };
        let logical = glyph_list(
            14.0,
            PhysicalSize {
                width: 40.0,
                height: 40.0,
            },
        );
        let one = CpuRasterizer.rasterize(&logical, Color::WHITE, &masks);
        let two = CpuRasterizer.rasterize(&logical.scaled(2.0), Color::WHITE, &masks);
        assert_eq!((one.surface.width(), one.surface.height()), (40, 40));
        assert_eq!((two.surface.width(), two.surface.height()), (80, 80));
        assert_eq!(ink_bbox(&one.surface), (14, 14));
        assert_eq!(
            ink_bbox(&two.surface),
            (28, 28),
            "the 2x raster must contain a 28px glyph mask, not a doubled 14px bitmap"
        );
        assert_eq!(
            *masks.requested.lock().expect("request log"),
            vec![14.0, 28.0],
            "the mask provider sees the device font size"
        );
    }

    /// The one thing that must never be true of the reference path: the width
    /// layout measured a run at and the width the shaper gives its glyphs are
    /// different numbers.
    ///
    /// Both halves read the request off the same [`crate::layout::TextStyle`]
    /// and both resolve it through the same nominal face, so this holds for
    /// every request - which is the property worth having, because a text run's
    /// fragment rect and its glyph run are produced by two different functions
    /// that could each be right about a different font.
    #[test]
    fn the_reference_path_measures_and_shapes_with_the_same_face() {
        use crate::layout::SimpleTextMeasurer;
        use crate::layout::{
            FontRequest, FontStyle, FontSynthesis, TextMeasure, TextMeasurer, TextStyle,
            nominal_advance, nominal_face,
        };

        for family in [
            "sans-serif",
            "monospace",
            "serif",
            "system-ui",
            "\"No Such Font\"",
        ] {
            for style in [
                FontStyle::Normal,
                FontStyle::Italic,
                FontStyle::Oblique(14.0),
                FontStyle::Oblique(-20.0),
            ] {
                for weight in [100_u16, 400, 500, 700, 900] {
                    let request = FontRequest {
                        family,
                        weight,
                        style,
                        synthesis: FontSynthesis::default(),
                    };
                    for text in [
                        "Rendering",
                        "Rendering \u{6e32}\u{67d3}",
                        "a b  c",
                        "iiii WWWW",
                    ] {
                        let measured: TextMeasure = SimpleTextMeasurer.measure(
                            text,
                            TextStyle {
                                font_size: 32.0,
                                line_height: 38.4,
                                font: request,
                            },
                        );
                        let shaped = ReferenceTextShaper.shape_font(
                            text,
                            &request,
                            32.0,
                            PhysicalPoint { x: 0.0, y: 0.0 },
                            Color::BLACK,
                        );
                        let drawn: f32 = shaped.glyphs.iter().map(|glyph| glyph.advance).sum();
                        assert!(
                            (measured.advance - drawn).abs() < 1e-4,
                            "{family} {style:?} {weight} measured {text:?} at {} but \
                             shaped it at {drawn}",
                            measured.advance
                        );
                        // And the two must be the nominal face's own number, so a
                        // future change to either half cannot quietly disagree.
                        assert!(
                            (measured.advance
                                - nominal_advance(nominal_face(&request), text, 32.0))
                            .abs()
                                < 1e-4
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn gradient_background_layers_clip_to_their_own_rounded_areas() {
        let output = parse_document("<!doctype html><body><div id=box></div></body>");
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #box { display:block; width:80px; height:40px; border:2px solid transparent; border-radius:12px; background:linear-gradient(#ffffff,#ffffff) padding-box, linear-gradient(#3377fe,#ba59ff) border-box }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        let selector = parse_selector_list("#box").unwrap();
        let box_node = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];

        let clips = display
            .list
            .items()
            .iter()
            .filter(|item| item.source == Some(box_node))
            .filter_map(|item| match &item.command {
                DisplayCommand::PushClip(ClipShape::RoundedRect { rect, radii }) => {
                    Some((*rect, *radii))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        // Border-box layer clip: the rounded border rect.
        assert!(
            clips.iter().any(|(rect, radii)| {
                *rect == PhysicalRect::new(0.0, 0.0, 84.0, 44.0)
                    && (radii.top_left - 12.0).abs() < f32::EPSILON
            }),
            "missing rounded border-box clip: {clips:?}"
        );
        // Padding-box layer clip: the rounded padding rect with inset radii.
        assert!(
            clips.iter().any(|(rect, radii)| {
                *rect == PhysicalRect::new(2.0, 2.0, 80.0, 40.0)
                    && (radii.top_left - 10.0).abs() < f32::EPSILON
            }),
            "missing rounded padding-box clip: {clips:?}"
        );
    }

    #[test]
    fn css_clip_path_basic_shapes_reach_the_display_list() {
        let output = parse_document(
            "<!doctype html><body><div id=inset></div><div id=circle></div><div id=poly></div></body>",
        );
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } div { display:block; width:80px; height:40px } \
             #inset { clip-path: inset(5px 10px 15px 20px round 4px) } \
             #circle { clip-path: circle(20px at 30px 10px) } \
             #poly { clip-path: polygon(0 0, 100% 0, 0 100%) }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        let node = |id: &str| {
            let selector = parse_selector_list(&format!("#{id}")).unwrap();
            select_all(
                &output.dom,
                output.dom.document(),
                &selector,
                &MatchContext::default(),
            )[0]
        };
        let clips = |source: NodeId| {
            display
                .list
                .items()
                .iter()
                .filter(|item| item.source == Some(source))
                .filter_map(|item| match &item.command {
                    DisplayCommand::PushClip(shape) => Some(*shape),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        let inset = clips(node("inset"));
        assert!(
            inset.iter().any(|shape| matches!(
                shape,
                ClipShape::RoundedRect { rect, radii }
                    if *rect == PhysicalRect::new(20.0, 5.0, 50.0, 20.0)
                        && (radii.top_left - 4.0).abs() < f32::EPSILON
            )),
            "{inset:?}"
        );
        let circle = clips(node("circle"));
        assert!(
            circle.iter().any(|shape| matches!(
                shape,
                ClipShape::Circle { center, radius }
                    if *center == PhysicalPoint { x: 30.0, y: 50.0 }
                        && (*radius - 20.0).abs() < f32::EPSILON
            )),
            "{circle:?}"
        );
        let polygon = clips(node("poly"));
        assert!(
            polygon.iter().any(|shape| matches!(
                shape,
                ClipShape::Polygon { count, fill_rule, .. }
                    if usize::from(*count) == 3 && *fill_rule == ClipFillRule::NonZero
            )),
            "{polygon:?}"
        );
    }

    #[test]
    fn css_clip_path_path_reference_box_and_calc_are_resolved() {
        let output = parse_document(
            "<!doctype html><body><div id=path></div><div id=padding></div><div id=calc></div></body>",
        );
        let sheet = parse_stylesheet(
            r"html, body { display:block; margin:0 } div { display:block; width:80px; height:40px }
              #path { clip-path: path('M0 0 H20 V20 H0 Z') }
              #padding { padding:10px; border:2px solid transparent; clip-path: inset(0) padding-box }
              #calc { clip-path: inset(calc(5px + 5px)) }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        let clips = |id: &str| {
            let selector = parse_selector_list(&format!("#{id}")).unwrap();
            let node = select_all(
                &output.dom,
                output.dom.document(),
                &selector,
                &MatchContext::default(),
            )[0];
            display
                .list
                .items()
                .iter()
                .filter(|item| item.source == Some(node))
                .filter_map(|item| match &item.command {
                    DisplayCommand::PushClip(shape) => Some(*shape),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        assert!(
            clips("path").iter().any(|shape| matches!(
                shape,
                ClipShape::Polygon { points, count, .. }
                    if usize::from(*count) == 5
                        && points[1] == PhysicalPoint { x: 20.0, y: 0.0 }
                        && points[2] == PhysicalPoint { x: 20.0, y: 20.0 }
            )),
            "{:?}",
            clips("path")
        );
        assert!(
            clips("padding").iter().any(|shape| matches!(
                shape,
                ClipShape::Rect(rect)
                    if rect.origin == PhysicalPoint { x: 2.0, y: 42.0 }
                        && rect.size.width == 100.0
                        && rect.size.height == 60.0
            )),
            "{:?}",
            clips("padding")
        );
        assert!(
            clips("calc").iter().any(|shape| matches!(
                shape,
                ClipShape::Rect(rect)
                    if rect.origin == PhysicalPoint { x: 10.0, y: 114.0 }
                        && rect.size.width == 60.0
                        && rect.size.height == 20.0
            )),
            "{:?}",
            clips("calc")
        );
    }

    #[test]
    fn ordinary_block_backgrounds_paint_below_floats_without_losing_nested_content() {
        let (_, display) = paint_body(
            "<div id=root><div id=left></div><div id=right></div><div id=box><div id=nested><span id=marker></span></div></div><div id=after></div></div>",
            "html,body,div{display:block;margin:0;padding:0} #root{width:240px;overflow:hidden} #left{float:left;width:60px;height:40px;background:orange} #right{float:right;width:50px;height:30px;background:purple} #box{height:24px;background:red;border-bottom:2px solid #112233} #nested{background:yellow;font:10px/20px sans-serif} #marker{display:inline-block;vertical-align:top;width:60px;height:20px;background:green} #after{height:20px;background:aqua}",
        );
        let raster =
            CpuRasterizer.rasterize(&display.list, Color::WHITE, &crate::paint::NoGlyphMasks);
        // Chrome 159 actual pixels: block backgrounds and border occupy
        // the full normal box, while the floats cover them. A nested line
        // occupies only the available band, and aqua resumes below them.
        for (x, y, color) in [
            (30, 10, Color::rgb(255, 165, 0)),
            (210, 10, Color::rgb(128, 0, 128)),
            (70, 10, Color::rgb(0, 128, 0)),
            (140, 10, Color::rgb(255, 255, 0)),
            (140, 24, Color::rgb(17, 34, 51)),
            (210, 35, Color::rgb(0, 255, 255)),
            (30, 35, Color::rgb(255, 165, 0)),
            (30, 43, Color::rgb(0, 255, 255)),
        ] {
            assert_eq!(raster.surface.pixel(x, y), Some(color), "pixel {x},{y}");
        }
    }

    #[test]
    fn empty_positioned_after_paints_its_background_over_in_flow_content() {
        let (_, display) = paint_body(
            "<div id=parent><div id=mark></div></div>",
            "html,body{display:block;margin:0;background:white}
             #parent{display:block;position:relative;background:lime;
                     width:160px;height:100px;margin:20px}
             #mark{display:block;background:red;width:80px;height:60px}
             #parent::after{content:'';position:absolute;left:5px;top:5px;
                        width:100px;height:70px;background:white}",
        );
        let items = display.list.items();
        let mark = items
            .iter()
            .position(|item| {
                matches!(
                    item.command, DisplayCommand::SolidRect { color, .. }
                        if color == Color::rgba(255,0,0,255)
                )
            })
            .expect("the in-flow red rectangle paints");
        let cover = items
            .iter()
            .position(|item| {
                matches!(
                    item.command, DisplayCommand::SolidRect { rect, color }
                        if color == Color::rgba(255,255,255,255)
                            && rect.size.width.to_bits() == 100.0_f32.to_bits()
                            && rect.size.height.to_bits() == 70.0_f32.to_bits()
                )
            })
            .expect("empty ::after must paint its own background");
        assert!(mark < cover);
        assert_eq!(items[cover].source, None, "generated boxes have no DOM id");
    }

    #[test]
    fn generated_principal_box_groups_its_own_text_effect_once() {
        let (_, display) = paint_body(
            "<div id=host></div>",
            "html,body,div{display:block}
             #host::before{content:'Text';display:block;width:100px;height:30px;
                           background:red;opacity:.5}",
        );
        let items = display.list.items();
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item.command, DisplayCommand::PushStackingContext(_)))
                .count(),
            1,
            "the generated text must not get a second opacity group"
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(
                    item.command, DisplayCommand::SolidRect { color, .. }
                        if color == Color::rgba(255,0,0,255)
                ))
                .count(),
            1,
            "borrowed styles must not paint a generated background twice"
        );
        assert!(
            items
                .iter()
                .any(|item| matches!(item.command, DisplayCommand::GlyphRun(_)))
        );
    }

    #[test]
    fn text_does_not_repeat_the_principal_box_effects() {
        for effect in ["opacity:.5", "filter:blur(2px)", "clip-path:inset(2px)"] {
            let (_, display) = paint_body(
                "<p>one line of text</p>",
                &format!("html,body,p{{display:block}} p{{{effect}}}"),
            );
            let count = display
                .list
                .items()
                .iter()
                .filter(|item| matches!(item.command, DisplayCommand::PushStackingContext(_)))
                .count();
            assert_eq!(count, 1, "{effect}");
        }
    }

    #[test]
    fn display_list_contains_background_border_glyphs_and_opacity_group() {
        let output = parse_document("<!doctype html><body><p>paint me</p></body>");
        let sheet = parse_stylesheet(
            "html, body, p { display:block } html { background-color:#102030 } p { background-color:#336699; color:white; opacity:.5; border-left-width:2px; border-left-style:solid; border-left-color:red }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        assert_eq!(display.diagnostics, []);
        assert!(
            display
                .list
                .items()
                .iter()
                .any(|item| { matches!(item.command, DisplayCommand::SolidRect { .. }) })
        );
        assert!(
            display
                .list
                .items()
                .iter()
                .any(|item| { matches!(item.command, DisplayCommand::Border(_)) })
        );
        assert!(
            display
                .list
                .items()
                .iter()
                .any(|item| { matches!(item.command, DisplayCommand::GlyphRun(_)) })
        );
        assert!(
            display
                .list
                .items()
                .iter()
                .any(|item| { matches!(item.command, DisplayCommand::PushStackingContext(_)) })
        );
        assert!(display.list.items().iter().any(|item| {
            matches!(
                item.command,
                DisplayCommand::SolidRect { rect, color }
                    if rect == PhysicalRect::new(0.0, 0.0, 1_280.0, 720.0)
                        && color == Color::rgb(0x10, 0x20, 0x30)
            )
        }));
    }

    #[test]
    fn atomic_inline_box_emits_its_own_background_and_border() {
        let output = parse_document("<!doctype html><body>before<a id=tile>inside</a>after</body>");
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #tile { display:inline-block; width:80px; height:20px; padding-left:4px; padding-right:4px; background-color:#123456; border-left-width:2px; border-left-style:solid; border-right-width:2px; border-right-style:solid }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        let selector = parse_selector_list("#tile").unwrap();
        let tile = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];

        assert!(display.list.items().iter().any(|item| {
            item.source == Some(tile)
                && matches!(
                    item.command,
                    DisplayCommand::SolidRect { rect, color }
                        if (rect.size.width - 92.0).abs() < f32::EPSILON
                            && color == Color::rgb(0x12, 0x34, 0x56)
                )
        }));
        assert!(display.list.items().iter().any(|item| {
            item.source == Some(tile) && matches!(item.command, DisplayCommand::Border(_))
        }));
    }

    #[test]
    fn linear_gradient_background_becomes_a_paint_command() {
        let output =
            parse_document("<!doctype html><body><button id=search>百度一�?/button></body>");
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #search { display:block; width:120px; height:40px; color:white; background:linear-gradient(90deg, #286aff, #9f66ff); }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        assert!(display.list.items().iter().any(|item| {
            matches!(
                &item.command,
                DisplayCommand::LinearGradient(gradient)
                    if gradient.stops.len() == 2
                        && gradient.rect.size.width > 0.0
                        && gradient.rect.size.height > 0.0
            )
        }));
    }

    #[test]
    fn gradient_stops_expand_multi_position_and_default_placement() {
        let palette = SystemPalette::default();
        let rect = PhysicalRect::new(0.0, 0.0, 100.0, 50.0);
        let linear = parse_linear_gradient(
            "repeating-linear-gradient(90deg, red 10% 20%, blue)",
            rect,
            palette,
            Color::BLACK,
            16.0,
            PhysicalSize {
                width: 100.0,
                height: 50.0,
            },
        )
        .expect("repeating linear gradient");
        assert!(linear.repeating);
        let offsets = linear
            .stops
            .iter()
            .map(|stop| stop.offset)
            .collect::<Vec<_>>();
        assert_eq!(offsets, vec![0.1, 0.2, 1.0]);
        assert_eq!(linear.stops[0].color, linear.stops[1].color);

        let radial = parse_radial_gradient(
            "repeating-radial-gradient(circle at center, red 0% 25%, blue 25% 50%)",
            rect,
            palette,
            Color::BLACK,
            16.0,
            PhysicalSize {
                width: 100.0,
                height: 50.0,
            },
        )
        .expect("repeating radial gradient");
        assert!(radial.repeating);
        let offsets = radial
            .stops
            .iter()
            .map(|stop| stop.offset)
            .collect::<Vec<_>>();
        assert_eq!(offsets, vec![0.0, 0.25, 0.25, 0.5]);

        let positional = parse_linear_gradient(
            "linear-gradient(red, yellow, blue 20%)",
            rect,
            palette,
            Color::BLACK,
            16.0,
            PhysicalSize {
                width: 100.0,
                height: 50.0,
            },
        )
        .expect("positional linear gradient");
        let offsets = positional
            .stops
            .iter()
            .map(|stop| stop.offset)
            .collect::<Vec<_>>();
        assert_eq!(offsets, vec![0.0, 0.1, 0.2]);

        let conic = parse_conic_gradient(
            "conic-gradient(from 0.25turn at 25% 75%, red 10% 20%, blue)",
            rect,
            palette,
            Color::BLACK,
            16.0,
            PhysicalSize {
                width: 100.0,
                height: 50.0,
            },
        )
        .expect("conic gradient");
        assert!((conic.from_angle - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        assert_eq!(conic.center, PhysicalPoint { x: 25.0, y: 37.5 });
        let offsets = conic
            .stops
            .iter()
            .map(|stop| stop.offset)
            .collect::<Vec<_>>();
        assert_eq!(offsets, vec![0.1, 0.2, 1.0]);
        assert_eq!(conic.stops[0].color, conic.stops[1].color);

        let at_only = parse_conic_gradient(
            "conic-gradient(at 10% 20%, red, blue)",
            rect,
            palette,
            Color::BLACK,
            16.0,
            PhysicalSize {
                width: 100.0,
                height: 50.0,
            },
        )
        .expect("at-only conic gradient");
        assert_eq!(at_only.center, PhysicalPoint { x: 10.0, y: 10.0 });
        assert!((at_only.from_angle - 0.0).abs() <= f32::EPSILON);
    }

    #[test]
    fn gradient_stop_lengths_hints_and_single_colors_keep_their_used_values() {
        let rect = PhysicalRect::new(0.0, 0.0, 100.0, 50.0);
        let viewport = PhysicalSize {
            width: 800.0,
            height: 600.0,
        };
        let palette = SystemPalette::default();
        let linear =
            |value| parse_linear_gradient(value, rect, palette, Color::BLACK, 16.0, viewport);
        let length_stops =
            linear("linear-gradient(90deg, red -25px, yellow calc(25% + 25px), blue 150px)")
                .expect("actual length-percentage stop positions");
        assert_eq!(
            length_stops
                .stops
                .iter()
                .map(|stop| stop.offset)
                .collect::<Vec<_>>(),
            vec![-0.25, 0.5, 1.5]
        );
        let radial = parse_radial_gradient(
            "radial-gradient(circle 40px, red -10px, blue 50px)",
            rect,
            palette,
            Color::BLACK,
            16.0,
            viewport,
        )
        .unwrap();
        assert_eq!(
            radial
                .stops
                .iter()
                .map(|stop| stop.offset)
                .collect::<Vec<_>>(),
            vec![-0.25, 1.25]
        );
        let conic = parse_conic_gradient(
            "conic-gradient(red -90deg, blue 450deg)",
            rect,
            palette,
            Color::BLACK,
            16.0,
            viewport,
        )
        .unwrap();
        assert_eq!(
            conic
                .stops
                .iter()
                .map(|stop| stop.offset)
                .collect::<Vec<_>>(),
            vec![-0.25, 1.25]
        );
        let hint = linear("linear-gradient(90deg, red 0px, 25px, blue 100px)").unwrap();
        assert_eq!(
            super::super::color::rgba_to_color(
                hint.interpolation.as_ref().unwrap()[0].sample(0.25)
            ),
            Color::rgb(128, 0, 128)
        );
        assert_eq!(linear("linear-gradient(red)").unwrap().stops.len(), 1);
        assert!(linear("linear-gradient(red 0deg, blue)").is_none());
        assert!(linear("linear-gradient(red, 20%, 30%, blue)").is_none());
        assert!(linear("linear-gradient(red, 20%)").is_none());
        assert!(linear("linear-gradient(red, garbage, blue)").is_none());
        // Legacy opaque stops retain their compact integer raster path.
        assert!(
            linear("linear-gradient(red, hsl(240 100% 50%))")
                .unwrap()
                .interpolation
                .is_none()
        );
        // The presence of any non-sRGB-interpolating color selects Oklab.
        assert!(
            linear("linear-gradient(rgb(none 255 0), red)")
                .unwrap()
                .interpolation
                .is_some()
        );
        assert!(
            linear("linear-gradient(color(srgb 1 0 0), blue)")
                .unwrap()
                .interpolation
                .is_some()
        );
    }

    #[test]
    fn conic_gradient_background_becomes_a_paint_command() {
        let output = parse_document("<!doctype html><body><div id=cone></div></body>");
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #cone { display:block; width:80px; height:40px; background:conic-gradient(from 45deg at 25% 25%, red, blue); }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        assert!(display.list.items().iter().any(|item| {
            matches!(
                &item.command,
                DisplayCommand::ConicGradient(gradient)
                    if gradient.stops.len() == 2
                        && (gradient.from_angle - std::f32::consts::FRAC_PI_4).abs() < 1e-6
                        && gradient.center.x > gradient.rect.origin.x
                        && gradient.center.y > gradient.rect.origin.y
            )
        }));
    }

    #[test]
    fn rounded_box_emits_rounded_clip_and_box_shadow() {
        let output = parse_document("<!doctype html><body><div id=card>card</div></body>");
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #card { display:block; width:120px; height:40px; border-radius:12px; background-color:#ffffff; box-shadow:0 4px 12px rgba(0,0,0,.25) }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );

        assert_eq!(display.diagnostics, []);
        assert!(display.list.items().iter().any(|item| {
            matches!(
                &item.command,
                DisplayCommand::PushClip(ClipShape::RoundedRect { radii, .. })
                    if radii.top_left > 0.0
            )
        }));
        assert!(display.list.items().iter().any(|item| {
            matches!(
                &item.command,
                DisplayCommand::BoxShadow(shadow)
                    if (shadow.blur_radius - 12.0).abs() < f32::EPSILON
                        && (shadow.offset.y - 4.0).abs() < f32::EPSILON
                        && shadow.color == Color::rgba(0, 0, 0, 64)
            )
        }));
    }

    #[test]
    fn overflow_hidden_wraps_descendants_in_a_padding_clip() {
        let output =
            parse_document("<!doctype html><body><div id=clip><span>child</span></div></body>");
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #clip { display:block; width:100px; height:20px; padding:4px; overflow-x:hidden; overflow-y:hidden; background-color:#123456 }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        let selector = parse_selector_list("#clip").unwrap();
        let clip_node = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let items: Vec<_> = display
            .list
            .items()
            .iter()
            .filter(|item| item.source == Some(clip_node))
            .collect();
        assert!(items.iter().any(|item| {
            matches!(item.command, DisplayCommand::PushClip(ClipShape::Rect(rect)) if rect.size.width > 0.0 && rect.size.height > 0.0)
        }));
        assert!(
            items
                .iter()
                .any(|item| matches!(item.command, DisplayCommand::PopClip))
        );
    }

    #[test]
    fn anonymous_inline_boxes_do_not_repaint_the_elements_box_decorations() {
        // The inline-level wrapper generated by an inline-block borrows the
        // element's formatting node so inherited properties reach its content.
        // Its geometry is the padding box, and painting the element's
        // background and border there would paint every inline-block twice -
        // the second pass can cover the element's own top border.
        let output = parse_document(
            "<!doctype html><body><div id=host><div id=ib><div>label</div></div></div></body>",
        );
        let sheet = parse_stylesheet(concat!(
            "html, body, div { display:block; margin:0; padding:0 } ",
            "#host { width:200px; height:80px; background:#fff } ",
            "#ib { display:inline-block; width:120px; height:40px; ",
            "background-color:#123456; border:2px solid #000; border-radius:6px }",
        ));
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        let decorated = |command: &DisplayCommand| {
            matches!(
                command,
                DisplayCommand::SolidRect { .. }
                    | DisplayCommand::Border(_)
                    | DisplayCommand::LinearGradient(_)
            )
        };
        let anonymous = display
            .list
            .items()
            .iter()
            .filter(|item| item.source.is_none() && decorated(&item.command))
            .count();
        assert_eq!(
            anonymous, 0,
            "an anonymous inline box must not paint the element's backgrounds or borders"
        );
        // The element itself still paints its single background and border.
        let selector = parse_selector_list("#ib").unwrap();
        let ib = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        assert!(display.list.items().iter().any(|item| {
            item.source == Some(ib)
                && matches!(
                    item.command,
                    DisplayCommand::SolidRect { color, .. }
                        if color == Color::rgb(0x12, 0x34, 0x56)
                )
        }));
        assert!(display.list.items().iter().any(|item| {
            item.source == Some(ib) && matches!(item.command, DisplayCommand::Border(_))
        }));
    }

    #[test]
    fn anonymous_line_boxes_do_not_clip_positioned_children() {
        // The absolutely positioned button is statically placed in an
        // anonymous line box that inherits the parent's style source. Its
        // `overflow:hidden` is a non-inherited property; clipping the line box
        // to it crops the button, which is positioned outside that line.
        let output = parse_document(
            "<!doctype html><body><div id=box><div style='height:44px'></div>\
             <button id=button style='position:absolute;right:0;top:24px;transform:translateY(-50%);background:#ff0'>ABC</button>\
             </div></body>",
        );
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #box { position:relative; display:block; width:352px; height:62px; overflow:hidden } #button { display:inline-block; border:0 }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        assert!(
            !display
                .list
                .items()
                .iter()
                .any(|item| item.source.is_none()
                    && matches!(item.command, DisplayCommand::PushClip(_))),
            "an anonymous line box must not emit an overflow clip"
        );
        // The button's own background and text are still painted.
        assert!(display.list.items().iter().any(|item| {
            matches!(
                &item.command,
                DisplayCommand::SolidRect { color, .. }
                    if *color == Color::rgb(255, 255, 0)
            )
        }));
    }

    #[test]
    fn overflow_visible_does_not_emit_a_clip() {
        let output = parse_document("<!doctype html><body><div id=box>child</div></body>");
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } #box { display:block; overflow:visible }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        assert!(!display.list.items().iter().any(|item| matches!(
            item.command,
            DisplayCommand::PushClip(_) | DisplayCommand::PopClip
        )));
    }

    fn decoded_cover_resources(cover: NodeId) -> crate::image::ImageResources {
        let mut images = crate::image::ImageResources::default();
        let key = crate::image::ImageResourceKey {
            owner: cover,
            requested_url: url::Url::parse("https://example.test/cover.png").unwrap(),
            source_snapshot: String::new(),
            source: crate::image::ImageSource::Element,
            selection_context: crate::image::ImageSelectionContext::default(),
        };
        let decoded = crate::image::DecodedImage::from_pixels(
            672,
            378,
            vec![Color::rgb(255, 0, 0); 672 * 378],
        )
        .unwrap();
        images
            .insert(key, decoded, crate::image::ImageLimits::default())
            .unwrap();
        images
    }

    fn cover_image_paints(
        display: &crate::paint::DisplayListBuildOutput,
        cover: NodeId,
    ) -> Vec<&ImagePaint> {
        display
            .list
            .items()
            .iter()
            .filter(|item| item.source == Some(cover))
            .filter_map(|item| match &item.command {
                DisplayCommand::Image(paint) => Some(paint),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn padding_top_hack_wrapper_paints_decoded_absolute_image() {
        let output = parse_document(
            "<!doctype html><body><div id=wrap><img id=cover src='cover.png'></div></body>",
        );
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } \
             #wrap { display:block; position:relative; width:400px; padding-top:56.25%; background-color:#f1f2f3 } \
             #cover { position:absolute; top:0; left:0; display:block; width:100%; height:100% }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions {
                viewport: crate::layout::PhysicalSize {
                    width: 400.0,
                    height: 300.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
        );
        let selector = parse_selector_list("#cover").unwrap();
        let cover = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let images = decoded_cover_resources(cover);
        let display = build_display_list_with_images(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
            Some(&images),
        );
        assert_eq!(display.diagnostics, []);

        // The wrapper's padding-top hack gives it a 400x225 padding box while
        // its content box stays empty; the absolute cover must still draw the
        // decoded bitmap across that box.
        let paints = cover_image_paints(&display, cover);
        assert_eq!(paints.len(), 1);
        assert_eq!(
            paints[0].destination,
            PhysicalRect::new(0.0, 0.0, 400.0, 225.0)
        );
        assert!(paints[0].destination.size.width > 0.0);
        assert!(paints[0].destination.size.height > 0.0);
        assert_eq!(paints[0].source, PhysicalRect::new(0.0, 0.0, 672.0, 378.0));
        assert_eq!(
            images
                .get(paints[0].resource)
                .expect("decoded bitmap stays registered")
                .intrinsic_size(),
            (672, 378)
        );
    }

    #[test]
    fn absolute_cover_image_survives_a_static_intermediate_wrapper() {
        let output = parse_document(
            "<!doctype html><body><div id=wrap><a id=link><img id=cover src='cover.png'></a></div></body>",
        );
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } \
             #wrap { display:block; position:relative; width:400px; padding-top:56.25%; background-color:#f1f2f3 } \
             #link { display:block } \
             #cover { position:absolute; top:0; left:0; display:block; width:100%; height:100% }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions {
                viewport: crate::layout::PhysicalSize {
                    width: 400.0,
                    height: 300.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
        );
        let selector = parse_selector_list("#cover").unwrap();
        let cover = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let images = decoded_cover_resources(cover);
        let display = build_display_list_with_images(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
            Some(&images),
        );
        assert_eq!(display.diagnostics, []);

        // The static intermediate collapses, so the absolute cover's laid-out
        // box is degenerate. Paint must still recover the wrapper's padding
        // box (the cover's CSS containing block) and draw the bitmap.
        let paints = cover_image_paints(&display, cover);
        assert_eq!(paints.len(), 1);
        assert_eq!(
            paints[0].destination,
            PhysicalRect::new(0.0, 0.0, 400.0, 225.0)
        );
        assert!(paints[0].destination.size.width > 0.0);
        assert!(paints[0].destination.size.height > 0.0);
        assert_eq!(
            images
                .get(paints[0].resource)
                .expect("decoded bitmap stays registered")
                .intrinsic_size(),
            (672, 378)
        );
    }

    #[test]
    fn overflow_hidden_picture_over_the_padding_hack_keeps_the_cover_visible() {
        let output = parse_document(
            "<!doctype html><body><div id=wrap><picture id=frame><img id=cover src='cover.png'></picture></div></body>",
        );
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } \
             #wrap { display:block; position:relative; width:298px; padding-top:56.25%; background-color:#f1f2f3 } \
             #frame { position:absolute; top:0; left:0; display:block; width:100%; height:100%; overflow:hidden } \
             #cover { display:block; width:100%; height:100% }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let selector = parse_selector_list("#cover").unwrap();
        let cover = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let frame_selector = parse_selector_list("#frame").unwrap();
        let frame = select_all(
            &output.dom,
            output.dom.document(),
            &frame_selector,
            &MatchContext::default(),
        )[0];
        let images = decoded_cover_resources(cover);
        let display = build_display_list_with_images(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
            Some(&images),
        );
        assert_eq!(display.diagnostics, []);

        // 56.25% of the 1280px viewport width is a 720px-tall padding box.
        let paints = cover_image_paints(&display, cover);
        assert_eq!(paints.len(), 1);
        assert_eq!(
            paints[0].destination,
            PhysicalRect::new(0.0, 0.0, 298.0, 720.0)
        );
        assert!(paints[0].destination.size.width > 0.0);
        assert!(paints[0].destination.size.height > 0.0);
        let clips = display
            .list
            .items()
            .iter()
            .filter(|item| item.source == Some(frame))
            .filter_map(|item| match &item.command {
                DisplayCommand::PushClip(ClipShape::Rect(rect)) => Some(*rect),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            clips.contains(&PhysicalRect::new(0.0, 0.0, 298.0, 720.0)),
            "picture overflow clip must cover the padding box: {clips:?}"
        );
    }

    #[test]
    fn paint_recovers_a_degenerate_percentage_cover_box() {
        let output = parse_document(
            "<!doctype html><body><div id=wrap><img id=cover src='cover.png'></div></body>",
        );
        let sheet = parse_stylesheet(
            "html, body { display:block; margin:0 } \
             #wrap { display:block; position:relative; width:400px; padding-top:56.25%; background-color:#f1f2f3 } \
             #cover { position:absolute; top:0; left:0; display:block; width:100%; height:100% }",
        );
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions {
                viewport: crate::layout::PhysicalSize {
                    width: 400.0,
                    height: 300.0,
                },
                ..LayoutOptions::default()
            },
            &SimpleTextMeasurer,
        );
        let selector = parse_selector_list("#cover").unwrap();
        let cover = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];

        // Simulate a layout that collapses the cover's percentage height
        // against the wrapper's empty content box: the cover fragment ends up
        // degenerate at the bottom edge of the padding box.
        let mut fragments = layout.fragments.iter().cloned().collect::<Vec<_>>();
        for fragment in &mut fragments {
            if fragment.source == Some(cover) {
                if let FragmentKind::Box(geometry) = &mut fragment.kind {
                    geometry.content_rect = PhysicalRect::new(0.0, 225.0, 400.0, 0.0);
                }
                fragment.rect = PhysicalRect::new(0.0, 225.0, 400.0, 0.0);
            }
        }
        let degraded = crate::layout::FragmentTree::new(
            layout.fragments.dom_revision,
            layout.fragments.viewport,
            layout.fragments.root(),
            fragments,
        );

        let images = decoded_cover_resources(cover);
        let display = build_display_list_with_images(
            &degraded,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
            Some(&images),
        );
        assert_eq!(display.diagnostics, []);

        // Paint restores the wrapper's padding box as the cover's content box
        // and still emits the bitmap draw.
        let paints = cover_image_paints(&display, cover);
        assert_eq!(paints.len(), 1);
        assert_eq!(
            paints[0].destination,
            PhysicalRect::new(0.0, 0.0, 400.0, 225.0)
        );
        assert_eq!(paints[0].source, PhysicalRect::new(0.0, 0.0, 672.0, 378.0));
    }

    #[test]
    fn object_fit_preserves_aspect_ratio_and_centers_content() {
        let content = PhysicalRect::new(10.0, 20.0, 200.0, 100.0);
        assert_eq!(
            Builder::object_fit_rect(content, 100.0, 100.0, ObjectFit::Contain),
            PhysicalRect::new(60.0, 20.0, 100.0, 100.0)
        );
        assert_eq!(
            Builder::object_fit_rect(content, 100.0, 100.0, ObjectFit::Cover),
            PhysicalRect::new(10.0, -30.0, 200.0, 200.0)
        );
        assert_eq!(
            Builder::object_fit_rect(content, 500.0, 100.0, ObjectFit::ScaleDown),
            PhysicalRect::new(10.0, 50.0, 200.0, 40.0)
        );
    }

    /// Builds the display list for a fixed two-box document styled by `css`,
    /// returning the parsed DOM and the list for per-node assertions.
    fn transform_display(css: &str) -> (ParseOutput, DisplayListBuildOutput) {
        let output =
            parse_document("<!doctype html><body><div id=box><div id=inner>x</div></div></body>");
        let sheet = parse_stylesheet(css);
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        assert!(display.diagnostics.is_empty(), "{:?}", display.diagnostics);
        (output, display)
    }

    /// Builds the display list for the same fixed document as
    /// [`transform_display`], but with the DOM available so paint can resolve
    /// ancestor-dependent state such as fixed positioning containing blocks.
    fn dom_display(css: &str) -> (ParseOutput, DisplayListBuildOutput) {
        let output =
            parse_document("<!doctype html><body><div id=box><div id=inner>x</div></div></body>");
        let sheet = parse_stylesheet(css);
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list_with_images_clip_paths_and_containers(
            Some(&output.dom),
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
            None,
            None,
            None,
        );
        assert!(display.diagnostics.is_empty(), "{:?}", display.diagnostics);
        (output, display)
    }

    fn node_contexts<'a>(
        output: &ParseOutput,
        selector: &str,
        display: &'a DisplayListBuildOutput,
    ) -> Vec<&'a StackingContext> {
        let selector = parse_selector_list(selector).unwrap();
        let node = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        display
            .list
            .items()
            .iter()
            .filter(|item| {
                item.source == Some(node)
                    && matches!(item.command, DisplayCommand::PushStackingContext(_))
            })
            .map(|item| match &item.command {
                DisplayCommand::PushStackingContext(context) => context,
                _ => unreachable!("filtered above"),
            })
            .collect()
    }

    #[test]
    fn transform_translate_resolves_percentages_against_the_border_box() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; transform: translate(50%, 20px) }",
        );
        let contexts = node_contexts(&output, "#box", &display);
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].reason, CompositingReason::Transform);
        assert!((contexts[0].opacity - 1.0).abs() < f32::EPSILON);
        assert!(contexts[0].transform.is_translation());
        let (tx, ty) = contexts[0].transform.translation();
        assert!((tx - 50.0).abs() < 1e-4, "{tx}");
        assert!((ty - 20.0).abs() < 1e-4, "{ty}");
    }

    #[test]
    fn transform_rotate_uses_the_border_box_center_by_default() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; transform: rotate(90deg) }",
        );
        let contexts = node_contexts(&output, "#box", &display);
        assert_eq!(contexts.len(), 1);
        let t = contexts[0].transform;
        // rotate(90deg) about (50, 25): (0, 0) maps to (75, -25).
        assert!((t.scale_x - 0.0).abs() < 1e-4, "{t:?}");
        assert!((t.skew_x - -1.0).abs() < 1e-4, "{t:?}");
        assert!((t.skew_y - 1.0).abs() < 1e-4, "{t:?}");
        assert!((t.scale_y - 0.0).abs() < 1e-4, "{t:?}");
        assert!((t.translate_x - 75.0).abs() < 1e-4, "{t:?}");
        assert!((t.translate_y - -25.0).abs() < 1e-4, "{t:?}");
    }

    #[test]
    fn a_transform_wraps_only_the_elements_own_box_not_its_text_run() {
        let (_output, display) = paint_body(
            "<div id=box>TEXT</div>",
            "#box { display:block; transform: scaleY(-1) }",
        );
        // One scope for the element's box. The text fragment resolves the same
        // style source; re-applying the matrix there would flip the glyphs a
        // second time and move them out of the box.
        let scopes = display
            .list
            .items()
            .iter()
            .filter(|item| matches!(item.command, DisplayCommand::PushStackingContext(_)))
            .count();
        assert_eq!(scopes, 1, "{:?}", display.list.items());
    }

    #[test]
    fn transform_origin_is_anchored_to_the_box_document_origin() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { margin-top:40px; width:100px; height:50px; transform: scaleY(-1) }",
        );
        let contexts = node_contexts(&output, "#box", &display);
        assert_eq!(contexts.len(), 1);
        let t = contexts[0].transform;
        assert!((t.scale_y + 1.0).abs() < 1e-4, "{t:?}");
        // The box is at y=40..90; its centre is y=65. scaleY(-1) about that
        // centre maps y to 130 - y, so the translation is 130. A box-local
        // origin would produce 50 here and move the box up the page.
        assert!((t.translate_y - 130.0).abs() < 1e-3, "{t:?}");
    }

    #[test]
    fn transform_origin_left_top_rebases_rotation_around_the_corner() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; transform: rotate(90deg); transform-origin: left top }",
        );
        let contexts = node_contexts(&output, "#box", &display);
        assert_eq!(contexts.len(), 1);
        let t = contexts[0].transform;
        // With the origin at the corner the rotation keeps (0, 0) fixed, so
        // the matrix is the bare rotation with zero translation.
        assert!((t.scale_x - 0.0).abs() < 1e-4, "{t:?}");
        assert!((t.skew_x - -1.0).abs() < 1e-4, "{t:?}");
        assert!((t.skew_y - 1.0).abs() < 1e-4, "{t:?}");
        assert!((t.scale_y - 0.0).abs() < 1e-4, "{t:?}");
        assert!((t.translate_x - 0.0).abs() < 1e-4, "{t:?}");
        assert!((t.translate_y - 0.0).abs() < 1e-4, "{t:?}");
    }

    #[test]
    fn transform_none_and_absent_transform_emit_no_stacking_context() {
        for css in [
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; transform: none }",
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px }",
        ] {
            let (_output, display) = transform_display(css);
            assert!(
                display
                    .list
                    .items()
                    .iter()
                    .all(|item| !matches!(item.command, DisplayCommand::PushStackingContext(_))),
                "unexpected stacking context for {css}"
            );
        }
    }

    #[test]
    fn opacity_and_transform_share_a_single_stacking_context() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; opacity:0.5; transform: translate(10px, 0) }",
        );
        let contexts = node_contexts(&output, "#box", &display);
        assert_eq!(contexts.len(), 1);
        assert!((contexts[0].opacity - 0.5).abs() < 1e-6);
        assert!(!contexts[0].transform.is_identity());
        assert_eq!(contexts[0].reason, CompositingReason::Transform);
    }

    #[test]
    fn paint_containment_clips_descendants_at_the_padding_box() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; padding:4px; contain:paint } \
             #inner { width:10px; height:10px; background-color:#123456 }",
        );
        let selector = parse_selector_list("#box").unwrap();
        let box_node = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let clips: Vec<_> = display
            .list
            .items()
            .iter()
            .filter(|item| item.source == Some(box_node))
            .filter_map(|item| match item.command {
                DisplayCommand::PushClip(shape) => Some(shape),
                _ => None,
            })
            .collect();
        // CSS Containment 2 §3.5: paint containment clips to the overflow clip
        // edge (the padding box here); `overflow` stays visible, so this clip
        // can only come from containment.
        assert!(
            clips.iter().any(|shape| matches!(
                shape,
                ClipShape::Rect(rect)
                    if *rect == PhysicalRect::new(0.0, 0.0, 108.0, 58.0)
            )),
            "{clips:?}"
        );
        assert!(display.list.items().iter().any(|item| {
            item.source == Some(box_node) && matches!(item.command, DisplayCommand::PopClip)
        }));
    }

    #[test]
    fn content_visibility_auto_applies_containment_clip_and_stacking_context() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; padding:4px; content-visibility:auto } \
             #inner { width:400px; height:90px; background-color:#123456 }",
        );
        let box_node = select_all(
            &output.dom,
            output.dom.document(),
            &parse_selector_list("#box").unwrap(),
            &MatchContext::default(),
        )[0];
        assert!(
            display
                .list
                .items()
                .iter()
                .any(|item| item.source == Some(box_node)
                    && matches!(item.command, DisplayCommand::PushClip(ClipShape::Rect(rect))
                if rect == PhysicalRect::new(0.0, 0.0, 108.0, 58.0)))
        );
        let contexts = node_contexts(&output, "#box", &display);
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].reason, CompositingReason::Containment);
    }

    #[test]
    fn size_and_style_containment_do_not_clip_or_create_a_stacking_context() {
        for contain in ["size", "inline-size", "style"] {
            let (output, display) = transform_display(&format!(
                "html, body, #box, #inner {{ display:block; margin:0 }} \
                 #box {{ width:100px; height:50px; contain:{contain} }}"
            ));
            assert!(
                node_contexts(&output, "#box", &display).is_empty(),
                "{contain} must not create a stacking context"
            );
            let selector = parse_selector_list("#box").unwrap();
            let box_node = select_all(
                &output.dom,
                output.dom.document(),
                &selector,
                &MatchContext::default(),
            )[0];
            assert!(
                !display.list.items().iter().any(|item| {
                    item.source == Some(box_node)
                        && matches!(item.command, DisplayCommand::PushClip(_))
                }),
                "{contain} must not clip"
            );
        }
    }

    #[test]
    fn layout_and_paint_containment_create_a_stacking_context() {
        for contain in ["layout", "paint", "strict", "content"] {
            let (output, display) = transform_display(&format!(
                "html, body, #box, #inner {{ display:block; margin:0 }} \
                 #box {{ width:100px; height:50px; contain:{contain} }}"
            ));
            let contexts = node_contexts(&output, "#box", &display);
            assert_eq!(contexts.len(), 1, "{contain}");
            assert_eq!(
                contexts[0].reason,
                CompositingReason::Containment,
                "{contain}"
            );
        }
    }

    #[test]
    fn fixed_boxes_inside_a_containment_box_use_the_document_coordinate_space() {
        let (output, display) = dom_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; contain:layout } \
             #inner { position:fixed; left:10px; top:10px; width:5px; height:5px; background-color:#123456 }",
        );
        let selector = parse_selector_list("#inner").unwrap();
        let inner_node = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let items: Vec<_> = display
            .list
            .items()
            .iter()
            .filter(|item| item.source == Some(inner_node))
            .collect();
        assert_ne!(items.len(), 0);
        // CSS Position 3 §2.1: the containment box is the fixed positioned
        // box's containing block, so it scrolls with the document.
        assert!(
            items
                .iter()
                .all(|item| item.coordinate_space == PaintCoordinateSpace::Document),
            "{items:?}"
        );

        let (plain_output, plain) = dom_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px } \
             #inner { position:fixed; left:10px; top:10px; width:5px; height:5px; background-color:#123456 }",
        );
        let selector = parse_selector_list("#inner").unwrap();
        let inner_node = select_all(
            &plain_output.dom,
            plain_output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        assert!(
            plain
                .list
                .items()
                .iter()
                .any(|item| item.source == Some(inner_node))
        );
        assert!(
            plain
                .list
                .items()
                .iter()
                .filter(|item| item.source == Some(inner_node))
                .all(|item| item.coordinate_space == PaintCoordinateSpace::Viewport)
        );
    }

    #[test]
    fn transform_group_wraps_child_commands() {
        let (output, display) = transform_display(
            "html, body, #box, #inner { display:block; margin:0 } \
             #box { width:100px; height:50px; transform: translate(10px, 0) } \
             #inner { width:10px; height:10px; background-color:#123456 }",
        );
        let selector = parse_selector_list("#box").unwrap();
        let box_node = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let selector = parse_selector_list("#inner").unwrap();
        let inner_node = select_all(
            &output.dom,
            output.dom.document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let items = display.list.items();
        let push_index = items
            .iter()
            .position(|item| {
                item.source == Some(box_node)
                    && matches!(item.command, DisplayCommand::PushStackingContext(_))
            })
            .expect("transform push");
        let pop_index = items
            .iter()
            .position(|item| {
                item.source == Some(box_node)
                    && matches!(item.command, DisplayCommand::PopStackingContext)
            })
            .expect("transform pop");
        let child_index = items
            .iter()
            .position(|item| {
                item.source == Some(inner_node)
                    && matches!(item.command, DisplayCommand::SolidRect { .. })
            })
            .expect("child background");
        assert!(push_index < child_index && child_index < pop_index);
    }

    #[test]
    fn transform2d_math_composes_inverts_and_classifies() {
        let translation = Transform2D {
            translate_x: 5.0,
            translate_y: 7.0,
            ..Transform2D::default()
        };
        assert!(translation.is_translation());
        let scale = Transform2D {
            scale_x: 2.0,
            scale_y: 3.0,
            ..Transform2D::default()
        };
        assert!(!scale.is_translation());
        assert_eq!(scale.apply(4.0, 5.0), (8.0, 15.0));

        // `then` applies its argument first: scale �?translation.
        let composed = scale.then(&translation);
        assert_eq!(composed.apply(1.0, 1.0), (12.0, 24.0));

        let inverse = composed.inverse().expect("invertible");
        let (x, y) = inverse.apply(12.0, 24.0);
        assert!((x - 1.0).abs() < 1e-4 && (y - 1.0).abs() < 1e-4);
        assert!(
            Transform2D {
                scale_x: 0.0,
                ..Transform2D::default()
            }
            .inverse()
            .is_none()
        );
        assert!(Transform2D::default().is_identity());
    }

    /// Builds a display list from an arbitrary body and one author sheet.
    fn paint_body(html: &str, css: &str) -> (ParseOutput, DisplayListBuildOutput) {
        let output = parse_document(&format!("<!doctype html><body>{html}</body>"));
        let sheet = parse_stylesheet(css);
        let styles = compute_document_styles(
            &output.dom,
            &[CascadeInput {
                sheet: &sheet,
                origin: CascadeOrigin::Author,
            }],
            &PropertyRegistry::standard_baseline(),
            &ComputationLimits::default(),
            &MatchContext::default(),
        );
        let formatting = build_formatting_tree(&output.dom, &styles, &FormattingLimits::default());
        let layout = layout_formatting_tree(
            &output.dom,
            &formatting,
            &styles,
            LayoutOptions::default(),
            &SimpleTextMeasurer,
        );
        let display = build_display_list(
            &layout.fragments,
            &formatting,
            &styles,
            DisplayListBuilderOptions::default(),
            &ReferenceTextShaper,
        );
        assert!(display.diagnostics.is_empty(), "{:?}", display.diagnostics);
        (output, display)
    }

    /// The reference shaper maps one glyph per `char`, so a run's text is
    /// exactly its glyph ids read back as characters.
    fn run_text(run: &GlyphRun) -> String {
        run.glyphs
            .iter()
            .map(|glyph| char::from_u32(glyph.glyph.0).unwrap_or('\u{fffd}'))
            .collect()
    }

    /// Text runs carry the text node as their source, so tests select them by
    /// their content rather than by an element id.
    fn text_runs(display: &DisplayListBuildOutput) -> Vec<GlyphRun> {
        display
            .list
            .items()
            .iter()
            .filter_map(|item| match &item.command {
                DisplayCommand::GlyphRun(run) => Some(run.clone()),
                _ => None,
            })
            .collect()
    }

    fn decorations(display: &DisplayListBuildOutput) -> Vec<TextDecoration> {
        display
            .list
            .items()
            .iter()
            .filter_map(|item| match &item.command {
                DisplayCommand::TextDecoration(decoration) => Some(*decoration),
                _ => None,
            })
            .collect()
    }

    fn shadows(display: &DisplayListBuildOutput) -> Vec<TextShadowPaint> {
        display
            .list
            .items()
            .iter()
            .filter_map(|item| match &item.command {
                DisplayCommand::TextShadow(shadow) => Some(*shadow),
                _ => None,
            })
            .collect()
    }

    fn markers(display: &DisplayListBuildOutput) -> Vec<ListMarkerPaint> {
        display
            .list
            .items()
            .iter()
            .filter_map(|item| match &item.command {
                DisplayCommand::ListMarker(marker) => Some(*marker),
                _ => None,
            })
            .collect()
    }

    fn marker_labels(display: &DisplayListBuildOutput) -> Vec<String> {
        text_runs(display)
            .iter()
            .map(run_text)
            .filter(|text| text.ends_with('.'))
            .collect()
    }

    #[test]
    fn letter_spacing_moves_each_glyph_origin_not_just_the_run_width() {
        let (_, display) = paint_body(
            "<p id=t>abcde</p>",
            "html, body, p { display:block; margin:0 } \
             #t { letter-spacing:4px }",
        );
        let runs = text_runs(&display);
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(run_text(&runs[0]), "abcde");
        let positions: Vec<f32> = runs[0]
            .glyphs
            .iter()
            .map(|glyph| glyph.position.x)
            .collect();
        // Each 8px glyph starts after the tracking of the units before it:
        // 0, 8+4, 16+8, 24+12, 32+16. No tracking follows the last glyph.
        assert_eq!(positions, [0.0, 12.0, 24.0, 36.0, 48.0]);
        assert!(
            runs[0]
                .glyphs
                .iter()
                .all(|glyph| (glyph.advance - 8.0).abs() < 1e-4),
            "the tracking belongs to the gaps, not to the glyph advances: {:?}",
            runs[0].glyphs
        );
        let last = runs[0].glyphs.last().expect("run has glyphs");
        assert_eq!(last.position.x + last.advance, 56.0);
    }

    #[test]
    fn negative_letter_spacing_moves_glyphs_left_and_keeps_the_run_end_exact() {
        let (_, display) = paint_body(
            "<p id=t>abc</p>",
            "html, body, p { display:block; margin:0 } \
             #t { letter-spacing:-3px }",
        );
        let runs = text_runs(&display);
        let positions: Vec<f32> = runs[0]
            .glyphs
            .iter()
            .map(|glyph| glyph.position.x)
            .collect();
        assert_eq!(positions, [0.0, 5.0, 10.0]);
        let last = runs[0].glyphs.last().expect("run has glyphs");
        assert_eq!(last.position.x + last.advance, 18.0);
    }

    #[test]
    fn tracking_at_an_inline_boundary_moves_the_following_runs_first_glyph() {
        let (_, display) = paint_body(
            "<p id=t>aa<span id=s>bb</span>cc</p>",
            "html, body, p { display:block; margin:0 } span { display:inline } \
             #t { letter-spacing:2px } #s { letter-spacing:6px }",
        );
        let runs = text_runs(&display);
        assert_eq!(runs.len(), 3, "{runs:?}");
        let starts: Vec<f32> = runs.iter().map(|run| run.glyphs[0].position.x).collect();
        // The 4px boundary gap is the average of 2px and 6px, and layout puts
        // it at the start of the run that follows the boundary.
        assert_eq!(starts, [0.0, 22.0, 48.0]);
        let ends: Vec<f32> = runs
            .iter()
            .map(|run| {
                let last = run.glyphs.last().expect("run has glyphs");
                last.position.x + last.advance
            })
            .collect();
        assert_eq!(ends, [18.0, 44.0, 66.0]);
    }

    #[test]
    fn word_spacing_moves_the_separator_and_the_word_after_it() {
        let (_, display) = paint_body(
            "<p id=t>a b</p>",
            "html, body, p { display:block; margin:0 } \
             #t { word-spacing:10px }",
        );
        let runs = text_runs(&display);
        let positions: Vec<f32> = runs[0]
            .glyphs
            .iter()
            .map(|glyph| glyph.position.x)
            .collect();
        // `a` is 8 wide, the separator is 4 + 10, and `b` follows at 22. The
        // 10px sits in the gap before the separator, exactly where layout put
        // it when it measured the separator's box.
        assert_eq!(positions, [0.0, 18.0, 22.0]);
        let last = runs[0].glyphs.last().expect("run has glyphs");
        assert_eq!(last.position.x + last.advance, 30.0);
    }

    #[test]
    fn text_indent_reaches_the_glyph_origins_of_the_first_line_only() {
        let (_, display) = paint_body(
            "<p id=t>aaa bbb ccc</p>",
            "html, body, p { display:block; margin:0 } \
             #t { width:100px; text-indent:40px }",
        );
        let runs = text_runs(&display);
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!(run_text(&runs[0]), "aaa bbb");
        assert_eq!(runs[0].glyphs[0].position.x, 40.0, "{runs:?}");
        assert_eq!(run_text(&runs[1]), "ccc");
        assert_eq!(runs[1].glyphs[0].position.x, 0.0, "{runs:?}");
    }

    #[test]
    fn underline_paints_one_stroke_spanning_the_run() {
        let (_, display) = paint_body(
            "<p id=t>Hi</p>",
            "html, body { display:block; margin:0 } \
             #t { display:block; text-decoration-line:underline }",
        );
        let runs = text_runs(&display);
        assert_eq!(runs.len(), 1, "{runs:?}");
        let found = decorations(&display);
        assert_eq!(found.len(), 1, "{found:?}");
        let decoration = found[0];
        assert_eq!(decoration.line, TextDecorationLine::Underline);
        assert_eq!(decoration.style, TextDecorationStyle::Solid);
        assert_eq!(decoration.color, Color::rgb(0, 0, 0));
        // An automatic thickness at the 16px default font size is one pixel.
        assert_eq!(decoration.thickness, 1.0);
        assert_eq!(decoration.rect.size.height, 1.0);
        // The stroke spans the whole run and sits just below its baseline.
        let first = runs[0].glyphs.first().expect("run has glyphs");
        let last = runs[0].glyphs.last().expect("run has glyphs");
        assert_eq!(decoration.rect.origin.x, first.position.x);
        assert_eq!(
            decoration.rect.size.width,
            last.position.x + last.advance - first.position.x
        );
        assert!(
            decoration.rect.origin.y >= first.position.y,
            "underline must not cross the baseline: {:?} vs {}",
            decoration.rect,
            first.position.y
        );
    }

    #[test]
    fn overline_and_line_through_bracket_the_baseline() {
        let (_, display) = paint_body(
            "<p id=t>Hi</p>",
            "html, body { display:block; margin:0 } \
             #t { display:block; text-decoration-line:overline line-through }",
        );
        let mut found = decorations(&display);
        found.sort_by_key(|decoration| match decoration.line {
            TextDecorationLine::Overline => 0,
            TextDecorationLine::LineThrough => 1,
            TextDecorationLine::Underline => 2,
        });
        assert_eq!(found.len(), 2, "{found:?}");
        let baseline = text_runs(&display)[0].glyphs[0].position.y;
        assert_eq!(found[0].line, TextDecorationLine::Overline);
        assert_eq!(found[1].line, TextDecorationLine::LineThrough);
        assert!(found[0].rect.origin.y < baseline);
        assert!(found[1].rect.origin.y < baseline);
        assert!(found[0].rect.origin.y < found[1].rect.origin.y);
    }

    #[test]
    fn decoration_colour_style_and_thickness_come_from_the_element() {
        let (_, display) = paint_body(
            "<p id=t>Hi</p>",
            "html, body { display:block; margin:0 } \
             #t { display:block; text-decoration-line:underline; \
                   text-decoration-color:#ff0000; text-decoration-style:dashed; \
                   text-decoration-thickness:3px }",
        );
        let found = decorations(&display);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].color, Color::rgb(255, 0, 0));
        assert_eq!(found[0].style, TextDecorationStyle::Dashed);
        assert_eq!(found[0].thickness, 3.0);
        assert_eq!(found[0].rect.size.height, 3.0);
    }

    #[test]
    fn decoration_reaches_runs_inside_descendant_inlines() {
        // CSS Text Decoration 3 §2: a decoration set on a box is propagated to
        // every line box it contains. The cascade does not implement that
        // propagation, so paint walks formatting ancestors; this is the case
        // that walk exists for.
        let (_, display) = paint_body(
            "<p id=p><em><span id=t>Hi</span></em></p>",
            "html, body, p { display:block; margin:0 } \
             #p { text-decoration-line:underline }",
        );
        let found = decorations(&display);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].line, TextDecorationLine::Underline);
    }

    #[test]
    fn an_undecorated_run_paints_no_decoration_or_shadow() {
        let (_, display) = paint_body(
            "<p id=t>Hi</p>",
            "html, body { display:block; margin:0 } #t { display:block }",
        );
        assert_eq!(decorations(&display), []);
        assert_eq!(shadows(&display), []);
    }

    #[test]
    fn text_shadow_layers_become_commands_ahead_of_their_run() {
        let (_, display) = paint_body(
            "<p id=t>Hi</p>",
            "html, body { display:block; margin:0 } \
             #t { display:block; text-shadow:2px 3px 4px #ff0000, 1px 1px #000000 }",
        );
        let found = shadows(&display);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].offset, PhysicalPoint { x: 2.0, y: 3.0 });
        assert_eq!(found[0].blur_radius, 4.0);
        assert_eq!(found[0].color, Color::rgb(255, 0, 0));
        assert_eq!(found[1].offset, PhysicalPoint { x: 1.0, y: 1.0 });
        assert_eq!(found[1].blur_radius, 0.0);
        assert_eq!(found[1].color, Color::rgb(0, 0, 0));

        // Each shadow is emitted before the run it describes, and its damage
        // bounds cover the run grown by the blur.
        let run_index = display
            .list
            .items()
            .iter()
            .position(|item| matches!(item.command, DisplayCommand::GlyphRun(_)))
            .expect("run painted");
        let shadow_indices = display
            .list
            .items()
            .iter()
            .enumerate()
            .filter(|(_, item)| matches!(item.command, DisplayCommand::TextShadow(_)))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(shadow_indices.len(), 2);
        for index in shadow_indices {
            let item = &display.list.items()[index];
            let DisplayCommand::TextShadow(shadow) = item.command else {
                unreachable!("filtered to shadows");
            };
            assert!(index < run_index, "a shadow must precede its run");
            assert_eq!(shadow.run, item.id.fragment_hint);
            assert!(item.bounds.size.width > 0.0 && item.bounds.size.height > 0.0);
        }
    }

    #[test]
    fn unordered_items_paint_a_disc_beside_the_content_edge() {
        let (_, display) = paint_body(
            "<ul><li>Hi</li></ul>",
            "html, body { display:block; margin:0 } \
             ul { display:block; padding-left:40px; list-style-type:disc } \
             li { display:list-item }",
        );
        let found = markers(&display);
        assert_eq!(found.len(), 1, "{found:?}");
        let marker = found[0];
        assert_eq!(marker.shape, ListMarkerShape::Disc);
        // A quarter-em bullet at 16px, and clear of the item's own text.
        assert_eq!(marker.rect.size.width, 4.0);
        assert_eq!(marker.rect.size.height, 4.0);
        let text_x = text_runs(&display)[0].glyphs[0].position.x;
        assert!(
            marker.rect.right() < text_x,
            "outside marker must precede the content: {:?} vs {text_x}",
            marker.rect
        );
        assert_eq!(marker.color, Color::rgb(0, 0, 0));
    }

    #[test]
    fn ordered_items_paint_their_ordinal() {
        let (_, display) = paint_body(
            "<ol><li>one</li><li>two</li><li>three</li></ol>",
            "html, body { display:block; margin:0 } \
             ol { display:block; padding-left:40px; list-style-type:decimal } \
             li { display:list-item }",
        );
        assert_eq!(marker_labels(&display), vec!["1.", "2.", "3."]);
        assert!(markers(&display).is_empty(), "ordered markers are text");
    }

    #[test]
    fn ordered_markers_follow_their_family() {
        let cases = [
            ("decimal-leading-zero", vec!["01.", "02.", "03."]),
            ("lower-alpha", vec!["a.", "b.", "c."]),
            ("upper-alpha", vec!["A.", "B.", "C."]),
            ("lower-roman", vec!["i.", "ii.", "iii."]),
            ("upper-roman", vec!["I.", "II.", "III."]),
            ("lower-latin", vec!["a.", "b.", "c."]),
            ("upper-latin", vec!["A.", "B.", "C."]),
        ];
        for (family, expected) in cases {
            let (_, display) = paint_body(
                "<ol><li>a</li><li>b</li><li>c</li></ol>",
                &format!(
                    "html, body {{ display:block; margin:0 }} \
                     ol {{ display:block; padding-left:40px; list-style-type:{family} }} \
                     li {{ display:list-item }}"
                ),
            );
            assert_eq!(marker_labels(&display), expected, "{family}");
        }
    }

    #[test]
    fn nested_lists_take_their_own_marker_family() {
        let (_, display) = paint_body(
            "<ul><li>a<ul><li>x</li></ul></li></ul>",
            "html, body { display:block; margin:0 } \
             ul { display:block; padding-left:40px } \
             li { display:list-item } \
             ul > li { list-style-type:disc } \
             ul ul > li { list-style-type:circle }",
        );
        let shapes = markers(&display)
            .iter()
            .map(|marker| marker.shape)
            .collect::<Vec<_>>();
        assert_eq!(shapes, vec![ListMarkerShape::Disc, ListMarkerShape::Circle]);
    }

    #[test]
    fn inside_markers_start_at_the_content_edge() {
        let (_, outside_display) = paint_body(
            "<ul><li>Hi</li></ul>",
            "html, body { display:block; margin:0 } \
             ul { display:block; padding-left:40px; list-style-type:disc } \
             li { display:list-item }",
        );
        let (_, inside_display) = paint_body(
            "<ul><li>Hi</li></ul>",
            "html, body { display:block; margin:0 } \
             ul { display:block; padding-left:40px; list-style-type:disc } \
             li { display:list-item; list-style-position:inside }",
        );
        let outside_marker = markers(&outside_display)[0].rect;
        let inside_marker = markers(&inside_display)[0].rect;
        let outside_text = text_runs(&outside_display)[0].glyphs[0].position.x;
        let inside_text = text_runs(&inside_display)[0].glyphs[0].position.x;
        assert!(outside_marker.origin.x < outside_text);
        assert_eq!(inside_marker.origin.x, inside_text);
    }

    #[test]
    fn no_marker_is_painted_when_the_item_loses_its_list_display() {
        let (_, display) = paint_body(
            "<ul><li>Hi</li></ul>",
            "html, body { display:block; margin:0 } \
             ul { display:block; padding-left:40px; list-style-type:disc } \
             li { display:block }",
        );
        assert_eq!(markers(&display), []);
    }

    #[test]
    fn list_style_type_none_paints_no_marker() {
        let (_, display) = paint_body(
            "<ul><li>Hi</li></ul>",
            "html, body { display:block; margin:0 } \
             ul { display:block; padding-left:40px; list-style-type:none } \
             li { display:list-item }",
        );
        assert_eq!(markers(&display), []);
    }
}
