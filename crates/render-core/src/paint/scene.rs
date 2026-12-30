//! Immutable paint-scene metadata used by retained CPU rasterizers.
//!
//! A [`PaintScene`] deliberately sits between layout-owned display-list
//! construction and rasterization. Layout engines can keep producing
//! [`DisplayList`] values while raster backends gain a stable, immutable unit
//! for scheduling, damage calculation, and retained-frame reuse.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::dom::DomRevision;
use crate::layout::{PhysicalPoint, PhysicalRect, PhysicalSize};

use super::color::Color;
use super::display_list::{
    BoxShadowPaint, ClipShape, DisplayCommand, DisplayItem, DisplayList, PaintCoordinateSpace,
    TextDecorationStyle,
};
use super::raster::{CpuRasterOutput, Surface};

/// The physical edge length of a paint tile.
///
/// Tiles are deliberately a raster concern rather than a layout primitive.
/// Keeping the value here makes it possible to revise layout independently of
/// work scheduling and invalidation.
pub const DEFAULT_PAINT_TILE_SIZE: u32 = 128;
const MAX_RETAINED_TILES: usize = 4096;

/// A viewport-relative rectangular tile that can be scheduled independently
/// when its scene classification permits it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaintTile {
    pub column: u32,
    pub row: u32,
    pub bounds: PhysicalRect,
}

/// Why an item or scene must use the conservative complete-raster path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintFallbackReason {
    /// The command changes clip, transform, or compositing state.
    StatefulCommand,
    /// The command has no bounded, independently replayable CPU path yet.
    UnsupportedCommand,
    /// Viewport and document items cannot safely share one retained surface.
    MixedCoordinateSpaces,
}

/// Whether a paint chunk can be replayed into an isolated damage rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintChunkClassification {
    TileSafe {
        coordinate_space: PaintCoordinateSpace,
    },
    FullRepaintRequired(PaintFallbackReason),
}

/// A contiguous immutable range of display-list items with one scheduling
/// classification.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintChunk {
    item_start: usize,
    item_end: usize,
    bounds: PhysicalRect,
    classification: PaintChunkClassification,
}

impl PaintChunk {
    #[must_use]
    pub const fn item_start(&self) -> usize {
        self.item_start
    }

    #[must_use]
    pub const fn item_end(&self) -> usize {
        self.item_end
    }

    #[must_use]
    pub const fn item_count(&self) -> usize {
        self.item_end - self.item_start
    }

    #[must_use]
    pub const fn bounds(&self) -> PhysicalRect {
        self.bounds
    }

    #[must_use]
    pub const fn classification(&self) -> PaintChunkClassification {
        self.classification
    }
}

/// Scene-wide classification used to select retained-frame behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintSceneClassification {
    TileSafe,
    FullRepaintRequired(PaintFallbackReason),
}

/// Immutable, shareable representation of a display list and its raster
/// scheduling metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintScene {
    display_list: Arc<DisplayList>,
    chunks: Arc<[PaintChunk]>,
    classification: PaintSceneClassification,
    has_scroll_anchored_content: bool,
    provisional_canvas_fill: Option<Color>,
    // A damage-only scene may replay unmodified clip and text commands.
    // These commands do not provide trusted independent dirty bounds.
    stable_replay: bool,
    glyph_epoch: Option<(u64, u64)>,
}

impl PaintScene {
    #[must_use]
    pub fn from_display_list(display_list: DisplayList) -> Self {
        Self::from_shared_display_list(Arc::new(display_list))
    }

    #[must_use]
    pub fn from_shared_display_list(display_list: Arc<DisplayList>) -> Self {
        let mut has_scroll_anchored_content = false;
        let mut canvas_prefix = true;
        let mut provisional_canvas_fill = None;
        let viewport_rect = PhysicalRect::new(
            0.0,
            0.0,
            display_list.viewport.width,
            display_list.viewport.height,
        );
        let chunks = display_list
            .items()
            .iter()
            .enumerate()
            .map(|(index, item)| {
                // An opaque, uniform canvas at the start of the paint
                // sequence is invariant under translation. Keep its color
                // for the exposed strip. Any viewport ink after document
                // or state commands must remain anchored.
                let uniform_canvas = canvas_prefix
                    && item.coordinate_space == PaintCoordinateSpace::Viewport
                    && item.bounds == viewport_rect
                    && matches!(&item.command, DisplayCommand::SolidRect { rect, color }
                        if *rect == viewport_rect && color.alpha == 255);
                if uniform_canvas {
                    if let DisplayCommand::SolidRect { color, .. } = &item.command {
                        provisional_canvas_fill = Some(*color);
                    }
                } else {
                    canvas_prefix = false;
                    has_scroll_anchored_content |= item.coordinate_space
                        == PaintCoordinateSpace::Viewport
                        || matches!(
                            &item.command,
                            DisplayCommand::PushSticky(_) | DisplayCommand::PopSticky
                        );
                }
                PaintChunk {
                    item_start: index,
                    item_end: index + 1,
                    bounds: item.bounds,
                    classification: classify_item(item),
                }
            })
            .collect::<Vec<_>>();

        let classification = classify_scene(&chunks);
        Self {
            display_list,
            chunks: chunks.into(),
            classification,
            has_scroll_anchored_content,
            provisional_canvas_fill,
            stable_replay: false,
            glyph_epoch: None,
        }
    }

    #[must_use]
    pub fn display_list(&self) -> &DisplayList {
        &self.display_list
    }

    #[must_use]
    pub fn shared_display_list(&self) -> Arc<DisplayList> {
        Arc::clone(&self.display_list)
    }

