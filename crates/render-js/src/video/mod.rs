#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::needless_ifs,
    clippy::too_many_lines,
    clippy::wrong_self_convention
)]

//! Video playback pipeline: MP4 demuxing, H.264 bitstream support, a decoder
//! backend boundary, the timestamped frame queue, and the presentation clock
//! that drives decoded frames onto the screen.
//!
//! Progressive MP4 can carry a companion AAC-LC track. The embedding supplies
//! the output device, and audio follows the video presentation clock.
//!
//! Phase scope (video playback phase 2 builds on phase 1):
//! - `demux_h264_track` locates the H.264 video track in a progressive MP4
//!   (`stsz`/`stco`/`stsc`/`stts`/`stss`/`ctts` plus the `avcC` record) via
//!   Mozilla's pure-Rust `mp4parse` crate.
//! - `avc` parses the decoder configuration and sequence parameter sets far
//!   enough to recover coded dimensions and NAL parameter sets, and converts
//!   AVCC-formatted samples to Annex-B access units.
//! - `VideoPipeline` is the lazy, pull-based entry point: `decode_next_frame`
//!   decodes one more sample whenever the caller asks for a frame, feeding a
//!   bounded [`FrameQueue`]. The `HTMLVideoElement` bindings hold one
//!   pipeline per element once its media loads.
//! - `present` adds the presentation machinery on top of the pipeline: a
//!   virtual-clock-anchored position (play/pause/seek/ended semantics,
//!   `timeupdate` throttling, fixed 1.0 playback rate), forward-only decode
//!   driven by the clock, retained-frame selection for the presented frame,
//!   and the RGBA hand-off the paint phase consumes through the page.
//! - Pixel decoding uses the bounded pure-Rust [`SoftwareDecoder`]
//!   backend. Metadata remains attached to pictures through AVC reorder.
//!   [`PlaceholderDecoder`] is retained only as an explicit negative test backend.

mod aac_source_buffer;
mod audio;
pub use aac_source_buffer::AacSourceBuffer;
mod audio_output;
pub(crate) mod av1_ipc;
pub use audio_output::{AudioOutput, AudioOutputFactory};
pub mod avc;
mod background;
pub mod decoder;
pub mod demuxer;
pub mod fragmented;
pub mod present;
pub(crate) mod progressive;
pub mod source_buffer;
pub mod source_registry;
pub mod stream;
pub mod webm;

#[cfg(test)]
pub(crate) mod test_mp4;

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

pub use decoder::DecodedPicture;
pub use decoder::PlaceholderDecoder;
pub use decoder::SoftwareDecoder;
pub use decoder::VideoDecoder;
pub use demuxer::DemuxedTrack;
pub use demuxer::VideoCodec;
pub use demuxer::VideoDecoderConfig;
pub use demuxer::VideoSample;
pub use demuxer::VideoTrackInfo;
pub use demuxer::demux_h264_track;
pub use fragmented::FragmentedAvcParser;
pub use present::FramePublication;
pub use present::PlaybackSignal;
use present::PresentationState;
pub use present::PresentedFrame;
pub use present::TIMEUPDATE_INTERVAL;
use stream::FragmentedVideoParser;

/// Default bound on frames retained by a [`FrameQueue`]. At typical frame
/// rates this is several seconds of buffered video, and it keeps a decoder
/// faster than its consumer from growing memory without bound.
pub const DEFAULT_FRAME_QUEUE_CAPACITY: usize = 120;

/// Failure modes of the video pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoError {
    /// The container bytes are not a usable MP4 or carry no usable track.
    Container(String),
    /// The track's codec is recognized but not playable here.
    UnsupportedCodec(String),
    /// H.264 bitstream syntax outside what this pipeline parses.
    Bitstream(String),
    /// No pixel-decode backend is wired (phase boundary; see module docs).
    DecoderUnavailable,
    /// A wired decoder backend failed on an access unit.
    Decode(String),
}

