//! Independent host-side fragmented AAC append controller. No DOM capability
//! is advertised by this typed layer.
use super::audio_output::AudioOutputFactory;
use super::fragmented::{FragmentedAacParser, MAX_MEDIA_BYTES};
use super::source_buffer::{AppendOutcome, SourceBufferError};
use super::{VideoError, VideoPipeline};
use std::cell::RefCell;
use std::rc::Rc;

/// An independent audio buffer with bounded pending/retained bytes and one
/// attached video presentation clock. There is no second running audio clock.
#[derive(Default)]
pub struct AacSourceBuffer {
    stream: Rc<RefCell<FragmentedAacParser>>,
    pending: Option<Vec<u8>>,
    retained: usize,
    attached: bool,
}

impl AacSourceBuffer {
    /// Create an empty, unattached buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether an append is queued but not committed.
    #[must_use]
    pub const fn updating(&self) -> bool {
        self.pending.is_some()
    }

    /// Preflight state and capacity before copying a script-visible input.
    ///
    /// # Errors
    /// Pending append, failed/ended parser or retained byte quota.
    pub fn check_append(&self, length: usize) -> Result<(), SourceBufferError> {
        let stream = self.stream.borrow();
        if self.updating() || stream.is_failed() || stream.is_ended() {
            return Err(SourceBufferError::InvalidState);
        }
        if length > MAX_MEDIA_BYTES.saturating_sub(self.retained) {
            return Err(SourceBufferError::QuotaExceeded);
        }
        Ok(())
    }

    /// Queue an immutable byte snapshot. No samples become visible yet.
    ///
    /// # Errors
    /// Pending append, failed/ended parser or retained byte quota.
    pub fn queue_append(&mut self, bytes: Vec<u8>) -> Result<(), SourceBufferError> {
        self.check_append(bytes.len())?;
        self.pending = Some(bytes);
        Ok(())
    }

    pub(crate) fn initialized(&self) -> bool {
        self.stream.borrow().sample_rate().is_some()
    }

    pub(crate) fn failed(&self) -> bool {
        self.stream.borrow().is_failed()
    }

    pub(crate) fn ended(&self) -> bool {
        self.stream.borrow().is_ended()
    }

    pub(crate) const fn attached(&self) -> bool {
        self.attached
    }

    pub(crate) fn can_finish(&self) -> bool {
        !self.updating() && self.stream.borrow().can_finish()
    }

    pub(crate) fn mark_decode_failed(&mut self) {
        self.pending = None;
        self.stream.borrow_mut().invalidate();
    }

    /// Commit pending input through the actual fragmented AAC parser.
    ///
    /// # Errors
    /// No pending operation or invalid container/configuration.
    pub fn complete_append(&mut self) -> Result<AppendOutcome, SourceBufferError> {
        let bytes = self.pending.take().ok_or(SourceBufferError::InvalidState)?;
        let mut stream = self.stream.borrow_mut();
        let initialized = stream.sample_rate().is_some();
        let committed_samples = stream.append(&bytes).map_err(SourceBufferError::Decode)?;
        self.retained += bytes.len();
        Ok(AppendOutcome {
            committed_samples,
            initialized_now: !initialized && stream.sample_rate().is_some(),
        })
    }

    /// Actual retained coded sample interval.
    #[must_use]
    pub fn buffered_range(&self) -> Option<(f64, f64)> {
        let stream = self.stream.borrow();
        if stream.is_failed() {
            None
        } else {
            stream.buffered_range()
        }
    }

    /// Finish only a complete, valid audio stream.
    ///
    /// # Errors
    /// Pending append or incomplete/failed/ended parser.
    pub fn finish(&mut self) -> Result<(), SourceBufferError> {
        if self.updating() {
            return Err(SourceBufferError::InvalidState);
        }
        self.stream
            .borrow_mut()
            .finish()
            .map_err(SourceBufferError::Decode)
    }

    /// Attach this exact stream to an independent fragmented AVC pipeline.
    /// Attachment can precede audio init, in which case playback waits.
    ///
    /// # Errors
    /// Already attached, invalid stream or incompatible video pipeline.
    pub fn attach(
        &mut self,
        video: &mut VideoPipeline,
        open: AudioOutputFactory,
    ) -> Result<(), VideoError> {
        if self.attached || self.stream.borrow().is_failed() {
            return Err(VideoError::Container(
                "audio buffer already attached or failed".into(),
            ));
        }
        video.install_fragmented_audio(Rc::downgrade(&self.stream), open)?;
        self.attached = true;
        Ok(())
    }

    /// Detach this exact audio source, releasing the output queue; stale
    /// buffers must not detach another stream or resume audio playback.
    ///
    /// # Errors
    /// Wrong or unattached pipeline.
    pub fn detach(&mut self, video: &mut VideoPipeline) -> Result<(), VideoError> {
        if !self.attached || !video.detach_fragmented_audio(&Rc::downgrade(&self.stream)) {
            return Err(VideoError::Container(
                "audio buffer is not attached to this pipeline".into(),
            ));
        }
        self.attached = false;
        Ok(())
    }
}
