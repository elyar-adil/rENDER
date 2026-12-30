//! Short, media-clock-driven audio queue for progressive or paired fragmented video. The platform
//! callback only consumes PCM. Parsing and decoding stay outside that callback.
use super::{
    VideoCodec, VideoError, VideoPipeline, audio::AudioTrack, fragmented::FragmentedAacParser,
};
use std::cell::RefCell;
use std::rc::Weak;

/// Open a stereo output accepting interleaved PCM at the source sample rate.
pub type AudioOutputFactory = fn(u32) -> Option<Box<dyn AudioOutput>>;

/// Desktop audio bridge. All durations and counts refer to source frames.
pub trait AudioOutput {
    fn queued_frames(&self) -> usize;
    fn write(&mut self, samples: &[f32]);
    fn clear(&mut self);
    fn set_gain(&mut self, gain: f32);
}

enum PlaybackAudioTrack {
    Progressive(Box<AudioTrack>),
    Fragmented(Weak<RefCell<FragmentedAacParser>>),
}

#[derive(Clone, Copy)]
pub(super) enum AudioGate {
    Unbound,
    Waiting,
    Failed,
    Buffered {
        start: f64,
        end: f64,
        terminal: bool,
    },
}

/// Intersect actual contiguous ranges. Only clean EOS extends each track's
/// last range to the highest end before intersecting the active tracks.
pub(super) fn paired_track_range(
    video: (f64, f64),
    audio: (f64, f64),
    terminal: bool,
) -> Option<(f64, f64)> {
    let start = video.0.max(audio.0);
    let common_end = video.1.min(audio.1);
    (start < common_end).then_some((
        start,
        if terminal {
            video.1.max(audio.1)
        } else {
            common_end
        },
    ))
}

impl AudioGate {
    pub(super) fn covers(self, position: f64) -> bool {
        match self {
            Self::Unbound => true,
            Self::Buffered { start, end, .. } => position >= start && position <= end,
            Self::Waiting | Self::Failed => false,
        }
    }
}

pub(super) struct PlaybackAudio {
    track: PlaybackAudioTrack,
    open: AudioOutputFactory,
    device: Option<Box<dyn AudioOutput>>,
    next: Option<f64>,
}

impl VideoPipeline {
    pub(crate) fn install_audio(&mut self, open: AudioOutputFactory) {
        if self.fragmented.is_none()
            && let Some(track) = self.progressive_metadata().and_then(AudioTrack::open)
        {
            self.audio = Some(PlaybackAudio {
                track: PlaybackAudioTrack::Progressive(Box::new(track)),
                open,
                device: None,
                next: None,
            });
        }
    }

    pub(super) fn install_fragmented_audio(
        &mut self,
        track: Weak<RefCell<FragmentedAacParser>>,
        open: AudioOutputFactory,
    ) -> Result<(), VideoError> {
        if self.audio.is_some()
            || !self.is_fragmented()
            || self.track.info.codec != VideoCodec::H264
        {
            return Err(VideoError::Container(
                "fragmented audio requires an independent AVC pipeline".into(),
            ));
        }
        self.audio = Some(PlaybackAudio {
            track: PlaybackAudioTrack::Fragmented(track),
            open,
            device: None,
            next: None,
        });
        Ok(())
    }

    pub(super) fn detach_fragmented_audio(
        &mut self,
        track: &Weak<RefCell<FragmentedAacParser>>,
    ) -> bool {
        if self.audio.as_ref().is_none_or(|audio| !matches!(&audio.track, PlaybackAudioTrack::Fragmented(current) if current.ptr_eq(track))) {
            return false;
        }
        self.flush_audio();
        self.audio = None;
        true
    }

