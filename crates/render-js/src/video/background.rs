//! Bounded realtime native AVC work queue. The page owns the parser, PTS
//! permutation and presentation clock; only compressed access units and
//! immutable decoded pictures cross this boundary. Never wait on the UI
//! thread for a result, queue slot, cancellation, or thread join.

use super::VideoDecoderConfig;
use super::av1_ipc::{AV1_PROCESS_BYTES, AV1_REPLY_PICTURES, Av1Client};
use super::avc::{AvcDecoderConfig, MAX_ACCESS_UNIT_BYTES, avcc_sample_to_annex_b};
use super::decoder::NativeDecodeBudget;
use super::webm::{WebmSample, WebmTrack};
use super::{DecodedPicture, SoftwareDecoder, VideoDecoder, VideoError, VideoSample};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel},
};
use std::thread;

const MAX_JOBS: usize = 4;
const MAX_JOB_BYTES: usize = MAX_ACCESS_UNIT_BYTES;
const MAX_INFLIGHT_BYTES: usize = 32 * 1024 * 1024;
// At most one access unit is actively converted and parsed per worker. Charge
// the bounded Annex-B and RBSP scratch, the checked config clone and small NAL
// metadata in addition to the input/result/decoder-picture reservations.
const MAX_WORKER_SCRATCH_BYTES: usize = 18 * 1024 * 1024;
const MAX_WORKERS: usize = 4;
const MAX_WORKER_BYTES: usize = 512 * 1024 * 1024;
static WORKERS: WorkerPool = WorkerPool::new(MAX_WORKERS, MAX_WORKER_BYTES);

/// Short, nonblocking atomic reservation. Every live worker owns both a slot
/// and its charged byte tier until actual thread exit; cancellation never
/// returns memory credit early while the decoder is still running.
struct WorkerPool {
    slots: AtomicUsize,
    bytes: AtomicUsize,
    max_slots: usize,
    max_bytes: usize,
}
impl WorkerPool {
    const fn new(max_slots: usize, max_bytes: usize) -> Self {
        Self {
            slots: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            max_slots,
            max_bytes,
        }
    }
    fn acquire(&self, bytes: usize) -> Result<WorkerPermit<'_>, VideoError> {
        if !reserve_atomic(&self.slots, 1, self.max_slots) {
            return Err(VideoError::Decode(
                "native video worker limit reached".into(),
            ));
        }
        if !reserve_atomic(&self.bytes, bytes, self.max_bytes) {
            self.slots.fetch_sub(1, Ordering::AcqRel);
            return Err(VideoError::Decode(
                "native video worker memory budget reached".into(),
            ));
        }
        Ok(WorkerPermit { pool: self, bytes })
    }
}
// Explicit compare-exchange loop preserves workspace Rust 1.88 MSRV while
// avoiding the atomic fetch_update deprecation in Rust 1.101.
fn reserve_atomic(counter: &AtomicUsize, amount: usize, limit: usize) -> bool {
    let mut used = counter.load(Ordering::Acquire);
    loop {
        let Some(next) = used.checked_add(amount).filter(|next| *next <= limit) else {
            return false;
        };
        match counter.compare_exchange_weak(used, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => used = actual,
        }
    }
}
struct WorkerPermit<'a> {
    pool: &'a WorkerPool,
    bytes: usize,
}
impl Drop for WorkerPermit<'_> {
    fn drop(&mut self) {
        self.pool.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
        self.pool.slots.fetch_sub(1, Ordering::AcqRel);
    }
}

// AV1 owns a hard-capped separate decoder process; charge its full virtual
// cap plus every potentially outstanding result picture and retained input.
fn av1_result_bytes(track: &WebmTrack) -> Result<usize, VideoError> {
    let count = track
        .width
        .checked_mul(track.height)
        .filter(|n| *n <= 4096 * 2160)
        .ok_or_else(|| VideoError::Decode("AV1 pixel budget exceeded".into()))?;
    if track.width == 0
        || track.height == 0
        || track.width > 4096
        || track.height > 4096
        || !track.width.is_multiple_of(2)
        || !track.height.is_multiple_of(2)
    {
        return Err(VideoError::Decode("AV1 invalid frame shape".into()));
    }
    let count =
        usize::try_from(count).map_err(|_| VideoError::Decode("AV1 frame size overflow".into()))?;
    count
        .checked_add(count / 2)
        .ok_or_else(|| VideoError::Decode("AV1 result size overflow".into()))
}
fn av1_reservation(result_bytes: usize) -> Result<usize, VideoError> {
    result_bytes
        .checked_mul(MAX_JOBS)
        .and_then(|n| n.checked_mul(AV1_REPLY_PICTURES))
        .and_then(|n| n.checked_add(AV1_PROCESS_BYTES))
        .and_then(|n| n.checked_add(MAX_INFLIGHT_BYTES))
        .and_then(|n| n.checked_add(MAX_WORKER_SCRATCH_BYTES))
        .ok_or_else(|| VideoError::Decode("AV1 worker reservation overflow".into()))
}

fn reservation(budget: NativeDecodeBudget) -> Result<usize, VideoError> {
    budget
        .result_bytes
        .checked_mul(MAX_JOBS)
        .and_then(|n| n.checked_add(budget.picture_bytes))
        .and_then(|n| n.checked_add(MAX_INFLIGHT_BYTES))
        .and_then(|n| n.checked_add(MAX_WORKER_SCRATCH_BYTES))
        .ok_or_else(|| VideoError::Decode("native AVC worker reservation overflow".into()))
}