impl fmt::Display for VideoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Container(message) => write!(formatter, "media container error: {message}"),
            Self::UnsupportedCodec(message) => {
                write!(formatter, "unsupported media codec: {message}")
            }
            Self::Bitstream(message) => write!(formatter, "H.264 bitstream error: {message}"),
            Self::DecoderUnavailable => write!(
                formatter,
                "H.264 pixel decoding is not wired in this build (phase 2)"
            ),
            Self::Decode(message) => write!(formatter, "decoder error: {message}"),
        }
    }
}

impl std::error::Error for VideoError {}

/// Pixel payload of a decoded frame. RGBA is the paint-ready layout the
/// frame queue hands to the render phase; NV12 is the layout hardware and
/// software H.264 decoders natively produce, so a backend can return it
/// without an intermediate conversion pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameData {
    /// Packed 8-bit RGBA, row-major, tightly packed.
    Rgba {
        width: u32,
        height: u32,
        /// `width * height * 4` pixel bytes.
        bytes: std::sync::Arc<Vec<u8>>,
    },
    /// Immutable decoder-owned planar YUV420; paint samples it without a full RGBA allocation.
    Planar420(std::sync::Arc<decoder::PlanarVideoFrame>),
    /// NV12: full-resolution luma plane followed by interleaved chroma.
    Nv12 {
        width: u32,
        height: u32,
        /// `width * height` luma bytes.
        luma: Vec<u8>,
        /// `width * height / 2` interleaved UV bytes.
        chroma_uv: Vec<u8>,
    },
}

impl FrameData {
    /// Coded dimensions of the payload.
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Rgba { width, height, .. } | Self::Nv12 { width, height, .. } => {
                (*width, *height)
            }
            Self::Planar420(frame) => frame.dimensions(),
        }
    }

    #[must_use]
    pub fn decoded_bytes(&self) -> usize {
        match self {
            Self::Rgba { bytes, .. } => bytes.capacity(),
            Self::Nv12 {
                luma, chroma_uv, ..
            } => luma.capacity().saturating_add(chroma_uv.capacity()),
            Self::Planar420(frame) => frame.decoded_bytes(),
        }
    }
}

/// One timestamped decoded frame as consumed by the future paint phase.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoFrame {
    /// Presentation timestamp in seconds (`ctts`-corrected).
    pub timestamp: f64,
    /// Decode timestamp in seconds.
    pub decode_timestamp: f64,
    /// Whether the frame decodes from a sync sample.
    pub keyframe: bool,
    /// Pixel payload.
    pub data: FrameData,
}

/// Bounded FIFO of decoded frames in presentation order.
///
/// When a push would exceed the capacity the oldest frame is evicted, which
/// keeps a fast decoder from outgrowing memory while a slow consumer drains.
#[derive(Clone, Debug)]
pub struct FrameQueue {
    frames: VecDeque<VideoFrame>,
    capacity: usize,
}

impl FrameQueue {
    /// An empty queue holding at most `capacity` frames.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// Push a frame; returns the evicted oldest frame when the queue was
    /// full.
    pub fn push(&mut self, frame: VideoFrame) -> Option<VideoFrame> {
        let evicted = if self.frames.len() >= self.capacity {
            self.frames.pop_front()
        } else {
            None
        };
        self.frames.push_back(frame);
        evicted
    }

    /// Pop the next frame in presentation order.
    pub fn pop(&mut self) -> Option<VideoFrame> {
        self.frames.pop_front()
    }

    /// Drain every queued frame, oldest first.
    pub fn drain(&mut self) -> Vec<VideoFrame> {
        self.frames.drain(..).collect()
    }

