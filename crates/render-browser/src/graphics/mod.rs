//! Experimental device-neutral graphics primitives and tile replay planning.
//!
//! This initial prototype is deliberately test-only: the live browser still
//! uses its existing deterministic CPU raster and presentation path.

mod alpha_compute;
mod alpha_math;
mod image_gpu;
mod image_scene;
mod opaque_gpu;

use render_core::layout::PhysicalRect;
use render_core::paint::{Color, DisplayCommand, DisplayList};

const TILE_EDGE: u32 = 128;
const MAX_AXIS: u32 = 4096;
const MAX_PIXEL_COUNT: u64 = 16 * 1024 * 1024;
const MAX_COMMANDS: usize = 65_536;
const MAX_TILE_REFS: usize = 262_144;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelRect {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl PixelRect {
    fn intersect(self, other: Self) -> Option<Self> {
        let result = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (result.left < result.right && result.top < result.bottom).then_some(result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpaqueRect {
    bounds: PixelRect,
    rgba: [u8; 4],
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TilePlan {
    bounds: PixelRect,
    // Preserve compositing order, including repeated/overlapping rectangles.
    commands: Vec<OpaqueRect>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OpaqueScenePlan {
    width: u32,
    height: u32,
    background: [u8; 4],
    tiles: Vec<TilePlan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ineligible {
    Viewport,
    Background,
    UnsupportedCommand,
    CoordinateSpace,
    Geometry,
    Budget,
}

/// Finite exact integer coordinates within a conservative representable range.
/// Negative origins/dimensions and unbounded f32 conversions are rejected
/// conservatively; no rounding of fractional edges is permitted.
#[allow(
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    reason = "finite exact integer in i32 range"
)]
fn integer(value: f32) -> Option<i32> {
    let exact = value.is_finite() && value.fract() == 0.0;
    if exact && (-16_777_216.0..=16_777_216.0).contains(&value) {
        Some(value as i32)
    } else {
        None
    }
}

fn viewport_axis(value: f32) -> Option<u32> {
    let value = u32::try_from(integer(value)?).ok()?;
    (value > 0 && value <= MAX_AXIS).then_some(value)
}

fn to_rgba(color: Color) -> [u8; 4] {
    [color.red, color.green, color.blue, color.alpha]
}

fn clip_to_viewport(
    rect: PhysicalRect,
    width: u32,
    height: u32,
) -> Result<Option<PixelRect>, Ineligible> {
    let left = integer(rect.origin.x).ok_or(Ineligible::Geometry)?;
    let top = integer(rect.origin.y).ok_or(Ineligible::Geometry)?;
    let rect_width = integer(rect.size.width).ok_or(Ineligible::Geometry)?;
    let rect_height = integer(rect.size.height).ok_or(Ineligible::Geometry)?;
    let right = integer(rect.right()).ok_or(Ineligible::Geometry)?;
    let bottom = integer(rect.bottom()).ok_or(Ineligible::Geometry)?;
    if left < 0 || top < 0 || rect_width <= 0 || rect_height <= 0 {
        return Err(Ineligible::Geometry);
    }
    if left.checked_add(rect_width) != Some(right) || top.checked_add(rect_height) != Some(bottom) {
        return Err(Ineligible::Geometry);
    }
    let width = i32::try_from(width).map_err(|_| Ineligible::Geometry)?;
    let height = i32::try_from(height).map_err(|_| Ineligible::Geometry)?;
    let clipped = PixelRect {
        left: u32::try_from(left.clamp(0, width)).map_err(|_| Ineligible::Geometry)?,
        top: u32::try_from(top.clamp(0, height)).map_err(|_| Ineligible::Geometry)?,
        right: u32::try_from(right.clamp(0, width)).map_err(|_| Ineligible::Geometry)?,
        bottom: u32::try_from(bottom.clamp(0, height)).map_err(|_| Ineligible::Geometry)?,
    };
    Ok((clipped.left < clipped.right && clipped.top < clipped.bottom).then_some(clipped))
}

impl OpaqueScenePlan {
    /// Lower an entire already-scaled, zero-scroll display list. Unsupported
    /// commands fail closed, rather than silently disappearing from the scene.
    fn lower(list: &DisplayList, background: Color) -> Result<Self, Ineligible> {
        let width = viewport_axis(list.viewport.width).ok_or(Ineligible::Viewport)?;
        let height = viewport_axis(list.viewport.height).ok_or(Ineligible::Viewport)?;
        if u64::from(width) * u64::from(height) > MAX_PIXEL_COUNT {
            return Err(Ineligible::Budget);
        }
        if background.alpha != u8::MAX {
            return Err(Ineligible::Background);
        }
        if list.items().len() > MAX_COMMANDS {
            return Err(Ineligible::Budget);
        }
        let columns = width.div_ceil(TILE_EDGE);
        let rows = height.div_ceil(TILE_EDGE);
        let mut tiles = Vec::new();
        for row in 0..rows {
            for col in 0..columns {
                let left = col * TILE_EDGE;
                let top = row * TILE_EDGE;
                tiles.push(TilePlan {
                    bounds: PixelRect {
                        left,
                        top,
                        right: (left + TILE_EDGE).min(width),
                        bottom: (top + TILE_EDGE).min(height),
                    },
                    commands: Vec::new(),
                });
            }
        }
        let mut refs = 0usize;
        let mut space = None;
        for item in list.items() {
            let DisplayCommand::SolidRect { rect, color } = &item.command else {
                return Err(Ineligible::UnsupportedCommand);
            };
            if color.alpha != u8::MAX || item.bounds != *rect {
                return Err(Ineligible::UnsupportedCommand);
            }
            match space {
                Some(previous) if previous != item.coordinate_space => {
                    return Err(Ineligible::CoordinateSpace);
                }
                None => space = Some(item.coordinate_space),
                Some(_) => {}
            }
            let Some(bounds) = clip_to_viewport(*rect, width, height)? else {
                continue;
            };
            for row in bounds.top / TILE_EDGE..=(bounds.bottom - 1) / TILE_EDGE {
                for col in bounds.left / TILE_EDGE..=(bounds.right - 1) / TILE_EDGE {
                    refs = refs.checked_add(1).ok_or(Ineligible::Budget)?;
                    if refs > MAX_TILE_REFS {
                        return Err(Ineligible::Budget);
                    }
                    let index =
                        usize::try_from(row * columns + col).map_err(|_| Ineligible::Budget)?;
                    let tile = &mut tiles[index];
                    let clipped = bounds.intersect(tile.bounds).ok_or(Ineligible::Geometry)?;
                    tile.commands.push(OpaqueRect {
                        bounds: clipped,
                        rgba: to_rgba(*color),
                    });
                }
            }
        }
        Ok(Self {
            width,
            height,
            background: to_rgba(background),
            tiles,
        })
    }

    /// Compare complete ordered per-tile values, not resource/DOM revision
    /// numbers or probabilistic hashes. A new texture, resize or background
    /// change invalidates every tile. Changed/removed commands replay the tile
    /// from its opaque background, not over stale pixels.
    fn dirty_indices(&self, previous: Option<&Self>) -> Vec<usize> {
        let Some(previous) = previous.filter(|old| {
            old.width == self.width
                && old.height == self.height
                && old.background == self.background
        }) else {
            return (0..self.tiles.len()).collect();
        };
        self.tiles
            .iter()
            .zip(&previous.tiles)
            .enumerate()
            .filter_map(|(index, (new, old))| (new != old).then_some(index))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_core::dom::Dom;
    use render_core::layout::{FragmentId, PhysicalPoint, PhysicalSize};
    use render_core::paint::{
        ClipShape, DisplayItem, DisplayItemId, FontInstanceId, GlyphRun, ImagePaint,
        ImageResourceId, LinearGradient, PaintCoordinateSpace, PaintPhase, Transform2D,
    };

    pub(super) fn item(rect: PhysicalRect, color: Color, ordinal: u32) -> DisplayItem {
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
            coordinate_space: PaintCoordinateSpace::Document,
            command: DisplayCommand::SolidRect { rect, color },
        }
    }

    pub(super) fn list(width: f32, height: f32, items: Vec<DisplayItem>) -> DisplayList {
        DisplayList::from_items(Dom::new().revision(), PhysicalSize { width, height }, items)
    }

    #[test]
    fn ordered_tiles_dirty_only_when_exact_commands_change() {
        let red = item(
            PhysicalRect::new(125.0, 0.0, 8.0, 4.0),
            Color::rgb(200, 0, 0),
            0,
        );
        let blue = item(
            PhysicalRect::new(130.0, 0.0, 5.0, 3.0),
            Color::rgb(0, 0, 200),
            1,
        );
        let plan =
            OpaqueScenePlan::lower(&list(257.0, 129.0, vec![red.clone(), blue]), Color::WHITE)
                .unwrap();
        assert_eq!(plan.tiles.len(), 6);
        assert_eq!(plan.tiles[0].commands.len(), 1);
        assert_eq!(
            plan.tiles[1]
                .commands
                .iter()
                .map(|c| c.rgba)
                .collect::<Vec<_>>(),
            vec![[200, 0, 0, 255], [0, 0, 200, 255]]
        );
        assert_eq!(plan.dirty_indices(None), (0..6).collect::<Vec<_>>());
        assert_eq!(plan.dirty_indices(Some(&plan)), [] as [usize; 0]);
        let removed = OpaqueScenePlan::lower(&list(257.0, 129.0, vec![red]), Color::WHITE).unwrap();
        assert_eq!(removed.dirty_indices(Some(&plan)), [1]);
    }

    #[test]
    fn eligibility_rejects_whole_unsupported_scene() {
        let rect = PhysicalRect::new(0.0, 0.0, 2.0, 2.0);
        let solid = item(rect, Color::WHITE, 0);
        let mut fractional = solid.clone();
        fractional.bounds.origin.x = 0.5;
        fractional.command = DisplayCommand::SolidRect {
            rect: fractional.bounds,
            color: Color::WHITE,
        };
        assert_eq!(
            OpaqueScenePlan::lower(&list(65.0, 3.0, vec![fractional]), Color::WHITE),
            Err(Ineligible::Geometry)
        );
        let alpha = item(rect, Color::rgba(255, 0, 0, 128), 1);
        assert_eq!(
            OpaqueScenePlan::lower(&list(65.0, 3.0, vec![solid.clone(), alpha]), Color::WHITE),
            Err(Ineligible::UnsupportedCommand)
        );
        let mut viewport = solid.clone();
        viewport.coordinate_space = PaintCoordinateSpace::Viewport;
        assert_eq!(
            OpaqueScenePlan::lower(
                &list(65.0, 3.0, vec![solid.clone(), viewport]),
                Color::WHITE
            ),
            Err(Ineligible::CoordinateSpace)
        );
        for command in [
            DisplayCommand::PushClip(ClipShape::Rect(rect)),
            DisplayCommand::PopClip,
            DisplayCommand::PushTransform(Transform2D::default()),
            DisplayCommand::PopTransform,
            DisplayCommand::PopStackingContext,
            DisplayCommand::PopSticky,
            DisplayCommand::GlyphRun(GlyphRun {
                font: FontInstanceId(1),
                font_size: 12.0,
                color: Color::BLACK,
                glyphs: Vec::new(),
            }),
            DisplayCommand::Image(ImagePaint {
                resource: ImageResourceId(1),
                destination: rect,
                source: rect,
                interpolate: false,
                content_revision: None,
            }),
            DisplayCommand::LinearGradient(LinearGradient {
                rect,
                start: PhysicalPoint::default(),
                end: PhysicalPoint { x: 2.0, y: 2.0 },
                stops: Vec::new(),
                interpolation: None,
                repeating: false,
            }),
        ] {
            let mut unsupported = solid.clone();
            unsupported.command = command;
            assert_eq!(
                OpaqueScenePlan::lower(
                    &list(65.0, 3.0, vec![solid.clone(), unsupported]),
                    Color::WHITE
                ),
                Err(Ineligible::UnsupportedCommand)
            );
        }
        assert_eq!(
            OpaqueScenePlan::lower(&list(f32::NAN, 3.0, Vec::new()), Color::WHITE),
            Err(Ineligible::Viewport)
        );
        assert_eq!(
            OpaqueScenePlan::lower(&list(65.0, 3.0, Vec::new()), Color::TRANSPARENT),
            Err(Ineligible::Background)
        );
    }
    #[test]
    fn eligibility_enforces_budgets_and_invalid_geometry() {
        let whole = item(PhysicalRect::new(0.0, 0.0, 4096.0, 4096.0), Color::WHITE, 0);
        // 257 full-viewport rects would reference 257*1024 = 263168 tiles.
        assert_eq!(
            OpaqueScenePlan::lower(&list(4096.0, 4096.0, vec![whole; 257]), Color::WHITE),
            Err(Ineligible::Budget),
        );
        for rect in [
            PhysicalRect::new(-1.0, 0.0, 2.0, 2.0),
            PhysicalRect::new(0.0, 0.0, -1.0, 2.0),
            PhysicalRect::new(16_777_216.0, 0.0, 2.0, 2.0),
        ] {
            assert_eq!(
                OpaqueScenePlan::lower(
                    &list(65.0, 3.0, vec![item(rect, Color::WHITE, 0)]),
                    Color::WHITE
                ),
                Err(Ineligible::Geometry),
            );
        }
        let malformed = item(
            PhysicalRect::new(f32::INFINITY, 0.0, 1.0, 1.0),
            Color::WHITE,
            0,
        );
        assert_eq!(
            OpaqueScenePlan::lower(&list(65.0, 3.0, vec![malformed]), Color::WHITE),
            Err(Ineligible::Geometry),
        );
        assert_eq!(
            OpaqueScenePlan::lower(&list(4097.0, 3.0, Vec::new()), Color::WHITE),
            Err(Ineligible::Viewport),
        );
    }
}
