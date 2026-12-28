//! Bounded append controller for a single fragmented AVC `SourceBuffer`.
//!
//! The front end queues an immutable copy of a `BufferSource`, completes the
//! append on the media task source, and publishes only the committed samples.
//! The initialization parser transfers ownership to the decoder exactly once.
//! This typed engine contract does not by itself expose a DOM MSE interface.

use super::{
    VideoError, VideoPipeline, fragmented::MAX_MEDIA_BYTES, stream::FragmentedVideoParser,
};
use std::cell::RefCell;
use std::rc::Rc;

/// A rejected append/end operation. The DOM layer maps synchronous state
/// and quota failures to `DOMException`, and parse/decode failures to the
/// asynchronous append error event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceBufferError {
    InvalidState,
    QuotaExceeded,
    Decode(VideoError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppendOutcome {
    pub committed_samples: usize,
    pub initialized_now: bool,
}

/// One bounded, contiguous, single-video-track AVC stream.
/// The owning media element and the append controller share the decoder.
pub struct AvcSourceBuffer {
    parser: Option<FragmentedVideoParser>,
    pipeline: Option<Rc<RefCell<VideoPipeline>>>,
    pending: Option<Vec<u8>>,
    retained_bytes: usize,
    failed: bool,
    ended: bool,
    native_background: bool,
}

impl Default for AvcSourceBuffer {
    fn default() -> Self {
        Self {
            parser: Some(FragmentedVideoParser::avc()),
            pipeline: None,
            pending: None,
            retained_bytes: 0,
            failed: false,
            ended: false,
            native_background: false,
        }
    }
}

impl AvcSourceBuffer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn with_native_background(native_background: bool) -> Self {
        Self {
            native_background,
            ..Self::default()
        }
    }

    // Experimental native AV1 only; default MSE source remains AVC MP4.
    pub(super) fn with_native_av1() -> Self {
        Self {
            parser: Some(FragmentedVideoParser::webm()),
            native_background: true,
            ..Self::default()
        }
    }

    /// True until the queued append algorithm completes, even if no
    /// complete initialization or media segment has arrived yet.
    #[must_use]
    pub const fn updating(&self) -> bool {
        self.pending.is_some()
    }

    #[must_use]
    pub const fn failed(&self) -> bool {
        self.failed
    }

    #[must_use]
    pub const fn ended(&self) -> bool {
        self.ended
    }

    /// Synchronous capacity check, before copying any `BufferSource` bytes.
    ///
    /// # Errors
    /// An outstanding append, failed/ended source or retained byte budget.
    pub fn check_append(&self, length: usize) -> Result<(), SourceBufferError> {
        if self.updating() || self.failed || self.ended {
            return Err(SourceBufferError::InvalidState);
        }
        if length > MAX_MEDIA_BYTES.saturating_sub(self.retained_bytes) {
            return Err(SourceBufferError::QuotaExceeded);
        }
        Ok(())
    }

    /// Queue the snapshot copied from a script-visible buffer. This changes
    /// updating synchronously, not the underlying buffered range. The caller
    /// has already copied the bytes and must run the completion separately.
    ///
    /// # Errors
    /// The same checked state and capacity constraints as `check_append`.
    pub fn queue_append(&mut self, bytes: Vec<u8>) -> Result<(), SourceBufferError> {
        self.check_append(bytes.len())?;
        self.pending = Some(bytes);
        Ok(())
    }

    /// Execute a queued append. No media bytes become visible as buffered
    /// until the actual parser has committed their complete fragment.
    ///
    /// # Errors
    /// No pending operation, or a parsed container/decoder failure. An
    /// asynchronous append failure poisons this stream, never fake EOS.
    pub fn complete_append(&mut self) -> Result<AppendOutcome, SourceBufferError> {
        let bytes = self.pending.take().ok_or(SourceBufferError::InvalidState)?;
        let appended = self.append(&bytes);
        match appended {
            Ok(outcome) => {
                self.retained_bytes += bytes.len();
                Ok(outcome)
            }
            Err(error) => {
                self.failed = true;
                self.parser = None;
                Err(SourceBufferError::Decode(error))
            }
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<AppendOutcome, VideoError> {
        if let Some(pipeline) = &self.pipeline {
            return Ok(AppendOutcome {
                committed_samples: pipeline.borrow_mut().append_fragmented(bytes)?,
                initialized_now: false,
            });
        }
        let parser = self.parser.as_mut().ok_or_else(|| {
            VideoError::Container("missing pending AVC initialization parser".to_owned())
        })?;
        let committed_samples = parser.append(bytes)?;
        let initialized_now = parser.track().is_some();
        if initialized_now {
            let parser = self.parser.take().ok_or_else(|| {
                VideoError::Container("missing initialized AVC stream".to_owned())
            })?;
            self.pipeline = Some(Rc::new(RefCell::new(
                VideoPipeline::from_stream_parser_mode(parser, self.native_background)?,
            )));
        }
        Ok(AppendOutcome {
            committed_samples,
            initialized_now,
        })
    }

    /// Actual committed time range, empty before the first complete media
    /// fragment. The current contiguous subset yields at most one range.
    #[must_use]
    pub fn buffered_range(&self) -> Option<(f64, f64)> {
        self.pipeline.as_ref()?.borrow().fragmented_buffered_range()
    }

    /// Retain the same decoder and presentation clock as the append source,
    /// instead of opening a separate copy of the entire stream for each append.
    #[must_use]
    pub fn pipeline(&self) -> Option<Rc<RefCell<VideoPipeline>>> {
        self.pipeline.clone()
    }

    /// The element decoder failed after a successful parse; do not permit
    /// another append to this poisoned source or claim a natural EOS.
    pub fn mark_decode_failed(&mut self) {
        self.failed = true;
        self.pending = None;
        self.parser = None;
    }

    pub(super) fn can_finish_avc(&self) -> bool {
        !self.updating()
            && !self.failed
            && !self.ended
            && self
                .pipeline
                .as_ref()
                .is_some_and(|p| p.borrow().can_finish_fragmented_avc())
    }

    /// Finish a complete, unfailed stream. The actual duration derives from
    /// coded sample ends. End is invalid while an append is still updating.
    ///
    /// # Errors
    /// Updating/failed/ended/uninitialized source or incomplete media data.
    pub fn finish(&mut self) -> Result<(), SourceBufferError> {
        if self.updating() || self.failed || self.ended {
            return Err(SourceBufferError::InvalidState);
        }
        let pipeline = self
            .pipeline
            .as_ref()
            .ok_or(SourceBufferError::InvalidState)?;
        pipeline
            .borrow_mut()
            .finish_fragmented()
            .map_err(SourceBufferError::Decode)?;
        self.ended = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/fragmented-avc-silent.mp4");

    #[test]
    fn native_uhd_initialization_keeps_sync_bounded_and_worker_lazy() {
        for init in [
            include_bytes!("../../tests/fixtures/fragmented-avc-uhd-init.mp4").as_slice(),
            include_bytes!("../../tests/fixtures/fragmented-avc-uhd60-init.mp4").as_slice(),
        ] {
            let mut sync = AvcSourceBuffer::new();
            sync.queue_append(init.to_vec()).unwrap();
            assert!(matches!(
                sync.complete_append(),
                Err(SourceBufferError::Decode(VideoError::UnsupportedCodec(_)))
            ));
            let mut native = AvcSourceBuffer::with_native_background(true);
            native.queue_append(init.to_vec()).unwrap();
            let result = native.complete_append().unwrap();
            assert!(result.initialized_now);
            assert_eq!(result.committed_samples, 0);
            let pipeline = native.pipeline().unwrap();
            let pipeline = pipeline.borrow();
            assert_eq!(
                (pipeline.track().info.width, pipeline.track().info.height),
                (3840, 2160)
            );
            assert!(pipeline.background_enabled);
            assert!(
                pipeline.background.is_none(),
                "init metadata must not allocate a worker before media"
            );
            assert!(native.buffered_range().is_none());
        }
    }

    #[test]
    fn append_controller_keeps_synchronous_queue_and_committed_ranges_separate() {
        // File offsets are independently verified by fragmented parser tests.
        let first_end = 9_682;
        let mut stream = AvcSourceBuffer::new();
        assert!(stream.pipeline().is_none());
        stream.queue_append(FIXTURE[..7].to_vec()).unwrap();
        assert!(stream.updating());
        assert_eq!(stream.buffered_range(), None);
        assert_eq!(
            stream.queue_append(vec![]),
            Err(SourceBufferError::InvalidState)
        );
        assert_eq!(stream.finish(), Err(SourceBufferError::InvalidState));
        assert_eq!(
            stream.complete_append().unwrap(),
            AppendOutcome {
                committed_samples: 0,
                initialized_now: false,
            }
        );
        assert!(!stream.updating());
        // Appending an arbitrary split consumes complete boxes only.
        stream.queue_append(FIXTURE[7..first_end].to_vec()).unwrap();
        assert_eq!(stream.buffered_range(), None);
        assert_eq!(
            stream.complete_append().unwrap(),
            AppendOutcome {
                committed_samples: 12,
                initialized_now: true,
            }
        );
        let pipeline = stream.pipeline().unwrap();
        assert_eq!(pipeline.borrow().track().info.width, 96);
        let before = stream.buffered_range();
        assert_eq!(before, Some((0.0, 2.0)));
        assert_eq!(
            stream.check_append(MAX_MEDIA_BYTES),
            Err(SourceBufferError::QuotaExceeded)
        );
        stream.queue_append(FIXTURE[first_end..].to_vec()).unwrap();
        assert_eq!(stream.buffered_range(), before);
        assert_eq!(stream.finish(), Err(SourceBufferError::InvalidState));
        assert_eq!(
            stream.complete_append().unwrap(),
            AppendOutcome {
                committed_samples: 12,
                initialized_now: false,
            }
        );
        assert_eq!(stream.buffered_range(), Some((0.0, 4.0)));
        assert!(Rc::ptr_eq(&pipeline, &stream.pipeline().unwrap()));
        stream.finish().unwrap();
        assert!(stream.ended());
        assert_eq!(
            stream.queue_append(vec![]),
            Err(SourceBufferError::InvalidState)
        );
        assert_eq!(pipeline.borrow().track().info.duration_seconds, Some(4.0));
        let mut control = VideoPipeline::open(FIXTURE).unwrap();
        let mut decoded = 0;
        loop {
            let a = pipeline.borrow_mut().decode_next_frame().unwrap();
            let b = control.decode_next_frame().unwrap();
            assert_eq!(a, b);
            if a.is_none() {
                break;
            }
            decoded += 1;
        }
        assert_eq!(decoded, 24);
    }

    #[test]
    fn append_controller_failure_is_async_and_prevents_future_appends() {
        let mut stream = AvcSourceBuffer::new();
        assert_eq!(
            stream.check_append(MAX_MEDIA_BYTES + 1),
            Err(SourceBufferError::QuotaExceeded)
        );
        assert!(!stream.updating());
        stream.queue_append(vec![0xff; 8]).unwrap();
        assert!(stream.updating());
        assert!(!stream.failed());
        assert!(matches!(
            stream.complete_append(),
            Err(SourceBufferError::Decode(_))
        ));
        assert!(!stream.updating());
        assert!(stream.failed());
        assert!(!stream.ended());
        assert!(stream.pipeline().is_none());
        assert_eq!(
            stream.queue_append(FIXTURE.to_vec()),
            Err(SourceBufferError::InvalidState)
        );
    }
}
