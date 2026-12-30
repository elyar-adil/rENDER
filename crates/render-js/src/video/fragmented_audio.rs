//! A bounded, independent AAC-LC fragmented MP4 parser and decoder.
//! This is a reusable codec primitive, not a `MediaSource` capability.
use super::{
    BoxRange, Fields, FragmentTrack, MAX_BOXES, MAX_MEDIA_BYTES, SampleDefaults, VideoError,
    box_at, children, container, exactly_one, parse_segment,
};
use std::io::Cursor;
use symphonia_codec_aac::AacDecoder;
use symphonia_core::audio::{AudioBufferRef, Signal};
use symphonia_core::codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder, DecoderOptions};
use symphonia_core::formats::Packet;

const AAC_FRAMES: u64 = 1024;
const MAX_PACKET: u32 = 8192;
// Keep the sample clock well inside exact f64 tick-to-seconds comparison
// precision. This still permits over a year at the highest admitted rate.
const MAX_AAC_TICKS: u64 = 1 << 42;
const MAX_PCM_FRAMES: usize = 96_000;

/// A committed AAC access unit on the exact sample clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AacAccessUnit {
    /// First PCM frame on the track's sample clock.
    pub frame: u64,
    /// Absolute compressed payload offset.
    pub offset: u64,
    /// Compressed payload byte count.
    pub size: u32,
}

struct AudioInitialization {
    track: FragmentTrack,
    decoder: AacDecoder,
    channels: usize,
}

/// Independent clear AAC-LC fragments with a contiguous sample-clock timeline.
/// A single track whose timescale equals its sample rate, no edit list, no
/// composition offsets, 1024 ticks per access unit. Gaps and overlaps fail
/// closed, rather than claiming ranges that cannot be decoded.
#[derive(Default)]
pub struct FragmentedAacParser {
    bytes: Vec<u8>,
    cursor: usize,
    boxes: usize,
    saw_ftyp: bool,
    pending_moof: Option<BoxRange>,
    init: Option<AudioInitialization>,
    units: Vec<AacAccessUnit>,
    decode_end: Option<u64>,
    ended: bool,
    failed: bool,
}

impl FragmentedAacParser {
    /// Construct a parser awaiting its initialization segment.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append arbitrary bytes. Returns the number of complete access units
    /// committed; a partial media segment never becomes visible.
    ///
    /// # Errors
    /// Unsupported configuration, invalid box/track/timeline or limits.
    pub fn append(&mut self, data: &[u8]) -> Result<usize, VideoError> {
        if self.failed
            || self.ended
            || self.bytes.len().saturating_add(data.len()) > MAX_MEDIA_BYTES
        {
            return Err(container("cannot append fragmented AAC data"));
        }
        let before = self.units.len();
        self.bytes.extend_from_slice(data);
        if let Err(error) = self.parse_available() {
            self.failed = true;
            return Err(error);
        }
        Ok(self.units.len() - before)
    }

    fn parse_available(&mut self) -> Result<(), VideoError> {
        while let Some(next) = box_at(&self.bytes, self.cursor, self.bytes.len())? {
            self.boxes += 1;
            if self.boxes > MAX_BOXES || (self.pending_moof.is_some() && next.kind != *b"mdat") {
                return Err(container("invalid AAC top-level box sequence"));
            }
            match &next.kind {
                b"ftyp" if !self.saw_ftyp && self.init.is_none() => self.saw_ftyp = true,
                b"moov" if self.saw_ftyp && self.init.is_none() => {
                    self.init = Some(audio_init(&self.bytes, next)?);
                }
                b"moof" if self.init.is_some() => self.pending_moof = Some(next),
                b"mdat" if self.pending_moof.is_some() => {
                    let init = self.init.as_mut().unwrap();
                    let moof = self.pending_moof.take().unwrap();
                    let segment = parse_segment(
                        &self.bytes,
                        init.track,
                        moof,
                        next,
                        self.decode_end,
                        self.decode_end.map(|end| end as i64),
                    )?;
                    let start = u64::try_from(segment.presentation_start)
                        .map_err(|_| container("negative AAC PTS"))?;
                    let expected_end = start
                        .checked_add(segment.samples.len() as u64 * AAC_FRAMES)
                        .ok_or_else(|| container("AAC clock overflow"))?;
                    if expected_end > MAX_AAC_TICKS
                        || segment.decode_end != expected_end
                        || segment.presentation_end != expected_end as i64
                    {
                        return Err(container("AAC fragment has unsupported sample duration"));
                    }
                    let mut committed = Vec::with_capacity(segment.samples.len());
                    for (i, sample) in segment.samples.into_iter().enumerate() {
                        let frame = start + i as u64 * AAC_FRAMES;
                        let seconds = frame as f64 / init.track.timescale as f64;
                        if sample.size > MAX_PACKET
                            || sample.decode_timestamp != seconds
                            || sample.composition_timestamp != seconds
                        {
                            return Err(container(
                                "AAC sample has unsupported duration, composition offset or size",
                            ));
                        }
                        committed.push(AacAccessUnit {
                            frame,
                            offset: sample.offset,
                            size: sample.size,
                        });
                    }
                    self.units.extend(committed);
                    self.decode_end = Some(expected_end);
                    init.track.sample_count = self.units.len();
                }
                b"free" | b"skip" | b"styp" | b"sidx" | b"mfra" | b"prft" => {}
                _ => return Err(container("unexpected fragmented AAC box")),
            }
            self.cursor = next.end;
        }
        Ok(())
    }

