//! Experimental native AV1 decoding client. A known sibling worker executable
//! receives only bounded binary messages under a verified Linux address-space
//! limit. No shell, media path or network credentials reach the worker.
//! Parent code remains entirely safe Rust and IO runs on the existing video
//! background thread, never on the UI thread.

use super::{
    DecodedPicture, FrameData, VideoError, VideoSample,
    decoder::PlanarVideoFrame,
    stream::validate_av1_config,
    webm::{WebmSample, WebmTrack},
};
use std::{
    collections::BTreeMap,
    env,
    io::{BufReader, BufWriter, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{RecvTimeoutError, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) const AV1_PROCESS_BYTES: usize = 320 * 1024 * 1024;
pub(super) const AV1_REPLY_PICTURES: usize = 2;
const MAX_PENDING: usize = 64;
const MAX_CONFIG: usize = 1024 * 1024;
const MAX_PACKET: usize = 8 * 1024 * 1024;
const MAX_PIXELS: u32 = 4096 * 2160;
const MAX_PTS_NS: u64 = (1 << 53) - 1;
const CONFIG: u8 = 1;
const PACKET: u8 = 2;
const DRAIN: u8 = 3;
const READY: u8 = 0x11;
const ACK: u8 = 0x12;
const FRAME: u8 = 0x13;
const DONE: u8 = 0x14;
const MAGIC: [u8; 4] = *b"RAV1";
const VERSION: u8 = 2;
const TIMEOUT: Duration = Duration::from_secs(10);

fn error(message: &str) -> VideoError {
    VideoError::Decode(message.into())
}
fn io_error(e: &std::io::Error) -> VideoError {
    VideoError::Decode(format!("AV1 worker IPC: {e}"))
}
type R<T> = Result<T, VideoError>;
fn read_array<const N: usize>(r: &mut impl Read) -> R<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b).map_err(|e| io_error(&e))?;
    Ok(b)
}
fn read_u8(r: &mut impl Read) -> R<u8> {
    Ok(read_array::<1>(r)?[0])
}
fn read_u32(r: &mut impl Read) -> R<u32> {
    Ok(u32::from_le_bytes(read_array(r)?))
}
fn read_u64(r: &mut impl Read) -> R<u64> {
    Ok(u64::from_le_bytes(read_array(r)?))
}
fn write_u8(w: &mut impl Write, n: u8) -> R<()> {
    w.write_all(&[n]).map_err(|e| io_error(&e))
}
fn write_u32(w: &mut impl Write, n: u32) -> R<()> {
    w.write_all(&n.to_le_bytes()).map_err(|e| io_error(&e))
}
fn write_u64(w: &mut impl Write, n: u64) -> R<()> {
    w.write_all(&n.to_le_bytes()).map_err(|e| io_error(&e))
}
fn write_len(w: &mut impl Write, n: usize) -> R<()> {
    write_u32(
        w,
        u32::try_from(n).map_err(|_| error("AV1 message length overflow"))?,
    )
}
fn read_len(r: &mut impl Read) -> R<usize> {
    usize::try_from(read_u32(r)?).map_err(|_| error("AV1 reply length overflow"))
}
fn plane(r: &mut impl Read, n: usize) -> R<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(n)
        .map_err(|_| error("AV1 plane allocation failed"))?;
    data.resize(n, 0);
    r.read_exact(&mut data).map_err(|e| io_error(&e))?;
    Ok(data)
}
fn pixels(w: u32, h: u32) -> R<usize> {
    if w == 0 || h == 0 || w > 4096 || h > 4096 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
        return Err(error("invalid AV1 picture dimensions"));
    }
    let count = w
        .checked_mul(h)
        .filter(|n| *n <= MAX_PIXELS)
        .ok_or_else(|| error("AV1 picture exceeds pixel budget"))?;
    usize::try_from(count).map_err(|_| error("AV1 picture size overflow"))
}

/// Experimental opt-in for native test builds only. Existence of a standalone
/// parser or decoder library is not enough: Linux memory-limit tool and known
/// sibling executable must be present. No default MIME advertisement.
pub(crate) fn enabled() -> bool {
    env::var_os("RENDER_EXPERIMENTAL_AV1_MSE").as_deref() == Some(std::ffi::OsStr::new("1"))
        && worker_path().is_ok()
}