    pub(super) fn audio_gate(&self) -> AudioGate {
        let Some(PlaybackAudioTrack::Fragmented(track)) =
            self.audio.as_ref().map(|audio| &audio.track)
        else {
            return AudioGate::Unbound;
        };
        let Some(track) = track.upgrade() else {
            return AudioGate::Failed;
        };
        let track = track.borrow();
        let Some(video) = &self.fragmented else {
            return AudioGate::Failed;
        };
        if track.is_failed() || video.is_failed() {
            return AudioGate::Failed;
        }
        let (Some(audio_range), Some(video_range)) =
            (track.buffered_range(), self.fragmented_buffered_range())
        else {
            return AudioGate::Waiting;
        };
        let terminal = track.is_ended() && video.is_ended();
        let Some((start, end)) = paired_track_range(video_range, audio_range, terminal) else {
            return if terminal {
                AudioGate::Failed
            } else {
                AudioGate::Waiting
            };
        };
        AudioGate::Buffered {
            start,
            end,
            terminal,
        }
    }

    /// Playable range of the attached independent streams, including the
    /// normalized terminal range after both tracks finish cleanly.
    #[must_use]
    pub fn paired_fragmented_range(&self) -> Option<(f64, f64)> {
        match self.audio_gate() {
            AudioGate::Buffered { start, end, .. } => Some((start, end)),
            _ => None,
        }
    }

    pub(super) fn flush_audio(&mut self) {
        if let Some(audio) = &mut self.audio {
            audio.next = None;
            if let Some(device) = &mut audio.device {
                device.clear();
            }
        }
    }

    pub(crate) fn advance_audio(&mut self, gain: f32) {
        if self.audio.is_none() {
            return;
        }
        if !self.is_playing()
            || self.is_seeking()
            || self.presentation_failed()
            || self.playback_ended()
            || gain <= 0.0
        {
            self.flush_audio();
            return;
        }
        let gate = self.audio_gate();
        let now = self.published_position();
        if !gate.covers(now)
            || (matches!(gate, AudioGate::Buffered { .. }) && self.waiting_for_fragment())
        {
            self.flush_audio();
            return;
        }
        let Some(audio) = self.audio.as_mut() else {
            return;
        };
        let (rate, coded_end) = match &audio.track {
            PlaybackAudioTrack::Progressive(track) => (track.sample_rate(), None),
            PlaybackAudioTrack::Fragmented(track) => {
                let Some(track) = track.upgrade() else {
                    return;
                };
                let track = track.borrow();
                let Some(rate) = track.sample_rate() else {
                    return;
                };
                (rate, track.coded_end_frame())
            }
        };
        // A normalized terminal range may outlive the real AAC samples.
        // Drain/clear the actual queue at the coded end; do not synthesize
        // decoder PCM for that tail.
        if matches!(gate, AudioGate::Buffered { terminal: true, .. })
            && coded_end.is_some_and(|end| now >= end as f64 / f64::from(rate))
        {
            self.flush_audio();
            return;
        }
        if audio.device.is_none() {
            audio.device = (audio.open)(rate);
        }
        let Some(device) = audio.device.as_mut() else {
            // Preserve optional progressive behavior; a missing required
            // fragmented audio device is not silent successful playback.
            if matches!(audio.track, PlaybackAudioTrack::Progressive(_)) {
                self.audio = None;
            } else {
                self.presentation.mark_failed();
            }
            return;
        };
        device.set_gain(gain);
        let mut queued = device.queued_frames();
        let mut next = audio.next.unwrap_or(now);
        let audible = next - queued as f64 / f64::from(rate);
        if (audible - now).abs() > 0.080 {
            device.clear();
            queued = 0;
            next = now;
        }
        let mut frames = (rate as usize / 12).saturating_sub(queued);
        if let AudioGate::Buffered { end, .. } = gate {
            // Use the same integer sample-clock boundary as the decoder,
            // conservatively truncating a fractional end from the video track.
            let start_frame = (next * f64::from(rate)).round() as u64;
            let end_frame = coded_end
                .filter(|coded| end >= *coded as f64 / f64::from(rate))
                .unwrap_or_else(|| (end * f64::from(rate)).floor() as u64);
            frames = frames.min(end_frame.saturating_sub(start_frame) as usize);
            next = start_frame as f64 / f64::from(rate);
        }
        if frames == 0 {
            return;
        }
        let base = self.progressive.as_ref().map_or(0, |window| window.start);
        let samples = match &mut audio.track {
            PlaybackAudioTrack::Progressive(track) => {
                track.render_window(&self.container, base, next, frames)
            }
            PlaybackAudioTrack::Fragmented(track) => {
                let Some(track) = track.upgrade() else {
                    return;
                };
                let decoded = track
                    .borrow_mut()
                    .decode_window((next * f64::from(rate)).round() as u64, frames);
                let Ok(samples) = decoded else {
                    device.clear();
                    audio.next = None;
                    self.presentation.mark_failed();
                    return;
                };
                samples
            }
        };
        device.write(&samples);
        audio.next = Some(next + frames as f64 / f64::from(rate));
    }
}