    #[must_use]
    pub fn chunks(&self) -> &[PaintChunk] {
        &self.chunks
    }

    #[must_use]
    pub const fn classification(&self) -> PaintSceneClassification {
        self.classification
    }

    #[must_use]
    pub const fn is_tile_safe(&self) -> bool {
        matches!(self.classification, PaintSceneClassification::TileSafe)
    }

    /// Whether a provisional vertical translation of the flattened page
    /// bitmap is safe with respect to scroll-anchored content.
    ///
    /// Fixed/viewport-space ink and sticky positioning do not necessarily
    /// move with the document. The accepted bitmap has already composited
    /// that ink over the background, so moving it (or copying a rectangle
    /// back into place) can expose a duplicate or an incorrect background.
    /// Keep the last correct frame until the exact next frame instead.
    #[must_use]
    pub const fn permits_provisional_bitmap_scroll(&self) -> bool {
        !self.has_scroll_anchored_content
    }

    /// Use the uniform opaque canvas, when proven, for the exposed strip of
    /// a document-only provisional bitmap scroll.
    #[must_use]
    pub fn provisional_bitmap_scroll_background(&self, fallback: Color) -> Option<Color> {
        self.permits_provisional_bitmap_scroll()
            .then(|| self.provisional_canvas_fill.unwrap_or(fallback))
    }

    /// At the unscrolled origin, document and viewport direct rectangles
    /// have identical physical coordinates. Normalize their spaces for the
    /// existing exact-damage path, including bounded box shadows, but never
    /// admit stateful commands, unsupported ink bounds, transforms, clips,
    /// filters, glyphs or images.
    #[must_use]
    pub fn unscrolled_direct_scene(&self) -> Option<Self> {
        if self.chunks.iter().any(|chunk| {
            !matches!(
                chunk.classification,
                PaintChunkClassification::TileSafe { .. }
            )
        }) {
            return None;
        }
        let mut list = self.display_list.as_ref().clone();
        for item in &mut list.items {
            item.coordinate_space = PaintCoordinateSpace::Viewport;
        }
        Some(Self::from_display_list(list))
    }

    /// A direct scene can be retained at a fixed physical scroll origin.
    /// At zero, both coordinate spaces coincide and use the existing exact
    /// normalization. Otherwise keep the original coordinate space and only
    /// admit an already tile-safe homogeneous scene.
    #[must_use]
    pub fn direct_damage_scene(&self, origin: PhysicalPoint) -> Option<Self> {
        self.direct_damage_scene_with_glyphs(origin, None)
    }

    /// Extend direct damage to unchanged, balanced rect/rounded clip stacks
    /// and unchanged glyph runs. A provider epoch binds the latter to the
    /// same immutable raster masks; absent proof, glyph scenes stay full.
    /// A changed/reordered/inserted stable command always falls back.
    #[must_use]
    pub fn direct_damage_scene_with_glyphs(
        &self,
        origin: PhysicalPoint,
        glyph_epoch: Option<(u64, u64)>,
    ) -> Option<Self> {
        if !origin.x.is_finite() || !origin.y.is_finite() || origin.x < 0.0 || origin.y < 0.0 {
            return None;
        }
        let mut list = self.display_list.as_ref().clone();
        let has_shadow = list
            .items
            .iter()
            .any(|item| matches!(item.command, DisplayCommand::BoxShadow(_)));
        if has_shadow && (origin.x > 32768.0 || origin.y > 32768.0) {
            return None;
        }
        let has_glyphs = list
            .items
            .iter()
            .any(|item| matches!(item.command, DisplayCommand::GlyphRun(_)));
        if has_glyphs && glyph_epoch.is_none() {
            return None;
        }
        let viewport = PhysicalRect::new(0.0, 0.0, self.viewport().width, self.viewport().height);
        let mut depth = 0_usize;
        let mut stable_replay = has_glyphs;
        let target_space = if origin == PhysicalPoint::default()
            || list
                .items
                .iter()
                .all(|item| item.coordinate_space == PaintCoordinateSpace::Viewport)
        {
            PaintCoordinateSpace::Viewport
        } else {
            PaintCoordinateSpace::Document
        };
        for item in &mut list.items {
            if let DisplayCommand::BoxShadow(shadow) = &item.command {
                if !covers_pixel_bounds(item.bounds, super::display_list::shadow_bounds(shadow)) {
                    return None;
                }
                item.bounds = union_rect(Some(item.bounds), safe_shadow_bounds(shadow)?)?;
            }
            match &item.command {
                DisplayCommand::PushClip(shape) => {
                    if !bounded_stable_clip(*shape) || depth >= 15 {
                        return None;
                    }
                    depth += 1;
                    stable_replay = true;
                }
                DisplayCommand::PopClip => {
                    depth = depth.checked_sub(1)?;
                    stable_replay = true;
                }
                DisplayCommand::GlyphRun(_) => {}
                _ if matches!(
                    classify_item(item),
                    PaintChunkClassification::TileSafe { .. }
                ) => {}
                _ => return None,
            }
            if origin == PhysicalPoint::default() {
                item.coordinate_space = target_space;
            } else if item.coordinate_space != target_space {
                // Only a full viewport canvas is safely rebasable at an
                // unchanged nonzero origin. Arbitrary fixed ink/clip isn't.
                let DisplayCommand::SolidRect { rect, .. } = &mut item.command else {
                    return None;
                };
                if depth != 0 || *rect != viewport || item.bounds != viewport {
                    return None;
                }
                rect.origin = origin;
                item.bounds.origin = origin;
                item.coordinate_space = target_space;
            }
        }
        if depth != 0 {
            return None;
        }
        let mut scene = Self::from_display_list(list);
        if stable_replay {
            // The ordinary classifier remains conservative. Only this
            // validated damage-only scene may replay stable state and ink.
            let mut chunks = scene.chunks.to_vec();
            for (item, chunk) in scene.display_list.items().iter().zip(&mut chunks) {
                if stable_damage_command(&item.command) {
                    chunk.classification = PaintChunkClassification::TileSafe {
                        coordinate_space: item.coordinate_space,
                    };
                }
            }
            scene.classification = classify_scene(&chunks);
            scene.chunks = chunks.into();
            scene.stable_replay = true;
            scene.glyph_epoch = if has_glyphs { glyph_epoch } else { None };
        }
        scene.is_tile_safe().then_some(scene)
    }

