//! Typed incremental video container boundary.
//!
//! AVC and AV1 initialization remain distinct. The AV1 subset here validates
//! real `WebM` sample tables and exact nanosecond timing; no AV1 decoder or
//! `MediaSource` capability is enabled by this container refactor.

use super::{
    DemuxedTrack, FragmentedAvcParser, VideoCodec, VideoDecoderConfig, VideoError, VideoSample,
    VideoTrackInfo,
    webm::{WebmCodec, WebmParser, WebmSample},
};

fn container(message: &str) -> VideoError {
    VideoError::Container(message.into())
}

fn unsupported(message: &str) -> VideoError {
    VideoError::UnsupportedCodec(message.into())
}

/// Checked AV1-only stream adapter for the generic presentation sample table.
/// Exact `WebM` nanosecond timestamps remain in the underlying parser for the
/// future native worker protocol; timestamps in seconds are presentation only.
#[derive(Default)]
pub struct WebmVideoStream {
    parser: WebmParser,
    track: Option<DemuxedTrack>,
    failed: bool,
    ended: bool,
}

impl WebmVideoStream {
    /// Create an empty typed stream.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append actual stream bytes and publish only complete cluster samples.
    ///
    /// # Errors
    /// Invalid container, unsupported AV1 configuration/stream shape, or a
    /// previous failure/finalization. No AVC configuration is substituted.
    pub fn append(&mut self, bytes: &[u8]) -> Result<usize, VideoError> {
        if self.failed || self.ended {
            return Err(container("WebM stream is not appendable"));
        }
        let result = self.parser.append(bytes).and_then(|()| self.sync_track());
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// Finalize a complete stream, committing a final unknown-size cluster if present.
    ///
    /// # Errors
    /// Invalid/truncated/uninitialized input or an already finished stream.
    pub fn finish(&mut self) -> Result<(), VideoError> {
        if self.failed || self.ended {
            return Err(container("WebM stream cannot finish"));
        }
        let result = (|| {
            self.parser.finish()?;
            self.sync_track()?;
            let end = self
                .buffered_range()
                .ok_or_else(|| container("WebM duration missing"))?
                .1;
            let track = self
                .track
                .as_mut()
                .ok_or_else(|| container("WebM track missing"))?;
            track.info.duration_seconds = Some(end);
            Ok(())
        })();
        self.failed = result.is_err();
        self.ended = result.is_ok();
        result
    }

    fn sync_track(&mut self) -> Result<usize, VideoError> {
        let Some(source) = self.parser.track() else {
            return Ok(0);
        };
        if self.track.is_none() {
            if source.codec != WebmCodec::Av1 {
                return Err(unsupported("WebM VP9 decoder is not wired"));
            }
            validate_av1_config(&source.codec_private)?;
            if source.width % 2 != 0 || source.height % 2 != 0 {
                return Err(unsupported("AV1 stream requires even 4:2:0 dimensions"));
            }
            if source.default_duration_ns.is_none() {
                return Err(unsupported(
                    "AV1 MSE subset requires default frame duration",
                ));
            }
            self.track = Some(DemuxedTrack {
                info: VideoTrackInfo {
                    codec: VideoCodec::Av1,
                    timescale: 1_000_000_000,
                    duration_seconds: None,
                    width: source.width,
                    height: source.height,
                    sample_count: 0,
                },
                config: VideoDecoderConfig::Av1(source.clone()),
                samples: Vec::new(),
            });
        }
        let track = self
            .track
            .as_mut()
            .ok_or_else(|| container("WebM track missing"))?;
        let start = track.samples.len();
        let next = self
            .parser
            .samples()
            .get(start..)
            .ok_or_else(|| container("WebM sample table shrank"))?;
        let duration = source
            .default_duration_ns
            .ok_or_else(|| container("WebM default duration missing"))?;
        // Timestamp rounding to the container TimecodeScale can put a
        // constant-rate frame one tick either side of its exact duration.
        let max_step = duration
            .checked_add(source.timecode_scale_ns)
            .ok_or_else(|| container("WebM duration overflow"))?;
        let mut previous = start
            .checked_sub(1)
            .map(|i| self.parser.samples()[i].timestamp_ns);
        let mut appended = Vec::new();
        appended
            .try_reserve_exact(next.len())
            .map_err(|_| container("WebM sample table allocation failed"))?;
        for sample in next {
            // Initial one-visible-picture subset matches the existing ordered
            // presentation table. Do not pretend invisible packets display a
            // picture or silently skip them before invisible-packet semantics are implemented.
            if sample.invisible {
                return Err(unsupported("invisible AV1 packet handling is not wired"));
            }
            if let Some(pts) = previous {
                let step = sample
                    .timestamp_ns
                    .checked_sub(pts)
                    .filter(|n| *n > 0 && *n <= max_step);
                if step.is_none() {
                    return Err(unsupported("noncontiguous or duplicate AV1 sample time"));
                }
            }
            if sample.index != start + appended.len() {
                return Err(container("WebM sample identity mismatch"));
            }
            let seconds = sample.timestamp_ns as f64 / 1_000_000_000.0;
            appended.push(VideoSample {
                index: sample.index,
                offset: u64::try_from(sample.offset)
                    .map_err(|_| container("WebM offset overflow"))?,
                size: u32::try_from(sample.size)
                    .map_err(|_| container("WebM sample size overflow"))?,
                decode_timestamp: seconds,
                composition_timestamp: seconds,
                keyframe: sample.keyframe,
            });
            previous = Some(sample.timestamp_ns);
        }
        let committed = appended.len();
        track.samples.extend(appended);
        track.info.sample_count = track.samples.len();
        Ok(committed)
    }

    /// Typed initialized track, when available.
    #[must_use]
    pub const fn track(&self) -> Option<&DemuxedTrack> {
        self.track.as_ref()
    }

    /// Source bytes for checked absolute packet offsets.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.parser.bytes()
    }

