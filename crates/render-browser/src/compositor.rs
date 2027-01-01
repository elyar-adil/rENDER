//! A dedicated scroll-compositing worker.
//!
//! The render worker owns style, layout, display-list construction and the
//! complete raster. A scroll frame needs none of those: the retained
//! [`CompositorCache`] already holds the scene, and composing a new viewport is
//! a translation plus a small amount of band rasterization. Running that work
//! on the render worker's queue would make a scroll wait behind an unrelated
//! full render, which is exactly the coupling this module removes.
//!
//! The worker deliberately knows nothing about winit or a native surface. It
//! returns a CPU [`Surface`]; only the browser shell may present a frame after
//! accepting its current active-page identity. Layout is never re-entered from
//! this path.
//!
//! One worker is created per browser process. Root segments, affine layers and
//! the band cache are shared through `Arc<CompositorCache>`; the cache's own
//! mutex makes concurrent animation frames and scroll frames safe.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use render_core::image::ImageResources;
use render_core::layout::PhysicalPoint;
use render_core::paint::{
    Color, CompositorCache, CpuRasterizer, GlyphMaskProvider, PaintScene, RasterControl,
    RasterRequest, Surface,
};

use crate::font_backend::SystemFontBackend;
use crate::worker::{
    RenderCancellation, RenderFailure, RenderJob, RenderWorker, RenderWorkerOptions,
    RenderWorkerStartError,
};

/// A small browser-shell overlay already composited over current page
/// pixels. It is expressed in absolute physical window coordinates, so both
/// presenters can incorporate it before the single accepted page present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackedPageOverlay {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl PackedPageOverlay {
    /// Reject malformed or out-of-page overlays before touching the native
    /// backing store. The caller can recover through a full frame.
    #[must_use]
    pub fn fits_page(
        &self,
        window: (u32, u32),
        page_origin: (u32, u32),
        page_size: (u32, u32),
    ) -> bool {
        let right = self.x.checked_add(self.width);
        let bottom = self.y.checked_add(self.height);
        self.width != 0
            && self.height != 0
            && (self.width as usize).checked_mul(self.height as usize) == Some(self.pixels.len())
            && self.x >= page_origin.0
            && self.y >= page_origin.1
            && right.is_some_and(|right| {
                right <= window.0 && right <= page_origin.0.saturating_add(page_size.0)
            })
            && bottom.is_some_and(|bottom| {
                bottom <= window.1 && bottom <= page_origin.1.saturating_add(page_size.1)
            })
    }
}

/// A platform surface the shell can present an accepted page frame into.
///
/// The browser shell implements this over its native window buffer. The trait
/// deliberately uses only CPU frame data and a [`Surface`], so the compositor
/// worker does not need a winit or softbuffer type in this crate. A future GPU
/// backend can implement the same two methods with a texture upload and a
/// swapchain present.
pub trait PlatformPresenter: Send {
    /// Presents a complete window frame, including browser chrome.
    ///
    /// # Errors
    ///
    /// Returns the platform's failure text when the surface cannot be resized
    /// or presented.
    fn present_full(&mut self, frame: &[u32], width: u32, height: u32) -> Result<(), String>;

    /// Presents `frame`, updating only `damage` rectangles when the platform
    /// can. A caller that has damage information should use this instead of
    /// [`Self::present_full`]; the default implementation remains correct for a
    /// presenter that can only replace the whole surface.
    ///
    /// # Errors
    ///
    /// Returns the platform's failure text when the surface cannot be resized
    /// or presented.
    fn present_frame(
        &mut self,
        frame: &[u32],
        width: u32,
        height: u32,
        _damage: &[(u32, u32, u32, u32)],
    ) -> Result<(), String> {
        self.present_full(frame, width, height)
    }

    /// True if an otherwise successful call could not acquire a drawable
    /// (e.g. a newly shown or occluded window). Its pixels have not reached
    /// the platform; the shell must keep its damage and retry.
    fn needs_present_retry(&self) -> bool {
        false
    }

    /// Whether the installed native sink can consume the worker's original
    /// RGBA surface directly, without needing a packed CPU viewport.
    /// Other presenters retain the existing packed acceptance path.
    fn prefers_rgba_page(&self) -> bool {
        false
    }