    pub(crate) fn needs_stable_replay(&self) -> bool {
        self.stable_replay
    }

    pub(crate) fn glyph_epoch(&self) -> Option<(u64, u64)> {
        self.glyph_epoch
    }

    /// Builds conservative damage from `previous` to this scene.
    ///
    /// The returned partial damage is valid only with a retained frame built
    /// from `previous`. Scenes with stateful, unsupported, or mixed-coordinate
    /// commands always request a complete raster.
    #[must_use]
    pub fn damage_from(&self, previous: &Self) -> PaintDamage {
        if self.stable_replay || previous.stable_replay {
            let current_items = self.display_list.items();
            let old_items = previous.display_list.items();
            // Stable state/ink can only be reused when every position and
            // stable command is identical. Changed bounded paint commands
            // may keep their position and report their usual dirty bounds.
            if self.stable_replay != previous.stable_replay
                || self.glyph_epoch != previous.glyph_epoch
                || self.viewport() != previous.viewport()
                || current_items.len() != old_items.len()
                || current_items.iter().zip(old_items).any(|(new, old)| {
                    new.id != old.id
                        || new.coordinate_space != old.coordinate_space
                        || ((stable_damage_command(&new.command)
                            || stable_damage_command(&old.command))
                            && new != old)
                })
            {
                return PaintDamage::full(previous, self);
            }
            // Comparing the ordered validated list avoids the map-based
            // diff overlooking duplicate IDs in externally supplied lists.
            let rects = current_items
                .iter()
                .zip(old_items)
                .filter(|(new, old)| new != old)
                .flat_map(|(new, old)| [new.bounds, old.bounds])
                .collect();
            return PaintDamage::partial(previous, self, rects);
        }
        let diff = self.display_list.diff(previous.display_list());
        if diff.full_repaint
            || !self.is_tile_safe()
            || !previous.is_tile_safe()
            || self.chunks.is_empty()
            || previous.chunks.is_empty()
            || self.tile_coordinate_space() != previous.tile_coordinate_space()
        {
            return PaintDamage::full(previous, self);
        }

        PaintDamage::partial(previous, self, diff.dirty_rects)
    }

    /// Returns viewport-relative tiles intersecting `damage`.
    ///
    /// Returning `None` means callers must use a full-raster fallback. This
    /// keeps tile scheduling conservative when scene state cannot be replayed
    /// independently.
    #[must_use]
    pub fn tiles_for_damage(
        &self,
        damage: &PaintDamage,
        viewport_origin: PhysicalPoint,
    ) -> Option<Vec<PaintTile>> {
        if !self.is_tile_safe() || damage.is_full_repaint() {
            return None;
        }
        if damage.is_empty() {
            return Some(Vec::new());
        }

        let coordinate_space = self.tile_coordinate_space()?;
        let viewport = pixel_viewport(self.viewport());
        let mut unique = BTreeMap::new();
        for rect in damage.viewport_rects(viewport, viewport_origin, coordinate_space) {
            for tile in tiles_covering(rect, viewport, DEFAULT_PAINT_TILE_SIZE)? {
                unique.insert((tile.row, tile.column), tile);
                if unique.len() > MAX_RETAINED_TILES {
                    return None;
                }
            }
        }
        Some(unique.into_values().collect())
    }

    #[must_use]
    pub fn revision(&self) -> DomRevision {
        self.display_list.dom_revision
    }

    #[must_use]
    pub fn viewport(&self) -> PhysicalSize {
        self.display_list.viewport
    }

    pub(crate) fn tile_coordinate_space(&self) -> Option<PaintCoordinateSpace> {
        match self.chunks.first()?.classification {
            PaintChunkClassification::TileSafe { coordinate_space } if self.is_tile_safe() => {
                Some(coordinate_space)
            }
            PaintChunkClassification::TileSafe { .. }
            | PaintChunkClassification::FullRepaintRequired(_) => None,
        }
    }
}

/// Damage derived from two immutable paint scenes.
#[derive(Clone, Debug, PartialEq)]
pub struct PaintDamage {
    from_list: Arc<DisplayList>,
    to_list: Arc<DisplayList>,
    from_revision: DomRevision,
    to_revision: DomRevision,
    rects: Vec<PhysicalRect>,
    full_repaint: bool,
}

impl PaintDamage {
    #[must_use]
    pub fn is_full_repaint(&self) -> bool {
        self.full_repaint
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.full_repaint && self.rects.is_empty()
    }

    #[must_use]
    pub fn rects(&self) -> &[PhysicalRect] {
        &self.rects
    }

    #[must_use]
    pub const fn from_revision(&self) -> DomRevision {
        self.from_revision
    }

    #[must_use]
    pub const fn to_revision(&self) -> DomRevision {
        self.to_revision
    }

