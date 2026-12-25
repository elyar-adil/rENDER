//! Exact repair rectangle controls; keep original tile replay and CPU oracle.
use super::*;

fn plan(display: &DisplayList, background: Color) -> AlphaPlan {
    AlphaPlan::lower(display, background).expect("eligible exact repair fixture")
}

fn batch(previous: &AlphaPlan, current: &AlphaPlan) -> Batch {
    let dirty = current.dirty_indices(Some(previous));
    Batch::build_repairs(current, previous, &dirty).expect("bounded repair batch")
}

fn rect(x: f32, y: f32, w: f32, h: f32, rgba: Color, id: u32) -> render_core::paint::DisplayItem {
    item(PhysicalRect::new(x, y, w, h), rgba, id)
}

#[test]
fn repair_replays_ordered_intersections_and_bounds_work() {
    let before = rect(0.0, 0.0, 128.0, 128.0, Color::BLACK, 0);
    let a = rect(36.0, 42.0, 20.0, 24.0, Color::rgba(1, 2, 3, 128), 1);
    let b = rect(36.0, 42.0, 20.0, 24.0, Color::rgba(4, 5, 6, 128), 1);
    let after = rect(30.0, 30.0, 100.0, 96.0, Color::rgba(7, 8, 9, 128), 2);
    let unrelated = rect(0.0, 0.0, 10.0, 10.0, Color::WHITE, 3);
    let a_plan = plan(
        &list(
            257.0,
            129.0,
            vec![before.clone(), a, after.clone(), unrelated.clone()],
        ),
        Color::WHITE,
    );
    let b_plan = plan(
        &list(257.0, 129.0, vec![before, b, after, unrelated]),
        Color::WHITE,
    );
    let repaired = batch(&a_plan, &b_plan);
    assert_eq!(repaired.dirty_pixels, 480);
    assert_eq!(repaired.pixel_work, 480 * 4);
    assert_eq!((repaired.groups_x, repaired.groups_y), (3, 3));
    assert_eq!(repaired.tiles.len(), TILE_BYTES);
    assert_eq!(repaired.commands.len(), 3 * COMMAND_BYTES);
    assert_eq!(&repaired.commands[16..20], &[0, 0, 0, 255]);
    assert_eq!(&repaired.commands[36..40], &[4, 5, 6, 128]);
    assert_eq!(&repaired.commands[56..60], &[7, 8, 9, 128]);
    assert_eq!(
        repair_bounds(&a_plan.tiles[0], &b_plan.tiles[0]),
        Some(PixelRect {
            left: 36,
            top: 42,
            right: 56,
            bottom: 66
        })
    );
    assert_eq!(repair_bounds(&b_plan.tiles[0], &b_plan.tiles[0]), None);
    let wrong_background = plan(&list(257.0, 129.0, vec![]), Color::BLACK);
    assert!(matches!(
        Batch::build_repairs(&wrong_background, &b_plan, &[0]),
        Err(Ineligible::Geometry)
    ));
}

fn checked_repair(
    renderer: &mut ResidentAlpha<'_>,
    display: &DisplayList,
    background: Color,
) -> Stats {
    let stats = renderer
        .render_repairs(&plan(display, background))
        .expect("resident exact repair compute");
    assert_eq!(stats.cpu_viewport_upload_bytes, 0);
    assert_cpu_pixels(renderer, display, background);
    eprintln!("GPU_ALPHA_REPAIR_DRAW {stats:?}");
    stats
}

