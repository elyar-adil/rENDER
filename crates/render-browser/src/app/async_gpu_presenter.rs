//! Opt-in X11 compositor presentation worker. The complete snapshot mailbox
//! has one active frame and at most one latest pending frame, never a queue of
//! stale partial damage commands.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError, Weak};
use std::time::{Duration, Instant};

use render_browser::compositor::PlatformPresenter;
use render_browser::gpu_presenter::GpuPresenter;
use render_core::paint::Surface;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

const DRAWABLE_RETRY: Duration = Duration::from_millis(16);

struct Snapshot {
    serial: u64,
    pixels: Vec<u32>,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct State {
    pending: Option<Snapshot>,
    spare: Vec<u32>,
    failure: Option<String>,
}

impl State {
    fn replace(&mut self, serial: u64, frame: &[u32], width: u32, height: u32) -> bool {
        let previous = self.pending.take();
        let coalesced = previous.is_some();
        let mut pixels = previous.map_or_else(|| std::mem::take(&mut self.spare), |job| job.pixels);
        pixels.clear();
        pixels.extend_from_slice(frame);
        self.pending = Some(Snapshot {
            serial,
            pixels,
            width,
            height,
        });
        coalesced
    }

    fn recycle(&mut self, job: Snapshot) {
        // A pending snapshot already owns the one buffer not in the worker.
        // Keep an idle spare only when that slot is empty.
        if self.pending.is_none() {
            self.spare = job.pixels;
        }
    }
}

#[derive(Default)]
struct Mailbox {
    state: Mutex<State>,
    changed: Condvar,
    latest: AtomicU64,
    retry: AtomicBool,
    failed: AtomicBool,
    closed: AtomicBool,
}

/// Keep the original synchronous presenter when the opt-in is unavailable
/// or the dedicated presentation thread cannot be started.
pub(super) fn maybe_start(
    presenter: GpuPresenter,
    window: &Arc<Window>,
) -> Box<dyn PlatformPresenter> {
    if std::env::var_os("RENDER_ASYNC_GPU_PRESENT").is_none()
        || !AsyncGpuPresenter::supported(window)
    {
        return Box::new(presenter);
    }
    match AsyncGpuPresenter::start(Box::new(presenter), Arc::downgrade(window)) {
        Ok(worker) => {
            eprintln!("render-browser asynchronous X11 GPU presentation enabled");
            Box::new(worker)
        }
        Err((presenter, error)) => {
            eprintln!("render-browser GPU presentation worker unavailable: {error}");
            presenter
        }
    }
}

pub(super) struct AsyncGpuPresenter {
    mailbox: Arc<Mailbox>,
}

impl AsyncGpuPresenter {
    /// Surface creation stays on the UI thread. Initially opt in only on
    /// actual X11 handles; other window systems retain synchronous presentation.
    pub(super) fn supported(window: &Window) -> bool {
        cfg!(target_os = "linux")
            && window.window_handle().is_ok_and(|handle| {
                matches!(
                    handle.as_raw(),
                    RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
                )
            })
    }

    pub(super) fn start(
        presenter: Box<GpuPresenter>,
        window: Weak<Window>,
    ) -> Result<Self, (Box<GpuPresenter>, String)> {
        let mailbox = Arc::new(Mailbox::default());
        let worker_mailbox = Arc::clone(&mailbox);
        // Retain the already initialized synchronous presenter if thread
        // creation fails. The holder is consumed once and never used for GPU
        // work; the presentation worker exclusively owns it afterwards.
        let holder = Arc::new(Mutex::new(Some(presenter)));
        let worker_holder = Arc::clone(&holder);
        let started = std::thread::Builder::new()
            .name("render-gpu-present".to_owned())
            .spawn(move || {
                let presenter = worker_holder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .expect("single presenter handoff");
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_worker(*presenter, &worker_mailbox, &window);
                }));
                if result.is_err() {
                    record_failure(
                        &worker_mailbox,
                        "GPU presentation worker panicked".to_owned(),
                    );
                    wake_window(&window);
                }
            });
        if let Err(error) = started {
            let presenter = holder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("failed spawn retains presenter");
            return Err((presenter, error.to_string()));
        }
        Ok(Self { mailbox })
    }

    fn enqueue(&self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
        let expected = (width as usize).checked_mul(height as usize);
        if expected != Some(frame.len()) || width == 0 || height == 0 {
            return Err("async GPU snapshot size mismatch".to_owned());
        }
        let mut state = match self.mailbox.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
                // The shell keeps its full CPU frame and retries its damage;
                // the UI never waits on the worker mailbox.
                self.mailbox.retry.store(true, Ordering::Release);
                return Ok(());
            }
            Err(TryLockError::Poisoned(_)) => {
                return Err("GPU presentation mailbox poisoned".to_owned());
            }
        };
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        let serial = self.mailbox.latest.fetch_add(1, Ordering::AcqRel) + 1;
        let coalesced = state.replace(serial, frame, width, height);
        self.mailbox.retry.store(false, Ordering::Release);
        drop(state);
        self.mailbox.changed.notify_one();
        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!(
                "ASYNC_GPU_ENQUEUE serial={serial} pixels={} coalesced={coalesced}",
                frame.len()
            );
        }
        Ok(())
    }
}

impl PlatformPresenter for AsyncGpuPresenter {
    fn present_full(&mut self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
        self.enqueue(frame, width, height)
    }

