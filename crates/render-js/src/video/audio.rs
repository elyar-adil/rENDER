//! Pull-based AAC-LC for progressive MP4. Only the compressed sample index
//! and one decoded access unit survive between calls.

use super::demuxer::build_sample_table;
use symphonia_codec_aac::AacDecoder;
use symphonia_core::audio::{AudioBufferRef, Signal};
use symphonia_core::codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder, DecoderOptions};
use symphonia_core::formats::Packet;

const UNIT: usize = 1024;
const MAX_FRAMES: usize = 96_000;
const MAX_PACKET_BYTES: usize = 8192;

struct AccessUnit {
    frame: i64,
    offset: usize,
    size: usize,
}

pub(crate) struct AudioTrack {
    decoder: AacDecoder,
    rate: u32,
    samples: Vec<AccessUnit>,
    first_frame: i64,
    end_frame: i64,
    cached: Option<usize>,
    pcm: Vec<f32>,
}

impl AudioTrack {
    pub(crate) fn open(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > super::fragmented::MAX_MEDIA_BYTES {
            return None;
        }
        let context = mp4parse::read_mp4(&mut std::io::Cursor::new(bytes)).ok()?;
        context
            .tracks
            .iter()
            .filter(|track| track.track_type == mp4parse::TrackType::Audio)
            .find_map(|track| Self::from_track(&context, track))
    }

    fn from_track(context: &mp4parse::MediaContext, track: &mp4parse::Track) -> Option<Self> {
        let mp4parse::SampleEntry::Audio(entry) = track.stsd.as_ref()?.descriptions.first()? else {
            return None;
        };
        let mp4parse::AudioCodecSpecific::ES_Descriptor(config) = &entry.codec_specific else {
            return None;
        };
        let rate = config.audio_sample_rate?;
        let scale = track.timescale?.0;
        let asc = &config.decoder_specific_data;
        if !entry.protection_info.is_empty()
            || config.audio_codec != mp4parse::CodecType::AAC
            || config.audio_object_type != Some(2)
            || config.extended_audio_object_type.is_some()
            || !matches!(config.audio_channel_count, Some(1 | 2))
            || !(2..=64).contains(&asc.len())
            || !(7350..=96_000).contains(&rate)
            || scale == 0
            || track
                .stsc
                .as_ref()?
                .samples
                .iter()
                .any(|chunk| chunk.sample_description_index != 1 || chunk.samples_per_chunk == 0)
        {
            return None;
        }
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_AAC)
            .with_extra_data(asc.to_vec().into_boxed_slice());
        let decoder = AacDecoder::try_new(&params, &DecoderOptions::default()).ok()?;
        let table = build_sample_table(track, scale).ok()?;
        let movie_scale = context.timescale.map_or(0, |s| s.0);
        let movie_frames =
            |ticks: u64| (ticks as f64 * f64::from(rate) / movie_scale as f64).round() as i64;
        let first_frame = track
            .empty_duration
            .filter(|_| movie_scale != 0)
            .map_or(0, |t| movie_frames(t.0));
        let skip = track.media_time.map_or(0.0, |t| t.0 as f64 / scale as f64);
        let mut samples = Vec::with_capacity(table.len());
        let mut previous = None;
        for sample in table {
            let frame = first_frame.checked_add(
                ((sample.composition_timestamp - skip) * f64::from(rate)).round() as i64,
            )?;
            let offset = usize::try_from(sample.offset).ok()?;
            let size = sample.size as usize;
            if size > MAX_PACKET_BYTES || previous.is_some_and(|p| frame <= p) {
                return None;
            }
            previous = Some(frame);
            samples.push(AccessUnit {
                frame,
                offset,
                size,
            });
        }
        let last = samples.last()?.frame;
        let end_frame = track
            .edited_duration
            .filter(|_| movie_scale != 0)
            .map_or_else(
                || last.saturating_add(UNIT as i64),
                |d| first_frame.saturating_add(movie_frames(d.0)),
            );
        Some(Self {
            decoder,
            rate,
            samples,
            first_frame,
            end_frame,
            cached: None,
            pcm: vec![0.0; 2 * UNIT],
        })
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn decode(&mut self, bytes: &[u8], base: usize, index: usize) -> Option<()> {
        let sample = self.samples.get(index)?;
        let start = sample.offset.checked_sub(base)?;
        let data = bytes.get(start..start.checked_add(sample.size)?)?;
        if data.is_empty() || data[0] >> 5 == 7 {
            // A packet starting with ID_END contains no channel element.
            return None;
        }
        let packet = Packet::new_from_slice(0, index as u64 * UNIT as u64, UNIT as u64, data);
        let AudioBufferRef::F32(audio) = self.decoder.decode(&packet).ok()? else {
            return None;
        };
        if audio.frames() != UNIT || audio.spec().rate != self.rate {
            return None;
        }
        let left = audio.chan(0);
        let right = audio.chan(usize::from(audio.spec().channels.count() == 2));
        for ((pair, l), r) in self
            .pcm
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(left)
            .zip(right)
        {
            pair[0] = if l.is_finite() {
                l.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            pair[1] = if r.is_finite() {
                r.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        self.cached = Some(index);
        Some(())
    }

    #[cfg(test)]
    fn render(&mut self, bytes: &[u8], start_seconds: f64, frames: usize) -> Vec<f32> {
        self.render_window(bytes, 0, start_seconds, frames)
    }

    pub(super) fn render_window(
        &mut self,
        bytes: &[u8],
        base: u64,
        start_seconds: f64,
        frames: usize,
    ) -> Vec<f32> {
        let frames = frames.min(MAX_FRAMES);
        // Match the video decoder boundary. A panicking codec must never be
        // reused after unwinding over a malformed stream.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.render_inner(
                bytes,
                usize::try_from(base).unwrap_or(usize::MAX),
                start_seconds,
                frames,
            )
        }))
        .unwrap_or_else(|_| {
            self.samples.clear();
            self.end_frame = 0;
            vec![0.0; frames * 2]
        })
    }

    fn render_inner(
        &mut self,
        bytes: &[u8],
        base: usize,
        start_seconds: f64,
        frames: usize,
    ) -> Vec<f32> {
        let mut output = vec![0.0; frames * 2];
        if !start_seconds.is_finite() || frames == 0 {
            return output;
        }
        let start = (start_seconds * f64::from(self.rate)).round() as i64;
        let begin = start.max(self.first_frame);
        let end = start.saturating_add(frames as i64).min(self.end_frame);
        if begin >= end {
            return output;
        }
        let first = self
            .samples
            .partition_point(|s| s.frame <= begin)
            .saturating_sub(1);
        // Bound the number of packets even for malformed, very dense STTS.
        for index in first
            ..self
                .samples
                .len()
                .min(first + 2 + frames.div_ceil(UNIT) * 2)
        {
            let time = self.samples[index].frame;
            if time >= end {
                break;
            }
            let from = begin.max(time);
            let until = end.min(time.saturating_add(UNIT as i64));
            if until <= from {
                continue;
            }
            let unit = &self.samples[index];
            if unit
                .offset
                .checked_sub(base)
                .and_then(|start| start.checked_add(unit.size))
                .is_none_or(|end| end > bytes.len())
            {
                self.cached = None;
                continue;
            }
            if self.cached != Some(index) {
                if self.cached.is_none_or(|last| last + 1 != index) {
                    // Restore the overlap window after a seek, including
                    // encoder priming packets that precede the edit point.
                    self.decoder.reset();
                    self.cached = None;
                    for prior in index.saturating_sub(2)..index {
                        let _ = self.decode(bytes, base, prior);
                    }
                }
                if self.decode(bytes, base, index).is_none() {
                    self.cached = None;
                    continue;
                }
            }
            let src = (from - time) as usize * 2;
            let dest = (from - start) as usize * 2;
            let length = (until - from) as usize * 2;
            output[dest..dest + length].copy_from_slice(&self.pcm[src..src + length]);
        }
        output
    }
}

