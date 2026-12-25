//! Device-neutral ordered image/rectangle commands and immutable asset snapshots.
//! Lowering accepts only a complete, balanced, pixel-aligned still-image scene.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use render_core::image::{DecodedImage, ImageResources, ImageSource};
use render_core::layout::PhysicalRect;
use render_core::paint::{Color, DisplayCommand, DisplayItem, DisplayList, ImagePaint};

use super::{
    Ineligible, MAX_AXIS, MAX_COMMANDS, MAX_PIXEL_COUNT, MAX_TILE_REFS, OpaqueRect, PixelRect,
    TILE_EDGE, integer, to_rgba, viewport_axis,
};

const MAX_ASSETS: usize = 64;
const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIP_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImageAsset {
    pub(super) resource: u64,
    pub(super) generation: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rgba: Arc<[u8]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TileCommand {
    Rect(OpaqueRect),
    Image {
        bounds: PixelRect,
        source_x: u32,
        source_y: u32,
        asset: Arc<ImageAsset>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImageTile {
    pub(super) bounds: PixelRect,
    pub(super) commands: Vec<TileCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImageScene {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) background: [u8; 4],
    pub(super) tiles: Vec<ImageTile>,
    pub(super) assets: Vec<Arc<ImageAsset>>,
}

struct CatalogEntry {
    // Keeps the allocation alive: no ABA or same-resource-ID stale reuse.
    source: Arc<DecodedImage>,
    asset: Arc<ImageAsset>,
}

/// Adapter-owned catalog, separate from the device-neutral asset snapshots.
/// Entries are retained only for the last complete eligible scene.
#[derive(Default)]
pub(super) struct Catalog {
    entries: BTreeMap<u64, CatalogEntry>,
    generation: u64,
}

fn device_rect(rect: PhysicalRect) -> Result<PixelRect, Ineligible> {
    let left = integer(rect.origin.x).ok_or(Ineligible::Geometry)?;
    let top = integer(rect.origin.y).ok_or(Ineligible::Geometry)?;
    let width = integer(rect.size.width).ok_or(Ineligible::Geometry)?;
    let height = integer(rect.size.height).ok_or(Ineligible::Geometry)?;
    let right = integer(rect.right()).ok_or(Ineligible::Geometry)?;
    let bottom = integer(rect.bottom()).ok_or(Ineligible::Geometry)?;
    if left < 0
        || top < 0
        || width <= 0
        || height <= 0
        || left.checked_add(width) != Some(right)
        || top.checked_add(height) != Some(bottom)
    {
        return Err(Ineligible::Geometry);
    }
    Ok(PixelRect {
        left: u32::try_from(left).map_err(|_| Ineligible::Geometry)?,
        top: u32::try_from(top).map_err(|_| Ineligible::Geometry)?,
        right: u32::try_from(right).map_err(|_| Ineligible::Geometry)?,
        bottom: u32::try_from(bottom).map_err(|_| Ineligible::Geometry)?,
    })
}

fn width(bounds: PixelRect) -> u32 {
    bounds.right - bounds.left
}
fn height(bounds: PixelRect) -> u32 {
    bounds.bottom - bounds.top
}

fn still_source(
    images: &ImageResources,
    item: &DisplayItem,
    paint: &ImagePaint,
) -> Result<Arc<DecodedImage>, Ineligible> {
    // get_shared alone does not expose resource provenance. Require the
    // matching element's still-image metadata, never a live frame/canvas,
    // animated resource, unknown id or unresolved node association.
    let owner = item.source.ok_or(Ineligible::UnsupportedCommand)?;
    let loaded = images
        .get_for_node(owner)
        .ok_or(Ineligible::UnsupportedCommand)?;
    if loaded.id != paint.resource
        || loaded.key.source != ImageSource::Element
        || loaded.animation.is_some()
        || loaded.content_revision.is_some()
        || paint.content_revision.is_some()
    {
        return Err(Ineligible::UnsupportedCommand);
    }
    let source = images
        .get_shared(paint.resource)
        .ok_or(Ineligible::UnsupportedCommand)?;
    if !Arc::ptr_eq(&source, &loaded.image) {
        return Err(Ineligible::UnsupportedCommand);
    }
    Ok(source)
}

fn packed_bytes(source: &DecodedImage) -> Result<usize, Ineligible> {
    if source.width() == 0
        || source.height() == 0
        || source.width() > MAX_AXIS
        || source.height() > MAX_AXIS
    {
        return Err(Ineligible::Geometry);
    }
    let packed = u64::from(source.width()) * u64::from(source.height()) * 4;
    let bytes = usize::try_from(packed).map_err(|_| Ineligible::Budget)?;
    // A planar resource reserves packed readback PLUS its plane bytes.
    // Reject before pixels() can materialize it. Still element provenance
    // above also rejects packed video/canvas/live stores.
    if source.decoded_bytes() != bytes {
        return Err(Ineligible::UnsupportedCommand);
    }
    if bytes > MAX_ASSET_BYTES {
        return Err(Ineligible::Budget);
    }
    Ok(bytes)
}

struct Lowering<'a> {
    previous: &'a Catalog,
    next: BTreeMap<u64, CatalogEntry>,
    generation: u64,
    bytes: usize,
    used: BTreeSet<u64>,
}

impl Lowering<'_> {
    fn asset(
        &mut self,
        item: &DisplayItem,
        paint: &ImagePaint,
        resources: &ImageResources,
    ) -> Result<Arc<ImageAsset>, Ineligible> {
        let source = still_source(resources, item, paint)?;
        let id = paint.resource.0;
        if let Some(entry) = self.next.get(&id) {
            return if Arc::ptr_eq(&entry.source, &source) {
                Ok(Arc::clone(&entry.asset))
            } else {
                Err(Ineligible::UnsupportedCommand)
            };
        }
        let bytes = packed_bytes(&source)?;
        self.bytes = self.bytes.checked_add(bytes).ok_or(Ineligible::Budget)?;
        if self.bytes > MAX_ASSET_BYTES || self.next.len() >= MAX_ASSETS {
            return Err(Ineligible::Budget);
        }
        let asset = if let Some(old) = self
            .previous
            .entries
            .get(&id)
            .filter(|old| Arc::ptr_eq(&old.source, &source))
        {
            Arc::clone(&old.asset)
        } else {
            let pixels = source.pixels();
            if pixels.len().checked_mul(4) != Some(bytes)
                || pixels.iter().any(|p| p.alpha != u8::MAX)
            {
                return Err(Ineligible::UnsupportedCommand);
            }
            let mut rgba = Vec::with_capacity(bytes);
            for &pixel in pixels {
                rgba.extend_from_slice(&to_rgba(pixel));
            }
            self.generation = self.generation.checked_add(1).ok_or(Ineligible::Budget)?;
            Arc::new(ImageAsset {
                resource: id,
                generation: self.generation,
                width: source.width(),
                height: source.height(),
                rgba: rgba.into(),
            })
        };
        self.next.insert(
            id,
            CatalogEntry {
                source,
                asset: Arc::clone(&asset),
            },
        );
        Ok(asset)
    }
}

enum VisibleCommand {
    Rect(OpaqueRect),
    Image {
        bounds: PixelRect,
        source: PixelRect,
        destination: PixelRect,
        asset: Arc<ImageAsset>,
    },
}

impl VisibleCommand {
    fn bounds(&self) -> PixelRect {
        match self {
            Self::Rect(rect) => rect.bounds,
            Self::Image { bounds, .. } => *bounds,
        }
    }

    fn clip_to_tile(&self, tile: PixelRect) -> Option<TileCommand> {
        let bounds = self.bounds().intersect(tile)?;
        Some(match self {
            Self::Rect(rect) => TileCommand::Rect(OpaqueRect {
                bounds,
                rgba: rect.rgba,
            }),
            Self::Image {
                source,
                destination,
                asset,
                ..
            } => TileCommand::Image {
                bounds,
                source_x: source.left + (bounds.left - destination.left),
                source_y: source.top + (bounds.top - destination.top),
                asset: Arc::clone(asset),
            },
        })
    }
}

fn lower_item(
    lower: &mut Lowering<'_>,
    item: &DisplayItem,
    active_clip: Option<PixelRect>,
    images: &ImageResources,
) -> Result<Option<VisibleCommand>, Ineligible> {
    match &item.command {
        DisplayCommand::SolidRect { rect, color } => {
            if item.bounds != *rect || color.alpha != u8::MAX {
                return Err(Ineligible::UnsupportedCommand);
            }
            let device = device_rect(*rect)?;
            Ok(active_clip
                .and_then(|clip| device.intersect(clip))
                .map(|bounds| {
                    VisibleCommand::Rect(OpaqueRect {
                        bounds,
                        rgba: to_rgba(*color),
                    })
                }))
        }
        DisplayCommand::Image(paint) => {
            if item.bounds != paint.destination {
                return Err(Ineligible::UnsupportedCommand);
            }
            let source = device_rect(paint.source)?;
            let destination = device_rect(paint.destination)?;
            if width(source) != width(destination) || height(source) != height(destination) {
                return Err(Ineligible::UnsupportedCommand);
            }
            let asset = lower.asset(item, paint, images)?;
            if source.right > asset.width || source.bottom > asset.height {
                return Err(Ineligible::Geometry);
            }
            let Some(bounds) = active_clip.and_then(|clip| destination.intersect(clip)) else {
                return Ok(None);
            };
            lower.used.insert(asset.resource);
            Ok(Some(VisibleCommand::Image {
                bounds,
                source,
                destination,
                asset,
            }))
        }
        _ => Err(Ineligible::UnsupportedCommand),
    }
}

impl ImageScene {
    pub(super) fn lower(
        list: &DisplayList,
        background: Color,
        images: &ImageResources,
        catalog: &mut Catalog,
    ) -> Result<Self, Ineligible> {
        let width = viewport_axis(list.viewport.width).ok_or(Ineligible::Viewport)?;
        let height = viewport_axis(list.viewport.height).ok_or(Ineligible::Viewport)?;
        if u64::from(width) * u64::from(height) > MAX_PIXEL_COUNT
            || list.items().len() > MAX_COMMANDS
        {
            return Err(Ineligible::Budget);
        }
        if background.alpha != u8::MAX {
            return Err(Ineligible::Background);
        }
        let viewport = PixelRect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let columns = width.div_ceil(TILE_EDGE);
        let rows = height.div_ceil(TILE_EDGE);
        let mut tiles = create_tiles(width, height, columns, rows);
        let mut lower = Lowering {
            previous: catalog,
            next: BTreeMap::new(),
            generation: catalog.generation,
            bytes: 0,
            used: BTreeSet::new(),
        };
        let mut clips = vec![Some(viewport)];
        let mut space = None;
        let mut refs = 0usize;
        for item in list.items() {
            match space {
                Some(prev) if prev != item.coordinate_space => {
                    return Err(Ineligible::CoordinateSpace);
                }
                None => space = Some(item.coordinate_space),
                Some(_) => {}
            }
            let active = *clips.last().ok_or(Ineligible::Geometry)?;
            match &item.command {
                DisplayCommand::PushClip(render_core::paint::ClipShape::Rect(rect)) => {
                    if clips.len() >= MAX_CLIP_DEPTH {
                        return Err(Ineligible::Budget);
                    }
                    let rect = device_rect(*rect)?;
                    clips.push(active.and_then(|clip| rect.intersect(clip)));
                }
                DisplayCommand::PopClip => {
                    if clips.len() <= 1 {
                        return Err(Ineligible::UnsupportedCommand);
                    }
                    clips.pop();
                }
                _ => {
                    if let Some(command) = lower_item(&mut lower, item, active, images)? {
                        bin_tiles(&mut tiles, &command, columns, &mut refs)?;
                    }
                }
            }
        }
        if clips.len() != 1 {
            return Err(Ineligible::UnsupportedCommand);
        }
        // Evict unreferenced assets from the catalog. A rejected scene never
        // mutates the retained catalog or its generation.
        lower.next.retain(|id, _| lower.used.contains(id));
        let assets = lower
            .next
            .values()
            .map(|entry| Arc::clone(&entry.asset))
            .collect();
        let Lowering {
            next, generation, ..
        } = lower;
        catalog.generation = generation;
        catalog.entries = next;
        Ok(Self {
            width,
            height,
            background: to_rgba(background),
            tiles,
            assets,
        })
    }

    pub(super) fn dirty_indices(&self, previous: Option<&Self>) -> Vec<usize> {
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

fn create_tiles(width: u32, height: u32, columns: u32, rows: u32) -> Vec<ImageTile> {
    let mut tiles = Vec::new();
    for row in 0..rows {
        for col in 0..columns {
            let left = col * TILE_EDGE;
            let top = row * TILE_EDGE;
            tiles.push(ImageTile {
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
    tiles
}

fn bin_tiles(
    tiles: &mut [ImageTile],
    command: &VisibleCommand,
    columns: u32,
    refs: &mut usize,
) -> Result<(), Ineligible> {
    let bounds = command.bounds();
    for row in bounds.top / TILE_EDGE..=(bounds.bottom - 1) / TILE_EDGE {
        for col in bounds.left / TILE_EDGE..=(bounds.right - 1) / TILE_EDGE {
            *refs = refs.checked_add(1).ok_or(Ineligible::Budget)?;
            if *refs > MAX_TILE_REFS {
                return Err(Ineligible::Budget);
            }
            let index = usize::try_from(row * columns + col).map_err(|_| Ineligible::Budget)?;
            let tile = &mut tiles[index];
            let clipped = command
                .clip_to_tile(tile.bounds)
                .ok_or(Ineligible::Geometry)?;
            tile.commands.push(clipped);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::graphics::tests::{item, list};
    use render_core::dom::{Dom, NodeId};
    use render_core::image::{ImageLimits, ImageResourceKey, ImageSelectionContext};
    use render_core::paint::{ClipShape, ImageResourceId, PaintCoordinateSpace};

    pub(in crate::graphics) fn install_image(
        owner: NodeId,
        width: u32,
        height: u32,
        seed: u8,
        alpha: u8,
        source: ImageSource,
    ) -> (ImageResources, ImageResourceId) {
        let colors = (0..width * height)
            .map(|pixel| {
                let component = |value: u32| u8::try_from(value % 256).unwrap();
                Color::rgba(
                    component(pixel * 7 + u32::from(seed)),
                    component(pixel * 19 + 41),
                    component(pixel * 13 + 173),
                    alpha,
                )
            })
            .collect();
        let image = DecodedImage::from_pixels(width, height, colors).unwrap();
        install_decoded(owner, image, source)
    }

    fn install_decoded(
        owner: NodeId,
        image: DecodedImage,
        source: ImageSource,
    ) -> (ImageResources, ImageResourceId) {
        let mut resources = ImageResources::default();
        let id = resources
            .insert(
                ImageResourceKey {
                    owner,
                    requested_url: "https://fixture.invalid/still".parse().unwrap(),
                    source_snapshot: "still".to_owned(),
                    source,
                    selection_context: ImageSelectionContext::default(),
                },
                image,
                ImageLimits::default(),
            )
            .unwrap();
        (resources, id)
    }

    pub(in crate::graphics) fn image_item(
        owner: NodeId,
        resource: ImageResourceId,
        destination: PhysicalRect,
        source: PhysicalRect,
        ordinal: u32,
    ) -> DisplayItem {
        let mut result = item(destination, Color::WHITE, ordinal);
        result.source = Some(owner);
        result.command = DisplayCommand::Image(ImagePaint {
            resource,
            destination,
            source,
            interpolate: false,
            content_revision: None,
        });
        result
    }

    pub(in crate::graphics) fn clip_item(
        rect: PhysicalRect,
        push: bool,
        ordinal: u32,
    ) -> DisplayItem {
        let mut result = item(rect, Color::WHITE, ordinal);
        result.command = if push {
            DisplayCommand::PushClip(ClipShape::Rect(rect))
        } else {
            DisplayCommand::PopClip
        };
        result
    }

    #[test]
    fn immutable_catalog_reuses_identity_and_detects_same_id_replacement() {
        let mut dom = Dom::new();
        let owner = dom.create_element("img");
        let (first, id) = install_image(owner, 8, 8, 1, 255, ImageSource::Element);
        let (next, same_id) = install_image(owner, 8, 8, 2, 255, ImageSource::Element);
        assert_eq!(id, same_id);
        let source = PhysicalRect::new(1.0, 1.0, 4.0, 4.0);
        let dest = PhysicalRect::new(126.0, 126.0, 4.0, 4.0);
        let clip = PhysicalRect::new(127.0, 127.0, 3.0, 3.0);
        let display = list(
            257.0,
            129.0,
            vec![
                clip_item(clip, true, 0),
                image_item(owner, id, dest, source, 1),
                clip_item(clip, false, 2),
            ],
        );
        let mut catalog = Catalog::default();
        let a = ImageScene::lower(&display, Color::WHITE, &first, &mut catalog).unwrap();
        assert_eq!(a.assets.len(), 1);
        let b = ImageScene::lower(&display, Color::WHITE, &first, &mut catalog).unwrap();
        assert!(Arc::ptr_eq(&a.assets[0], &b.assets[0]));
        assert_eq!(b.dirty_indices(Some(&a)), [] as [usize; 0]);
        let c = ImageScene::lower(&display, Color::WHITE, &next, &mut catalog).unwrap();
        assert_ne!(a.assets[0].generation, c.assets[0].generation);
        assert_ne!(a.assets[0].rgba, c.assets[0].rgba);
        assert_eq!(c.dirty_indices(Some(&b)), [0, 1, 3, 4]);
        let empty = ImageScene::lower(
            &list(257.0, 129.0, Vec::new()),
            Color::WHITE,
            &next,
            &mut catalog,
        )
        .unwrap();
        assert_eq!(empty.assets, []);
        assert_eq!(catalog.entries.len(), 0);
    }

    #[test]
    fn negative_or_unknown_image_and_clip_state_reject_without_catalog_mutation() {
        let mut dom = Dom::new();
        let owner = dom.create_element("img");
        let (resources, id) = install_image(owner, 8, 8, 1, 255, ImageSource::Element);
        let rect = PhysicalRect::new(1.0, 1.0, 4.0, 4.0);
        let eligible = image_item(owner, id, rect, rect, 0);
        let mut catalog = Catalog::default();
        let reject =
            |commands: Vec<DisplayItem>, images: &ImageResources, catalog: &mut Catalog| {
                assert!(
                    ImageScene::lower(&list(65.0, 3.0, commands), Color::WHITE, images, catalog)
                        .is_err()
                );
                assert_eq!(catalog.entries.len(), 0);
                assert_eq!(catalog.generation, 0);
            };
        for bad in [
            image_item(owner, id, PhysicalRect::new(1.0, 1.0, 8.0, 4.0), rect, 1),
            image_item(owner, id, PhysicalRect::new(0.5, 1.0, 4.0, 4.0), rect, 1),
            image_item(owner, id, PhysicalRect::new(-1.0, 1.0, 4.0, 4.0), rect, 1),
            image_item(owner, id, rect, PhysicalRect::new(6.0, 6.0, 4.0, 4.0), 1),
            image_item(owner, ImageResourceId(999), rect, rect, 1),
        ] {
            reject(vec![eligible.clone(), bad], &resources, &mut catalog);
        }
        let mut live = eligible.clone();
        if let DisplayCommand::Image(paint) = &mut live.command {
            paint.content_revision = Some(dom.revision());
        }
        reject(vec![live], &resources, &mut catalog);
        let mut wrong_space = eligible.clone();
        wrong_space.coordinate_space = PaintCoordinateSpace::Viewport;
        reject(
            vec![eligible.clone(), wrong_space],
            &resources,
            &mut catalog,
        );
        let mut unsupported = eligible.clone();
        unsupported.command = DisplayCommand::PopTransform;
        reject(vec![unsupported], &resources, &mut catalog);
        reject(
            vec![clip_item(rect, true, 0), eligible.clone()],
            &resources,
            &mut catalog,
        );
        reject(vec![clip_item(rect, false, 0)], &resources, &mut catalog);
        let (alpha, alpha_id) = install_image(owner, 8, 8, 1, 128, ImageSource::Element);
        reject(
            vec![image_item(owner, alpha_id, rect, rect, 0)],
            &alpha,
            &mut catalog,
        );
        let (video, video_id) = install_image(owner, 8, 8, 1, 255, ImageSource::VideoFrame);
        reject(
            vec![image_item(owner, video_id, rect, rect, 0)],
            &video,
            &mut catalog,
        );
        let planar = render_core::video::decoder::PlanarVideoFrame::from_planes(
            8,
            8,
            vec![120; 64],
            vec![128; 16],
            vec![128; 16],
            false,
            1,
        )
        .unwrap();
        let (planar, planar_id) = install_decoded(
            owner,
            DecodedImage::from_planar_video(Arc::new(planar)),
            ImageSource::Element,
        );
        reject(
            vec![image_item(owner, planar_id, rect, rect, 0)],
            &planar,
            &mut catalog,
        );
        assert!(
            ImageScene::lower(
                &list(65.0, 3.0, vec![eligible]),
                Color::TRANSPARENT,
                &resources,
                &mut catalog
            )
            .is_err()
        );
    }
}
