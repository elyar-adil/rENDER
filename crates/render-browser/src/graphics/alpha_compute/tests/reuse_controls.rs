//! Actual pixel controls for buffer/bind-group reuse and device epoch loss.
use super::super::reuse::{DeviceEpoch, ResidentReuse, ReuseError, ReuseStats};
use super::*;

fn checked_reuse(
    renderer: &mut ResidentReuse<'_>,
    display: &DisplayList,
    background: Color,
) -> ReuseStats {
    let plan = AlphaPlan::lower(display, background).expect("eligible reuse fixture");
    let stats = renderer.render(&plan).expect("resident reuse replay");
    assert_eq!(stats.draw.cpu_viewport_upload_bytes, 0);
    assert_eq!(
        stats.upload_bytes,
        stats.draw.metadata_bytes + stats.draw.command_bytes
    );
    assert_cpu_pixels(&renderer.base, display, background);
    eprintln!("GPU_ALPHA_REUSE_DRAW {stats:?}");
    stats
}

#[test]
#[ignore = "requires an actual wgpu adapter"]
fn resident_buffers_reuse_grow_shrink_resize_and_do_not_read_stale_tail() {
    let (gpu, queue) = device();
    let epoch = DeviceEpoch::new(gpu, queue);
    let mut renderer = ResidentReuse::new(&epoch).expect("resident epoch");
    let original = PhysicalRect::new(3.0, 1.0, 8.0, 2.0);
    let a = list(
        65.0,
        3.0,
        vec![item(original, Color::rgba(45, 18, 99, 127), 0)],
    );
    let b = list(
        65.0,
        3.0,
        vec![item(original, Color::rgba(71, 126, 10, 127), 0)],
    );
    let initial = checked_reuse(&mut renderer, &a, Color::WHITE);
    assert_eq!(initial.buffer_allocations, 2);
    assert_eq!(initial.bind_group_builds, 1);
    assert!(initial.texture_recreated);
    assert_eq!(initial.resident_capacity_bytes, 512);
    let changed = checked_reuse(&mut renderer, &b, Color::WHITE);
    assert_eq!(changed.buffer_allocations + changed.bind_group_builds, 0);
    assert!(!changed.texture_recreated);
    assert_eq!(changed.upload_bytes, TILE_BYTES + COMMAND_BYTES);
    let noop = checked_reuse(&mut renderer, &b, Color::WHITE);
    assert_eq!(noop.upload_bytes, 0);
    assert_eq!(noop.buffer_allocations + noop.bind_group_builds, 0);
    assert_eq!(noop.draw.dirty_pixels + noop.draw.dispatch_invocations, 0);
    let mut many = Vec::new();
    for i in 0..48u8 {
        many.push(item(
            original,
            Color::rgba(i * 3, 99, 137, 127),
            u32::from(i),
        ));
    }
    let stress = list(65.0, 3.0, many);
    let grown = checked_reuse(&mut renderer, &stress, Color::WHITE);
    assert_eq!(grown.buffer_allocations, 2);
    assert_eq!(grown.bind_group_builds, 1);
    assert!(grown.resident_capacity_bytes > initial.resident_capacity_bytes);
    assert!(!grown.texture_recreated);
    let shrunk = checked_reuse(&mut renderer, &a, Color::WHITE);
    assert_eq!(shrunk.buffer_allocations + shrunk.bind_group_builds, 0);
    assert_eq!(
        shrunk.resident_capacity_bytes,
        grown.resident_capacity_bytes
    );
    assert_eq!(shrunk.upload_bytes, TILE_BYTES + COMMAND_BYTES);
    let empty = list(65.0, 3.0, vec![]);
    let cleared = checked_reuse(&mut renderer, &empty, Color::WHITE);
    assert_eq!(cleared.buffer_allocations + cleared.bind_group_builds, 0);
    assert_eq!(
        cleared.resident_capacity_bytes,
        grown.resident_capacity_bytes
    );
    assert_eq!(cleared.upload_bytes, TILE_BYTES + COMMAND_BYTES);
    let resized = list(
        257.0,
        129.0,
        vec![item(original, Color::rgba(1, 2, 3, 128), 0)],
    );
    let reset = checked_reuse(&mut renderer, &resized, Color::WHITE);
    assert!(reset.texture_recreated);
    assert_eq!(reset.buffer_allocations, 2);
    assert_eq!(reset.bind_group_builds, 1);
    assert_eq!(reset.draw.dirty_pixels, 257 * 129);
    eprintln!(
        "GPU_ALPHA_REUSE_PASS exact pixels across warm reuse, no-op, growth, shrink, stale-tail clear and resize"
    );
}

#[test]
#[ignore = "requires actual wgpu adapter and device loss callback"]
fn destroyed_device_epoch_cannot_reuse_old_bindings_and_fresh_epoch_renders() {
    let (gpu, queue) = device();
    let epoch = DeviceEpoch::new(gpu, queue);
    let mut renderer = ResidentReuse::new(&epoch).expect("resident epoch");
    let display = list(
        16.0,
        16.0,
        vec![item(
            PhysicalRect::new(1.0, 2.0, 8.0, 7.0),
            Color::rgba(33, 99, 211, 128),
            0,
        )],
    );
    checked_reuse(&mut renderer, &display, Color::WHITE);
    epoch.device.destroy();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !epoch.is_lost() && std::time::Instant::now() < deadline {
        let _ = epoch.device.poll(wgpu::PollType::Poll);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(epoch.is_lost(), "actual device loss callback not observed");
    let plan = AlphaPlan::lower(&display, Color::WHITE).unwrap();
    assert_eq!(renderer.render(&plan), Err(ReuseError::DeviceLost));
    assert!(renderer.base.texture.is_none());
    assert!(renderer.base.previous.is_none());
    assert!(matches!(
        ResidentReuse::new(&epoch),
        Err(ReuseError::DeviceLost)
    ));
    drop(renderer);
    let (new_device, new_queue) = device();
    let fresh = DeviceEpoch::new(new_device, new_queue);
    let mut renderer = ResidentReuse::new(&fresh).expect("fresh independent epoch");
    let stats = checked_reuse(&mut renderer, &display, Color::WHITE);
    assert!(stats.texture_recreated);
    assert_eq!(stats.draw.dirty_pixels, 16 * 16);
    assert_eq!(stats.buffer_allocations, 2);
    eprintln!(
        "GPU_ALPHA_EPOCH_PASS actual destroyed device rejected, independent fresh epoch exact pixels"
    );
}
