//! Test-only resident resource reuse. Device ownership and callbacks belong
//! to one epoch; a lost epoch is never recovered by reusing stale resources.
//! Geometry packing and exact shader math are the existing repair path.

use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const MIN_CAPACITY: u64 = 256;
const MAX_REUSE_BUFFER: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReuseError {
    Admission(Ineligible),
    DeviceLost,
    Completion,
}

impl From<Ineligible> for ReuseError {
    fn from(value: Ineligible) -> Self {
        Self::Admission(value)
    }
}

/// The owned handle pair is consumed once. All resident renderers borrow this
/// epoch; its sole callback is shared, not overwritten by per-renderer caches.
pub(super) struct DeviceEpoch {
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    lost: Arc<AtomicBool>,
}

impl DeviceEpoch {
    pub(super) fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let callback = Arc::clone(&lost);
        device.set_device_lost_callback(move |_, _| {
            callback.store(true, Ordering::Release);
        });
        Self {
            device,
            queue,
            lost,
        }
    }

    pub(super) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }
}

fn capacity(required: usize, maximum: u64) -> Result<u64, ReuseError> {
    let required = u64::try_from(required).map_err(|_| Ineligible::Budget)?;
    let maximum = maximum.min(MAX_REUSE_BUFFER) & !3;
    if required == 0 || !required.is_multiple_of(4) || required > maximum {
        return Err(Ineligible::Budget.into());
    }
    Ok(required.max(MIN_CAPACITY).next_power_of_two().min(maximum))
}

/// Prove that the current metadata refers only to the bytes uploaded for this
/// batch, never to unused/stale tail records in the larger storage binding.
/// A single inaccessible zero command is permitted for an empty list.
pub(super) fn validate_active_ranges(batch: &Batch, dirty: usize) -> Result<(), ReuseError> {
    if dirty == 0
        || batch.tiles.len() != dirty.checked_mul(TILE_BYTES).ok_or(Ineligible::Budget)?
        || batch.commands.is_empty()
        || !batch.commands.len().is_multiple_of(COMMAND_BYTES)
    {
        return Err(Ineligible::Geometry.into());
    }
    let available =
        u32::try_from(batch.commands.len() / COMMAND_BYTES).map_err(|_| Ineligible::Budget)?;
    let mut cursor = 0u32;
    for tile in batch.tiles.as_chunks::<TILE_BYTES>().0 {
        let first = u32::from_le_bytes(tile[16..20].try_into().expect("tile first word"));
        let count = u32::from_le_bytes(tile[20..24].try_into().expect("tile count word"));
        if first != cursor {
            return Err(Ineligible::Geometry.into());
        }
        cursor = cursor.checked_add(count).ok_or(Ineligible::Budget)?;
        if cursor > available {
            return Err(Ineligible::Geometry.into());
        }
    }
    if cursor == available || (cursor == 0 && available == 1) {
        Ok(())
    } else {
        Err(Ineligible::Geometry.into())
    }
}

struct Bindings {
    tiles: wgpu::Buffer,
    commands: wgpu::Buffer,
    group: wgpu::BindGroup,
    tile_capacity: u64,
    command_capacity: u64,
}

fn create_storage(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rENDER resident alpha input capacity"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

impl Bindings {
    fn new(
        device: &wgpu::Device,
        pipeline: &wgpu::ComputePipeline,
        texture: &wgpu::Texture,
        tile_capacity: u64,
        command_capacity: u64,
    ) -> Self {
        let tiles = create_storage(device, tile_capacity);
        let commands = create_storage(device, command_capacity);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let layout = pipeline.get_bind_group_layout(0);
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rENDER resident alpha repair inputs"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: tiles.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: commands.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
            ],
        });
        // The bind group holds the texture view and both buffer resources.
        Self {
            tiles,
            commands,
            group,
            tile_capacity,
            command_capacity,
        }
    }

    fn accommodates(&self, tiles: u64, commands: u64) -> bool {
        self.tile_capacity >= tiles && self.command_capacity >= commands
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ReuseStats {
    pub(super) draw: Stats,
    pub(super) upload_bytes: usize,
    pub(super) buffer_allocations: u32,
    pub(super) bind_group_builds: u32,
    pub(super) texture_recreated: bool,
    pub(super) resident_capacity_bytes: u64,
}

pub(super) struct ResidentReuse<'a> {
    epoch: &'a DeviceEpoch,
    // Reuse its exact existing pipeline/texture/scene definitions, never its
    // transient-buffer submission path.
    pub(super) base: ResidentAlpha<'a>,
    bindings: Option<Bindings>,
}