    /// Number of queued frames.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether no frame is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

/// Lazy demux/decode pipeline over one buffered MP4.
///
/// The pipeline owns the container bytes, the demuxed sample table, a
/// decoder backend, and the presentation state (clock, retained frames).
/// Decoding is pull-based: every [`Self::decode_next_frame`] call decodes
/// samples until a frame is available or the stream ends, and
/// [`Self::advance_playback`] drives that pull on the presentation clock.
/// This is the object the `HTMLVideoElement` bindings retain.
pub struct VideoPipeline {
    audio: Option<audio_output::PlaybackAudio>,
    track: DemuxedTrack,
    container: Vec<u8>,
    progressive: Option<progressive::RangeWindow>,
    /// A fragmented stream owns its retained bytes inside the incremental
    /// parser. Progressive MP4 retains the original container instead.
    fragmented: Option<FragmentedVideoParser>,
    next_sample: usize,
    flushed: bool,
    decoder: Box<dyn VideoDecoder>,
    decoder_ready: bool,
    background_enabled: bool,
    background: Option<background::DecodeWorker>,
    background_samples_without_picture: usize,
    background_wait_started: Option<std::time::Instant>,
    queue: FrameQueue,
    /// Exact container presentation permutation (including B-frame offsets).
    presentation_order: Vec<usize>,
    next_presentation: usize,
    pending_pictures: BTreeMap<usize, VideoFrame>,
    presentation: PresentationState,
}

impl VideoPipeline {
    /// Open a pipeline over a fully buffered progressive or fragmented MP4 with the
    /// portable, bounded pure-Rust software decoder.
    ///
    /// # Errors
    ///
    /// [`VideoError::Container`] when no H.264 video track can be demuxed,
    /// plus whatever [`Self::with_decoder`] propagates.
    pub fn open(container: &[u8]) -> Result<Self, VideoError> {
        if container.len() > fragmented::MAX_MEDIA_BYTES {
            return Err(VideoError::Container(
                "media exceeds 16 MiB buffer budget".to_owned(),
            ));
        }
        let mut pipeline = Self::with_decoder(container, Box::new(SoftwareDecoder::new()))?;
        if pipeline.track.samples.is_empty() || pipeline.track.samples.len() > 120_000 {
            return Err(VideoError::Container(
                "invalid or excessive AVC sample count".to_owned(),
            ));
        }
        pipeline.decoder.configure(pipeline.track.avc_config()?)?;
        pipeline.decoder_ready = true;
        // A real play/load is not successful solely because MP4 metadata
        // parsed: require at least one decoded picture first.
        let first = pipeline
            .decode_next_frame()?
            .ok_or_else(|| VideoError::Decode("AVC stream has no decoded picture".to_owned()))?;
        pipeline.queue.frames.push_front(first);
        Ok(pipeline)
    }

    /// Open a pipeline with an explicit decoder backend (tests now, the real
    /// H.264 backend later).
    ///
    /// # Errors
    ///
    /// [`VideoError::Container`] when no H.264 video track can be demuxed
    /// from `container`.
    pub fn with_decoder(
        container: &[u8],
        decoder: Box<dyn VideoDecoder>,
    ) -> Result<Self, VideoError> {
        // Dispatch on actual top-level fragments first. A hybrid file with
        // both an ordinary sample table and fragments is not our supported
        // stream subset; silently choosing its ordinary samples would drop
        // later media while incorrectly reporting successful playback.
        if fragmented::contains_fragment(container) {
            let mut parser = FragmentedAvcParser::new();
            parser.append(container)?;
            parser.finish()?;
            let track = parser
                .track()
                .ok_or_else(|| VideoError::Container("missing fragmented AVC track".to_owned()))?
                .clone();
            Ok(Self::from_track(
                track,
                Vec::new(),
                Some(FragmentedVideoParser::Avc(parser)),
                decoder,
            ))
        } else {
            let track = demux_h264_track(container)?;
            Ok(Self::from_track(track, container.to_vec(), None, decoder))
        }
    }

    fn from_track(
        track: DemuxedTrack,
        container: Vec<u8>,
        fragmented: Option<FragmentedVideoParser>,
        decoder: Box<dyn VideoDecoder>,
    ) -> Self {
        let duration = track.info.duration_seconds;
        let presentation_order = Self::ordered_samples(&track.samples, 0);
        Self {
            audio: None,
            track,
            container,
            progressive: None,
            fragmented,
            next_sample: 0,
            flushed: false,
            decoder,
            decoder_ready: false,
            background_enabled: false,
            background: None,
            background_samples_without_picture: 0,
            background_wait_started: None,
            queue: FrameQueue::new(DEFAULT_FRAME_QUEUE_CAPACITY),
            presentation_order,
            next_presentation: 0,
            pending_pictures: BTreeMap::new(),
            presentation: PresentationState::new(duration),
        }
    }

