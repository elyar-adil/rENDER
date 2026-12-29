//! Opt-in X11 GPU worker. One active update and one latest pending update;
//! page-only updates own their raw Surface and are tied to a full chrome base.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError, Weak};
use std::time::{Duration, Instant};

use render_browser::compositor::PlatformPresenter;
use render_browser::gpu_presenter::GpuPresenter;
use render_core::paint::Surface;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

const DRAWABLE_RETRY: Duration = Duration::from_millis(16);

struct PageSnapshot {
    serial: u64,
    base: u64,
    size: (u32, u32),
    surface: Surface,
    origin: (u32, u32),
}

struct FullSnapshot {
    base: u64,
    pixels: Vec<u32>,
    size: (u32, u32),
    page: Option<PageSnapshot>,
}

enum Update {
    Full(FullSnapshot),
    Page(PageSnapshot),
}

impl Update {
    fn serial(&self) -> u64 {
        match self {
            Self::Full(full) => full.page.as_ref().map_or(full.base, |page| page.serial),
            Self::Page(page) => page.serial,
        }
    }

    fn base(&self) -> u64 {
        match self {
            Self::Full(full) => full.base,
            Self::Page(page) => page.base,
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Self::Full(full) => full.size,
            Self::Page(page) => page.size,
        }
    }

    fn pixel_count(&self) -> usize {
        match self {
            Self::Full(full) => full.pixels.len(),
            Self::Page(page) => page.surface.pixels().len(),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Full(full) if full.page.is_some() => "full_page",
            Self::Full(_) => "full",
            Self::Page(_) => "page",
        }
    }
}

#[derive(Default)]
struct State {
    pending: Option<Update>,
    spare: Vec<u32>,
    base_size: (u32, u32),
    failure: Option<String>,
}

impl State {
    fn replace_full(&mut self, base: u64, frame: &[u32], size: (u32, u32)) -> bool {
        let previous = self.pending.take();
        let coalesced = previous.is_some();
        let mut pixels = if let Some(Update::Full(full)) = previous {
            full.pixels
        } else {
            std::mem::take(&mut self.spare)
        };
        pixels.clear();
        pixels.extend_from_slice(frame);
        self.base_size = size;
        self.pending = Some(Update::Full(FullSnapshot {
            base,
            pixels,
            size,
            page: None,
        }));
        coalesced
    }

    fn replace_page(&mut self, page: PageSnapshot) -> Result<(bool, bool), String> {
        if let Some(Update::Full(full)) = &mut self.pending {
            // The full chrome base cannot be discarded when its newer page
            // arrives before that base has reached the GPU.
            if full.base != page.base {
                return Err("pending GPU base does not match page".to_owned());
            }
            let coalesced = full.page.replace(page).is_some();
            return Ok((true, coalesced));
        }
        // Do not retain a third packed spare alongside active and pending pages.
        self.spare = Vec::new();
        let coalesced = self.pending.replace(Update::Page(page)).is_some();
        Ok((false, coalesced))
    }

    fn recycle(&mut self, update: Update) {
        if self.pending.is_none()
            && let Update::Full(full) = update
        {
            self.spare = full.pixels;
        }
    }

    fn attach_pending_page(&mut self, update: &mut Update) {
        let Update::Full(full) = update else {
            return;
        };
        if matches!(&self.pending, Some(Update::Page(page)) if page.base == full.base) {
            let Some(Update::Page(page)) = self.pending.take() else {
                unreachable!("checked pending page");
            };
            full.page = Some(page);
        }
    }
}

#[derive(Default)]
struct Mailbox {
    state: Mutex<State>,
    changed: Condvar,
    latest: AtomicU64,
    valid_base: AtomicU64,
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

struct AsyncGpuPresenter {
    mailbox: Arc<Mailbox>,
}

impl AsyncGpuPresenter {
    fn supported(window: &Window) -> bool {
        cfg!(target_os = "linux")
            && window.window_handle().is_ok_and(|handle| {
                matches!(
                    handle.as_raw(),
                    RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
                )
            })
    }