    fn full(previous: &PaintScene, current: &PaintScene) -> Self {
        Self {
            from_list: previous.shared_display_list(),
            to_list: current.shared_display_list(),
            from_revision: previous.revision(),
            to_revision: current.revision(),
            rects: Vec::new(),
            full_repaint: true,
        }
    }

    fn partial(previous: &PaintScene, current: &PaintScene, rects: Vec<PhysicalRect>) -> Self {
        Self {
            from_list: previous.shared_display_list(),
            to_list: current.shared_display_list(),
            from_revision: previous.revision(),
            to_revision: current.revision(),
            rects: merge_rects(rects),
            full_repaint: false,
        }
    }

    pub(crate) fn matches_transition(&self, previous: &PaintScene, current: &PaintScene) -> bool {
        !self.full_repaint
            && self.from_revision == previous.revision()
            && self.to_revision == current.revision()
            && Arc::ptr_eq(&self.from_list, &previous.display_list)
            && Arc::ptr_eq(&self.to_list, &current.display_list)
    }

    pub(crate) fn viewport_rects(
        &self,
        viewport: PhysicalSize,
        viewport_origin: PhysicalPoint,
        coordinate_space: PaintCoordinateSpace,
    ) -> impl Iterator<Item = PhysicalRect> + '_ {
        let offset = match coordinate_space {
            PaintCoordinateSpace::Document => PhysicalPoint {
                x: -finite_non_negative(viewport_origin.x),
                y: -finite_non_negative(viewport_origin.y),
            },
            PaintCoordinateSpace::Viewport => PhysicalPoint::default(),
        };
        self.rects.iter().filter_map(move |bounds| {
            let translated = PhysicalRect::new(
                bounds.origin.x + offset.x,
                bounds.origin.y + offset.y,
                bounds.size.width,
                bounds.size.height,
            );
            intersect_rect(translated, viewport_rect(viewport))
        })
    }
}

/// A completed frame that may be reused by a matching damage request.
#[derive(Clone, Debug, PartialEq)]
pub struct RetainedFrame {
    scene: PaintScene,
    viewport_origin: PhysicalPoint,
    background: Color,
    surface: Surface,
    diagnostic_free: bool,
}

impl RetainedFrame {
    #[must_use]
    pub fn new(
        scene: PaintScene,
        viewport_origin: PhysicalPoint,
        background: Color,
        surface: Surface,
    ) -> Self {
        Self {
            scene,
            viewport_origin,
            background,
            surface,
            diagnostic_free: false,
        }
    }

    /// Capture a completed raster only when it reported no diagnostics.
    /// This proof is required to skip unchanged clipped text outside damage.
    #[must_use]
    pub fn from_complete_raster(
        scene: PaintScene,
        viewport_origin: PhysicalPoint,
        background: Color,
        raster: CpuRasterOutput,
    ) -> Option<Self> {
        if !raster.diagnostics.is_empty() {
            return None;
        }
        Some(Self {
            scene,
            viewport_origin,
            background,
            surface: raster.surface,
            diagnostic_free: true,
        })
    }

    pub(crate) fn diagnostic_free(&self) -> bool {
        self.diagnostic_free
    }

    #[must_use]
    pub fn scene(&self) -> &PaintScene {
        &self.scene
    }

    #[must_use]
    pub const fn viewport_origin(&self) -> PhysicalPoint {
        self.viewport_origin
    }

    #[must_use]
    pub const fn background(&self) -> Color {
        self.background
    }

    #[must_use]
    pub fn surface(&self) -> &Surface {
        &self.surface
    }

    pub(crate) fn is_compatible_with(
        &self,
        scene: &PaintScene,
        viewport_origin: PhysicalPoint,
        background: Color,
    ) -> bool {
        self.background == background
            && same_point(self.viewport_origin, viewport_origin)
            && self.surface.width() == ceil_to_u32(scene.viewport().width)
            && self.surface.height() == ceil_to_u32(scene.viewport().height)
    }
}

// Compare pixel envelopes rather than rounded float equality: display-list
// scaling and recomputing an outset may round the same CSS edge differently,
// but an admitted command must still fit every pixel in its damage bounds.
fn covers_pixel_bounds(outer: PhysicalRect, inner: PhysicalRect) -> bool {
    [
        outer.origin.x,
        outer.origin.y,
        outer.right(),
        outer.bottom(),
        inner.origin.x,
        inner.origin.y,
        inner.right(),
        inner.bottom(),
    ]
    .into_iter()
    .all(f32::is_finite)
        && outer.size.width >= 0.0
        && outer.size.height >= 0.0
        && inner.size.width >= 0.0
        && inner.size.height >= 0.0
        && outer.origin.x.floor() <= inner.origin.x.floor()
        && outer.origin.y.floor() <= inner.origin.y.floor()
        && outer.right().ceil() >= inner.right().ceil()
        && outer.bottom().ceil() >= inner.bottom().ceil()
}

// A large mask can select the rasterizer's analytic fallback in a full
// frame but select the convolved mask in a small tile. Restrict direct
// retained replay to shadows whose worst-case mask fits comfortably below
// the 16M-pixel limit, even after adding inset convolution support.
fn safe_shadow_bounds(shadow: &BoxShadowPaint) -> Option<PhysicalRect> {
    let rect = shadow.rect;
    if ![
        rect.origin.x,
        rect.origin.y,
        rect.right(),
        rect.bottom(),
        shadow.blur_radius,
        shadow.spread_radius,
        shadow.offset.x,
        shadow.offset.y,
        shadow.radii.top_left,
        shadow.radii.top_right,
        shadow.radii.bottom_right,
        shadow.radii.bottom_left,
    ]
    .into_iter()
    .all(|value| value.is_finite() && value.abs() <= 32768.0)
        || rect.size.width <= 0.0
        || rect.size.height <= 0.0
        || shadow.spread_radius * 2.0 < -rect.size.width.min(rect.size.height)
    {
        return None;
    }
    let bounds = super::display_list::shadow_bounds(shadow);
    let support = f64::from(shadow.blur_radius.max(0.0)) * 3.0 + 8.0;
    let width = f64::from(bounds.size.width) + support;
    let height = f64::from(bounds.size.height) + support;
    if width * height > 8_000_000.0 {
        return None;
    }
    Some(PhysicalRect::new(
        bounds.origin.x - 4.0,
        bounds.origin.y - 4.0,
        bounds.size.width + 8.0,
        bounds.size.height + 8.0,
    ))
}