    /// An actual retained contiguous range, not an advertised capability.
    #[must_use]
    pub fn buffered_range(&self) -> Option<(f64, f64)> {
        let track = self.track.as_ref()?;
        if track.samples.is_empty() {
            return None;
        }
        let exact = self.parser.samples();
        let first = exact.first()?.timestamp_ns;
        let last = exact.get(track.samples.len() - 1)?.timestamp_ns;
        let duration = self.parser.track()?.default_duration_ns?;
        let end = last.checked_add(duration)?;
        Some((first as f64 / 1_000_000_000.0, end as f64 / 1_000_000_000.0))
    }

    /// Exact packet metadata for the typed native worker boundary.
    #[must_use]
    pub fn exact_sample(&self, index: usize) -> Option<WebmSample> {
        if index >= self.track.as_ref()?.samples.len() {
            return None;
        }
        self.parser.samples().get(index).copied()
    }

    /// Whether this stream can no longer append after a parse error.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        self.failed
    }

    /// Whether a complete stream reached an explicit end.
    #[must_use]
    pub const fn is_ended(&self) -> bool {
        self.ended
    }
}

/// Validate the initial 8-bit 4:2:0 Main AV1 config record. This is container
/// admission only. The native worker must validate actual decoded pictures.
///
/// # Errors
/// Malformed configuration or unsupported profile/bit-depth/chroma.
pub fn validate_av1_config(config: &[u8]) -> Result<(), VideoError> {
    if config.len() < 5
        || config.len() > 1024 * 1024
        || config[0] != 0x81
        || config[1] >> 5 != 0
        || config[2] & 0x70 != 0
        || config[2] & 0x0c != 0x0c
        || config[3] & 0xe0 != 0
        || (config[3] & 0x10 == 0 && config[3] & 0x0f != 0)
    {
        return Err(unsupported(
            "invalid or unsupported AV1 codec configuration",
        ));
    }
    Ok(())
}

/// Generic incremental typed video parser. No MIME advertisement is inferred
/// from the existence of a parser; decoding and runtime availability are
/// checked independently.
pub enum FragmentedVideoParser {
    /// Existing fragmented AVC MP4 path.
    Avc(FragmentedAvcParser),
    /// Typed AV1 `WebM` container path.
    Webm(WebmVideoStream),
}