#[cfg(test)]
mod tests {
    use super::{AudioOutput, VideoPipeline};
    use crate::video::{AacSourceBuffer, PlaybackSignal, source_buffer::AvcSourceBuffer};
    use std::cell::RefCell;
    use std::time::Duration;

    thread_local! {
        static OUTPUT: RefCell<(f32, Vec<f32>)> = const { RefCell::new((0.0, Vec::new())) };
    }

    struct Capture;

    impl AudioOutput for Capture {
        fn queued_frames(&self) -> usize {
            OUTPUT.with(|v| v.borrow().1.len() / 2)
        }
        fn write(&mut self, samples: &[f32]) {
            OUTPUT.with(|v| v.borrow_mut().1.extend_from_slice(samples));
        }
        fn set_gain(&mut self, gain: f32) {
            OUTPUT.with(|v| v.borrow_mut().0 = gain);
        }
        fn clear(&mut self) {
            OUTPUT.with(|v| v.borrow_mut().1.clear());
        }
    }

    const VIDEO: &[u8] = include_bytes!("../../tests/fixtures/fragmented-avc-silent.mp4");
    const AUDIO: &[u8] = include_bytes!("../../tests/fixtures/fragmented-aac-signal.mp4");

    fn independent_video() -> AvcSourceBuffer {
        let mut video = AvcSourceBuffer::new();
        video.queue_append(VIDEO.to_vec()).unwrap();
        video.complete_append().unwrap();
        video
    }

    fn capture(rate: u32) -> Option<Box<dyn AudioOutput>> {
        (rate == 16_000).then(|| Box::new(Capture) as Box<dyn AudioOutput>)
    }

    fn tick(video: &mut VideoPipeline, millis: u64) -> Vec<PlaybackSignal> {
        let signals = video.advance_playback(Duration::from_millis(millis), false);
        video.advance_audio(1.0);
        signals
    }