fn stable_damage_command(command: &DisplayCommand) -> bool {
    matches!(
        command,
        DisplayCommand::PushClip(_) | DisplayCommand::PopClip | DisplayCommand::GlyphRun(_)
    )
}

fn bounded_stable_clip(shape: ClipShape) -> bool {
    let rect = match shape {
        ClipShape::Rect(rect) => rect,
        ClipShape::RoundedRect { rect, radii } => {
            if ![
                radii.top_left,
                radii.top_right,
                radii.bottom_left,
                radii.bottom_right,
            ]
            .into_iter()
            .all(|r| (0.0..=32768.0).contains(&r))
            {
                return false;
            }
            rect
        }
        _ => return false,
    };
    [rect.origin.x, rect.origin.y, rect.right(), rect.bottom()]
        .into_iter()
        .all(|v| v.is_finite() && v.abs() <= 32768.0)
        && rect.size.width >= 0.0
        && rect.size.height >= 0.0
}

fn classify_item(item: &DisplayItem) -> PaintChunkClassification {
    match &item.command {
        DisplayCommand::SolidRect { rect, .. } if item.bounds == *rect => {
            PaintChunkClassification::TileSafe {
                coordinate_space: item.coordinate_space,
            }
        }
        // A CSS box shadow's finite paint bounds already include its offset,
        // spread and blur outset. The rasterizer expands a clipped mask by
        // the full convolution support, so replay into a damage tile retains
        // exactly the same shadow edges as a complete frame. Do not admit
        // arbitrary externally supplied bounds that omit any covered pixel.
        DisplayCommand::BoxShadow(shadow)
            if safe_shadow_bounds(shadow)
                .is_some_and(|required| covers_pixel_bounds(item.bounds, required)) =>
        {
            PaintChunkClassification::TileSafe {
                coordinate_space: item.coordinate_space,
            }
        }
        // Double and wavy decorations have ink outside their nominal stroke
        // rectangle, so their damage must remain a full-raster fallback.
        DisplayCommand::TextDecoration(decoration)
            if item.bounds == decoration.rect
                && decoration.thickness.is_finite()
                && decoration.thickness <= decoration.rect.size.height
                && matches!(
                    decoration.style,
                    TextDecorationStyle::Solid
                        | TextDecorationStyle::Dotted
                        | TextDecorationStyle::Dashed
                ) =>
        {
            PaintChunkClassification::TileSafe {
                coordinate_space: item.coordinate_space,
            }
        }
        DisplayCommand::PushClip(_)
        | DisplayCommand::PopClip
        | DisplayCommand::PushTransform(_)
        | DisplayCommand::PopTransform
        | DisplayCommand::PushStackingContext(_)
        | DisplayCommand::PopStackingContext
        | DisplayCommand::PushSticky(_)
        | DisplayCommand::PopSticky => {
            PaintChunkClassification::FullRepaintRequired(PaintFallbackReason::StatefulCommand)
        }
        DisplayCommand::SolidRect { .. }
        | DisplayCommand::TextDecoration(_)
        | DisplayCommand::TextShadow(_)
        | DisplayCommand::ListMarker(_)
        | DisplayCommand::Border(_)
        | DisplayCommand::BoxShadow(_)
        | DisplayCommand::GlyphRun(_)
        | DisplayCommand::Image(_)
        | DisplayCommand::LinearGradient(_)
        | DisplayCommand::RadialGradient(_)
        | DisplayCommand::ConicGradient(_) => {
            PaintChunkClassification::FullRepaintRequired(PaintFallbackReason::UnsupportedCommand)
        }
    }
}

fn classify_scene(chunks: &[PaintChunk]) -> PaintSceneClassification {
    let mut coordinate_space = None;
    for chunk in chunks {
        match chunk.classification {
            PaintChunkClassification::FullRepaintRequired(reason) => {
                return PaintSceneClassification::FullRepaintRequired(reason);
            }
            PaintChunkClassification::TileSafe {
                coordinate_space: item_space,
            } => match coordinate_space {
                Some(previous) if previous != item_space => {
                    return PaintSceneClassification::FullRepaintRequired(
                        PaintFallbackReason::MixedCoordinateSpaces,
                    );
                }
                Some(_) => {}
                None => coordinate_space = Some(item_space),
            },
        }
    }
    PaintSceneClassification::TileSafe
}

fn merge_rects(mut rects: Vec<PhysicalRect>) -> Vec<PhysicalRect> {
    rects.retain(is_non_empty_finite);
    let mut index = 0;
    while index < rects.len() {
        let mut candidate = rects[index];
        let mut other = index + 1;
        while other < rects.len() {
            if touches_or_overlaps(candidate, rects[other]) {
                candidate = union_rect(Some(candidate), rects[other]).expect("finite rectangles");
                rects.swap_remove(other);
            } else {
                other += 1;
            }
        }
        rects[index] = candidate;
        index += 1;
    }
    rects
}

