//! Canonical image decode is independent of transport, layout and input.
//! One process-local slot bounds both active and completed-but-unapplied
//! decoded images; legal individual images can be large (up to 512 MiB).
//! Coalesce at most 16 proven-small raster responses; a larger/unknown
//! response closes the group, so at most one full-size image is admitted.
use render_browser::images::{ImageFetch, PreparedImageResult, prepare_image_result};
use render_browser::pipeline::PreparedResources;
use render_core::image::ImageLimits;
use render_net::{CompletionWake, FetchError, FetchResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};

struct Slot {
    busy: Arc<AtomicBool>,
    wake: CompletionWake,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
        self.wake.notify();
    }
}

pub(super) const MAX_GROUP: usize = 16;

/// Bounded header inspection is a scheduling hint only, never a decision
/// to accept a response. The full canonical decoder still verifies MIME,
/// actual dimensions and all limits. Stop after any unproved image.
pub(super) fn coalescible_response(result: &FetchResult) -> bool {
    let Ok(response) = result else {
        return true;
    };
    if response.body.len() > 64 * 1024 {
        return false;
    }
    // Only PNG has one mandatory fixed-position IHDR before the pixels.
    // Reading it is constant-time and cannot inflate metadata or start a
    // decoder on the input thread. Other formats close the group.
    let bytes = &response.body;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.get(8..16) != Some(b"\0\0\0\x0dIHDR") {
        return false;
    }
    let Some((width, height)) = bytes.get(16..24).map(|size| {
        (
            u32::from_be_bytes(size[..4].try_into().expect("four bytes")),
            u32::from_be_bytes(size[4..].try_into().expect("four bytes")),
        )
    }) else {
        return false;
    };
    width > 0 && height > 0 && width <= 512 && height <= 512
}

struct Job {
    inputs: Vec<(ImageFetch, FetchResult)>,
    prepared: PreparedResources,
    reply: mpsc::Sender<Decoded>,
    cancelled: Arc<AtomicBool>,
    slot: Slot,
}

pub(super) struct Decoded {
    pub(super) results: Vec<PreparedImageResult>,
    // Remain charged until the event loop consumes (or drops) these pixels.
    _slot: Slot,
}