    #[test]
    fn separate_real_tracks_share_clock_queue_seek_stall_resume_and_exact_detach() {
        let video_buffer = independent_video();
        let pipeline = video_buffer.pipeline().unwrap();
        let mut video = pipeline.borrow_mut();
        let mut audio = AacSourceBuffer::new();
        let mut foreign = AacSourceBuffer::new();
        audio.attach(&mut video, capture).unwrap();
        assert!(audio.attach(&mut video, capture).is_err());
        assert!(foreign.attach(&mut video, capture).is_err());
        assert!(foreign.detach(&mut video).is_err());
        Capture.clear();
        video.start_playback();
        video.seek_to(0.0);
        tick(&mut video, 0);
        tick(&mut video, 1000);
        assert!(video.is_seeking() && video.waiting_for_fragment());
        assert_eq!(video.published_position(), 0.0);
        assert_eq!(Capture.queued_frames(), 0);
        // This is the end of the first complete mdat in the generated tone.
        let first = 1657;
        audio.queue_append(AUDIO[..first - 1].to_vec()).unwrap();
        assert!(audio.updating());
        assert!(audio.queue_append(vec![]).is_err());
        assert_eq!(audio.buffered_range(), None);
        assert_eq!(audio.complete_append().unwrap().committed_samples, 0);
        audio
            .queue_append(AUDIO[first - 1..first].to_vec())
            .unwrap();
        assert_eq!(audio.complete_append().unwrap().committed_samples, 4);
        assert_eq!(video.paired_fragmented_range(), Some((0.0, 0.256)));
        tick(&mut video, 2000);
        assert!(!video.is_seeking());
        assert_eq!(video.published_position(), 0.0);
        assert!(video.current_frame_rgba().is_some());
        assert!(Capture.queued_frames() > 0);
        tick(&mut video, 2128);
        assert!((video.published_position() - 0.128).abs() < 1e-9);
        OUTPUT.with(|v| assert!(v.borrow().1.iter().any(|s| s.abs() > 0.02)));
        video.seek_to(0.24);
        tick(&mut video, 2200);
        assert!(
            Capture.queued_frames() > 0 && Capture.queued_frames() <= 256,
            "audio must not queue beyond the common 0.256s boundary"
        );
        tick(&mut video, 3000);
        assert!((video.published_position() - 0.256).abs() < 1e-9);
        assert!(video.waiting_for_fragment());
        assert_eq!(Capture.queued_frames(), 0);
        assert_eq!(video.current_frame_timestamp(), Some(1.0 / 6.0));
        tick(&mut video, 4000);
        assert_eq!(video.published_position(), 0.256);
        audio.queue_append(AUDIO[first..].to_vec()).unwrap();
        tick(&mut video, 5000);
        assert_eq!(video.published_position(), 0.256);
        assert_eq!(audio.complete_append().unwrap().committed_samples, 5);
        assert_eq!(video.paired_fragmented_range(), Some((0.0, 0.576)));
        tick(&mut video, 6000);
        assert_eq!(
            video.published_position(),
            0.256,
            "waiting wall time must not accrue"
        );
        tick(&mut video, 6150);
        assert!((video.published_position() - 0.406).abs() < 1e-9);
        assert_eq!(video.current_frame_timestamp(), Some(2.0 / 6.0));
        OUTPUT.with(|v| assert!(v.borrow().1.iter().any(|s| s.abs() > 0.02)));
        video.seek_to(0.5);
        assert_eq!(Capture.queued_frames(), 0);
        tick(&mut video, 6200);
        assert_eq!(video.published_position(), 0.5);
        assert!(!video.is_seeking());
        assert!(Capture.queued_frames() > 0);
        video.pause_playback();
        assert_eq!(Capture.queued_frames(), 0);
        video.start_playback();
        video.seek_to(0.75);
        assert!(video.is_seeking());
        tick(&mut video, 7100);
        assert!(video.is_seeking());
        assert_eq!(Capture.queued_frames(), 0);
        audio.detach(&mut video).unwrap();
        assert_eq!(video.paired_fragmented_range(), None);
        assert!(audio.detach(&mut video).is_err());
        tick(&mut video, 7200);
        assert!(!video.is_seeking());
        assert_eq!(video.published_position(), 0.75);
        tick(&mut video, 7300);
        assert!((video.published_position() - 0.85).abs() < 1e-9);
        assert_eq!(Capture.queued_frames(), 0);
    }

    // Version-1 tfdt boxes of our generated fixture: shift exact sample
    // clock without changing encoded packets or inventing duration.
    fn shifted_audio(ticks: u64) -> Vec<u8> {
        let mut bytes = AUDIO.to_vec();
        for (offset, base) in [(792usize, 0u64), (1721, 4096), (2491, 8192)] {
            assert_eq!(&AUDIO[offset..offset + 4], b"tfdt");
            assert_eq!(AUDIO[offset + 4], 1);
            assert_eq!(
                u64::from_be_bytes(AUDIO[offset + 8..offset + 16].try_into().unwrap()),
                base
            );
            bytes[offset + 8..offset + 16].copy_from_slice(&(base + ticks).to_be_bytes());
        }
        bytes
    }