enum JobKind {
    Sample {
        sample: VideoSample,
        bytes: Vec<u8>,
        webm_timing: Option<WebmSample>,
    },
    Flush,
}
struct Job {
    generation: u64,
    kind: JobKind,
}
impl Job {
    fn bytes(&self) -> usize {
        match &self.kind {
            JobKind::Sample { bytes, .. } => bytes.len(),
            JobKind::Flush => 0,
        }
    }
}
struct Reply {
    generation: u64,
    input_bytes: usize,
    picture: Result<Vec<DecodedPicture>, VideoError>,
}
#[derive(Default)]
struct Control {
    generation: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
}

pub(super) struct DecodeWorker {
    tx: SyncSender<Job>,
    rx: Receiver<Reply>,
    control: Arc<Control>,
    generation: u64,
    inflight: usize,
    inflight_bytes: usize,
}

impl DecodeWorker {
    pub(super) fn spawn(config: AvcDecoderConfig) -> Result<Self, VideoError> {
        let budget = NativeDecodeBudget::from_config(&config)?;
        let permit = WORKERS.acquire(reservation(budget)?)?;
        let (tx, commands) = sync_channel::<Job>(MAX_JOBS);
        let (results, rx) = sync_channel::<Reply>(MAX_JOBS);
        let control = Arc::new(Control::default());
        let worker_control = Arc::clone(&control);
        thread::Builder::new()
            .name("render-avc-decode".into())
            .spawn(move || {
                let _permit = permit;
                work(&config, budget, &commands, &results, &worker_control);
            })
            .map_err(|error| VideoError::Decode(format!("start AVC worker: {error}")))?;
        Ok(Self {
            tx,
            rx,
            control,
            generation: 0,
            inflight: 0,
            inflight_bytes: 0,
        })
    }

    pub(super) fn try_spawn_av1(config: WebmTrack) -> Result<Option<Self>, VideoError> {
        let result_bytes = av1_result_bytes(&config)?;
        let needed = av1_reservation(result_bytes)?;
        if needed > MAX_WORKER_BYTES {
            return Err(VideoError::Decode(
                "AV1 worker exceeds process-wide budget".into(),
            ));
        }
        // An EOS/seek can start a new pipeline while the previous process is
        // reaping. Preserve actual lifetime credit and report transient busy
        // distinctly instead of releasing early or failing the seek.
        let Ok(permit) = WORKERS.acquire(needed) else {
            return Ok(None);
        };
        let (tx, commands) = sync_channel::<Job>(MAX_JOBS);
        let (results, rx) = sync_channel::<Reply>(MAX_JOBS);
        let control = Arc::new(Control::default());
        let worker_control = Arc::clone(&control);
        thread::Builder::new()
            .name("render-av1-decode".into())
            .spawn(move || {
                let _permit = permit;
                work_av1(&config, result_bytes, &commands, &results, &worker_control);
            })
            .map_err(|error| VideoError::Decode(format!("start AV1 worker: {error}")))?;
        Ok(Some(Self {
            tx,
            rx,
            control,
            generation: 0,
            inflight: 0,
            inflight_bytes: 0,
        }))
    }

    pub(super) fn has_inflight(&self) -> bool {
        self.inflight != 0
    }

    pub(super) fn has_room(&self, bytes: usize) -> bool {
        bytes <= MAX_JOB_BYTES
            && self.inflight < MAX_JOBS
            && self
                .inflight_bytes
                .checked_add(bytes)
                .is_some_and(|n| n <= MAX_INFLIGHT_BYTES)
    }

    pub(super) fn enqueue_sample(
        &mut self,
        sample: VideoSample,
        bytes: &[u8],
        webm_timing: Option<WebmSample>,
    ) -> Result<bool, VideoError> {
        if bytes.len() > MAX_JOB_BYTES {
            return Err(VideoError::Decode(
                "AVC sample exceeds native worker byte bound".into(),
            ));
        }
        if !self.has_room(bytes.len()) {
            return Ok(false);
        }
        self.enqueue(JobKind::Sample {
            sample,
            bytes: bytes.to_vec(),
            webm_timing,
        })
    }

    pub(super) fn enqueue_flush(&mut self) -> Result<bool, VideoError> {
        if !self.has_room(0) {
            return Ok(false);
        }
        self.enqueue(JobKind::Flush)
    }