    pub(crate) fn can_finish(&self) -> bool {
        !self.failed
            && !self.ended
            && !self.units.is_empty()
            && self.cursor == self.bytes.len()
            && self.pending_moof.is_none()
    }

    pub(crate) fn invalidate(&mut self) {
        self.failed = true;
    }

    /// Close the parser after at least one complete media segment.
    ///
    /// # Errors
    /// Failed, empty, incomplete or already finished source.
    pub fn finish(&mut self) -> Result<(), VideoError> {
        if self.failed
            || self.ended
            || self.units.is_empty()
            || self.cursor != self.bytes.len()
            || self.pending_moof.is_some()
        {
            return Err(container("incomplete or invalid fragmented AAC stream"));
        }
        self.ended = true;
        Ok(())
    }

    /// Actual AAC sample rate, only after validated initialization.
    #[must_use]
    pub fn sample_rate(&self) -> Option<u32> {
        self.init.as_ref().map(|init| init.track.timescale as u32)
    }

    /// Whether a malformed parse/decode permanently invalidated this stream.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        self.failed
    }

    /// Whether the complete byte stream has ended.
    #[must_use]
    pub const fn is_ended(&self) -> bool {
        self.ended
    }

    /// Complete units in decode order. No partial mdat is published.
    #[must_use]
    pub fn units(&self) -> &[AacAccessUnit] {
        &self.units
    }

    /// Actual retained coded frame range in seconds. Not a promise of a
    /// decoded/audio-output capability.
    #[must_use]
    pub fn buffered_range(&self) -> Option<(f64, f64)> {
        let rate = f64::from(self.sample_rate()?);
        Some((
            self.units.first()?.frame as f64 / rate,
            self.decode_end? as f64 / rate,
        ))
    }

    pub(crate) const fn coded_end_frame(&self) -> Option<u64> {
        self.decode_end
    }

    /// Decode a bounded stereo PCM window by exact sample-clock position.
    /// Restores two access units of overlap context after each random seek.
    /// Unavailable time is returned as silence; malformed compressed data is
    /// an error, not silent success.
    ///
    /// # Errors
    /// Invalid decoder, compressed access unit or window size.
    pub fn decode_window(
        &mut self,
        start_frame: u64,
        frames: usize,
    ) -> Result<Vec<f32>, VideoError> {
        if self.failed || frames > MAX_PCM_FRAMES {
            return Err(container("invalid AAC decode window"));
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.decode_inner(start_frame, frames)
        }));
        match result {
            Ok(Ok(pcm)) => Ok(pcm),
            Ok(Err(error)) => {
                self.failed = true;
                Err(error)
            }
            Err(_) => {
                self.failed = true;
                Err(VideoError::Decode("AAC decoder panicked".into()))
            }
        }
    }

    fn decode_inner(&mut self, start: u64, frames: usize) -> Result<Vec<f32>, VideoError> {
        let init = self
            .init
            .as_mut()
            .ok_or_else(|| container("missing AAC decoder"))?;
        let mut output = vec![0.0; frames * 2];
        let end = start
            .checked_add(frames as u64)
            .ok_or_else(|| container("AAC window overflow"))?;
        let first = self
            .units
            .partition_point(|unit| unit.frame + AAC_FRAMES <= start);
        init.decoder.reset();
        for (index, unit) in self.units.iter().enumerate().skip(first.saturating_sub(2)) {
            if unit.frame >= end {
                break;
            }
            let offset = usize::try_from(unit.offset)
                .map_err(|_| container("AAC sample offset overflow"))?;
            let data = self
                .bytes
                .get(offset..offset + unit.size as usize)
                .ok_or_else(|| container("AAC sample out of range"))?;
            if data.is_empty() || data[0] >> 5 == 7 {
                return Err(VideoError::Decode("empty AAC access unit".into()));
            }
            let packet = Packet::new_from_slice(0, unit.frame, AAC_FRAMES, data);
            let AudioBufferRef::F32(audio) = init
                .decoder
                .decode(&packet)
                .map_err(|error| VideoError::Decode(format!("AAC decode failed: {error}")))?
            else {
                return Err(VideoError::Decode("unexpected AAC sample format".into()));
            };
            if audio.frames() != AAC_FRAMES as usize
                || audio.spec().rate != init.track.timescale as u32
                || audio.spec().channels.count() != init.channels
            {
                return Err(VideoError::Decode(
                    "unexpected AAC decoded configuration".into(),
                ));
            }
            if index < first {
                continue;
            }
            let from = start.max(unit.frame);
            let until = end.min(unit.frame + AAC_FRAMES);
            let left = audio.chan(0);
            let right = audio.chan(init.channels - 1);
            for frame in from..until {
                let src = (frame - unit.frame) as usize;
                let dst = (frame - start) as usize * 2;
                if !left[src].is_finite() || !right[src].is_finite() {
                    return Err(VideoError::Decode("nonfinite AAC sample".into()));
                }
                output[dst] = left[src].clamp(-1.0, 1.0);
                output[dst + 1] = right[src].clamp(-1.0, 1.0);
            }
        }
        Ok(output)
    }
}