#[test]
#[ignore = "requires an actual wgpu adapter"]
fn resident_repair_matches_cpu_overlap_reorder_remove_move_edges_and_resize() {
    let (device, queue) = device();
    let mut renderer = ResidentAlpha::new(&device, &queue).expect("repair compute limits");
    let back = rect(0.0, 0.0, 257.0, 129.0, Color::rgb(37, 65, 99), 0);
    let a = rect(36.0, 42.0, 20.0, 24.0, Color::rgba(211, 15, 45, 127), 1);
    let b = rect(40.0, 44.0, 12.0, 12.0, Color::rgba(19, 45, 219, 128), 2);
    let changed = rect(36.0, 42.0, 20.0, 24.0, Color::rgba(18, 207, 13, 255), 1);
    let edge = rect(126.0, 126.0, 5.0, 5.0, Color::rgba(189, 87, 199, 128), 1);
    let scene = |commands| list(257.0, 129.0, commands);
    let initial = scene(vec![back.clone(), a, b.clone()]);
    let first = checked_repair(&mut renderer, &initial, Color::WHITE);
    assert_eq!(first.dirty_pixels, 257 * 129);
    let changed_scene = scene(vec![back.clone(), changed.clone(), b.clone()]);
    let change = checked_repair(&mut renderer, &changed_scene, Color::WHITE);
    assert_eq!(change.dirty_pixels, 480);
    assert_eq!(change.dirty_tiles, 1);
    assert_eq!(change.dispatch_invocations, 576);
    assert_eq!(change.pixel_work, 480 * 4);
    let unchanged = checked_repair(&mut renderer, &changed_scene, Color::WHITE);
    assert_eq!(
        unchanged,
        Stats {
            total_tiles: 6,
            ..Stats::default()
        }
    );
    let reordered = scene(vec![back.clone(), b.clone(), changed]);
    assert_eq!(
        checked_repair(&mut renderer, &reordered, Color::WHITE).dirty_pixels,
        480
    );
    let moved = scene(vec![back.clone(), b, edge]);
    let movement = checked_repair(&mut renderer, &moved, Color::WHITE);
    assert_eq!(movement.dirty_tiles, 4);
    assert!(movement.dirty_pixels < 4 * 128 * 128);
    let removed = scene(vec![back]);
    let removal = checked_repair(&mut renderer, &removed, Color::WHITE);
    assert!(removal.dirty_pixels < 4 * 128 * 128);
    let empty = scene(vec![]);
    let clear = checked_repair(&mut renderer, &empty, Color::WHITE);
    assert_eq!(clear.dirty_pixels, 257 * 129);
    let recolored = checked_repair(&mut renderer, &empty, Color::rgb(220, 50, 100));
    assert_eq!(recolored.dirty_pixels, 257 * 129);
    let resized = list(65.0, 3.0, vec![]);
    let resize = checked_repair(&mut renderer, &resized, Color::WHITE);
    assert_eq!(resize.dirty_pixels, 65 * 3);
    // A scaled small overlay crosses a tile boundary at DPR2. Both physical
    // repair regions sum to the exact scaled area and preserve all pixels.
    let dpr_a = scene(vec![
        rect(0.0, 0.0, 257.0, 129.0, Color::BLACK, 0),
        rect(36.0, 42.0, 20.0, 24.0, Color::rgba(1, 23, 45, 128), 1),
    ])
    .scaled(2.0);
    let dpr_b = scene(vec![
        rect(0.0, 0.0, 257.0, 129.0, Color::BLACK, 0),
        rect(36.0, 42.0, 20.0, 24.0, Color::rgba(89, 23, 45, 128), 1),
    ])
    .scaled(2.0);
    assert_eq!(
        checked_repair(&mut renderer, &dpr_a, Color::WHITE).dirty_pixels,
        514 * 258
    );
    let scaled = checked_repair(&mut renderer, &dpr_b, Color::WHITE);
    assert_eq!(scaled.dirty_tiles, 2);
    assert_eq!(scaled.dirty_pixels, 1920);
    eprintln!(
        "GPU_ALPHA_REPAIR_PASS exact pixels across change, no-op, reorder, cross-tile move, removal, backdrop, resize and DPR2"
    );
}

fn word(bytes: &[u8], index: usize) -> u32 {
    u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
}

fn physical(value: u32) -> f32 {
    f32::from(u16::try_from(value).unwrap())
}