    #[test]
    fn shorter_video_retention_constrains_audio_and_valid_final_end_requires_both() {
        const FIRST_VIDEO: usize = 9682;
        let mut video_buffer = AvcSourceBuffer::new();
        video_buffer
            .queue_append(VIDEO[..FIRST_VIDEO].to_vec())
            .unwrap();
        video_buffer.complete_append().unwrap();
        let pipeline = video_buffer.pipeline().unwrap();
        let mut audio = AacSourceBuffer::new();
        // Same synthetic calibration signal extended to 2.496s source
        // duration, including one AAC priming unit = 2.56s coded duration.
        // ffmpeg -f lavfi -i sine=frequency=437:sample_rate=16000:duration=2.496
        // -c:a aac -b:a 20k -movflags +empty_moov+default_base_moof+frag_keyframe
        // -frag_duration 256000 -f mp4 fragmented-aac-long-signal.mp4
        let longer = include_bytes!("../../tests/fixtures/fragmented-aac-long-signal.mp4");
        audio.queue_append(longer.to_vec()).unwrap();
        assert!(audio.finish().is_err());
        audio.complete_append().unwrap();
        {
            let mut video = pipeline.borrow_mut();
            audio.attach(&mut video, capture).unwrap();
            assert_eq!(video.paired_fragmented_range(), Some((0.0, 2.0)));
            video.start_playback();
            video.seek_to(0.5);
            for ms in 0..4 {
                tick(&mut video, ms);
                if !video.is_seeking() {
                    break;
                }
            }
            assert!(!video.is_seeking());
            assert_eq!(video.published_position(), 0.5);
            assert!(Capture.queued_frames() > 0);
            tick(&mut video, 3000);
            assert!(video.published_position() <= 2.0);
            assert!(video.waiting_for_fragment());
            assert_eq!(Capture.queued_frames(), 0);
        }
        video_buffer
            .queue_append(VIDEO[FIRST_VIDEO..].to_vec())
            .unwrap();
        video_buffer.complete_append().unwrap();
        {
            let mut video = pipeline.borrow_mut();
            assert_eq!(video.paired_fragmented_range(), Some((0.0, 2.56)));
            let frozen = video.published_position();
            tick(&mut video, 4000);
            assert!((video.published_position() - frozen).abs() < 1e-9);
            tick(&mut video, 4100);
            assert!(video.published_position() > frozen && video.published_position() < 2.56);
        }
        audio.finish().unwrap();
        video_buffer.finish().unwrap();
        {
            let mut video = pipeline.borrow_mut();
            assert_eq!(video.paired_fragmented_range(), Some((0.0, 4.0)));
            video.seek_to(3.5);
            for ms in 5000..5004 {
                assert!(!tick(&mut video, ms).contains(&PlaybackSignal::DecodeFailed));
                if !video.is_seeking() {
                    break;
                }
            }
            assert!(!video.is_seeking());
            assert_eq!(video.published_position(), 3.5);
            assert!(video.current_frame_timestamp().is_some());
            assert_eq!(Capture.queued_frames(), 0);
            assert!(tick(&mut video, 6000).contains(&PlaybackSignal::Ended));
            assert_eq!(video.published_position(), 4.0);
        }

        let mut video_buffer = independent_video();
        video_buffer.finish().unwrap();
        let pipeline = video_buffer.pipeline().unwrap();
        let mut video = pipeline.borrow_mut();
        let mut audio = AacSourceBuffer::new();
        audio.queue_append(shifted_audio(54784)).unwrap();
        audio.complete_append().unwrap();
        audio.finish().unwrap();
        audio.attach(&mut video, capture).unwrap();
        assert_eq!(video.paired_fragmented_range(), Some((3.424, 4.0)));
        video.start_playback();
        video.seek_to(3.5);
        for ms in 0..4 {
            tick(&mut video, ms);
            if !video.is_seeking() {
                break;
            }
        }
        assert!(!video.is_seeking());
        assert!(Capture.queued_frames() > 0);
        let signals = tick(&mut video, 1000);
        assert!(signals.contains(&PlaybackSignal::Ended));
        assert!(video.playback_ended());
        assert_eq!(video.published_position(), 4.0);
        assert_eq!(Capture.queued_frames(), 0);
        assert_eq!(tick(&mut video, 2000), []);
    }