impl<'a> ResidentReuse<'a> {
    pub(super) fn new(epoch: &'a DeviceEpoch) -> Result<Self, ReuseError> {
        if epoch.is_lost() {
            return Err(ReuseError::DeviceLost);
        }
        Ok(Self {
            epoch,
            base: ResidentAlpha::new(&epoch.device, &epoch.queue)?,
            bindings: None,
        })
    }

    fn discard(&mut self) {
        self.bindings = None;
        self.base.texture = None;
        self.base.previous = None;
    }

    fn ensure_live(&mut self) -> Result<(), ReuseError> {
        if self.epoch.is_lost() {
            self.discard();
            Err(ReuseError::DeviceLost)
        } else {
            Ok(())
        }
    }

    fn check_device_limits(&self, plan: &AlphaPlan) -> Result<(), ReuseError> {
        let limits = self.epoch.device.limits();
        if plan.width > limits.max_texture_dimension_2d
            || plan.height > limits.max_texture_dimension_2d
        {
            return Err(Ineligible::Budget.into());
        }
        Ok(())
    }

    fn prepare(&self, plan: &AlphaPlan, dirty: &[usize]) -> Result<(Batch, u64, u64), ReuseError> {
        let compatible = self.base.previous.as_ref().filter(|old| {
            old.width == plan.width
                && old.height == plan.height
                && old.background == plan.background
        });
        let batch = if let Some(previous) = compatible {
            Batch::build_repairs(plan, previous, dirty)?
        } else {
            Batch::build(plan, dirty)?
        };
        validate_active_ranges(&batch, dirty.len())?;
        let limits = self.epoch.device.limits();
        let maximum = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        let z = u32::try_from(dirty.len()).map_err(|_| Ineligible::Budget)?;
        let max_groups = limits.max_compute_workgroups_per_dimension;
        if z > max_groups || batch.groups_x > max_groups || batch.groups_y > max_groups {
            return Err(Ineligible::Budget.into());
        }
        let tiles = capacity(batch.tiles.len(), maximum)?;
        let commands = capacity(batch.commands.len(), maximum)?;
        Ok((batch, tiles, commands))
    }

    fn ensure_bindings(
        &mut self,
        plan: &AlphaPlan,
        tiles: u64,
        commands: u64,
        stats: &mut ReuseStats,
    ) {
        let recreate = self
            .base
            .previous
            .as_ref()
            .is_none_or(|old| old.width != plan.width || old.height != plan.height);
        if recreate {
            self.bindings = None;
            self.base.texture = Some(create_texture(&self.epoch.device, plan));
            stats.texture_recreated = true;
        }
        if self
            .bindings
            .as_ref()
            .is_none_or(|old| !old.accommodates(tiles, commands))
        {
            // Keep the other reusable capacity when only one buffer grows.
            let (tiles, commands) = self.bindings.as_ref().map_or((tiles, commands), |old| {
                (
                    tiles.max(old.tile_capacity),
                    commands.max(old.command_capacity),
                )
            });
            self.bindings = Some(Bindings::new(
                &self.epoch.device,
                &self.base.pipeline,
                self.base.texture.as_ref().expect("resident texture"),
                tiles,
                commands,
            ));
            stats.buffer_allocations = 2;
            stats.bind_group_builds = 1;
        }
    }