    /// Open an *unended* fragmented AVC stream from a complete initialization
    /// segment. The first fragment may arrive later. This typed engine API
    /// does not advertise a DOM `MediaSource` implementation.
    ///
    /// # Errors
    /// Invalid/unsupported initialization and AVC decoder configuration.
    pub fn open_fragmented(initialization: &[u8]) -> Result<Self, VideoError> {
        let mut parser = FragmentedAvcParser::new();
        parser.append(initialization)?;
        Self::from_fragmented_parser(parser)
    }

    /// Transfer an incremental parser into the decoder once its complete
    /// initialization segment is available. The parser may already contain
    /// coded samples, and may retain a partially appended next box. Preserve
    /// both without re-parsing or copying the underlying byte stream.
    ///
    /// This is the ownership hand-off needed by an asynchronous source
    /// buffer whose initialization arrives across several append operations.
    pub(crate) fn from_fragmented_parser(parser: FragmentedAvcParser) -> Result<Self, VideoError> {
        Self::from_fragmented_parser_mode(parser, false)
    }

    pub(super) fn from_fragmented_parser_mode(
        parser: FragmentedAvcParser,
        native_background: bool,
    ) -> Result<Self, VideoError> {
        Self::from_stream_parser_mode(FragmentedVideoParser::Avc(parser), native_background)
    }

    pub(super) fn from_stream_parser_mode(
        parser: FragmentedVideoParser,
        native_background: bool,
    ) -> Result<Self, VideoError> {
        if parser.is_failed() || parser.is_ended() {
            return Err(VideoError::Container(
                "cannot create a decoder from failed or ended fragmented input".to_owned(),
            ));
        }
        let track = parser
            .track()
            .ok_or_else(|| {
                VideoError::Container("fragmented stream needs complete initialization".to_owned())
            })?
            .clone();
        let mut pipeline = Self::from_track(
            track,
            Vec::new(),
            Some(parser),
            Box::new(SoftwareDecoder::new()),
        );
        if native_background {
            // Validate the native SPS tier before metadata is reported. The
            // actual decoder and process-wide slot/byte reservation are lazy,
            // acquired by the background worker only when input is decoded.
            pipeline.enable_background_decode()?;
        } else {
            pipeline.decoder.configure(pipeline.track.avc_config()?)?;
            pipeline.decoder_ready = true;
        }
        Ok(pipeline)
    }

    /// Append bytes to the unended stream; only newly complete fragments
    /// extend the decode/presentation tables. Starvation is not EOS.
    ///
    /// # Errors
    /// A progressive pipeline, ended stream, format violation or budget limit.
    pub fn append_fragmented(&mut self, bytes: &[u8]) -> Result<usize, VideoError> {
        let parser = self.fragmented.as_mut().ok_or_else(|| {
            VideoError::Container("append requires a fragmented video pipeline".to_owned())
        })?;
        let committed = match parser.append(bytes) {
            Ok(samples) => samples,
            Err(error) => {
                if parser.is_failed() {
                    self.background = None;
                    self.presentation.mark_failed();
                }
                return Err(error);
            }
        };
        let start = self.track.samples.len();
        let samples = &parser
            .track()
            .ok_or_else(|| VideoError::Container("missing fragmented initialization".to_owned()))?
            .samples;
        let appended = samples
            .get(start..)
            .filter(|samples| samples.len() == committed)
            .ok_or_else(|| {
                VideoError::Container("fragmented sample table changed unexpectedly".to_owned())
            })?;
        self.track.samples.extend_from_slice(appended);
        self.track.info.sample_count = self.track.samples.len();
        // The parser rejects overlapping presentation ranges across
        // independent fragments, so no previously published index is moved.
        self.presentation_order
            .extend(Self::ordered_samples(&self.track.samples, start));
        Ok(committed)
    }

    pub(super) fn can_finish_fragmented_avc(&self) -> bool {
        matches!(&self.fragmented, Some(FragmentedVideoParser::Avc(parser)) if parser.can_finish())
    }

