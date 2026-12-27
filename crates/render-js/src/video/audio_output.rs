//! Short, media-clock-driven audio queue for progressive video. The platform
//! callback only consumes PCM. Parsing and decoding stay outside that callback.
use super::{VideoPipeline, audio::AudioTrack};

/// Open a stereo output accepting interleaved PCM at the source sample rate.
pub type AudioOutputFactory = fn(u32) -> Option<Box<dyn AudioOutput>>;

/// Desktop audio bridge. All durations and counts refer to source frames.
pub trait AudioOutput {
    fn queued_frames(&self) -> usize;
    fn write(&mut self, samples: &[f32]);
    fn clear(&mut self);
    fn set_gain(&mut self, gain: f32);
}

pub(super) struct PlaybackAudio {
    track: AudioTrack,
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
                track,
                open,
                device: None,
                next: None,
            });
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
        let now = self.published_position();
        let Some(audio) = self.audio.as_mut() else {
            return;
        };
        let rate = audio.track.sample_rate();
        if audio.device.is_none() {
            audio.device = (audio.open)(rate);
        }
        let Some(device) = audio.device.as_mut() else {
            self.audio = None;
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
        let frames = (rate as usize / 12).saturating_sub(queued);
        if frames == 0 {
            return;
        }
        let base = self.progressive.as_ref().map_or(0, |window| window.start);
        let samples = audio
            .track
            .render_window(&self.container, base, next, frames);
        device.write(&samples);
        audio.next = Some(next + frames as f64 / f64::from(rate));
    }
}

#[cfg(test)]
mod tests {
    use super::{AudioOutput, VideoPipeline};
    use std::cell::RefCell;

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