    fn start(
        presenter: Box<GpuPresenter>,
        window: Weak<Window>,
    ) -> Result<Self, (Box<GpuPresenter>, String)> {
        let mailbox = Arc::new(Mailbox::default());
        let worker_mailbox = Arc::clone(&mailbox);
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

    fn enqueue_full(&self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
        let expected = (width as usize).checked_mul(height as usize);
        if expected != Some(frame.len()) || width == 0 || height == 0 {
            return Err("async GPU snapshot size mismatch".to_owned());
        }
        let mut state = match self.mailbox.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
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
        let coalesced = state.replace_full(serial, frame, (width, height));
        self.mailbox.valid_base.store(serial, Ordering::Release);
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

    fn enqueue_page(
        &self,
        page: Surface,
        origin: (u32, u32),
    ) -> Result<Duration, String> {
        let started = Instant::now();
        let mut state = self
            .mailbox
            .state
            .try_lock()
            .map_err(|_| "GPU presentation mailbox busy".to_owned())?;
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        let base = self.mailbox.valid_base.load(Ordering::Acquire);
        let size = state.base_size;
        // A skipped complete enqueue may contain newer chrome. In that case
        // use the shell's complete-frame fallback instead of an old base.
        if base == 0
            || self.mailbox.retry.load(Ordering::Acquire)
            || origin.0 != 0
            || page.width() != size.0
            || origin.1.checked_add(page.height()) != Some(size.1)
        {
            return Err("async GPU page has no current complete base".to_owned());
        }
        let serial = self.mailbox.latest.fetch_add(1, Ordering::AcqRel) + 1;
        let pixels = page.pixels().len();
        let (attached, coalesced) = state.replace_page(PageSnapshot {
            serial,
            base,
            size,
            surface: page,
            origin,
        })?;
        drop(state);
        self.mailbox.changed.notify_one();
        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!(
                "ASYNC_GPU_ENQUEUE_PAGE serial={serial} base={base} pixels={pixels} attached={attached} coalesced={coalesced}"
            );
        }
        Ok(started.elapsed())
    }
}

impl PlatformPresenter for AsyncGpuPresenter {
    fn present_full(&mut self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
        self.enqueue_full(frame, width, height)
    }

    fn present_frame(
        &mut self,
        frame: &[u32],
        width: u32,
        height: u32,
        _damage: &[(u32, u32, u32, u32)],
    ) -> Result<(), String> {
        self.enqueue_full(frame, width, height)
    }

    fn invalidate_pending(&mut self) {
        self.mailbox.valid_base.store(0, Ordering::Release);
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
        Err("async GPU requires owned page pixels".to_owned())
    }