    /// Complete the fragmented stream. Only now may decoder drain/flush be
    /// treated as the natural end of media.
    ///
    /// # Errors
    /// A progressive pipeline or incomplete/invalid fragmented stream.
    pub fn finish_fragmented(&mut self) -> Result<(), VideoError> {
        let parser = self.fragmented.as_mut().ok_or_else(|| {
            VideoError::Container("finish requires a fragmented video pipeline".to_owned())
        })?;
        parser.finish()?;
        let ended_track = parser
            .track()
            .ok_or_else(|| VideoError::Container("missing ended fragmented track".to_owned()))?;
        let start = self.track.samples.len();
        let newly_committed = ended_track.samples.get(start..).ok_or_else(|| {
            VideoError::Container("fragmented sample table shrank at EOS".to_owned())
        })?;
        self.track.samples.extend_from_slice(newly_committed);
        self.track.info.sample_count = self.track.samples.len();
        self.presentation_order
            .extend(Self::ordered_samples(&self.track.samples, start));
        self.track.info.duration_seconds = ended_track.info.duration_seconds;
        self.presentation
            .set_duration(self.track.info.duration_seconds);
        Ok(())
    }

    /// Whether this pipeline reads the fragmented byte stream format,
    /// including streams that have reached EOS or failed.
    #[must_use]
    pub const fn is_fragmented(&self) -> bool {
        self.fragmented.is_some()
    }

    /// Actual retained time range for the current fragmented subset; absent
    /// for a progressive pipeline or before a complete media segment.
    #[must_use]
    pub fn fragmented_buffered_range(&self) -> Option<(f64, f64)> {
        self.fragmented.as_ref()?.buffered_range()
    }

    /// Whether temporary absence of a decoded picture means the source is
    /// awaiting more data rather than being a complete, exhausted media file.
    #[must_use]
    pub fn is_fragmented_open(&self) -> bool {
        self.fragmented
            .as_ref()
            .is_some_and(|parser| !parser.is_ended() && !parser.is_failed())
    }

    fn ordered_samples(samples: &[VideoSample], start: usize) -> Vec<usize> {
        let mut order: Vec<_> = (start..samples.len()).collect();
        order.sort_by(|a, b| {
            samples[*a]
                .composition_timestamp
                .total_cmp(&samples[*b].composition_timestamp)
                .then(a.cmp(b))
        });
        order
    }

    fn reset_decoder_to_sample(&mut self, index: usize) {
        if let Some(worker) = &mut self.background {
            worker.reset();
        }
        self.background_samples_without_picture = 0;
        self.background_wait_started = None;
        self.next_sample = index;
        self.flushed = false;
        self.decoder_ready = false;
        self.queue.frames.clear();
        self.pending_pictures.clear();
        self.presentation_order = Self::ordered_samples(&self.track.samples, index);
        self.next_presentation = 0;
    }