#[allow(
    clippy::cast_precision_loss,
    reason = "physical paint coordinates are represented as f32 throughout the layout API"
)]
fn tiles_covering(
    rect: PhysicalRect,
    viewport: PhysicalSize,
    tile_size: u32,
) -> Option<Vec<PaintTile>> {
    let tile_size = tile_size.max(1);
    let viewport = viewport_rect(viewport);
    let Some(rect) = intersect_rect(rect, viewport) else {
        return Some(Vec::new());
    };

    let tile_size_f32 = tile_size as f32;
    let first_column = floor_to_u32(rect.origin.x / tile_size_f32);
    let first_row = floor_to_u32(rect.origin.y / tile_size_f32);
    let last_column = ceil_to_u32(rect.right() / tile_size_f32);
    let last_row = ceil_to_u32(rect.bottom() / tile_size_f32);
    let count = u64::from(last_row.saturating_sub(first_row))
        * u64::from(last_column.saturating_sub(first_column));
    if count > MAX_RETAINED_TILES as u64 {
        return None;
    }
    let mut tiles = Vec::with_capacity(usize::try_from(count).ok()?);
    for row in first_row..last_row {
        for column in first_column..last_column {
            let bounds = PhysicalRect::new(
                column as f32 * tile_size_f32,
                row as f32 * tile_size_f32,
                tile_size_f32,
                tile_size_f32,
            );
            if let Some(bounds) = intersect_rect(bounds, viewport) {
                tiles.push(PaintTile {
                    column,
                    row,
                    bounds,
                });
            }
        }
    }
    Some(tiles)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "match physical raster surface's rounded dimensions"
)]
fn pixel_viewport(viewport: PhysicalSize) -> PhysicalSize {
    PhysicalSize {
        width: ceil_to_u32(viewport.width) as f32,
        height: ceil_to_u32(viewport.height) as f32,
    }
}

fn viewport_rect(viewport: PhysicalSize) -> PhysicalRect {
    PhysicalRect::new(
        0.0,
        0.0,
        finite_non_negative(viewport.width),
        finite_non_negative(viewport.height),
    )
}

fn union_rect(current: Option<PhysicalRect>, next: PhysicalRect) -> Option<PhysicalRect> {
    if !is_non_empty_finite(&next) {
        return current;
    }
    Some(match current {
        Some(current) => {
            let left = current.origin.x.min(next.origin.x);
            let top = current.origin.y.min(next.origin.y);
            let right = current.right().max(next.right());
            let bottom = current.bottom().max(next.bottom());
            PhysicalRect::new(left, top, right - left, bottom - top)
        }
        None => next,
    })
}

fn intersect_rect(first: PhysicalRect, second: PhysicalRect) -> Option<PhysicalRect> {
    let left = first.origin.x.max(second.origin.x);
    let top = first.origin.y.max(second.origin.y);
    let right = first.right().min(second.right());
    let bottom = first.bottom().min(second.bottom());
    (right > left && bottom > top).then(|| PhysicalRect::new(left, top, right - left, bottom - top))
}

fn touches_or_overlaps(first: PhysicalRect, second: PhysicalRect) -> bool {
    first.origin.x <= second.right()
        && first.right() >= second.origin.x
        && first.origin.y <= second.bottom()
        && first.bottom() >= second.origin.y
}

fn same_point(first: PhysicalPoint, second: PhysicalPoint) -> bool {
    first.x.to_bits() == second.x.to_bits() && first.y.to_bits() == second.y.to_bits()
}

fn is_non_empty_finite(rect: &PhysicalRect) -> bool {
    rect.origin.x.is_finite()
        && rect.origin.y.is_finite()
        && rect.size.width.is_finite()
        && rect.size.height.is_finite()
        && rect.size.width > 0.0
        && rect.size.height > 0.0
}

fn finite_non_negative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "paint tiles use clamped physical raster coordinates"
)]
fn ceil_to_u32(value: f32) -> u32 {
    value.ceil().max(0.0) as u32
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "paint tiles use clamped physical raster coordinates"
)]
fn floor_to_u32(value: f32) -> u32 {
    value.floor().max(0.0) as u32
}

#[cfg(test)]
mod tests {
    use crate::dom::Dom;
    use crate::layout::{FragmentId, PhysicalPoint, PhysicalRect, PhysicalSize};
    use crate::paint::{
        Color, DisplayCommand, DisplayItem, DisplayItemId, DisplayList, PaintCoordinateSpace,
        PaintPhase,
    };

    use super::{PaintFallbackReason, PaintScene, PaintSceneClassification};