    /// Ordinary drawable retries keep the existing low-frequency delay.
    /// A saturated GPU submission queue can wake sooner without busy polling.
    fn retry_delay(&self) -> Duration {
        Duration::from_millis(50)
    }

    /// A fatal GPU device error is different from transient drawable
    /// unavailability. The shell may replace that sink with CPU presentation.
    fn device_failed(&self) -> bool {
        false
    }

    /// Composites one page surface at `origin` into the last full frame and
    /// presents the window without touching the chrome.
    ///
    /// Returns the time spent in the platform present call on success.
    ///
    /// # Errors
    ///
    /// Returns the platform's failure text when no full frame has established
    /// the base surface yet, or when the present itself fails.
    fn present_page(
        &mut self,
        page: &Surface,
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String>;

    /// Present a page whose packed RGB representation is already available.
    /// GPU presenters may keep using the original RGBA surface; CPU presenters
    /// can reuse the shell's canonical packed pixels without converting twice.
    ///
    /// # Errors
    ///
    /// Returns the platform's failure text if presentation fails.
    fn present_packed_page(
        &mut self,
        page: &Surface,
        _packed_rgb: &[u32],
        origin_x: u32,
        origin_y: u32,
    ) -> Result<Duration, String> {
        self.present_page(page, origin_x, origin_y)
    }

    /// Present current page pixels and an already composited native overlay
    /// atomically. Presenters without overlay support must fail closed rather
    /// than showing a page with an erased scrollbar or other overlay.
    /// # Errors
    /// Returns the platform's failure text if the overlay or present fails.
    fn present_packed_page_with_overlay(
        &mut self,
        page: &Surface,
        packed_rgb: &[u32],
        origin_x: u32,
        origin_y: u32,
        overlay: Option<&PackedPageOverlay>,
    ) -> Result<Duration, String> {
        if overlay.is_some() {
            return Err("native page overlays are not supported".to_owned());
        }
        self.present_packed_page(page, packed_rgb, origin_x, origin_y)
    }
}

/// The platform presenter slot owned by the browser shell.
///
/// Installed after the window exists and emptied when it is destroyed. The
/// compositor worker never holds a presenter handle.
pub type SharedPresenter = Arc<Mutex<Option<Box<dyn PlatformPresenter>>>>;

#[must_use]
pub fn shared_presenter() -> SharedPresenter {
    Arc::new(Mutex::new(None))
}

/// The input of one scroll-compositing job.
///
/// The scroll position travels in [`render_core::worker::RenderIdentity`], so a
/// job and its completion share the same identity the rest of the pipeline
/// uses for supersession and coalescing. Everything else is a cheap clone of
/// state that already belongs to the page.
#[derive(Clone, Debug)]
pub struct CompositorScroll {
    /// Retained bands, when the accepted scene permits independent layering.
    pub compositor: Option<Arc<CompositorCache>>,
    /// Accepted physical scene and background. Required for fractional
    /// scrolls and for complex scenes with no safe retained layer extraction.
    pub exact_scene: Option<(Arc<PaintScene>, Color)>,
    pub images: ImageResources,
    pub content_height: f32,
    pub viewport_height: f32,
}

/// One completed scroll frame.
#[derive(Debug)]
pub struct CompositorFrame {
    pub surface: Surface,
    #[cfg(test)]
    diagnostics: Vec<render_core::paint::RasterDiagnostic>,
    /// Time spent inside the compositor worker for this frame.
    pub render_time: Duration,
    /// Thread that executed the frame. Used by the independent-thread test and
    /// useful in frame logs.
    pub worker_thread: std::thread::ThreadId,
    pub content_height: f32,
    pub viewport_height: f32,
}

/// The browser's dedicated scroll-compositing queue.
pub type CompositorWorker = RenderWorker<CompositorScroll, CompositorFrame>;

/// Starts the dedicated compositor worker.
///
/// `wake` is called after a frame is queued for collection, exactly like the
/// render worker's wake callback, so the event loop never polls on a timer.
///
/// # Errors
///
/// Returns the render worker's configuration or spawn error.
pub fn start_compositor_worker<W>(
    fonts: Arc<SystemFontBackend>,
    wake: W,
) -> Result<CompositorWorker, RenderWorkerStartError>
where
    W: Fn() + Send + Sync + 'static,
{
    RenderWorker::start(
        RenderWorkerOptions {
            // A page has one outstanding scroll frame at a time: a newer
            // scroll supersedes the older one. A small queue keeps a burst of
            // wheel events from retaining old surfaces.
            queue_capacity: 8,
            worker_count: 1,
        },
        move |job: RenderJob<CompositorScroll>, cancellation: &RenderCancellation| {
            let started = Instant::now();
            // Select one actual cancellation-aware raster control per frame.
            // The independent compositor may share large disjoint blit rows.
            let parallel_control = CompositorRasterControl { cancellation };
            #[cfg(test)]
            let probe_control = WorkerRasterControl {
                cancellation,
                probe_tab: job.identity.tab_id,
            };
            #[cfg(test)]
            let control: &dyn RasterControl =
                if fractional_tests::has_raster_cancel_probe(job.identity.tab_id) {
                    &probe_control
                } else {
                    &parallel_control
                };
            #[cfg(not(test))]
            let control: &dyn RasterControl = &parallel_control;
            let CompositorScroll {
                compositor,
                exact_scene,
                images,
                content_height,
                viewport_height,
            } = job.payload;
            // The retained cache is a physical-pixel scene; the identity's
            // scroll offset stays in CSS pixels like every other page metric.
            let device_scale =
                if job.identity.device_scale.is_finite() && job.identity.device_scale > 0.0 {
                    job.identity.device_scale
                } else {
                    1.0
                };
            let origin = PhysicalPoint {
                x: job.identity.scroll_offset.x * device_scale,
                y: job.identity.scroll_offset.y * device_scale,
            };
            if !origin.x.is_finite() || !origin.y.is_finite() {
                return Err(RenderFailure::Task(
                    "non-finite physical scroll offset".to_owned(),
                ));
            }
            let output = if let Some(compositor) = compositor.as_ref()
                && origin.x.fract() == 0.0
                && origin.y.fract() == 0.0
            {
                compositor.render(
                    origin,
                    fonts.as_ref() as &dyn GlyphMaskProvider,
                    Some(&images),
                    Some(control),
                )
            } else {
                // Fractional offsets and complex scenes without extractable
                // bands both replay the exact accepted physical scene. The
                // scroll worker stays independent of any pending restyle or
                // layout; never substitute stale/incomplete pixels.
                let (scene, background) = exact_scene.as_ref().ok_or_else(|| {
                    RenderFailure::Task("exact scroll has no accepted paint scene".to_owned())
                })?;
                CpuRasterizer
                    .rasterize_request(
                        RasterRequest::new(scene, *background, fonts.as_ref())
                            .with_images(&images)
                            .with_viewport_origin(origin),
                        control,
                    )
                    .map_err(|_| RenderFailure::Cancelled)?
            };
            cancellation.check()?;
            #[cfg(test)]
            tests::scroll_accepted_after_check(job.identity.tab_id);
            let render_time = started.elapsed();
            Ok(CompositorFrame {
                surface: output.surface,
                #[cfg(test)]
                diagnostics: output.diagnostics,
                render_time,
                worker_thread: std::thread::current().id(),
                content_height,
                viewport_height,
            })
        },
        wake,
    )
}

/// Presents a page surface through the installed platform sink.
///
/// Call only after the shell accepts a current active-page frame. A missing
/// sink, a platform error or an unavailable drawable returns `None`, so the
/// shell can use its ordinary redraw path.
#[must_use]
pub fn present_page(
    presenter: &SharedPresenter,
    page: &Surface,
    origin: (u32, u32),
) -> Option<Duration> {
    let mut presenter = presenter.lock().unwrap_or_else(PoisonError::into_inner);
    let sink = presenter.as_mut()?;
    let elapsed = sink.present_page(page, origin.0, origin.1).ok()?;
    // Do not mark the retained scroll frame as actually on-screen when the
    // swapchain only accepted its upload but could not provide a drawable.
    (!sink.needs_present_retry()).then_some(elapsed)
}

/// Reuse the already packed page pixels when the installed native presenter
/// supports them. The same drawable retry gate applies as for RGBA.
#[must_use]
pub fn present_packed_page(
    presenter: &SharedPresenter,
    page: &Surface,
    packed_rgb: &[u32],
    origin: (u32, u32),
) -> Option<Duration> {
    let mut presenter = presenter.lock().unwrap_or_else(PoisonError::into_inner);
    let sink = presenter.as_mut()?;
    let elapsed = sink
        .present_packed_page(page, packed_rgb, origin.0, origin.1)
        .ok()?;
    (!sink.needs_present_retry()).then_some(elapsed)
}

/// Presents a page and its native overlay in the same platform operation.
/// The drawable retry gate is identical to the existing packed path.
#[must_use]
pub fn present_packed_page_with_overlay(
    presenter: &SharedPresenter,
    page: &Surface,
    packed_rgb: &[u32],
    origin: (u32, u32),
    overlay: Option<&PackedPageOverlay>,
) -> Option<Duration> {
    let mut presenter = presenter.lock().unwrap_or_else(PoisonError::into_inner);
    let sink = presenter.as_mut()?;
    let elapsed = sink
        .present_packed_page_with_overlay(page, packed_rgb, origin.0, origin.1, overlay)
        .ok()?;
    (!sink.needs_present_retry()).then_some(elapsed)
}

impl RasterControl for RenderCancellation {
    #[inline]
    fn is_cancelled(&self) -> bool {
        RenderCancellation::is_cancelled(self)
    }
}

/// Only the dedicated scroll worker lends a CPU to independent blit rows.
/// Keep normal multi-worker raster tasks serial within each job.
struct CompositorRasterControl<'a> {
    cancellation: &'a RenderCancellation,
}