    fn enqueue(&mut self, kind: JobKind) -> Result<bool, VideoError> {
        let job = Job {
            generation: self.generation,
            kind,
        };
        let bytes = job.bytes();
        match self.tx.try_send(job) {
            Ok(()) => {
                self.inflight += 1;
                self.inflight_bytes += bytes;
                Ok(true)
            }
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Disconnected(_)) => {
                Err(VideoError::Decode("native AVC worker disconnected".into()))
            }
        }
    }

    /// Drain at most one reply. Old generations still release queue credits,
    /// but their pictures/errors must never change the new seek's timeline.
    pub(super) fn poll(&mut self) -> Result<WorkerPoll, VideoError> {
        match self.rx.try_recv() {
            Ok(reply) => {
                self.inflight = self.inflight.saturating_sub(1);
                self.inflight_bytes = self.inflight_bytes.saturating_sub(reply.input_bytes);
                if reply.generation != self.generation {
                    return Ok(WorkerPoll::Stale);
                }
                Ok(WorkerPoll::Pictures(reply.picture?))
            }
            Err(TryRecvError::Empty) => Ok(WorkerPoll::Pending),
            Err(TryRecvError::Disconnected) => {
                Err(VideoError::Decode("native AVC worker disconnected".into()))
            }
        }
    }

    pub(super) fn reset(&mut self) {
        // In-flight jobs remain credited until their replies arrive. The worker
        // skips queued stale jobs and resets its codec on the first new job.
        self.generation = self.generation.wrapping_add(1);
        self.control
            .generation
            .store(self.generation, Ordering::Release);
    }
}

impl Drop for DecodeWorker {
    fn drop(&mut self) {
        // Dropping both bounded channels releases a blocked worker. It owns
        // no DOM/page state and observes cancellation between bounded jobs.
        self.control.cancelled.store(true, Ordering::Release);
    }
}

pub(super) enum WorkerPoll {
    Pending,
    Stale,
    Pictures(Vec<DecodedPicture>),
}

fn work(
    config: &AvcDecoderConfig,
    budget: NativeDecodeBudget,
    commands: &Receiver<Job>,
    results: &SyncSender<Reply>,
    control: &Control,
) {
    let mut decoder = SoftwareDecoder::native_planar(budget);
    let mut generation = None;
    let mut error: Option<VideoError> = None;
    let parameter_sets: Vec<&[u8]> = config
        .sequence_parameters
        .iter()
        .chain(config.picture_parameters.iter())
        .map(Vec::as_slice)
        .collect();
    while let Ok(job) = commands.recv() {
        if control.cancelled.load(Ordering::Acquire) {
            break;
        }
        let input_bytes = job.bytes();
        let picture = if job.generation != control.generation.load(Ordering::Acquire) {
            // Return only queue credit; the page discards this generation.
            Ok(Vec::new())
        } else {
            if generation != Some(job.generation) {
                generation = Some(job.generation);
                error = decoder.configure(config).err();
            }
            if let Some(previous) = &error {
                Err(previous.clone())
            } else {
                let pictures = match job.kind {
                    JobKind::Sample { sample, bytes, .. } => {
                        avcc_sample_to_annex_b(&bytes, config.nal_length_size, &parameter_sets)
                            .and_then(|access_unit| decoder.decode(&access_unit, sample))
                    }
                    JobKind::Flush => decoder.flush(),
                };
                let pictures =
                    pictures.and_then(|pictures| check_result_bound(pictures, budget.result_bytes));
                if let Err(failure) = &pictures {
                    error = Some(failure.clone());
                }
                pictures
            }
        };
        if control.cancelled.load(Ordering::Acquire) {
            break;
        }
        if results
            .send(Reply {
                generation: job.generation,
                input_bytes,
                picture,
            })
            .is_err()
        {
            break;
        }
    }
}

fn work_av1(
    config: &WebmTrack,
    result_bytes: usize,
    commands: &Receiver<Job>,
    results: &SyncSender<Reply>,
    control: &Control,
) {
    let mut decoder: Option<Av1Client> = None;
    let mut generation = None;
    let mut error: Option<VideoError> = None;
    while let Ok(job) = commands.recv() {
        if control.cancelled.load(Ordering::Acquire) {
            break;
        }
        let input_bytes = job.bytes();
        let picture = if job.generation != control.generation.load(Ordering::Acquire) {
            Ok(Vec::new())
        } else {
            if generation != Some(job.generation) {
                // A generation change kills/reaps the previous bounded process
                // before opening another. Watchdog also kills stale IPC.
                decoder = None;
                generation = Some(job.generation);
                match Av1Client::spawn(
                    config,
                    job.generation,
                    Arc::clone(&control.cancelled),
                    Arc::clone(&control.generation),
                ) {
                    Ok(client) => {
                        decoder = Some(client);
                        error = None;
                    }
                    Err(failure) => error = Some(failure),
                }
            }
            if let Some(previous) = &error {
                Err(previous.clone())
            } else if let Some(client) = &mut decoder {
                let pictures = match job.kind {
                    JobKind::Sample {
                        sample,
                        bytes,
                        webm_timing: Some(timing),
                    } => client.decode(sample, timing, &bytes),
                    JobKind::Sample { .. } => Err(VideoError::Decode(
                        "AV1 packet lacks exact WebM timing".into(),
                    )),
                    JobKind::Flush => client.flush(),
                };
                let pictures =
                    pictures.and_then(|pictures| check_av1_result_bound(pictures, result_bytes));
                if let Err(failure) = &pictures {
                    error = Some(failure.clone());
                }
                pictures
            } else {
                Err(VideoError::DecoderUnavailable)
            }
        };
        if control.cancelled.load(Ordering::Acquire) {
            break;
        }
        if results
            .send(Reply {
                generation: job.generation,
                input_bytes,
                picture,
            })
            .is_err()
        {
            break;
        }
    }
}