    fn store_pictures(&mut self, pictures: Vec<DecodedPicture>) -> Result<(), VideoError> {
        for picture in pictures {
            let sample = picture.sample;
            if self.track.samples.get(sample.index) != Some(&sample)
                || self.pending_pictures.contains_key(&sample.index)
            {
                return Err(VideoError::Decode(
                    "decoder returned invalid or duplicate sample identity".to_owned(),
                ));
            }
            self.pending_pictures.insert(
                sample.index,
                VideoFrame {
                    timestamp: sample.composition_timestamp,
                    decode_timestamp: sample.decode_timestamp,
                    keyframe: sample.keyframe,
                    data: picture.data,
                },
            );
            let bytes = self.pending_pictures.values().fold(0usize, |total, frame| {
                total.saturating_add(frame.data.decoded_bytes())
            });
            if self.pending_pictures.len() > 16 || bytes > 64 * 1024 * 1024 {
                return Err(VideoError::Decode(
                    "AVC presentation reorder exceeds picture/byte budget".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Metadata of the demuxed track.
    #[must_use]
    pub const fn track(&self) -> &DemuxedTrack {
        &self.track
    }

    /// Samples still waiting to be fed to the decoder.
    #[must_use]
    pub fn samples_remaining(&self) -> usize {
        self.track.samples.len() - self.next_sample
    }

    /// Frames currently queued for presentation.
    #[must_use]
    pub fn queued_frames(&self) -> usize {
        self.queue.len()
    }

    /// Drain every queued frame, presentation order.
    pub fn take_ready_frames(&mut self) -> Vec<VideoFrame> {
        self.queue.drain()
    }

    /// Decode forward until one frame is available; `None` means the stream
    /// is exhausted (and flushed) or an unended fragmented stream is
    /// temporarily waiting for bytes. Inspect [`Self::is_fragmented_open`]
    /// before interpreting an absent picture as end of media.
    ///
    /// Decoders carry each picture's original sample timing through delayed
    /// output/reorder, so the presentation timestamp never inherits the
    /// later access unit that happened to release a picture.
    ///
    /// # Errors
    ///
    /// Propagates backend [`VideoError`]s; a sample whose byte range falls
    /// outside the buffered container raises [`VideoError::Container`].
    pub fn decode_next_frame(&mut self) -> Result<Option<VideoFrame>, VideoError> {
        if self.background_enabled {
            return Err(VideoError::Decode(
                "native background pipeline must be polled".into(),
            ));
        }
        if self
            .fragmented
            .as_ref()
            .is_some_and(FragmentedVideoParser::is_failed)
        {
            return Err(VideoError::Container(
                "fragmented media parser is failed".to_owned(),
            ));
        }
        if let Some(frame) = self.queue.pop() {
            return Ok(Some(frame));
        }
        let mut samples_without_picture = 0usize;
        loop {
            let Some(&expected) = self.presentation_order.get(self.next_presentation) else {
                if !self.pending_pictures.is_empty() {
                    return Err(VideoError::Decode(
                        "decoder emitted unexpected extra pictures".to_owned(),
                    ));
                }
                return Ok(None);
            };
            if let Some(frame) = self.pending_pictures.remove(&expected) {
                self.next_presentation += 1;
                return Ok(Some(frame));
            }
            if self.next_sample >= self.track.samples.len() {
                if self.is_fragmented_open() {
                    return Ok(None);
                }
                if self.flushed {
                    return Err(VideoError::Decode(
                        "decoder did not produce every AVC sample".to_owned(),
                    ));
                }
                self.flushed = true;
                let pictures = self.decoder.flush()?;
                self.store_pictures(pictures)?;
                continue;
            }
            if samples_without_picture >= 64 {
                return Err(VideoError::Decode(
                    "AVC output stalled for 64 samples".to_owned(),
                ));
            }
            samples_without_picture += 1;
            let index = self.next_sample;
            let sample = self.track.samples[index];
            if self.progressive_starved() {
                return Ok(None);
            }
            let base = self.progressive.as_ref().map_or(0, |window| window.start);
            let start = usize::try_from(sample.offset - base).map_err(|_| {
                VideoError::Container("sample offset exceeds addressable bytes".to_owned())
            })?;
            let container = self
                .fragmented
                .as_ref()
                .map_or(self.container.as_slice(), FragmentedVideoParser::bytes);
            let end = start
                .checked_add(usize::try_from(sample.size).unwrap_or(usize::MAX))
                .filter(|end| *end <= container.len())
                .ok_or_else(|| {
                    VideoError::Container(format!(
                        "sample {index} range {start}..+{} overruns the container",
                        sample.size
                    ))
                })?;
            let payload = &container[start..end];
            if !self.decoder_ready {
                self.decoder.configure(self.track.avc_config()?)?;
                self.decoder_ready = true;
            }
            let config = self.track.avc_config()?;
            let parameter_sets: Vec<&[u8]> = config
                .sequence_parameters
                .iter()
                .chain(config.picture_parameters.iter())
                .map(Vec::as_slice)
                .collect();
            let access_unit =
                avc::avcc_sample_to_annex_b(payload, config.nal_length_size, &parameter_sets)?;
            let pictures = self.decoder.decode(&access_unit, sample)?;
            self.store_pictures(pictures)?;
            self.next_sample += 1;
        }
    }
}

impl fmt::Debug for VideoPipeline {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VideoPipeline")
            .field("info", &self.track.info)
            .field("samples_remaining", &self.samples_remaining())
            .field("queued_frames", &self.queue.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use crate::video::FrameData;
    use crate::video::VideoDecoder;
    use crate::video::VideoError;
    use crate::video::VideoPipeline;
    use crate::video::avc::SeqParameterSet;
    use crate::video::decoder::DecodedPicture;
    use crate::video::test_mp4::ColorTestDecoder;
    use crate::video::test_mp4::TestMp4Builder;

    /// A decoder backend that fails on the first access unit, proving errors
    /// propagate instead of being swallowed by the queue.
    struct FailingDecoder;

    impl VideoDecoder for FailingDecoder {
        fn configure(
            &mut self,
            _config: &crate::video::avc::AvcDecoderConfig,
        ) -> Result<(), VideoError> {
            Ok(())
        }

        fn decode(
            &mut self,
            _access_unit: &[u8],
            _sample: crate::video::VideoSample,
        ) -> Result<Vec<DecodedPicture>, VideoError> {
            Err(VideoError::Decode("backend exploded".to_owned()))
        }
    }

    #[test]
    fn decodes_frames_in_order_with_timestamps() {
        let fixture = TestMp4Builder::new().build();
        let mut pipeline =
            VideoPipeline::with_decoder(&fixture, Box::new(ColorTestDecoder::new(64, 48)))
                .expect("fixture opens");
        assert_eq!(pipeline.track().info.sample_count, 4);
        assert_eq!(pipeline.samples_remaining(), 4);

        let mut timestamps = Vec::new();
        let mut keyframes = Vec::new();
        let mut colors = Vec::new();
        while let Some(frame) = pipeline.decode_next_frame().expect("decode proceeds") {
            timestamps.push(frame.timestamp);
            keyframes.push(frame.keyframe);
            let FrameData::Rgba { bytes, .. } = frame.data else {
                panic!("test decoder emits RGBA");
            };
            colors.push(bytes[0]);
        }
        assert_eq!(timestamps, vec![0.0, 0.5, 1.0, 1.5]);
        assert_eq!(keyframes, vec![true, false, false, false]);
        // One synthetic frame per sample, colored by its decode order.
        assert_eq!(colors, vec![1, 2, 3, 4]);
        assert_eq!(pipeline.samples_remaining(), 0);
        // Exhausted streams stay exhausted.
        assert!(pipeline.decode_next_frame().expect("idempotent").is_none());
    }

    #[test]
    fn queue_drains_oldest_first_and_bounded_push_evicts() {
        let fixture = TestMp4Builder::new().build();
        let mut pipeline =
            VideoPipeline::with_decoder(&fixture, Box::new(ColorTestDecoder::new(64, 48)))
                .expect("fixture opens");
        // Decode one frame at a time: `decode_next_frame` hands back the
        // earliest frame directly and leaves the queue empty behind it.
        let first = pipeline
            .decode_next_frame()
            .expect("decode proceeds")
            .expect("first frame");
        assert_eq!(first.timestamp, 0.0);
        assert_eq!(pipeline.take_ready_frames(), []);
        let second = pipeline
            .decode_next_frame()
            .expect("decode proceeds")
            .expect("second frame");
        assert_eq!(second.timestamp, 0.5);
        assert_eq!(pipeline.take_ready_frames(), []);

        let mut queue = crate::video::FrameQueue::new(2);
        for timestamp in [0.0, 1.0, 2.0, 3.0] {
            queue.push(crate::video::VideoFrame {
                timestamp,
                decode_timestamp: timestamp,
                keyframe: false,
                data: FrameData::Rgba {
                    width: 1,
                    height: 1,
                    bytes: std::sync::Arc::new(vec![0, 0, 0, 255]),
                },
            });
        }
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop().expect("oldest retained").timestamp, 2.0);
    }

    #[test]
    fn sample_overrun_and_backend_errors_propagate() {
        let fixture = TestMp4Builder::new().build();
        let mut pipeline =
            VideoPipeline::with_decoder(&fixture, Box::new(FailingDecoder)).expect("fixture opens");
        assert!(matches!(
            pipeline.decode_next_frame(),
            Err(VideoError::Decode(_))
        ));

        // A container whose sample table points past the buffer is rejected
        // at slice time rather than panicking: the builder claims more bytes
        // for the last sample than the mdat payload carries.
        let inflated = TestMp4Builder::new().with_last_sample_inflation(64).build();
        let mut pipeline =
            VideoPipeline::with_decoder(&inflated, Box::new(ColorTestDecoder::new(64, 48)))
                .expect("inflated container still demuxes");
        let mut decoded = 0;
        loop {
            match pipeline.decode_next_frame() {
                Ok(Some(_)) => decoded += 1,
                Ok(None) => panic!("the overrunning sample must error, not end the stream"),
                Err(VideoError::Container(_)) => break,
                Err(error) => panic!("unexpected error while decoding: {error}"),
            }
        }
        // The three in-bounds samples decoded before the overrun failed.
        assert_eq!(decoded, 3);
    }

    // Generated from FFmpeg testsrc2 (96x64, 6 fps, 2 s, no audio),
    // x264 High profile with 2 B-frames and explicit BT.709 limited range.
    // Expected selected pixel samples were independently decoded by ffmpeg.
    const REAL_AVC: &[u8] = include_bytes!("../../tests/fixtures/progressive-avc-silent.mp4");

    #[test]
    fn software_decoder_real_b_frames_keep_edited_pts_and_pixels() {
        let mut pipeline = VideoPipeline::open(REAL_AVC).expect("valid real AVC opens");
        let mut frames = Vec::new();
        while let Some(frame) = pipeline.decode_next_frame().expect("real AVC decodes") {
            frames.push(frame);
        }
        assert_eq!(frames.len(), 12);
        for (index, frame) in frames.iter().enumerate() {
            assert!(
                (frame.timestamp - index as f64 / 6.0).abs() < 0.000_01,
                "frame {index} timestamp {}",
                frame.timestamp
            );
            assert_eq!(frame.data.dimensions(), (96, 64));
        }
        for (index, expected) in [
            (0, [3u8, 61, 0]),
            (1, [32, 61, 0]),
            (2, [26, 61, 0]),
            (5, [34, 0, 47]),
            (11, [0, 62, 2]),
        ] {
            let FrameData::Rgba { bytes, .. } = &frames[index].data else {
                panic!("expected RGBA frame");
            };
            let p = (25 * 96 + 23) * 4;
            for (actual, reference) in bytes[p..p + 3].iter().zip(expected) {
                assert!(
                    actual.abs_diff(reference) <= 2,
                    "frame {index}: pixel {actual} differs from {reference}"
                );
            }
            assert_eq!(bytes[p + 3], 255);
        }
    }

    #[test]
    fn real_software_media_rejects_truncation_and_oversize() {
        assert!(VideoPipeline::open(&REAL_AVC[..REAL_AVC.len() / 2]).is_err());
        assert!(VideoPipeline::open(&vec![0; 16 * 1024 * 1024 + 1]).is_err());
    }

    #[test]
    fn placeholder_decoder_reports_unavailable() {
        let fixture = TestMp4Builder::new().build();
        let mut pipeline = VideoPipeline::with_decoder(
            &fixture,
            Box::new(crate::video::PlaceholderDecoder::new()),
        )
        .expect("fixture opens");
        assert!(matches!(
            pipeline.decode_next_frame(),
            Err(VideoError::DecoderUnavailable)
        ));
        let error = pipeline.decode_next_frame().unwrap_err();
        assert_eq!(
            error.to_string(),
            "H.264 pixel decoding is not wired in this build (phase 2)"
        );
    }

    #[test]
    fn sequence_parameter_sets_round_trip_through_avcc() {
        let fixture = TestMp4Builder::new().build();
        let track = crate::video::demux_h264_track(&fixture).expect("fixture demuxes");
        let sps = track
            .avc_config()
            .unwrap()
            .sequence_parameters
            .first()
            .expect("fixture carries an SPS");
        let parsed: SeqParameterSet =
            crate::video::avc::parse_seq_parameter_set(sps).expect("SPS parses");
        assert_eq!((parsed.width, parsed.height), (64, 48));
    }
}