    fn present_frame(
        &mut self,
        frame: &[u32],
        width: u32,
        height: u32,
        _damage: &[(u32, u32, u32, u32)],
    ) -> Result<(), String> {
        // A full snapshot is independent of any dropped pending visual frame.
        // The worker is intentionally not given dependent page/chrome deltas.
        self.enqueue(frame, width, height)
    }

    fn invalidate_pending(&mut self) {
        // No mailbox lock: any not-yet-presented snapshot will fail the
        // worker's serial check. An in-flight GPU submission remains bounded.
        self.mailbox.latest.fetch_add(1, Ordering::AcqRel);
        self.mailbox.retry.store(false, Ordering::Release);
        self.mailbox.changed.notify_one();
    }

    fn needs_present_retry(&self) -> bool {
        self.mailbox.retry.load(Ordering::Acquire) || self.mailbox.failed.load(Ordering::Acquire)
    }

    fn present_page(
        &mut self,
        _page: &Surface,
        _origin_x: u32,
        _origin_y: u32,
    ) -> Result<Duration, String> {
        // The shell's normal accepted-frame fallback composes the whole
        // window, keeping the chrome and the latest page predictor consistent.
        Err("async GPU requires a complete native snapshot".to_owned())
    }
}

impl Drop for AsyncGpuPresenter {
    fn drop(&mut self) {
        self.mailbox.closed.store(true, Ordering::Release);
        self.mailbox.changed.notify_all();
        // No join on the native UI thread. A driver wait cannot prevent exit.
    }
}

fn wake_window(window: &Weak<Window>) {
    if let Some(window) = window.upgrade() {
        window.request_redraw();
    }
}

fn record_failure(mailbox: &Mailbox, error: String) {
    let mut state = mailbox
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.failure = Some(error);
    state.pending = None;
    mailbox.failed.store(true, Ordering::Release);
}

fn run_worker(mut presenter: GpuPresenter, mailbox: &Mailbox, window: &Weak<Window>) {
    loop {
        let job = {
            let mut state = mailbox
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while state.pending.is_none() && !mailbox.closed.load(Ordering::Acquire) {
                // Drop must never block the UI on this mutex. A bounded
                // idle sleep also covers a shutdown notification racing wait.
                let (next, _) = mailbox
                    .changed
                    .wait_timeout(state, Duration::from_millis(250))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state = next;
            }
            if mailbox.closed.load(Ordering::Acquire) {
                return;
            }
            state.pending.take().expect("pending snapshot")
        };
        // Do not present an obsolete queued frame or an obsolete window size.
        // An already handed-off frame is bounded to the one active submission.
        let Some(native_window) = window.upgrade() else {
            return;
        };
        let size = native_window.inner_size();
        drop(native_window);
        let superseded = job.serial != mailbox.latest.load(Ordering::Acquire);
        let resized = (job.width, job.height) != (size.width, size.height);
        if superseded || resized || mailbox.closed.load(Ordering::Acquire) {
            if resized && !superseded {
                mailbox.retry.store(true, Ordering::Release);
                wake_window(window);
            }
            mailbox
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recycle(job);
            continue;
        }
        let started = Instant::now();
        let result = presenter.present_full(&job.pixels, job.width, job.height);
        if let Err(error) = result {
            record_failure(mailbox, error);
            wake_window(window);
            return;
        }
        let retry = presenter.needs_present_retry();
        let mut state = mailbox
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if retry && state.pending.is_none() && !mailbox.closed.load(Ordering::Acquire) {
            // A missing drawable does not lose the latest accepted snapshot.
            // Wait on the same mailbox (new input can replace this retry)
            // without spinning or requesting a tight loop of UI redraws.
            state.pending = Some(job);
            let (_state, _) = mailbox
                .changed
                .wait_timeout(state, DRAWABLE_RETRY)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        }
        if !retry && std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!(
                "ASYNC_GPU_PRESENT_DONE serial={} pixels={} time_us={}",
                job.serial,
                job.pixels.len(),
                started.elapsed().as_micros()
            );
        }
        state.recycle(job);
        drop(state);
        if mailbox.retry.load(Ordering::Acquire) && !mailbox.closed.load(Ordering::Acquire) {
            // A contended UI enqueue retained damage; the next redraw will
            // submit the newest complete window instead of the skipped one.
            wake_window(window);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_keeps_only_one_latest_pending_snapshot_and_reuses_storage() {
        let mut state = State::default();
        assert!(!state.replace(1, &[1; 8], 4, 2));
        let active = state.pending.take().unwrap();
        assert!(!state.replace(2, &[2; 8], 4, 2));
        let allocation = state.pending.as_ref().unwrap().pixels.as_ptr();
        assert!(state.replace(3, &[3; 8], 2, 4));
        state.recycle(active);
        assert_eq!(state.spare, [] as [u32; 0]);
        let newest = state.pending.take().unwrap();
        assert_eq!(newest.serial, 3);
        assert_eq!((newest.width, newest.height), (2, 4));
        assert_eq!(newest.pixels.as_ptr(), allocation);
        assert_eq!(newest.pixels, [3; 8]);
        state.recycle(newest);
        assert!(!state.replace(4, &[4; 8], 4, 2));
        assert_eq!(state.pending.as_ref().unwrap().pixels.as_ptr(), allocation);
        assert_eq!(state.spare, [] as [u32; 0]);
    }
}