    fn item(
        ordinal: u32,
        rect: PhysicalRect,
        coordinate_space: PaintCoordinateSpace,
        command: DisplayCommand,
    ) -> DisplayItem {
        DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: ordinal,
                phase: PaintPhase::Background,
                ordinal,
            },
            fragment: FragmentId::from_index(0),
            source: None,
            bounds: rect,
            coordinate_space,
            command,
        }
    }

    fn list(items: Vec<DisplayItem>) -> DisplayList {
        DisplayList {
            dom_revision: Dom::new().revision(),
            viewport: PhysicalSize {
                width: 256.0,
                height: 256.0,
            },
            items,
        }
    }

    #[test]
    fn provisional_bitmap_scroll_allows_only_uniform_canvas_prefix() {
        let viewport = PhysicalRect::new(0.0, 0.0, 256.0, 256.0);
        let body = PhysicalRect::new(0.0, 2.0, 20.0, 20.0);
        let canvas = item(
            0,
            viewport,
            PaintCoordinateSpace::Viewport,
            DisplayCommand::SolidRect {
                rect: viewport,
                color: Color::rgb(9, 15, 22),
            },
        );
        let document = item(
            1,
            body,
            PaintCoordinateSpace::Document,
            DisplayCommand::SolidRect {
                rect: body,
                color: Color::BLACK,
            },
        );
        let safe = PaintScene::from_display_list(list(vec![canvas.clone(), document.clone()]));
        assert_eq!(
            safe.provisional_bitmap_scroll_background(Color::WHITE),
            Some(Color::rgb(9, 15, 22))
        );
        let unsafe_overlay =
            PaintScene::from_display_list(list(vec![document.clone(), canvas.clone()]));
        assert_eq!(
            unsafe_overlay.provisional_bitmap_scroll_background(Color::WHITE),
            None
        );
        let mut partial = canvas.clone();
        partial.bounds = body;
        partial.command = DisplayCommand::SolidRect {
            rect: body,
            color: Color::BLACK,
        };
        let unsafe_partial = PaintScene::from_display_list(list(vec![partial, document.clone()]));
        assert!(!unsafe_partial.permits_provisional_bitmap_scroll());
        let mut translucent = canvas;
        translucent.command = DisplayCommand::SolidRect {
            rect: viewport,
            color: Color::rgba(9, 15, 22, 128),
        };
        let unsafe_alpha = PaintScene::from_display_list(list(vec![translucent, document]));
        assert!(!unsafe_alpha.permits_provisional_bitmap_scroll());
    }

    #[test]
    fn provisional_bitmap_scroll_authored_fixed_sticky_and_uniform_canvas() {
        use crate::document::{Document, DocumentRenderOptions};
        for position in ["fixed", "sticky", "relative"] {
            for device_scale in [1.0, 2.0] {
                let html = format!(
                    "<!doctype html><style>html{{margin:0}}body{{margin:0;background:#fff}}header{{position:{position};top:0;left:0;width:100%;height:20px;background:#e12132;z-index:2}}main{{height:500px;background:linear-gradient(#2364ab,#5bba82)}}</style><header></header><main></main>"
                );
                let document = Document::parse(&html);
                let options = DocumentRenderOptions {
                    device_scale,
                    layout: crate::layout::LayoutOptions {
                        viewport: PhysicalSize {
                            width: 80.0,
                            height: 60.0,
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let output = document.render_reference(options);
                let scene = PaintScene::from_display_list(output.display.list);
                assert_eq!(
                    scene.permits_provisional_bitmap_scroll(),
                    position == "relative",
                    "authored {position} at device scale {device_scale}"
                );
            }
        }
    }

    #[test]
    fn stateful_commands_force_the_conservative_path() {
        let scene = PaintScene::from_display_list(list(vec![item(
            0,
            PhysicalRect::new(0.0, 0.0, 20.0, 20.0),
            PaintCoordinateSpace::Document,
            DisplayCommand::PopClip,
        )]));

        assert_eq!(
            scene.classification(),
            PaintSceneClassification::FullRepaintRequired(PaintFallbackReason::StatefulCommand)
        );
    }

    #[test]
    fn shadow_damage_is_admitted_only_with_its_full_pixel_bounds() {
        let shadow = super::super::display_list::BoxShadowPaint {
            rect: PhysicalRect::new(19.25, 30.5, 70.125, 50.5),
            offset: PhysicalPoint { x: 4.5, y: 6.75 },
            blur_radius: 11.0,
            spread_radius: 3.0,
            color: Color::rgba(0, 0, 0, 100),
            inset: false,
            radii: super::super::display_list::CornerRadii::default(),
        };
        let bounds = super::super::display_list::shadow_bounds(&shadow);
        let safe = PaintScene::from_display_list(list(vec![item(
            0,
            bounds,
            PaintCoordinateSpace::Document,
            DisplayCommand::BoxShadow(shadow),
        )]));
        assert!(!safe.is_tile_safe());
        assert!(
            safe.direct_damage_scene(PhysicalPoint::default())
                .unwrap()
                .is_tile_safe()
        );
        assert!(
            safe.direct_damage_scene(PhysicalPoint { x: 0.0, y: 31.25 })
                .unwrap()
                .is_tile_safe()
        );
        let huge = super::super::display_list::BoxShadowPaint {
            rect: PhysicalRect::new(0.0, 0.0, 8000.0, 8000.0),
            ..shadow
        };
        let oversized = PaintScene::from_display_list(list(vec![item(
            0,
            super::super::display_list::shadow_bounds(&huge),
            PaintCoordinateSpace::Document,
            DisplayCommand::BoxShadow(huge),
        )]));
        assert!(
            oversized
                .direct_damage_scene(PhysicalPoint::default())
                .is_none()
        );
        let truncated = PaintScene::from_display_list(list(vec![item(
            0,
            shadow.rect,
            PaintCoordinateSpace::Document,
            DisplayCommand::BoxShadow(shadow),
        )]));
        assert!(
            truncated
                .direct_damage_scene(PhysicalPoint::default())
                .is_none()
        );
        assert_eq!(
            truncated.classification(),
            PaintSceneClassification::FullRepaintRequired(PaintFallbackReason::UnsupportedCommand)
        );
    }

    #[test]
    fn mixed_coordinate_spaces_force_the_conservative_path() {
        let rect = PhysicalRect::new(0.0, 0.0, 20.0, 20.0);
        let scene = PaintScene::from_display_list(list(vec![
            item(
                0,
                rect,
                PaintCoordinateSpace::Document,
                DisplayCommand::SolidRect {
                    rect,
                    color: Color::BLACK,
                },
            ),
            item(
                1,
                rect,
                PaintCoordinateSpace::Viewport,
                DisplayCommand::SolidRect {
                    rect,
                    color: Color::WHITE,
                },
            ),
        ]));

        assert_eq!(
            scene.classification(),
            PaintSceneClassification::FullRepaintRequired(
                PaintFallbackReason::MixedCoordinateSpaces
            )
        );
    }

    #[test]
    fn fixed_canvas_background_can_join_document_damage_at_same_origin() {
        let canvas = PhysicalRect::new(0.0, 0.0, 256.0, 256.0);
        let body = PhysicalRect::new(10.0, 100.0, 50.0, 30.0);
        let scene = PaintScene::from_display_list(list(vec![
            item(
                0,
                canvas,
                PaintCoordinateSpace::Viewport,
                DisplayCommand::SolidRect {
                    rect: canvas,
                    color: Color::WHITE,
                },
            ),
            item(
                1,
                body,
                PaintCoordinateSpace::Document,
                DisplayCommand::SolidRect {
                    rect: body,
                    color: Color::BLACK,
                },
            ),
        ]));
        let origin = PhysicalPoint { x: 0.0, y: 99.375 };
        let direct = scene.direct_damage_scene(origin).unwrap();
        assert!(direct.is_tile_safe());
        assert_eq!(direct.display_list().items()[0].bounds.origin, origin);
        assert_eq!(direct.display_list().items()[1].bounds, body);
        assert_eq!(
            direct.tile_coordinate_space(),
            Some(PaintCoordinateSpace::Document)
        );
    }

    #[test]
    fn unscrolled_direct_normalization_preserves_order_and_rejects_state() {
        let rect = PhysicalRect::new(1.0, 1.0, 20.0, 20.0);
        let original = PaintScene::from_display_list(list(vec![
            item(
                0,
                rect,
                PaintCoordinateSpace::Document,
                DisplayCommand::SolidRect {
                    rect,
                    color: Color::BLACK,
                },
            ),
            item(
                1,
                rect,
                PaintCoordinateSpace::Viewport,
                DisplayCommand::SolidRect {
                    rect,
                    color: Color::WHITE,
                },
            ),
        ]));
        let normalized = original.unscrolled_direct_scene().unwrap();
        assert!(normalized.is_tile_safe());
        assert!(
            original
                .direct_damage_scene(crate::layout::PhysicalPoint { x: 0.0, y: 1.25 })
                .is_none()
        );
        for (before, after) in original
            .display_list()
            .items()
            .iter()
            .zip(normalized.display_list().items())
        {
            assert_eq!(before.id, after.id);
            assert_eq!(before.command, after.command);
            assert_eq!(after.coordinate_space, PaintCoordinateSpace::Viewport);
        }
        let stateful = PaintScene::from_display_list(list(vec![item(
            0,
            rect,
            PaintCoordinateSpace::Document,
            DisplayCommand::PopClip,
        )]));
        assert!(stateful.unscrolled_direct_scene().is_none());
    }

    #[test]
    fn decorations_with_ink_outside_nominal_rectangle_require_full_repaint() {
        let rect = PhysicalRect::new(127.0, 127.0, 40.0, 2.0);
        for (style, safe) in [
            (super::TextDecorationStyle::Solid, true),
            (super::TextDecorationStyle::Dotted, true),
            (super::TextDecorationStyle::Dashed, true),
            (super::TextDecorationStyle::Double, false),
            (super::TextDecorationStyle::Wavy, false),
        ] {
            let scene = PaintScene::from_display_list(list(vec![item(
                0,
                rect,
                PaintCoordinateSpace::Document,
                DisplayCommand::TextDecoration(crate::paint::TextDecoration {
                    rect,
                    color: Color::BLACK,
                    line: crate::paint::TextDecorationLine::Underline,
                    style,
                    thickness: 2.0,
                }),
            )]));
            assert_eq!(scene.is_tile_safe(), safe, "{style:?}");
        }
    }

    #[test]
    fn direct_scene_damage_selects_intersecting_tiles() {
        let rect = PhysicalRect::new(129.0, 129.0, 10.0, 10.0);
        let previous = PaintScene::from_display_list(list(vec![item(
            0,
            rect,
            PaintCoordinateSpace::Document,
            DisplayCommand::SolidRect {
                rect,
                color: Color::BLACK,
            },
        )]));
        let current = PaintScene::from_display_list(list(vec![item(
            0,
            rect,
            PaintCoordinateSpace::Document,
            DisplayCommand::SolidRect {
                rect,
                color: Color::WHITE,
            },
        )]));

        let damage = current.damage_from(&previous);
        let tiles = current
            .tiles_for_damage(&damage, crate::layout::PhysicalPoint::default())
            .expect("direct scene is tile-safe");

        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].column, 1);
        assert_eq!(tiles[0].row, 1);
    }

    #[test]
    fn identical_safe_scenes_produce_empty_partial_damage() {
        let rect = PhysicalRect::new(1.0, 1.0, 10.0, 10.0);
        let make_scene = || {
            PaintScene::from_display_list(list(vec![item(
                0,
                rect,
                PaintCoordinateSpace::Document,
                DisplayCommand::SolidRect {
                    rect,
                    color: Color::BLACK,
                },
            )]))
        };
        let previous = make_scene();
        let current = make_scene();

        let damage = current.damage_from(&previous);

        assert!(!damage.is_full_repaint());
        assert!(damage.is_empty());
        assert_eq!(
            current.tiles_for_damage(&damage, crate::layout::PhysicalPoint::default()),
            Some(Vec::new())
        );
    }
}