    fn present_page_owned(
        &mut self,
        page: Surface,
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String> {
        self.enqueue_page(page, (origin_x, origin_y))
    }
}

impl Drop for AsyncGpuPresenter {
    fn drop(&mut self) {
        self.mailbox.closed.store(true, Ordering::Release);
        self.mailbox.changed.notify_all();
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

fn take_update(mailbox: &Mailbox) -> Option<Update> {
    let mut state = mailbox
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while state.pending.is_none() && !mailbox.closed.load(Ordering::Acquire) {
        let (next, _) = mailbox
            .changed
            .wait_timeout(state, Duration::from_millis(250))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state = next;
    }
    if mailbox.closed.load(Ordering::Acquire) {
        return None;
    }
    state.pending.take()
}

fn update_current(update: &Update, mailbox: &Mailbox, window: &Weak<Window>) -> bool {
    if mailbox.closed.load(Ordering::Acquire)
        || update.base() != mailbox.valid_base.load(Ordering::Acquire)
    {
        return false;
    }
    // A full base may still be required by a newer page queued behind it.
    if matches!(update, Update::Page(_))
        && update.serial() != mailbox.latest.load(Ordering::Acquire)
    {
        return false;
    }
    let Some(native) = window.upgrade() else {
        return false;
    };
    let size = native.inner_size();
    if update.size() != (size.width, size.height) {
        mailbox.retry.store(true, Ordering::Release);
        native.request_redraw();
        return false;
    }
    true
}

fn present_update(presenter: &mut GpuPresenter, update: &Update) -> Result<(), String> {
    match update {
        Update::Full(full) => {
            if let Some(page) = &full.page {
                presenter.present_full_with_page(
                    &full.pixels,
                    full.size.0,
                    full.size.1,
                    &page.surface,
                    page.origin,
                )
            } else {
                presenter.present_full(&full.pixels, full.size.0, full.size.1)
            }
        }
        Update::Page(page) => presenter
            .present_page(&page.surface, page.origin.0, page.origin.1)
            .map(|_| ()),
    }
}

fn finish_update(mailbox: &Mailbox, mut update: Update, retry: bool, window: &Weak<Window>) {
    let mut state = mailbox
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if retry
        && update.base() == mailbox.valid_base.load(Ordering::Acquire)
        && !mailbox.closed.load(Ordering::Acquire)
    {
        // A full base whose drawable was missing must not be discarded if a
        // newer page depends on it. Merge that page and retry one snapshot.
        state.attach_pending_page(&mut update);
        if state.pending.is_none() {
            state.pending = Some(update);
            let (_state, _) = mailbox
                .changed
                .wait_timeout(state, DRAWABLE_RETRY)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            return;
        }
    }
    state.recycle(update);
    drop(state);
    if mailbox.retry.load(Ordering::Acquire) && !mailbox.closed.load(Ordering::Acquire) {
        wake_window(window);
    }
}

fn run_worker(mut presenter: GpuPresenter, mailbox: &Mailbox, window: &Weak<Window>) {
    let mut ready_base = 0;
    while let Some(mut update) = take_update(mailbox) {
        {
            let mut state = mailbox
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.attach_pending_page(&mut update);
        }
        if !update_current(&update, mailbox, window) {
            finish_update(mailbox, update, false, window);
            continue;
        }
        if matches!(update, Update::Page(_)) && ready_base != update.base() {
            // A failed or discarded base can never cause page-only content
            // to be drawn against the wrong chrome.
            mailbox.retry.store(true, Ordering::Release);
            wake_window(window);
            finish_update(mailbox, update, false, window);
            continue;
        }
        let started = Instant::now();
        if let Err(error) = present_update(&mut presenter, &update) {
            record_failure(mailbox, error);
            wake_window(window);
            return;
        }
        let retry = presenter.needs_present_retry();
        if !retry {
            if matches!(update, Update::Full(_)) {
                ready_base = update.base();
            }
            if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!(
                    "ASYNC_GPU_PRESENT_DONE serial={} pixels={} kind={} time_us={}",
                    update.serial(),
                    update.pixel_count(),
                    update.kind(),
                    started.elapsed().as_micros()
                );
            }
        }
        finish_update(mailbox, update, retry, window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_core::paint::Color;

    fn page(serial: u64, base: u64) -> PageSnapshot {
        PageSnapshot {
            serial,
            base,
            size: (4, 4),
            surface: Surface::new(4, 2, Color::rgb(1, 2, 3)),
            origin: (0, 2),
        }
    }

    #[test]
    fn newest_page_preserves_required_full_base_and_replaces_previous_page() {
        let mut state = State::default();
        assert!(!state.replace_full(1, &[1; 16], (4, 4)));
        assert_eq!(state.replace_page(page(2, 1)).unwrap(), (true, false));
        assert_eq!(state.replace_page(page(3, 1)).unwrap(), (true, true));
        let update = state.pending.take().unwrap();
        assert_eq!(update.base(), 1);
        assert_eq!(update.serial(), 3);
        assert_eq!(update.kind(), "full_page");
        assert_eq!(state.replace_page(page(4, 1)).unwrap(), (false, false));
        assert_eq!(state.replace_page(page(5, 1)).unwrap(), (false, true));
        let mut update = update;
        state.attach_pending_page(&mut update);
        assert_eq!(update.serial(), 5);
        assert!(state.pending.is_none());
        state.recycle(update);
        assert!(!state.replace_full(6, &[6; 16], (4, 4)));
        assert_eq!(state.pending.as_ref().unwrap().base(), 6);
        assert_eq!(state.spare, [] as [u32; 0]);
    }

    #[test]
    fn complete_snapshot_replaces_older_pending_page_dependency() {
        let mut state = State::default();
        state.replace_full(1, &[1; 16], (4, 4));
        let _ = state.pending.take();
        assert_eq!(state.replace_page(page(2, 1)).unwrap(), (false, false));
        assert!(state.replace_full(3, &[3; 16], (4, 4)));
        assert_eq!(state.pending.as_ref().unwrap().kind(), "full");
        assert_eq!(state.pending.as_ref().unwrap().base(), 3);
    }
}