// Generated locally with FFmpeg. The green 64x48, 10 fps video lasts 600 ms,
// while the 20 kbit/s AAC-LC track is a 512 ms mono calibration signal:
// -f lavfi -i sine=frequency=437:sample_rate=16000:duration=0.512
// -c:a aac -b:a 20k -movflags +faststart
#[cfg(test)]
pub(super) fn test_signal() -> Vec<u8> {
    include_bytes!("../../tests/fixtures/progressive-avc-aac.mp4").to_vec()
}

#[cfg(test)]
mod tests {
    use super::{AudioTrack, MAX_FRAMES, UNIT, test_signal};

    #[test]
    fn aac_lc_respects_priming_mono_expansion_and_edit_duration() {
        let bytes = test_signal();
        let mut track = AudioTrack::open(&bytes).expect("AAC-LC");
        assert_eq!(track.sample_rate(), 16_000);
        assert_eq!(track.samples[0].frame, -(UNIT as i64));
        assert_eq!(track.samples[1].frame, 0);
        assert_eq!(track.end_frame, 8192);
        let pcm = track.render(&bytes, 0.0, 8192 + UNIT);
        assert_eq!(pcm.len(), 2 * (8192 + UNIT));
        assert!(pcm.as_chunks::<2>().0.iter().all(|pair| pair[0] == pair[1]));
        assert!(pcm[8192 * 2..].iter().all(|v| *v == 0.0));
        // Correlate the decoded samples with the independent input signal.
        let projection: f64 = pcm[..8192 * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .map(|(i, pair)| {
                f64::from(pair[0]) * (std::f64::consts::TAU * 437.0 * i as f64 / 16_000.0).sin()
            })
            .sum();
        assert!(projection > 300.0, "expected in-phase signal: {projection}");
    }

    #[test]
    fn random_seeks_and_split_buffers_match_sequential_pcm() {
        let bytes = test_signal();
        let reference = AudioTrack::open(&bytes).unwrap().render(&bytes, 0.0, 8192);
        let mut track = AudioTrack::open(&bytes).unwrap();
        for frame in [6200, 17, 806, 1595, 5000, 3700, 0] {
            let pcm = track.render(&bytes, frame as f64 / 16_000.0, 789);
            let expected = &reference[frame * 2..(frame + 789) * 2];
            let diff = pcm
                .iter()
                .zip(expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(diff < 0.01, "frame {frame}, peak delta {diff}");
        }
    }

    #[test]
    fn malformed_input_and_missing_samples_are_bounded() {
        assert!(AudioTrack::open(b"invalid").is_none());
        let bytes = test_signal();
        let mut track = AudioTrack::open(&bytes).unwrap();
        assert_eq!(track.render(&[], 0.0, 512), vec![0.0; 1024]);
        assert_eq!(track.render(&bytes, f64::NAN, 32), vec![0.0; 64]);
        assert_eq!(track.render(&bytes, 1.0, usize::MAX).len(), 2 * MAX_FRAMES);
        let before = track.render(&bytes, -0.001, 64);
        assert!(before[..32].iter().all(|v| *v == 0.0));
        assert!(before[32..].iter().any(|v| v.abs() > 0.01));
        assert_eq!(track.render(&[], 0.0, 32), vec![0.0; 64]);
    }
}