impl RasterControl for CompositorRasterControl<'_> {
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    fn allow_parallel_rows(&self) -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::thread::available_parallelism().is_ok_and(|count| count.get() >= 4)
        })
    }
}

#[cfg(test)]
struct WorkerRasterControl<'a> {
    cancellation: &'a RenderCancellation,
    probe_tab: u64,
}

#[cfg(test)]
impl RasterControl for WorkerRasterControl<'_> {
    fn is_cancelled(&self) -> bool {
        fractional_tests::before_raster_cancel_check(self.probe_tab);
        self.cancellation.is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use render_core::dom::DomRevision;
    use render_core::image::ImageResources;
    use render_core::layout::{FragmentId, PhysicalRect, PhysicalSize};
    use render_core::paint::{
        Color, CompositorCache, DisplayCommand, DisplayItem, DisplayItemId, DisplayList,
        PaintCoordinateSpace, PaintPhase, Surface,
    };

    use super::{
        CompositorScroll, PlatformPresenter, SharedPresenter, shared_presenter,
        start_compositor_worker,
    };
    use crate::font_backend::SystemFontBackend;
    use crate::worker::{RenderIdentity, RenderJob, RenderOffset, RenderViewport};

    #[test]
    fn skipped_swapchain_scroll_frame_is_not_reported_as_visible() {
        struct SkippingSink;
        impl PlatformPresenter for SkippingSink {
            fn present_full(
                &mut self,
                _frame: &[u32],
                _width: u32,
                _height: u32,
            ) -> Result<(), String> {
                Ok(())
            }
            fn needs_present_retry(&self) -> bool {
                true
            }
            fn present_page(
                &mut self,
                _page: &Surface,
                _x: u32,
                _y: u32,
            ) -> Result<Duration, String> {
                Ok(Duration::ZERO)
            }
        }

        let presenter = shared_presenter();
        *presenter.lock().expect("presenter") = Some(Box::new(SkippingSink));
        let page = Surface::new(2, 2, Color::rgb(1, 2, 3));
        assert_eq!(super::present_page(&presenter, &page, (0, 0)), None);
    }

    #[derive(Default)]
    struct RecordingPresenter {
        base: Vec<u32>,
        width: u32,
        height: u32,
        presents: Arc<Mutex<Vec<(u32, u32)>>>,
    }

    impl PlatformPresenter for RecordingPresenter {
        fn present_full(&mut self, frame: &[u32], width: u32, height: u32) -> Result<(), String> {
            self.base = frame.to_vec();
            self.width = width;
            self.height = height;
            Ok(())
        }

        fn present_page(
            &mut self,
            page: &Surface,
            origin_x: u32,
            origin_y: u32,
        ) -> Result<Duration, String> {
            let started = Instant::now();
            if self.width == 0 || self.height == 0 {
                return Err("no full frame has been presented yet".to_owned());
            }
            for row in 0..page.height() {
                for column in 0..page.width() {
                    let x = origin_x + column;
                    let y = origin_y + row;
                    if x >= self.width || y >= self.height {
                        continue;
                    }
                    let color = page.pixel(column, row).unwrap_or(Color::TRANSPARENT);
                    let index = (y * self.width + x) as usize;
                    self.base[index] = (u32::from(color.red) << 16)
                        | (u32::from(color.green) << 8)
                        | u32::from(color.blue);
                }
            }
            self.presents
                .lock()
                .expect("present log lock")
                .push((origin_x, origin_y));
            Ok(started.elapsed())
        }
    }

    fn install_presenter(presenter: &SharedPresenter, log: Arc<Mutex<Vec<(u32, u32)>>>) {
        let mut slot = presenter.lock().expect("presenter slot");
        *slot = Some(Box::new(RecordingPresenter {
            base: Vec::new(),
            width: 0,
            height: 0,
            presents: log,
        }));
    }

    fn compositor() -> Arc<CompositorCache> {
        let viewport = PhysicalSize {
            width: 80.0,
            height: 60.0,
        };
        let bounds = PhysicalRect::new(0.0, 0.0, 80.0, 160.0);
        let item = DisplayItem {
            id: DisplayItemId {
                source: None,
                fragment_hint: 0,
                phase: PaintPhase::Background,
                ordinal: 0,
            },
            fragment: FragmentId::from_index(0),
            source: None,
            bounds,
            coordinate_space: PaintCoordinateSpace::Document,
            command: DisplayCommand::SolidRect {
                rect: bounds,
                color: Color::WHITE,
            },
        };
        let list = DisplayList::from_items(DomRevision::default(), viewport, vec![item]);
        Arc::new(
            CompositorCache::from_display_list(Arc::new(list), Color::WHITE)
                .expect("the fixture is compositable"),
        )
    }

    fn identity(generation: u64, scroll_y: f32) -> RenderIdentity {
        RenderIdentity {
            tab_id: 1,
            generation,
            document_serial: 1,
            dom_revision: 1,
            element_scroll_generation: 0,
            viewport: RenderViewport {
                width: 80,
                height: 60,
            },
            scroll_offset: RenderOffset {
                x: 0.0,
                y: scroll_y,
            },
            device_scale: 1.0,
            external_styles_generation: 0,
            animation_time_millis: 0,
            dark_mode: false,
        }
    }

    /// The worker must run on its own thread and return a composed surface for
    /// each scroll position. Twenty sequential frames exercise the queue and
    /// the per-frame timing path; the generous upper bound catches a frame
    /// accidentally falling back to layout-scale work.
    #[test]
    fn twenty_scroll_frames_run_on_the_dedicated_thread() {
        let fonts = Arc::new(SystemFontBackend::load().expect("platform fonts load"));
        let presenter = shared_presenter();
        let presents = Arc::new(Mutex::new(Vec::new()));
        install_presenter(&presenter, Arc::clone(&presents));
        presenter
            .lock()
            .expect("presenter slot")
            .as_mut()
            .expect("presenter installed")
            .present_full(&vec![0x00ff_ffff; 80 * 70], 80, 70)
            .expect("the base window frame is presentable");
        let (sender, receiver) = mpsc::channel();
        let worker = start_compositor_worker(Arc::clone(&fonts), move || {
            let _ = sender.send(());
        })
        .expect("the compositor worker starts");
        let cache = compositor();
        let caller = std::thread::current().id();
        let mut worst = Duration::ZERO;
        for generation in 1..=20 {
            let scroll_y = f32::from(u16::try_from(generation * 4).expect("small fixture"));
            worker
                .submit(RenderJob {
                    identity: identity(generation, scroll_y),
                    source_snapshot: Arc::from("fixture"),
                    payload: CompositorScroll {
                        compositor: Some(Arc::clone(&cache)),
                        exact_scene: None,
                        images: ImageResources::default(),
                        content_height: 160.0,
                        viewport_height: 60.0,
                    },
                })
                .expect("the worker accepts a scroll job");
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut frame = None;
            while frame.is_none() {
                assert!(
                    Instant::now() < deadline,
                    "scroll frame {generation} never completed"
                );
                if receiver.recv_timeout(Duration::from_millis(50)).is_ok() {
                    for completed in worker.drain_latest() {
                        frame = completed.result.ok();
                    }
                }
            }
            let frame = frame.expect("a frame was produced");
            assert_ne!(
                frame.worker_thread, caller,
                "the frame must not be composed on the caller's thread"
            );
            assert_eq!(
                presents.lock().expect("present log").len(),
                usize::try_from(generation - 1).expect("small fixture"),
                "the worker must never present before the caller accepts the frame"
            );
            assert!(super::present_page(&presenter, &frame.surface, (0, 10)).is_some());
            assert_eq!(frame.surface.width(), 80);
            assert_eq!(frame.surface.height(), 60);
            assert_eq!(frame.surface.pixel(5, 5), Some(Color::WHITE));
            worst = worst.max(frame.render_time);
        }
        assert_eq!(
            presents.lock().expect("present log").len(),
            20,
            "every scroll frame reaches the platform surface"
        );
        assert_eq!(
            presents.lock().expect("present log")[0],
            (0, 10),
            "the page is composited below the browser chrome"
        );
        assert!(
            worst < Duration::from_secs(2),
            "a 80x60 scroll frame took {worst:?}"
        );
        worker.shutdown();
    }

    const SCROLL_ACCEPTED_TAB: u64 = 0x05c0_0011;
    type CancellationProbe = (mpsc::Sender<()>, mpsc::Receiver<()>);
    static SCROLL_ACCEPTED_GATE: Mutex<Option<CancellationProbe>> = Mutex::new(None);

    // Test-only deterministic rendezvous after the actual cancellation check.
    pub(super) fn scroll_accepted_after_check(tab_id: u64) {
        if tab_id != SCROLL_ACCEPTED_TAB {
            return;
        }
        let gate = SCROLL_ACCEPTED_GATE.lock().expect("probe gate").take();
        if let Some((entered, release)) = gate {
            entered.send(()).expect("probe waiter");
            release
                .recv_timeout(Duration::from_secs(10))
                .expect("probe released");
        }
    }

    #[test]
    fn cancel_after_check_never_presents_or_publishes() {
        let fonts = Arc::new(SystemFontBackend::load().expect("system fonts"));
        let presenter = shared_presenter();
        let presents = Arc::new(Mutex::new(Vec::new()));
        install_presenter(&presenter, Arc::clone(&presents));
        presenter
            .lock()
            .expect("presenter slot")
            .as_mut()
            .unwrap()
            .present_full(&vec![0x00ff_ffff; 80 * 70], 80, 70)
            .unwrap();
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        *SCROLL_ACCEPTED_GATE.lock().expect("probe gate") =
            Some((entered_sender, release_receiver));
        let worker = start_compositor_worker(fonts, || {}).expect("worker starts");
        let mut job_identity = identity(1, 40.0);
        job_identity.tab_id = SCROLL_ACCEPTED_TAB;
        worker
            .submit(RenderJob {
                identity: job_identity,
                source_snapshot: Arc::from("neutral-cancel-probe"),
                payload: CompositorScroll {
                    compositor: Some(compositor()),
                    exact_scene: None,
                    images: ImageResources::default(),
                    content_height: 160.0,
                    viewport_height: 60.0,
                },
            })
            .expect("worker accepts");
        entered_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("after cancellation check");
        assert!(presents.lock().unwrap().is_empty());
        worker.cancel_tab(SCROLL_ACCEPTED_TAB);
        release_sender.send(()).expect("release cancellation probe");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut accepted = 0;
        while worker.is_tab_busy(SCROLL_ACCEPTED_TAB) {
            accepted += worker.drain_latest().len();
            assert!(Instant::now() < deadline, "worker did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
        let count = presents.lock().expect("present log").len();
        assert_eq!(count, 0, "cancelled work must never reach the sink");
        assert_eq!(
            accepted, 0,
            "cancelled work must never publish a completion"
        );
        eprintln!(
            "SCROLL_ACCEPTED_CANCEL_AFTER_CHECK tab={SCROLL_ACCEPTED_TAB} cancelled=true presented={count} accepted={accepted}"
        );
        worker.shutdown();
    }
}

#[cfg(test)]
#[path = "compositor_fractional_tests.rs"]
mod fractional_tests;