fn cpu_repair_patch(batch: &Batch) -> render_core::paint::Surface {
    // Independently interpret the exact uploaded geometry with the existing
    // CPU rasterizer. This does not use the shader's integer math oracle.
    let left = word(&batch.tiles, 0);
    let top = word(&batch.tiles, 1);
    let width = word(&batch.tiles, 2) - left;
    let height = word(&batch.tiles, 3) - top;
    let first = word(&batch.tiles, 4);
    let count = word(&batch.tiles, 5);
    let mut items = Vec::new();
    for index in first..first + count {
        let r = usize::try_from(index * 5).unwrap();
        let x = word(&batch.commands, r);
        let y = word(&batch.commands, r + 1);
        let [red, green, blue, alpha] = word(&batch.commands, r + 4).to_le_bytes();
        items.push(rect(
            physical(x - left),
            physical(y - top),
            physical(word(&batch.commands, r + 2) - x),
            physical(word(&batch.commands, r + 3) - y),
            Color::rgba(red, green, blue, alpha),
            index,
        ));
    }
    let display = list(physical(width), physical(height), items);
    let pixels = CpuRasterizer.rasterize(&display, Color::WHITE, &NoGlyphMasks);
    assert_eq!(pixels.diagnostics, []);
    pixels.surface
}

#[test]
fn cpu_patch_reconstruction_matches_complete_raster_across_64_ordered_transitions() {
    let channel = |x: u32| u8::try_from(x % 256).unwrap();
    for seed in 0..64u32 {
        let mut before = Vec::new();
        for i in 0..7u32 {
            before.push(rect(
                physical((seed * 17 + i * 7) % 31),
                physical((seed * 29 + i * 5) % 23),
                physical(1 + (seed * 3 + i * 11) % 21),
                physical(1 + (seed * 7 + i * 13) % 17),
                Color::rgba(
                    channel(seed * 31 + i * 43),
                    channel(seed * 13 + i * 19),
                    channel(seed * 7 + i * 17),
                    channel(seed * 59 + i * 37),
                ),
                i,
            ));
        }
        let mut after = before.clone();
        match seed % 5 {
            0 => after.swap(1, 4),
            1 => {
                after.remove(3);
            }
            2 => after.insert(2, rect(4.0, 6.0, 21.0, 10.0, Color::BLACK, 8)),
            3 => after[2] = rect(8.0, 5.0, 22.0, 15.0, Color::rgba(211, 9, 81, 127), 2),
            _ => {}
        }
        let old = list(31.0, 23.0, before);
        let new = list(31.0, 23.0, after);
        let old_plan = plan(&old, Color::WHITE);
        let new_plan = plan(&new, Color::WHITE);
        let old_pixels = CpuRasterizer.rasterize(&old, Color::WHITE, &NoGlyphMasks);
        let new_pixels = CpuRasterizer.rasterize(&new, Color::WHITE, &NoGlyphMasks);
        assert_eq!(old_pixels.diagnostics, []);
        assert_eq!(new_pixels.diagnostics, []);
        let Some(repair) = repair_bounds(&old_plan.tiles[0], &new_plan.tiles[0]) else {
            assert_eq!(old_pixels.surface, new_pixels.surface);
            continue;
        };
        let batch = batch(&old_plan, &new_plan);
        assert_eq!(batch.dirty_pixels, area(repair));
        let patch = cpu_repair_patch(&batch);
        for y in 0..23 {
            for x in 0..31 {
                let pixel =
                    if x >= repair.left && x < repair.right && y >= repair.top && y < repair.bottom
                    {
                        patch.pixel(x - repair.left, y - repair.top)
                    } else {
                        old_pixels.surface.pixel(x, y)
                    };
                assert_eq!(
                    pixel,
                    new_pixels.surface.pixel(x, y),
                    "seed={seed} at {x},{y}"
                );
            }
        }
    }
    eprintln!("ALPHA_CPU_REPAIR_PASS 64 exact ordered transitions, 45632 pixels");
}