pub(crate) struct DecodeReply {
    receiver: Receiver<Decoded>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for DecodeReply {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl DecodeReply {
    pub(super) fn try_recv(&self) -> Result<Decoded, TryRecvError> {
        self.receiver.try_recv()
    }
}

pub(crate) struct ImageDecoder {
    sender: Option<SyncSender<Job>>,
    busy: Arc<AtomicBool>,
    wake: CompletionWake,
    #[cfg(test)]
    gate: Option<(mpsc::Sender<()>, Receiver<()>)>,
}

impl ImageDecoder {
    pub(crate) fn new(wake: CompletionWake) -> Self {
        Self {
            sender: None,
            busy: Arc::new(AtomicBool::new(false)),
            wake,
            #[cfg(test)]
            gate: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_gate(
        wake: CompletionWake,
        started: mpsc::Sender<()>,
        release: Receiver<()>,
    ) -> Self {
        let mut decoder = Self::new(wake);
        decoder.gate = Some((started, release));
        decoder
    }

    pub(super) fn available(&self) -> bool {
        !self.busy.load(Ordering::Acquire)
    }

    fn start(
        wake: CompletionWake,
        #[cfg(test)] gate: Option<(mpsc::Sender<()>, Receiver<()>)>,
    ) -> Option<SyncSender<Job>> {
        let (sender, jobs) = mpsc::sync_channel::<Job>(1);
        std::thread::Builder::new()
            .name("canonical-image-decoder".to_owned())
            .spawn(move || {
                #[cfg(test)]
                let mut gate = gate;
                for Job {
                    inputs,
                    prepared,
                    reply,
                    cancelled,
                    slot,
                } in jobs
                {
                    #[cfg(test)]
                    if let Some((started, release)) = gate.take() {
                        let _ = started.send(());
                        let _ = release.recv_timeout(std::time::Duration::from_secs(10));
                    }
                    if cancelled.load(Ordering::Acquire) {
                        continue;
                    }
                    let mut results = Vec::with_capacity(inputs.len());
                    for (resource, result) in inputs {
                        if cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        let trace = std::env::var_os("RENDER_IMAGE_DECODE_TRACE").is_some();
                        let began = std::time::Instant::now();
                        if trace {
                            eprintln!(
                                "render-browser image-decode-start worker bytes={}",
                                result.as_ref().map_or(0, |r| r.body.len())
                            );
                        }
                        let fallback = resource.clone();
                        let decoded =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                prepare_image_result(
                                    resource,
                                    result,
                                    ImageLimits::default(),
                                    &prepared,
                                )
                            }))
                            .unwrap_or_else(|_| {
                                prepare_image_result(
                                    fallback,
                                    Err(FetchError::WorkerStopped),
                                    ImageLimits::default(),
                                    &prepared,
                                )
                            });
                        if trace {
                            eprintln!(
                                "render-browser image-decode-end worker elapsed_us={}",
                                began.elapsed().as_micros()
                            );
                        }
                        results.push(decoded);
                    }
                    if !cancelled.load(Ordering::Acquire) {
                        let _ = reply.send(Decoded {
                            results,
                            _slot: slot,
                        });
                    }
                    wake.notify();
                }
            })
            .ok()?;
        Some(sender)
    }

    pub(super) fn submit(
        &mut self,
        inputs: Vec<(ImageFetch, FetchResult)>,
        prepared: PreparedResources,
    ) -> DecodeReply {
        assert!(self.available(), "admission only while decode slot is free");
        self.busy.store(true, Ordering::Release);
        let (reply, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let slot = Slot {
            busy: Arc::clone(&self.busy),
            wake: self.wake.clone(),
        };
        if self.sender.is_none() {
            self.sender = Self::start(
                self.wake.clone(),
                #[cfg(test)]
                self.gate.take(),
            );
        }
        let job = Job {
            inputs,
            prepared,
            reply,
            cancelled: Arc::clone(&cancelled),
            slot,
        };
        let failed = if let Some(sender) = &self.sender {
            sender.try_send(job).err().map(|error| match error {
                TrySendError::Full(job) | TrySendError::Disconnected(job) => job,
            })
        } else {
            Some(job)
        };
        if let Some(job) = failed {
            self.sender = None;
            // Thread startup/disconnection must not decode on the UI or
            // leave document load pending forever.
            let results = job
                .inputs
                .into_iter()
                .map(|(resource, _response)| {
                    prepare_image_result(
                        resource,
                        Err(FetchError::WorkerStopped),
                        ImageLimits::default(),
                        &job.prepared,
                    )
                })
                .collect();
            let _ = job.reply.send(Decoded {
                results,
                _slot: job.slot,
            });
            self.wake.notify();
        }
        DecodeReply {
            receiver,
            cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_browser::images::{apply_prepared_image_result, plan_images};
    use render_core::document::Document;
    use render_core::image::ImageResources;
    use render_net::{CancelToken, FetchConfig, HttpTransport, Url};
    use std::time::Duration;

    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR4nGPcwqXBwMDAxMDAwMDAAAALfgDqOflJPQAAAABJRU5ErkJggg==";

    #[test]
    fn cancelled_job_retains_slot_until_worker_stops_and_next_job_is_exact() {
        let document = Document::parse(&format!("<img src='{PNG}'>"));
        let plan = plan_images(
            &document,
            &Url::parse("https://decode.test/page").unwrap(),
            ImageLimits::default(),
        );
        let resource = plan.resources[0].clone();
        let response = HttpTransport::new(FetchConfig::default())
            .fetch(&resource.request, &CancelToken::default());
        assert!(coalescible_response(&response));
        let (entered, started) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let (event, events) = mpsc::channel();
        let wake = CompletionWake::new(move || {
            let _ = event.send(());
        });
        let mut decoder = ImageDecoder::with_test_gate(wake.clone(), entered, proceed);
        let reply = decoder.submit(
            vec![(resource.clone(), response.clone())],
            PreparedResources::default(),
        );
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!decoder.available());
        // Closing or navigating the owning page drops only its receiver.
        drop(reply);
        assert!(!decoder.available(), "running work retains its capacity");
        release.send(()).unwrap();
        events.recv_timeout(Duration::from_secs(5)).unwrap();
        wake.begin_drain();
        assert!(decoder.available());
        let reply = decoder.submit(vec![(resource, response)], PreparedResources::default());
        events.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let completion = reply.try_recv().expect("published before wake");
            assert!(
                !decoder.available(),
                "unapplied pixels retain their capacity"
            );
            let mut images = ImageResources::default();
            let result = apply_prepared_image_result(
                &document,
                &plan,
                completion.results.into_iter().next().unwrap(),
                &mut images,
                ImageLimits::default(),
            );
            assert_eq!(result.loaded.len(), 1);
            assert_eq!(result.diagnostics, []);
            let image = images.get(result.loaded[0].resource_id).unwrap();
            assert_eq!(image.intrinsic_size(), (2, 2));
            assert_eq!(
                image.pixel(0, 0),
                Some(render_core::paint::Color::rgb(180, 10, 40))
            );
        }
        assert!(decoder.available());
    }
}