fn check_av1_result_bound(
    pictures: Vec<DecodedPicture>,
    limit: usize,
) -> Result<Vec<DecodedPicture>, VideoError> {
    if pictures.len() > AV1_REPLY_PICTURES
        || pictures.iter().any(|p| p.data.decoded_bytes() > limit)
    {
        return Err(VideoError::Decode(
            "AV1 reply exceeds picture/byte budget".into(),
        ));
    }
    Ok(pictures)
}

fn check_result_bound(
    pictures: Vec<DecodedPicture>,
    limit: usize,
) -> Result<Vec<DecodedPicture>, VideoError> {
    if pictures.len() > 1
        || pictures
            .iter()
            .any(|picture| picture.data.decoded_bytes() > limit)
    {
        return Err(VideoError::Decode(
            "native AVC result exceeds one-picture/byte bound".into(),
        ));
    }
    Ok(pictures)
}

/// Keep pending compute distinct from actual byte starvation or EOS.
pub(super) enum FramePoll {
    Frame(super::VideoFrame),
    Pending,
    Starved,
    Exhausted,
}

impl super::VideoPipeline {
    /// Native MSE initializes the background backend before any picture is
    /// decoded. Deterministic virtual-time users retain the synchronous API.
    pub(crate) fn enable_background_decode(&mut self) -> Result<(), VideoError> {
        if self.background_enabled {
            return Ok(());
        }
        if self.next_sample != 0
            || !self.pending_pictures.is_empty()
            || !self.queue.frames.is_empty()
        {
            return Err(VideoError::Decode(
                "background AVC must start before first sample".into(),
            ));
        }
        match &self.track.config {
            VideoDecoderConfig::Avc(config) => {
                NativeDecodeBudget::from_config(config)?;
            }
            VideoDecoderConfig::Av1(config) => {
                if !super::av1_ipc::enabled()
                    || std::env::var_os("RENDER_VIDEO_PACKED_SOURCE").is_some()
                {
                    return Err(VideoError::UnsupportedCodec(
                        "bounded native AV1 worker unavailable".into(),
                    ));
                }
                let bytes = av1_reservation(av1_result_bytes(config)?)?;
                if bytes > MAX_WORKER_BYTES {
                    return Err(VideoError::Decode(
                        "AV1 worker exceeds process-wide budget".into(),
                    ));
                }
            }
        }
        self.background_enabled = true;
        Ok(())
    }

    pub(crate) const fn uses_background_decode(&self) -> bool {
        self.background_enabled
    }

    pub(crate) fn abort_background_decode(&mut self) {
        if self.background_enabled {
            self.background = None;
            self.presentation.mark_failed();
        }
    }

    pub(super) fn poll_presentation_frame(&mut self) -> Result<FramePoll, VideoError> {
        if !self.background_enabled {
            return Ok(match self.decode_next_frame()? {
                Some(frame) => FramePoll::Frame(frame),
                None if self.is_fragmented_open() || self.progressive_starved() => {
                    FramePoll::Starved
                }
                None => FramePoll::Exhausted,
            });
        }
        if self
            .fragmented
            .as_ref()
            .is_some_and(super::FragmentedVideoParser::is_failed)
        {
            return Err(VideoError::Container(
                "fragmented media parser is failed".into(),
            ));
        }
        if self.background.is_none() {
            if self
                .presentation_order
                .get(self.next_presentation)
                .is_none()
            {
                return if self.is_fragmented_open() {
                    Ok(FramePoll::Starved)
                } else {
                    Ok(FramePoll::Exhausted)
                };
            }
            self.background = match &self.track.config {
                VideoDecoderConfig::Avc(config) => Some(DecodeWorker::spawn(config.clone())?),
                VideoDecoderConfig::Av1(config) => DecodeWorker::try_spawn_av1(config.clone())?,
            };
            if self.background.is_none() {
                let started = self
                    .background_wait_started
                    .get_or_insert_with(std::time::Instant::now);
                if started.elapsed() >= std::time::Duration::from_secs(2) {
                    return Err(VideoError::Decode(
                        "native AV1 worker capacity unavailable".into(),
                    ));
                }
                return Ok(FramePoll::Pending);
            }
            self.background_wait_started = None;
        }
        // Take only as many replies as needed to get the next PTS. A worker can
        // run ahead by at most MAX_JOBS, then naturally waits for queue credit.
        for _ in 0..MAX_JOBS {
            if self
                .presentation_order
                .get(self.next_presentation)
                .is_some_and(|expected| self.pending_pictures.contains_key(expected))
            {
                break;
            }
            match self.background.as_mut().expect("background mode").poll()? {
                WorkerPoll::Pending => break,
                WorkerPoll::Stale => {}
                WorkerPoll::Pictures(pictures) => {
                    self.background_samples_without_picture += 1;
                    self.store_pictures(pictures)?;
                    if self.background_samples_without_picture > 64 {
                        return Err(VideoError::Decode(
                            "native AVC output stalled for 64 samples".into(),
                        ));
                    }
                }
            }
        }
        if let Some(&expected) = self.presentation_order.get(self.next_presentation) {
            if let Some(frame) = self.pending_pictures.remove(&expected) {
                self.next_presentation += 1;
                self.background_samples_without_picture = 0;
                self.fill_background_queue()?;
                return Ok(FramePoll::Frame(frame));
            }
        } else {
            if !self.pending_pictures.is_empty() {
                return Err(VideoError::Decode(
                    "native AVC emitted unexpected extra pictures".into(),
                ));
            }
            if self
                .background
                .as_ref()
                .expect("background mode")
                .has_inflight()
            {
                return Ok(FramePoll::Pending);
            }
            if !self.is_fragmented_open()
                && !self.flushed
                && matches!(self.track.config, VideoDecoderConfig::Av1(_))
            {
                // AV1 requires the explicit decoder drain acknowledgement,
                // even when every expected sample has already presented
                // before endOfStream. Keep its process reservation until
                // that reply reaches this generation and is validated.
                self.fill_background_queue()?;
                return Ok(FramePoll::Pending);
            }
            return if self.is_fragmented_open() {
                Ok(FramePoll::Starved)
            } else {
                // The codec is drained. Release its worker permit; a future
                // out-of-history seek lazily restarts at its sync sample.
                self.background = None;
                Ok(FramePoll::Exhausted)
            };
        }
        self.fill_background_queue()?;
        if self
            .background
            .as_ref()
            .expect("background mode")
            .has_inflight()
        {
            return Ok(FramePoll::Pending);
        }
        if self.progressive_starved() {
            return Ok(FramePoll::Starved);
        }
        if self.next_sample >= self.track.samples.len() {
            if self.is_fragmented_open() {
                return Ok(FramePoll::Starved);
            }
            if self.flushed {
                return Err(VideoError::Decode(
                    "native AVC did not produce every sample".into(),
                ));
            }
        }
        Ok(FramePoll::Pending)
    }