    #[test]
    fn required_audio_failure_is_not_silent_success_and_dead_source_does_not_play() {
        let video_buffer = independent_video();
        let pipeline = video_buffer.pipeline().unwrap();
        let mut video = pipeline.borrow_mut();
        let mut audio = AacSourceBuffer::new();
        audio.queue_append(AUDIO.to_vec()).unwrap();
        audio.complete_append().unwrap();
        audio.attach(&mut video, |_| None).unwrap();
        video.start_playback();
        video.seek_to(0.1);
        tick(&mut video, 0);
        assert!(video.presentation_failed());
        assert_eq!(tick(&mut video, 100), vec![PlaybackSignal::DecodeFailed]);
        assert_eq!(tick(&mut video, 200), []);

        let video_buffer = independent_video();
        let pipeline = video_buffer.pipeline().unwrap();
        let mut video = pipeline.borrow_mut();
        let mut audio = AacSourceBuffer::new();
        audio.queue_append(AUDIO.to_vec()).unwrap();
        audio.complete_append().unwrap();
        audio.attach(&mut video, capture).unwrap();
        video.start_playback();
        video.seek_to(0.15);
        tick(&mut video, 0);
        assert!(Capture.queued_frames() > 0);
        drop(audio);
        assert_eq!(tick(&mut video, 100), vec![PlaybackSignal::DecodeFailed]);
        assert_eq!(Capture.queued_frames(), 0);
        assert_eq!(tick(&mut video, 200), []);
    }

    #[test]
    fn aac_and_avc_share_the_same_progressive_window() {
        use crate::video::progressive::MediaRange;
        let bytes = super::super::audio::test_signal();
        let count = super::super::demux_h264_track(&bytes).unwrap().samples[1].offset as usize;
        let initial = MediaRange {
            start: 0,
            end: count as u64 - 1,
            total: bytes.len() as u64,
        };
        let mut video = VideoPipeline::open_progressive_range(
            bytes[..count].to_vec(),
            initial,
            None,
            None,
            false,
        )
        .unwrap();
        video.install_audio(|_| Some(Box::new(Capture)));
        video.start_playback();
        video.seek_to(0.0);
        let request = video.request_media_range().unwrap();
        video
            .supply_media_range(request, bytes[count..].to_vec(), None)
            .unwrap();
        video.advance_playback(std::time::Duration::ZERO, false);
        assert!(video.current_frame_timestamp().is_some());
        Capture.clear();
        video.advance_audio(1.0);
        OUTPUT.with(|output| assert!(output.borrow().1.iter().any(|s| s.abs() > 0.01)));
        video.pause_playback();
    }

    #[test]
    fn progressive_audio_tracks_video_gain_pause_seek_and_mute() {
        let bytes = super::super::audio::test_signal();
        let mut video = VideoPipeline::open(&bytes).expect("decodes the AVC track");
        video.install_audio(|rate| {
            assert_eq!(rate, 16_000);
            Some(Box::new(Capture))
        });
        video.start_playback();
        video.advance_audio(0.5);
        video.advance_audio(0.5);
        OUTPUT.with(|v| {
            let captured = v.borrow();
            assert!((captured.0 - 0.5).abs() < f32::EPSILON);
            assert_eq!(captured.1.len(), 2 * (16_000 / 12));
            assert!(captured.1.iter().any(|s| s.abs() > 0.01));
        });
        video.seek_to(0.25);
        assert_eq!(Capture.queued_frames(), 0);
        video.advance_audio(1.0);
        assert!(Capture.queued_frames() > 0);
        video.advance_audio(0.0);
        assert_eq!(Capture.queued_frames(), 0);
        video.advance_audio(1.0);
        video.pause_playback();
        assert_eq!(Capture.queued_frames(), 0);
    }
}