impl FragmentedVideoParser {
    /// New existing AVC container parser.
    #[must_use]
    pub fn avc() -> Self {
        Self::Avc(FragmentedAvcParser::new())
    }

    /// New typed AV1 `WebM` parser without a decoder.
    #[must_use]
    pub fn webm() -> Self {
        Self::Webm(WebmVideoStream::new())
    }

    /// Append actual bytes.
    ///
    /// # Errors
    /// Invalid, ended, or unsupported stream.
    pub fn append(&mut self, bytes: &[u8]) -> Result<usize, VideoError> {
        match self {
            Self::Avc(parser) => parser.append(bytes),
            Self::Webm(parser) => parser.append(bytes),
        }
    }

    /// Explicitly finalize a complete stream.
    ///
    /// # Errors
    /// Missing or invalid initialization/media.
    pub fn finish(&mut self) -> Result<(), VideoError> {
        match self {
            Self::Avc(parser) => parser.finish(),
            Self::Webm(parser) => parser.finish(),
        }
    }

    /// Initialized typed track.
    #[must_use]
    pub fn track(&self) -> Option<&DemuxedTrack> {
        match self {
            Self::Avc(parser) => parser.track(),
            Self::Webm(parser) => parser.track(),
        }
    }

    /// Actual retained bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Avc(parser) => parser.bytes(),
            Self::Webm(parser) => parser.bytes(),
        }
    }

    /// Actual retained buffered range.
    #[must_use]
    pub fn buffered_range(&self) -> Option<(f64, f64)> {
        match self {
            Self::Avc(parser) => parser.buffered_range(),
            Self::Webm(parser) => parser.buffered_range(),
        }
    }

    /// Permanently failed input.
    #[must_use]
    pub fn is_failed(&self) -> bool {
        match self {
            Self::Avc(parser) => parser.is_failed(),
            Self::Webm(parser) => parser.is_failed(),
        }
    }

    /// Explicitly finalized input.
    #[must_use]
    pub fn is_ended(&self) -> bool {
        match self {
            Self::Avc(parser) => parser.is_ended(),
            Self::Webm(parser) => parser.is_ended(),
        }
    }

    /// Exact `WebM` packet timing/identity, separate from f64 presentation time.
    #[must_use]
    pub fn exact_webm_sample(&self, index: usize) -> Option<WebmSample> {
        match self {
            Self::Avc(_) => None,
            Self::Webm(parser) => parser.exact_sample(index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const AV1: &[u8] = include_bytes!("../../tests/fixtures/webm-av1-silent.webm");

    #[test]
    fn actual_typed_av1_stream_preserves_config_and_exact_timing_without_fake_avc() {
        let mut parser = FragmentedVideoParser::webm();
        for chunk in AV1.chunks(13) {
            parser.append(chunk).unwrap();
        }
        parser.finish().unwrap();
        let track = parser.track().unwrap();
        assert_eq!(
            (
                track.info.codec,
                track.info.width,
                track.info.height,
                track.info.sample_count
            ),
            (VideoCodec::Av1, 64, 48, 4)
        );
        assert!(matches!(track.config, VideoDecoderConfig::Av1(_)));
        assert!(track.avc_config().is_err());
        for (i, sample) in track.samples.iter().enumerate() {
            let exact = parser.exact_webm_sample(i).unwrap();
            assert_eq!(exact.timestamp_ns, i as u64 * 250_000_000);
            assert_eq!(sample.offset, exact.offset as u64);
            assert_eq!(sample.size, exact.size as u32);
            assert_eq!(sample.composition_timestamp, i as f64 * 0.25);
        }
        assert_eq!(parser.buffered_range(), Some((0.0, 1.0)));
        assert_eq!(track.info.duration_seconds, Some(1.0));
        assert!(parser.is_ended());
    }

    #[test]
    fn typed_av1_configuration_cannot_enter_avc_native_or_sync_decoder_yet() {
        for native in [false, true] {
            let mut parser = FragmentedVideoParser::webm();
            parser.append(AV1).unwrap();
            let result = super::super::VideoPipeline::from_stream_parser_mode(parser, native);
            assert!(matches!(result, Err(VideoError::UnsupportedCodec(_))));
        }
    }
}