    fn fill_background_queue(&mut self) -> Result<(), VideoError> {
        for _ in 0..MAX_JOBS {
            if self.next_sample >= self.track.samples.len() {
                if !self.is_fragmented_open()
                    && !self.flushed
                    && (self.next_presentation < self.presentation_order.len()
                        || matches!(self.track.config, VideoDecoderConfig::Av1(_)))
                    && self
                        .background
                        .as_mut()
                        .expect("background mode")
                        .enqueue_flush()?
                {
                    self.flushed = true;
                }
                break;
            }
            let sample = self.track.samples[self.next_sample];
            if self.progressive_starved() {
                break;
            }
            let base = self.progressive.as_ref().map_or(0, |window| window.start);
            let start = usize::try_from(sample.offset - base).map_err(|_| {
                VideoError::Container("sample offset exceeds addressable bytes".into())
            })?;
            let container = self.fragmented.as_ref().map_or(
                self.container.as_slice(),
                super::FragmentedVideoParser::bytes,
            );
            let end = start
                .checked_add(usize::try_from(sample.size).unwrap_or(usize::MAX))
                .filter(|end| *end <= container.len())
                .ok_or_else(|| {
                    VideoError::Container("sample range overruns native AVC container".into())
                })?;
            let timing = self
                .fragmented
                .as_ref()
                .and_then(|parser| parser.exact_webm_sample(sample.index));
            if !self
                .background
                .as_mut()
                .expect("background mode")
                .enqueue_sample(sample, &container[start..end], timing)?
            {
                break;
            }
            self.next_sample += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{VideoFrame, VideoPipeline};
    use std::time::{Duration, Instant};

    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/fragmented-avc-silent.mp4");
    // Tests contend on the actual process-wide worker budget. Keep these
    // specific worker lifecycle scenarios deterministic even in a parallel suite.
    static TEST_WORKERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn worker_pool_reserves_bytes_and_slots_atomically_with_rollback_and_release() {
        let pool = WorkerPool::new(4, 100);
        let first = pool.acquire(60).unwrap();
        let second = pool.acquire(40).unwrap();
        assert!(pool.acquire(1).is_err());
        assert_eq!(pool.slots.load(Ordering::Acquire), 2);
        assert_eq!(pool.bytes.load(Ordering::Acquire), 100);
        drop(first);
        let third = pool.acquire(60).unwrap();
        assert_eq!(pool.bytes.load(Ordering::Acquire), 100);
        drop(second);
        drop(third);
        assert_eq!(pool.slots.load(Ordering::Acquire), 0);
        assert_eq!(pool.bytes.load(Ordering::Acquire), 0);
        let slots = WorkerPool::new(1, 100);
        let one = slots.acquire(1).unwrap();
        assert!(slots.acquire(1).is_err());
        drop(one);
        assert_eq!(slots.bytes.load(Ordering::Acquire), 0);
        let overflow = WorkerPool::new(4, usize::MAX);
        let all = overflow.acquire(usize::MAX).unwrap();
        assert!(overflow.acquire(1).is_err());
        assert_eq!(overflow.slots.load(Ordering::Acquire), 1);
        drop(all);
    }

    #[test]
    fn reservation_is_held_until_worker_thread_exit_and_not_overcommitted_under_race() {
        let pool = WorkerPool::new(4, 100);
        std::thread::scope(|scope| {
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (finish_tx, finish_rx) = std::sync::mpsc::channel();
            let pool_ref = &pool;
            let thread = scope.spawn(move || {
                let permit = pool_ref.acquire(60).unwrap();
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                drop(permit);
            });
            started_rx.recv().unwrap();
            assert_eq!(pool.bytes.load(Ordering::Acquire), 60);
            assert!(pool.acquire(50).is_err(), "live thread retains reservation");
            assert_eq!(pool.slots.load(Ordering::Acquire), 1);
            finish_tx.send(()).unwrap();
            thread.join().unwrap();
        });
        assert_eq!(pool.bytes.load(Ordering::Acquire), 0);
        assert_eq!(pool.slots.load(Ordering::Acquire), 0);
        let simultaneous = std::sync::Barrier::new(4);
        let successes = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let permit = pool.acquire(40);
                    if permit.is_ok() {
                        successes.fetch_add(1, Ordering::AcqRel);
                    }
                    simultaneous.wait();
                    // All attempts completed while successful permits remain live.
                    assert_eq!(successes.load(Ordering::Acquire), 2);
                    assert!(pool.bytes.load(Ordering::Acquire) <= 100);
                    drop(permit);
                });
            }
        });
        assert_eq!(pool.bytes.load(Ordering::Acquire), 0);
        assert_eq!(pool.slots.load(Ordering::Acquire), 0);
    }

    #[test]
    #[ignore = "requires explicitly built sibling AV1 worker and native experimental opt-in"]
    fn actual_native_av1_worker_pipeline_exact_pixels_eos_and_seek_generation() {
        use sha2::{Digest, Sha256};
        const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/webm-av1-silent.webm");
        const HASHES: [&str; 4] = [
            "44f958d2effd4d7e16647a83848b3bc8d9f55ca47f6b1a1bbb662f62f0b5b729",
            "c73608f448e6c9d17721dc2952583798089e72102a73817e7e56c814567a7c12",
            "09fc1ed1c6565056fa8968efc5560d20f4ef903aaa9aaac0f6dbe167ad3677ea",
            "1584ebfb447b7b2e8fe80a33c793f69ca1638321088c7a68b926ebe52bcb39dc",
        ];
        assert!(super::super::av1_ipc::enabled());
        let mut parser = super::super::FragmentedVideoParser::webm();
        parser.append(FIXTURE).unwrap();
        let mut pipeline = VideoPipeline::from_stream_parser_mode(parser, true).unwrap();
        pipeline.finish_fragmented().unwrap();
        let collect = |pipeline: &mut VideoPipeline, start: usize| {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut index = start;
            loop {
                assert!(Instant::now() < deadline, "actual AV1 worker timed out");
                match pipeline.poll_presentation_frame().unwrap() {
                    FramePoll::Frame(frame) => {
                        assert_eq!(frame.timestamp, index as f64 * 0.25);
                        let super::super::FrameData::Planar420(planes) = frame.data else {
                            panic!("AV1 worker did not return planar data")
                        };
                        assert_eq!(planes.dimensions(), (64, 48));
                        let mut h = Sha256::new();
                        for plane in planes.plane_bytes() {
                            h.update(plane);
                        }
                        assert_eq!(format!("{:x}", h.finalize()), HASHES[index]);
                        index += 1;
                    }
                    FramePoll::Pending => std::thread::sleep(Duration::from_millis(1)),
                    FramePoll::Starved => panic!("ended AV1 stream starved"),
                    FramePoll::Exhausted => break,
                }
            }
            assert_eq!(index, HASHES.len());
            assert!(
                pipeline.flushed,
                "AV1 EOS requires actual worker drain acknowledgement"
            );
            assert!(
                pipeline.background.is_none(),
                "drained codec worker is released"
            );
        };
        collect(&mut pipeline, 0);
        println!("AV1 actual typed 4-picture EOS verified");
        pipeline.reset_decoder_to_sample(2);
        collect(&mut pipeline, 2);
        println!("AV1 actual typed 2-picture seek generation verified");
    }

    #[test]
    fn native_av1_process_and_two_picture_replies_fit_shared_worker_budget() {
        let track = WebmTrack {
            codec: super::super::webm::WebmCodec::Av1,
            number: 1,
            width: 4096,
            height: 2160,
            timecode_scale_ns: 1_000_000,
            default_duration_ns: Some(16_666_666),
            codec_private: Vec::new(),
        };
        let bytes = av1_result_bytes(&track).unwrap();
        assert_eq!(bytes, 4096 * 2160 * 3 / 2);
        let reservation = av1_reservation(bytes).unwrap();
        assert!(reservation <= MAX_WORKER_BYTES);
        let pool = WorkerPool::new(MAX_WORKERS, MAX_WORKER_BYTES);
        let first = pool.acquire(reservation).unwrap();
        assert!(pool.acquire(reservation).is_err());
        assert_eq!(pool.bytes.load(Ordering::Acquire), reservation);
        drop(first);
        assert_eq!(pool.bytes.load(Ordering::Acquire), 0);
    }

    #[test]
    fn low_planar_and_uhd_tiers_fit_the_global_budget_without_overcommit() {
        let init = include_bytes!("../../tests/fixtures/fragmented-avc-uhd-init.mp4");
        let mut parser = super::super::fragmented::FragmentedAvcParser::new();
        parser.append(init).unwrap();
        let high =
            NativeDecodeBudget::from_config(parser.track().unwrap().avc_config().unwrap()).unwrap();
        let empty = AvcDecoderConfig {
            sequence_parameters: Vec::new(),
            picture_parameters: Vec::new(),
            ..parser.track().unwrap().avc_config().unwrap().clone()
        };
        let low = NativeDecodeBudget::from_config(&empty).unwrap();
        let pool = WorkerPool::new(MAX_WORKERS, MAX_WORKER_BYTES);
        let mut low_permits = Vec::new();
        for _ in 0..MAX_WORKERS {
            low_permits.push(pool.acquire(reservation(low).unwrap()).unwrap());
        }
        assert!(pool.acquire(reservation(low).unwrap()).is_err());
        drop(low_permits);
        let a = pool.acquire(reservation(high).unwrap()).unwrap();
        let b = pool.acquire(reservation(high).unwrap()).unwrap();
        assert!(pool.acquire(reservation(high).unwrap()).is_err());
        assert!(pool.acquire(reservation(low).unwrap()).is_err());
        drop(a);
        drop(b);
        assert_eq!(pool.bytes.load(Ordering::Acquire), 0);
        assert_eq!(pool.slots.load(Ordering::Acquire), 0);
    }

    fn initial_end(bytes: &[u8]) -> usize {
        let mut at = 0;
        while at + 8 <= bytes.len() {
            let size = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            if &bytes[at + 4..at + 8] == b"moof" {
                return at;
            }
            assert!(size >= 8);
            at += size;
        }
        panic!("fixture contains fragments")
    }

    fn asynchronous_fixture() -> VideoPipeline {
        let end = initial_end(FIXTURE);
        let mut pipeline = VideoPipeline::open_fragmented(&FIXTURE[..end]).unwrap();
        pipeline.enable_background_decode().unwrap();
        assert!(matches!(
            pipeline.poll_presentation_frame().unwrap(),
            FramePoll::Starved
        ));
        assert!(
            pipeline.background.is_none(),
            "empty stream spawns no worker"
        );
        pipeline.append_fragmented(&FIXTURE[end..]).unwrap();
        pipeline.finish_fragmented().unwrap();
        pipeline
    }

    fn packed_readback(mut frame: VideoFrame) -> VideoFrame {
        let super::super::FrameData::Planar420(planes) = frame.data else {
            panic!("native worker must retain planar source, not packed pixels")
        };
        let (width, height) = planes.dimensions();
        frame.data = super::super::FrameData::Rgba {
            width,
            height,
            bytes: std::sync::Arc::new(planes.to_rgba()),
        };
        frame
    }

    fn collect_background(pipeline: &mut VideoPipeline) -> Vec<VideoFrame> {
        let mut frames = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "bounded worker must finish");
            match pipeline.poll_presentation_frame().unwrap() {
                FramePoll::Frame(frame) => frames.push(packed_readback(frame)),
                FramePoll::Exhausted => break,
                FramePoll::Pending => thread::sleep(Duration::from_millis(1)),
                FramePoll::Starved => panic!("finished fixture must not starve"),
            }
        }
        assert!(pipeline.background.is_none(), "EOS releases worker");
        frames
    }

    fn collect_sync(pipeline: &mut VideoPipeline) -> Vec<VideoFrame> {
        let mut frames = Vec::new();
        while let Some(frame) = pipeline.decode_next_frame().unwrap() {
            frames.push(frame);
        }
        frames
    }

    #[test]
    fn ranged_background_avc_resumes_after_starvation_and_matches_the_complete_file() {
        use crate::video::progressive::MediaRange;
        let _guard = TEST_WORKERS.lock().unwrap();
        let movie = include_bytes!("../../tests/fixtures/progressive-avc-silent.mp4");
        let mut synchronous = VideoPipeline::open(movie).unwrap();
        let count = synchronous.track().samples[1].offset as usize;
        let reference = collect_sync(&mut synchronous);
        let initial = MediaRange {
            start: 0,
            end: count as u64 - 1,
            total: movie.len() as u64,
        };
        let mut worker = VideoPipeline::open_progressive_range(
            movie[..count].to_vec(),
            initial,
            None,
            None,
            true,
        )
        .unwrap();
        worker.start_playback();
        let mut actual = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline);
            match worker.poll_presentation_frame().unwrap() {
                FramePoll::Frame(frame) => actual.push(packed_readback(frame)),
                FramePoll::Pending => thread::sleep(Duration::from_millis(1)),
                FramePoll::Exhausted => panic!("missing data cannot be EOS"),
                FramePoll::Starved => break,
            }
        }
        let request = worker.request_media_range().unwrap();
        assert_eq!(request.start, count as u64);
        worker
            .supply_media_range(request, movie[count..].to_vec(), None)
            .unwrap();
        actual.extend(collect_background(&mut worker));
        assert_eq!(actual, reference);
    }

    #[test]
    fn background_pixels_and_b_frame_pts_are_exactly_synchronous() {
        let _guard = TEST_WORKERS.lock().unwrap();
        let mut background = asynchronous_fixture();
        assert!(matches!(
            background.poll_presentation_frame().unwrap(),
            FramePoll::Pending
        ));
        let mut synchronous = VideoPipeline::open(FIXTURE).unwrap();
        let reference = collect_sync(&mut synchronous);
        let actual = collect_background(&mut background);
        assert_eq!(actual.len(), 24);
        assert_eq!(
            actual, reference,
            "actual decoded pixels and PTS must match"
        );
        assert!(matches!(
            background.poll_presentation_frame().unwrap(),
            FramePoll::Exhausted
        ));
    }

    #[test]
    fn generation_reset_discards_inflight_old_frames_and_releases_after_eos() {
        let _guard = TEST_WORKERS.lock().unwrap();
        let mut pipeline = asynchronous_fixture();
        // Queue real old-generation packets, then seek to the next sync point
        // without waiting for any worker result.
        assert!(matches!(
            pipeline.poll_presentation_frame().unwrap(),
            FramePoll::Pending
        ));
        let worker = pipeline.background.as_ref().unwrap();
        assert!(worker.inflight > 0 && worker.inflight <= MAX_JOBS);
        assert!(worker.inflight_bytes <= MAX_INFLIGHT_BYTES);
        let sample_index = pipeline
            .track
            .samples
            .iter()
            .skip(1)
            .find(|sample| sample.keyframe)
            .unwrap()
            .index;
        let target = pipeline.track.samples[sample_index].composition_timestamp;
        pipeline.reset_decoder_to_sample(sample_index);
        let mut synchronous = VideoPipeline::open(FIXTURE).unwrap();
        synchronous.reset_decoder_to_sample(sample_index);
        let expected = collect_sync(&mut synchronous);
        let actual = collect_background(&mut pipeline);
        assert_eq!(actual, expected);
        assert_eq!(
            actual.first().unwrap().timestamp.to_bits(),
            target.to_bits()
        );
        // No worker remains; a backward seek recreates one and starts at the
        // original keyframe rather than accidentally publishing old frames.
        pipeline.reset_decoder_to_sample(0);
        let mut synchronous = VideoPipeline::open(FIXTURE).unwrap();
        assert_eq!(
            collect_background(&mut pipeline),
            collect_sync(&mut synchronous)
        );
    }

    #[test]
    fn pending_compute_is_not_fragment_starvation_and_pause_freezes() {
        let _guard = TEST_WORKERS.lock().unwrap();
        let end = initial_end(FIXTURE);
        let mut pipeline = VideoPipeline::open_fragmented(&FIXTURE[..end]).unwrap();
        pipeline.enable_background_decode().unwrap();
        pipeline.append_fragmented(&FIXTURE[end..]).unwrap();
        pipeline.finish_fragmented().unwrap();
        pipeline.seek_to(0.0);
        assert!(
            pipeline.is_seeking(),
            "initial decode is genuinely asynchronous"
        );
        assert!(
            !pipeline.waiting_for_fragment(),
            "queued compute is not missing media"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seek_signals = Vec::new();
        while pipeline.is_seeking() {
            assert!(Instant::now() < deadline);
            seek_signals.extend(pipeline.advance_playback(Duration::ZERO, false));
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(seek_signals, [super::super::PlaybackSignal::TimeUpdate]);
        let first = pipeline.current_frame_rgba().expect("real frame at zero");
        pipeline.bind_to_node(render_dom::NodeId::from_u64(7));
        let (changed, published) = pipeline.take_frame_publication();
        assert!(changed);
        let Some(super::super::present::PaintVideoFrame::Planar(planes)) = published else {
            panic!("publication must keep native planes")
        };
        assert_eq!(planes.to_rgba(), *first.bytes);
        assert!(planes.decoded_bytes() < first.bytes.len());
        pipeline.start_playback();
        assert!(
            !pipeline
                .advance_playback(Duration::ZERO, false)
                .contains(&super::super::PlaybackSignal::TimeUpdate)
        );
        pipeline.pause_playback();
        pipeline.advance_playback(Duration::from_secs(5), false);
        assert_eq!(pipeline.published_position().to_bits(), 0.0_f64.to_bits());
        assert_eq!(pipeline.current_frame_rgba().unwrap(), first);
    }
    #[test]
    fn interrupted_open_source_resumes_with_exact_pixels_without_false_eos() {
        let _guard = TEST_WORKERS.lock().unwrap();
        let init_end = initial_end(FIXTURE);
        let mut next = init_end;
        let mut moofs = 0;
        while next + 8 <= FIXTURE.len() {
            let size = u32::from_be_bytes(FIXTURE[next..next + 4].try_into().unwrap()) as usize;
            if &FIXTURE[next + 4..next + 8] == b"moof" {
                moofs += 1;
                if moofs == 2 {
                    break;
                }
            }
            assert!(size >= 8);
            next += size;
        }
        assert_eq!(moofs, 2);
        let mut pipeline = VideoPipeline::open_fragmented(&FIXTURE[..init_end]).unwrap();
        pipeline.enable_background_decode().unwrap();
        pipeline
            .append_fragmented(&FIXTURE[init_end..next])
            .unwrap();
        let mut frames = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline);
            match pipeline.poll_presentation_frame().unwrap() {
                FramePoll::Frame(frame) => frames.push(packed_readback(frame)),
                FramePoll::Pending => thread::sleep(Duration::from_millis(1)),
                FramePoll::Starved => break,
                FramePoll::Exhausted => panic!("open fragment cannot be EOS"),
            }
        }
        assert!(
            frames.len() > 1,
            "partial stream decodes multiple real frames"
        );
        pipeline.append_fragmented(&FIXTURE[next..]).unwrap();
        pipeline.finish_fragmented().unwrap();
        frames.extend(collect_background(&mut pipeline));
        let mut control = VideoPipeline::open(FIXTURE).unwrap();
        assert_eq!(frames, collect_sync(&mut control));
    }
}