fn audio_init(bytes: &[u8], moov: BoxRange) -> Result<AudioInitialization, VideoError> {
    let context = mp4parse::read_mp4(&mut Cursor::new(&bytes[..moov.end]))
        .map_err(|error| container(&format!("AAC initialization: {error}")))?;
    if context.mvex.is_none() || context.tracks.len() != 1 || !context.psshs.is_empty() {
        return Err(container("expected one clear fragmented AAC track"));
    }
    let track = &context.tracks[0];
    let descriptions = &track
        .stsd
        .as_ref()
        .ok_or_else(|| container("missing AAC description"))?
        .descriptions;
    let [mp4parse::SampleEntry::Audio(entry)] = descriptions.as_slice() else {
        return Err(container("unsupported AAC sample description"));
    };
    let mp4parse::AudioCodecSpecific::ES_Descriptor(config) = &entry.codec_specific else {
        return Err(container("missing AAC configuration"));
    };
    let rate = config
        .audio_sample_rate
        .ok_or_else(|| container("missing AAC sampling rate"))?;
    let channels = config
        .audio_channel_count
        .ok_or_else(|| container("missing AAC channels"))?;
    let asc = &config.decoder_specific_data;
    if track.track_type != mp4parse::TrackType::Audio
        || !entry.protection_info.is_empty()
        || config.audio_codec != mp4parse::CodecType::AAC
        || config.audio_object_type != Some(2)
        || config.extended_audio_object_type.is_some()
        || !matches!(channels, 1 | 2)
        || !(7350..=96_000).contains(&rate)
        || !(2..=64).contains(&asc.len())
        || track
            .timescale
            .is_none_or(|scale| scale.0 != u64::from(rate))
        || track.media_time.is_some()
        || track.empty_duration.is_some()
        || track.edited_duration.is_some()
        || track
            .stsz
            .as_ref()
            .is_some_and(|sizes| sizes.sample_size != 0 || !sizes.sample_sizes.is_empty())
        || track
            .stts
            .as_ref()
            .is_some_and(|timing| !timing.samples.is_empty())
        || track
            .stco
            .as_ref()
            .is_some_and(|offsets| !offsets.offsets.is_empty())
    {
        return Err(VideoError::UnsupportedCodec(
            "unsupported fragmented AAC-LC configuration".into(),
        ));
    }
    let track_id = track
        .track_id
        .filter(|id| *id != 0)
        .ok_or_else(|| container("missing AAC track ID"))?;
    let mvex = exactly_one(&children(bytes, moov)?, *b"mvex")?;
    let trex = exactly_one(&children(bytes, mvex)?, *b"trex")?;
    let mut fields = Fields::new(trex.bytes(bytes));
    if fields.fullbox()? != (0, 0) || fields.u32()? != track_id || fields.u32()? != 1 {
        return Err(container("invalid AAC track defaults"));
    }
    let defaults = SampleDefaults {
        duration: fields.u32()?,
        size: fields.u32()?,
        flags: fields.u32()?,
    };
    fields.finish()?;
    let mut params = CodecParameters::new();
    params
        .for_codec(CODEC_TYPE_AAC)
        .with_extra_data(asc.to_vec().into_boxed_slice());
    let decoder = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        AacDecoder::try_new(&params, &DecoderOptions::default())
    }))
    .map_err(|_| VideoError::Decode("AAC configuration panicked".into()))?
    .map_err(|error| VideoError::Decode(format!("AAC configuration rejected: {error}")))?;
    Ok(AudioInitialization {
        track: FragmentTrack {
            track_id,
            timescale: u64::from(rate),
            timeline_shift: 0.0,
            defaults,
            sample_count: 0,
        },
        decoder,
        channels: usize::from(channels),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::fragmented::FragmentedAvcParser;

    // Neutral 437 Hz calibration signal, generated locally:
    // ffmpeg -f lavfi -i sine=frequency=437:sample_rate=16000:duration=0.512
    // -c:a aac -b:a 20k -movflags +empty_moov+default_base_moof+frag_keyframe
    // -frag_duration 256000 -f mp4 fragmented-aac-signal.mp4
    const TONE: &[u8] = include_bytes!("../../tests/fixtures/fragmented-aac-signal.mp4");
    const AVC: &[u8] = include_bytes!("../../tests/fixtures/fragmented-avc-silent.mp4");

    fn first_mdat_end(bytes: &[u8]) -> usize {
        let mut cursor = 0;
        while let Some(item) = box_at(bytes, cursor, bytes.len()).unwrap() {
            if item.kind == *b"mdat" {
                return item.end;
            }
            cursor = item.end;
        }
        panic!("missing mdat");
    }

    #[test]
    fn actual_fragmented_aac_pcm_exact_timestamps_and_independent_track_intersection() {
        let mut audio = FragmentedAacParser::new();
        let mut video = FragmentedAvcParser::new();
        let first = first_mdat_end(TONE);
        assert_eq!(audio.append(&TONE[..first - 1]).unwrap(), 0);
        assert_eq!(audio.sample_rate(), Some(16000));
        assert_eq!(audio.buffered_range(), None);
        assert_eq!(audio.append(&TONE[first - 1..first]).unwrap(), 4);
        assert_eq!(audio.buffered_range(), Some((0.0, 0.256)));
        video.append(AVC).unwrap();
        let (v0, v1) = video.buffered_range().unwrap();
        let (a0, a1) = audio.buffered_range().unwrap();
        assert_eq!((a0.max(v0), a1.min(v1)), (0.0, 0.256));
        for chunk in TONE[first..].chunks(13) {
            audio.append(chunk).unwrap();
        }
        audio.finish().unwrap();
        assert_eq!(audio.buffered_range(), Some((0.0, 0.576)));
        let independent_offsets = [852, 1095, 1315, 1500, 1781, 1951, 2113, 2267, 2535];
        let independent_sizes = [243, 220, 185, 157, 170, 162, 154, 160, 195];
        assert_eq!(audio.units().len(), 9);
        for (i, unit) in audio.units().iter().enumerate() {
            assert_eq!(unit.frame, i as u64 * AAC_FRAMES);
            assert_eq!(
                (unit.offset, unit.size),
                (independent_offsets[i], independent_sizes[i])
            );
        }
        let pcm = audio.decode_window(0, 10240).unwrap();
        assert!(pcm.as_chunks::<2>().0.iter().all(|pair| pair[0] == pair[1]));
        assert!(pcm[9216 * 2..].iter().all(|v| *v == 0.0));
        // Ignore encoder priming (first 1024 coded frames, no edit list).
        let projection = pcm[1024 * 2..9216 * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .map(|(i, pair)| {
                f64::from(pair[0]) * (std::f64::consts::TAU * 437.0 * i as f64 / 16000.0).sin()
            })
            .sum::<f64>();
        assert!(projection > 300.0, "tone projection {projection}");
        for frame in [6200, 17, 806, 1595, 5000, 3700, 0] {
            let got = audio.decode_window(frame, 789).unwrap();
            let expected = &pcm[frame as usize * 2..(frame as usize + 789) * 2];
            let diff = got
                .iter()
                .zip(expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(diff < 0.01, "seek {frame}, peak delta {diff}");
        }
        assert!(audio.append(&[]).is_err());
    }

    #[test]
    fn actual_stereo_channels_and_nonzero_clock_are_not_synthetic_silence() {
        // Separate left/right calibration sinusoids, not a musical work.
        // ffmpeg -f lavfi -i "aevalsrc=0.12*sin(2*PI*437*t)|0.12*sin(2*PI*733*t):s=48000:d=0.128"
        // -c:a aac -b:a 64k -movflags +empty_moov+default_base_moof+frag_keyframe
        // -frag_duration 64000 -f mp4 fragmented-aac-stereo-signal.mp4
        const STEREO: &[u8] =
            include_bytes!("../../tests/fixtures/fragmented-aac-stereo-signal.mp4");
        let mut shifted = STEREO.to_vec();
        let mut cursor = 0;
        while let Some(item) = box_at(STEREO, cursor, STEREO.len()).unwrap() {
            if item.kind == *b"moof" {
                let traf = exactly_one(&children(STEREO, item).unwrap(), *b"traf").unwrap();
                let tfdt = exactly_one(&children(STEREO, traf).unwrap(), *b"tfdt").unwrap();
                assert_eq!(STEREO[tfdt.payload], 1);
                let base = u64::from_be_bytes(STEREO[tfdt.end - 8..tfdt.end].try_into().unwrap());
                shifted[tfdt.end - 8..tfdt.end].copy_from_slice(&(base + 48000).to_be_bytes());
            }
            cursor = item.end;
        }
        let mut track = FragmentedAacParser::new();
        track.append(&shifted).unwrap();
        track.finish().unwrap();
        assert_eq!(track.sample_rate(), Some(48000));
        assert_eq!(track.units()[0].frame, 48000);
        let (a0, a1) = track.buffered_range().unwrap();
        let mut video = FragmentedAvcParser::new();
        video.append(AVC).unwrap();
        let (v0, v1) = video.buffered_range().unwrap();
        assert_eq!((a0.max(v0), a1.min(v1)), (1.0, a1));
        let pcm = track.decode_window(48000 - 64, 64 + 1024 + 6144).unwrap();
        assert!(pcm[..128].iter().all(|v| *v == 0.0));
        let pcm = &pcm[(64 + 1024) * 2..];
        for (channel, frequency, other) in [(0, 437.0, 733.0), (1, 733.0, 437.0)] {
            let project = |f: f64| {
                pcm.as_chunks::<2>()
                    .0
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        f64::from(p[channel])
                            * (std::f64::consts::TAU * f * i as f64 / 48000.0).sin()
                    })
                    .sum::<f64>()
            };
            let wanted = project(frequency);
            let crosstalk = project(other).abs();
            assert!(
                wanted > 150.0 && crosstalk < wanted * 0.1,
                "channel {channel}: wanted {wanted}, crosstalk {crosstalk}"
            );
        }
    }

    #[test]
    fn gap_or_truncated_fragment_is_not_published_and_wrong_codec_is_rejected() {
        let mut wrong = FragmentedAacParser::new();
        assert!(wrong.append(AVC).is_err());
        let mut partial = FragmentedAacParser::new();
        let first = first_mdat_end(TONE);
        partial.append(&TONE[..first - 1]).unwrap();
        assert!(partial.finish().is_err());
        assert_eq!(partial.units(), []);
        let mut gap = TONE.to_vec();
        let mut cursor = first;
        let mut changed = false;
        while let Some(item) = box_at(TONE, cursor, TONE.len()).unwrap() {
            if item.kind == *b"moof" {
                let traf = exactly_one(&children(TONE, item).unwrap(), *b"traf").unwrap();
                let tfdt = exactly_one(&children(TONE, traf).unwrap(), *b"tfdt").unwrap();
                // Increase decode base by one tick without changing size.
                gap[tfdt.end - 1] ^= 1;
                changed = true;
                break;
            }
            cursor = item.end;
        }
        assert!(changed);
        let mut stream = FragmentedAacParser::new();
        stream.append(&gap[..first]).unwrap();
        assert!(stream.append(&gap[first..]).is_err());
        assert_eq!(stream.units().len(), 4);
        assert!(stream.decode_window(0, 1).is_err());
    }
}