#[cfg(target_os = "linux")]
fn worker_path() -> R<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let self_path = env::current_exe()
        .map_err(|e| io_error(&e))?
        .canonicalize()
        .map_err(|e| io_error(&e))?;
    let parent = self_path
        .parent()
        .ok_or_else(|| error("missing executable directory"))?;
    let path = parent.join("render-av1-worker");
    let metadata = std::fs::symlink_metadata(&path).map_err(|e| io_error(&e))?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.permissions().mode() & 0o111 == 0
        || path.canonicalize().map_err(|e| io_error(&e))?.parent() != Some(parent)
        || !std::path::Path::new("/usr/bin/prlimit").is_file()
    {
        return Err(error("bounded AV1 sibling worker unavailable"));
    }
    Ok(path)
}
#[cfg(not(target_os = "linux"))]
fn worker_path() -> R<PathBuf> {
    Err(error("bounded AV1 worker unavailable on platform"))
}

enum Watch {
    Arm(Instant),
    Disarm,
    Stop,
}
struct ChildGuard {
    child: Arc<Mutex<Child>>,
    writer: Option<BufWriter<ChildStdin>>,
    reader: BufReader<ChildStdout>,
    timer: Option<SyncSender<Watch>>,
    watchdog: Option<JoinHandle<()>>,
}
impl ChildGuard {
    fn spawn(generation: u64, cancelled: Arc<AtomicBool>, active: Arc<AtomicU64>) -> R<Self> {
        let worker = worker_path()?;
        let mut child = Command::new("/usr/bin/prlimit")
            .arg(format!("--as={AV1_PROCESS_BYTES}:{AV1_PROCESS_BYTES}"))
            .args(["--core=0:0", "--nofile=64:64", "--"])
            .arg(worker)
            .arg("--worker")
            .env_clear()
            .env("MALLOC_ARENA_MAX", "2")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| io_error(&e))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error("AV1 worker pipe unavailable"));
        };
        let child = Arc::new(Mutex::new(child));
        let watched = Arc::clone(&child);
        let (tx, rx) = sync_channel(2);
        let watchdog = thread::Builder::new()
            .name("render-av1-watch".into())
            .spawn(move || {
                let mut deadline = None;
                loop {
                    match rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(Watch::Arm(until)) => deadline = Some(until),
                        Ok(Watch::Disarm) => deadline = None,
                        Ok(Watch::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    if cancelled.load(Ordering::Acquire)
                        || active.load(Ordering::Acquire) != generation
                        || deadline.is_some_and(|until| Instant::now() >= until)
                    {
                        if let Ok(mut child) = watched.lock() {
                            let _ = child.kill();
                        }
                        break;
                    }
                }
            })
            .map_err(|e| {
                if let Ok(mut process) = child.lock() {
                    let _ = process.kill();
                    let _ = process.wait();
                }
                io_error(&e)
            })?;
        Ok(Self {
            child,
            writer: Some(BufWriter::new(stdin)),
            reader: BufReader::with_capacity(65536, stdout),
            timer: Some(tx),
            watchdog: Some(watchdog),
        })
    }
    fn writer(&mut self) -> R<&mut BufWriter<ChildStdin>> {
        self.writer
            .as_mut()
            .ok_or_else(|| error("AV1 worker stdin closed"))
    }
    fn arm(&self) -> R<()> {
        self.timer
            .as_ref()
            .ok_or_else(|| error("AV1 watchdog absent"))?
            .send(Watch::Arm(Instant::now() + TIMEOUT))
            .map_err(|_| error("AV1 watchdog ended"))
    }
    fn disarm(&self) -> R<()> {
        self.timer
            .as_ref()
            .ok_or_else(|| error("AV1 watchdog absent"))?
            .send(Watch::Disarm)
            .map_err(|_| error("AV1 watchdog ended"))
    }
    fn finish(&mut self) -> R<()> {
        self.writer.take();
        // The last command is still armed. A non-exiting child gets killed
        // by watchdog, and no blocking wait holds the mutex.
        loop {
            let status = self
                .child
                .lock()
                .map_err(|_| error("AV1 worker mutex poisoned"))?
                .try_wait()
                .map_err(|e| io_error(&e))?;
            if let Some(status) = status {
                self.stop_watchdog();
                return if status.success() {
                    Ok(())
                } else {
                    Err(error("AV1 worker exit failed"))
                };
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn stop_watchdog(&mut self) {
        if let Some(timer) = self.timer.take() {
            let _ = timer.send(Watch::Stop);
        }
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.writer.take();
        // Drop occurs in the decode background worker, not the UI.
        if let Ok(mut child) = self.child.lock()
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.stop_watchdog();
    }
}

pub(super) struct Av1Client {
    child: ChildGuard,
    generation: u64,
    width: u32,
    height: u32,
    expected: BTreeMap<u64, (VideoSample, u64)>,
    returned: usize,
    duration_ns: u64,
    decode_elapsed: Duration,
}

impl Av1Client {
    pub(super) fn spawn(
        track: &WebmTrack,
        generation: u64,
        cancelled: Arc<AtomicBool>,
        active: Arc<AtomicU64>,
    ) -> R<Self> {
        validate_av1_config(&track.codec_private)?;
        pixels(track.width, track.height)?;
        if track.codec_private.len() > MAX_CONFIG {
            return Err(error("AV1 config exceeds bound"));
        }
        let duration_ns = track
            .default_duration_ns
            .ok_or_else(|| error("missing AV1 frame duration"))?;
        let protocol_generation = generation
            .checked_add(1)
            .ok_or_else(|| error("AV1 generation overflow"))?;
        let mut child = ChildGuard::spawn(generation, cancelled, active)?;
        child.arm()?;
        let w = child.writer()?;
        w.write_all(&MAGIC).map_err(|e| io_error(&e))?;
        write_u8(w, VERSION)?;
        write_u8(w, CONFIG)?;
        write_u64(w, protocol_generation)?;
        write_u32(w, track.width)?;
        write_u32(w, track.height)?;
        write_u8(w, 4)?;
        write_len(w, track.codec_private.len())?;
        w.write_all(&track.codec_private)
            .map_err(|e| io_error(&e))?;
        w.flush().map_err(|e| io_error(&e))?;
        if read_u8(&mut child.reader)? != READY
            || read_u64(&mut child.reader)? != protocol_generation
            || read_u64(&mut child.reader)? != AV1_PROCESS_BYTES as u64
        {
            return Err(error("AV1 worker cap/protocol handshake failed"));
        }
        child.disarm()?;
        Ok(Self {
            child,
            generation: protocol_generation,
            width: track.width,
            height: track.height,
            expected: BTreeMap::new(),
            returned: 0,
            duration_ns,
            decode_elapsed: Duration::ZERO,
        })
    }

    pub(super) fn decode(
        &mut self,
        sample: VideoSample,
        timing: WebmSample,
        bytes: &[u8],
    ) -> R<Vec<DecodedPicture>> {
        let id = u64::try_from(sample.index).map_err(|_| error("AV1 sample index overflow"))?;
        if sample.index != timing.index
            || sample.offset != timing.offset as u64
            || sample.size as usize != timing.size
            || timing.size != bytes.len()
            || timing.invisible
            || timing.timestamp_ns > MAX_PTS_NS
            || bytes.is_empty()
            || bytes.len() > MAX_PACKET
            || self.expected.len() >= MAX_PENDING
            || self
                .expected
                .insert(id, (sample, timing.timestamp_ns))
                .is_some()
        {
            return Err(error("invalid or duplicate AV1 packet metadata"));
        }
        let started = Instant::now();
        self.child.arm()?;
        let w = self.child.writer()?;
        write_u8(w, PACKET)?;
        write_u64(w, self.generation)?;
        write_u64(w, id)?;
        write_u64(w, timing.timestamp_ns)?;
        write_u64(w, self.duration_ns)?;
        write_u8(w, 0)?;
        write_len(w, bytes.len())?;
        w.write_all(bytes).map_err(|e| io_error(&e))?;
        w.flush().map_err(|e| io_error(&e))?;
        let pictures = self.receive(Some(id))?;
        self.child.disarm()?;
        self.decode_elapsed += started.elapsed();
        Ok(pictures)
    }

    pub(super) fn flush(&mut self) -> R<Vec<DecodedPicture>> {
        let started = Instant::now();
        self.child.arm()?;
        let w = self.child.writer()?;
        write_u8(w, DRAIN)?;
        write_u64(w, self.generation)?;
        w.flush().map_err(|e| io_error(&e))?;
        let pictures = self.receive(None)?;
        self.child.finish()?;
        self.decode_elapsed += started.elapsed();
        if std::env::var_os("RENDER_VIDEO_PROFILE").is_some() {
            eprintln!(
                "render-video-profile av1-worker pictures={} ipc_us={} process_cap_bytes={}",
                self.returned,
                self.decode_elapsed.as_micros(),
                AV1_PROCESS_BYTES
            );
        }
        Ok(pictures)
    }

    fn receive(&mut self, ack: Option<u64>) -> R<Vec<DecodedPicture>> {
        let mut pictures = Vec::new();
        loop {
            let r = &mut self.child.reader;
            let tag = read_u8(r)?;
            if read_u64(r)? != self.generation {
                return Err(error("stale AV1 worker generation"));
            }
            match tag {
                FRAME => {
                    if pictures.len() >= AV1_REPLY_PICTURES {
                        return Err(error("AV1 worker reply exceeds bounded pictures"));
                    }
                    let id = read_u64(r)?;
                    let pts = read_u64(r)?;
                    let width = read_u32(r)?;
                    let height = read_u32(r)?;
                    let matrix = read_u8(r)?;
                    let range = read_u8(r)?;
                    let len = read_len(r)?;
                    let count = pixels(width, height)?;
                    let (sample, expected_pts) = self
                        .expected
                        .remove(&id)
                        .ok_or_else(|| error("unexpected AV1 worker sample identity"))?;
                    if pts != expected_pts
                        || (width, height) != (self.width, self.height)
                        || !matches!(matrix, 1 | 2 | 5 | 6)
                        || range > 1
                        || len != count + count / 2
                    {
                        return Err(error("invalid AV1 worker picture metadata"));
                    }
                    // Directly allocate the owned result planes, no intermediate
                    // RGBA or full frame copy. Each reply is bounded before any
                    // additional allocation and charged against worker pool.
                    let y = plane(r, count)?;
                    let u = plane(r, count / 4)?;
                    let v = plane(r, count / 4)?;
                    let data = FrameData::Planar420(Arc::new(PlanarVideoFrame::from_planes(
                        width,
                        height,
                        y,
                        u,
                        v,
                        range == 1,
                        matrix,
                    )?));
                    pictures.push(DecodedPicture { data, sample });
                    self.returned += 1;
                }
                ACK => {
                    if Some(read_u64(r)?) != ack {
                        return Err(error("unexpected AV1 packet acknowledgment"));
                    }
                    return Ok(pictures);
                }
                DONE => {
                    if ack.is_some() || read_len(r)? != self.returned || !self.expected.is_empty() {
                        return Err(error("invalid AV1 drain completion"));
                    }
                    return Ok(pictures);
                }
                _ => return Err(error("invalid AV1 worker reply")),
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires explicitly built sibling AV1 worker and real Linux process isolation"]
    fn actual_av1_worker_refuses_excessive_limit_and_watchdog_reaps_blocked_io() {
        let worker = worker_path().unwrap();
        // A real boundedness refusal, before parsing any supplied protocol.
        let too_high = AV1_PROCESS_BYTES + 4096;
        let output = Command::new("/usr/bin/prlimit")
            .arg(format!("--as={too_high}:{too_high}"))
            .args(["--core=0:0", "--nofile=64:64", "--"])
            .arg(worker)
            .arg("--worker")
            .env_clear()
            .env("MALLOC_ARENA_MAX", "2")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("address-space cap absent or too high")
        );

        // Complete an actual worker codec Ready handshake first. In each
        // case the isolated decoder is alive and waiting for its next packet.
        // Exercise the production watchdog's deadline, generation cancellation
        // and shutdown without changing the production timeout.
        let mut parser = super::super::webm::WebmParser::new();
        parser
            .append(include_bytes!("../../tests/fixtures/webm-av1-silent.webm"))
            .unwrap();
        let track = parser.track().unwrap();
        for reason in 0..3 {
            let cancelled = Arc::new(AtomicBool::new(false));
            let active = Arc::new(AtomicU64::new(4));
            let client =
                Av1Client::spawn(track, 4, Arc::clone(&cancelled), Arc::clone(&active)).unwrap();
            let mut guard = client.child;
            let started = Instant::now();
            let timeout = if reason == 0 {
                Duration::from_millis(150)
            } else {
                Duration::from_secs(2)
            };
            guard
                .timer
                .as_ref()
                .unwrap()
                .send(Watch::Arm(started + timeout))
                .unwrap();
            if reason == 1 {
                active.store(5, Ordering::Release);
            } else if reason == 2 {
                cancelled.store(true, Ordering::Release);
            }
            assert!(
                read_u8(&mut guard.reader).is_err(),
                "blocked read must unblock on worker termination"
            );
            assert!(
                guard.finish().is_err(),
                "terminated worker must fail closed"
            );
            let status = guard
                .child
                .lock()
                .unwrap()
                .try_wait()
                .unwrap()
                .expect("worker reaped");
            assert!(!status.success());
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(1),
                "watchdog did not promptly terminate blocked worker: {elapsed:?}"
            );
            println!("actual worker watchdog reason {reason}: reaped after {elapsed:?}");
        }
    }
}