    fn enqueue(&self, batch: &Batch, z: u32) {
        let bindings = self.bindings.as_ref().expect("resident inputs");
        // Queue operations remain ordered. The shader's explicit validated
        // first/count indices cannot read unwritten capacity tails.
        self.epoch
            .queue
            .write_buffer(&bindings.tiles, 0, &batch.tiles);
        self.epoch
            .queue
            .write_buffer(&bindings.commands, 0, &batch.commands);
        let mut encoder = self
            .epoch
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&self.base.pipeline);
            pass.set_bind_group(0, &bindings.group, &[]);
            pass.dispatch_workgroups(batch.groups_x, batch.groups_y, z);
        }
        self.epoch.queue.submit(Some(encoder.finish()));
    }

    pub(super) fn render(&mut self, plan: &AlphaPlan) -> Result<ReuseStats, ReuseError> {
        self.ensure_live()?;
        self.check_device_limits(plan)?;
        let dirty = plan.dirty_indices(self.base.previous.as_ref());
        let mut stats = ReuseStats {
            draw: Stats {
                total_tiles: plan.tiles.len(),
                dirty_tiles: dirty.len(),
                ..Stats::default()
            },
            ..ReuseStats::default()
        };
        if dirty.is_empty() {
            stats.resident_capacity_bytes = self.capacity_bytes();
            return Ok(stats);
        }
        // Every bounds/range/capacity admission check precedes resource changes
        // and uploads. The previous plan is committed only after completion.
        let (batch, tiles, commands) = self.prepare(plan, &dirty)?;
        let z = u32::try_from(dirty.len()).map_err(|_| Ineligible::Budget)?;
        self.ensure_live()?;
        self.ensure_bindings(plan, tiles, commands, &mut stats);
        self.ensure_live()?;
        self.enqueue(&batch, z);
        if self
            .epoch
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .is_err()
        {
            // A completion failure leaves the device state uncertain. Poison
            // this entire epoch, rather than accepting another resident frame.
            self.epoch.lost.store(true, Ordering::Release);
            self.discard();
            return Err(ReuseError::Completion);
        }
        self.ensure_live()?;
        self.base.previous = Some(plan.clone());
        stats.draw.metadata_bytes = batch.tiles.len();
        stats.draw.command_bytes = batch.commands.len();
        stats.draw.pixel_work = batch.pixel_work;
        stats.draw.dirty_pixels = batch.dirty_pixels;
        stats.draw.dispatch_invocations = u64::from(batch.groups_x)
            * u64::from(batch.groups_y)
            * u64::from(z)
            * u64::from(WORKGROUP_EDGE)
            * u64::from(WORKGROUP_EDGE);
        stats.upload_bytes = batch.tiles.len() + batch.commands.len();
        stats.resident_capacity_bytes = self.capacity_bytes();
        Ok(stats)
    }

    fn capacity_bytes(&self) -> u64 {
        self.bindings
            .as_ref()
            .map_or(0, |b| b.tile_capacity + b.command_capacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_grows_within_limit_and_rejects_invalid_active_ranges() {
        assert_eq!(capacity(20, 8192), Ok(256));
        assert_eq!(capacity(260, 8192), Ok(512));
        assert_eq!(capacity(260, 300), Ok(300));
        assert_eq!(capacity(304, 300), Err(Ineligible::Budget.into()));
        assert_eq!(capacity(1, 8192), Err(Ineligible::Budget.into()));
        assert_eq!(capacity(0, 8192), Err(Ineligible::Budget.into()));
        let mut batch = Batch {
            tiles: vec![0; TILE_BYTES],
            commands: vec![0; COMMAND_BYTES],
            pixel_work: 1,
            dirty_pixels: 1,
            groups_x: 1,
            groups_y: 1,
        };
        assert_eq!(validate_active_ranges(&batch, 1), Ok(()));
        batch.tiles[20..24].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(validate_active_ranges(&batch, 1), Ok(()));
        // Would read a stale spare record if the entire capacity were trusted.
        batch.tiles[20..24].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            validate_active_ranges(&batch, 1),
            Err(Ineligible::Geometry.into())
        );
        batch.tiles[16..20].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            validate_active_ranges(&batch, 1),
            Err(Ineligible::Geometry.into())
        );
    }
}
