//! Progressive media output. Keep a short bounded FIFO in source frames.
//! The device thread never waits for the decoder or allocates sample buffers.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use render_core::video::AudioOutput;

struct Queue {
    frames: VecDeque<[f32; 2]>,
    source_rate: u32,
    device_rate: u32,
    phase: u32,
    gain: f32,
}

impl Queue {
    fn new(source_rate: u32, device_rate: u32) -> Self {
        Self {
            frames: VecDeque::with_capacity(source_rate as usize / 4),
            source_rate,
            device_rate,
            phase: 0,
            gain: 1.0,
        }
    }

    fn extend(&mut self, pcm: &[f32]) {
        let room = self.frames.capacity() - self.frames.len();
        self.frames
            .extend(pcm.as_chunks::<2>().0.iter().take(room).copied());
    }

    #[allow(clippy::cast_precision_loss)]
    fn next_sample(&mut self) -> [f32; 2] {
        let Some(&left) = self.frames.front() else {
            self.phase = 0;
            return [0.0; 2];
        };
        let right = self.frames.get(1).copied().unwrap_or(left);
        let mix = self.phase as f32 / self.device_rate as f32;
        self.phase += self.source_rate;
        while self.phase >= self.device_rate {
            self.phase -= self.device_rate;
            self.frames.pop_front();
        }
        std::array::from_fn(|i| {
            let sample = (left[i] + (right[i] - left[i]) * mix) * self.gain;
            if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            }
        })
    }
}

struct DeviceOutput {
    queue: Arc<Mutex<Queue>>,
    _stream: cpal::Stream,
}

impl AudioOutput for DeviceOutput {
    fn queued_frames(&self) -> usize {
        self.queue.lock().map_or(0, |q| q.frames.len())
    }

    fn write(&mut self, samples: &[f32]) {
        if let Ok(mut q) = self.queue.lock() {
            q.extend(samples);
        }
    }

    fn clear(&mut self) {
        if let Ok(mut q) = self.queue.lock() {
            q.frames.clear();
            q.phase = 0;
        }
    }

    fn set_gain(&mut self, gain: f32) {
        if let Ok(mut q) = self.queue.lock() {
            q.gain = gain;
        }
    }
}

pub(super) fn open(source_rate: u32) -> Option<Box<dyn AudioOutput>> {
    let device = cpal::default_host().default_output_device()?;
    let supported = device.default_output_config().ok()?;
    let config = supported.config();
    if config.channels == 0 || !(8_000..=384_000).contains(&config.sample_rate.0) {
        return None;
    }
    let queue = Arc::new(Mutex::new(Queue::new(source_rate, config.sample_rate.0)));
    let stream = match supported.sample_format() {
        SampleFormat::F32 => stream::<f32>(&device, &config, &queue),
        SampleFormat::I16 => stream::<i16>(&device, &config, &queue),
        SampleFormat::U16 => stream::<u16>(&device, &config, &queue),
        SampleFormat::I32 => stream::<i32>(&device, &config, &queue),
        _ => None,
    }?;
    stream.play().ok()?;
    Some(Box::new(DeviceOutput {
        queue,
        _stream: stream,
    }))
}

fn stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    queue: &Arc<Mutex<Queue>>,
) -> Option<cpal::Stream> {
    let queue = Arc::clone(queue);
    let channels = usize::from(config.channels);
    device
        .build_output_stream(
            config,
            move |out: &mut [T], _| {
                out.fill(T::from_sample(0.0));
                let Ok(mut queue) = queue.try_lock() else {
                    return;
                };
                for frame in out.chunks_exact_mut(channels) {
                    let [l, r] = queue.next_sample();
                    if channels == 1 {
                        frame[0] = T::from_sample(f32::midpoint(l, r));
                    } else {
                        frame[0] = T::from_sample(l);
                        frame[1] = T::from_sample(r);
                    }
                }
            },
            |error| eprintln!("audio output: {error}"),
            None,
        )
        .ok()
}

#[cfg(test)]
mod tests {
    use super::Queue;

    #[test]
    #[allow(clippy::float_cmp)]
    fn output_resamples_interleaved_stereo_with_bounded_latency_and_silent_underrun() {
        let mut q = Queue::new(24_000, 48_000);
        q.extend(&[0.0, 1.0, 1.0, 0.0]);
        q.gain = 0.5;
        assert_eq!(q.next_sample(), [0.0, 0.5]);
        assert_eq!(q.next_sample(), [0.25, 0.25]);
        assert_eq!(q.next_sample(), [0.5, 0.0]);
        assert_eq!(q.next_sample(), [0.5, 0.0]);
        assert_eq!(q.next_sample(), [0.0, 0.0]);
        q.extend(&vec![0.75; 48_000]);
        assert_eq!(q.frames.len(), 6000);
    }
}
