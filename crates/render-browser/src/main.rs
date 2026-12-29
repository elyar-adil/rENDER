//! Native browser shell for the self-owned Rust rendering pipeline.
// Explorer should start only the browser window. Keep the test harness and
// the separate render-headless and render-perf binaries on the console.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]
#![allow(clippy::cast_precision_loss)]
mod app;
#[cfg(test)]
mod app_tests;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod audio;
mod content_interaction;
mod diagnostics;
mod fetch_handles;
mod frame;
mod interaction_state;
mod page_selection;
mod page_source;
mod page_state;
mod platform_presenter;
mod profile;
mod render_worker;

use crate::app::BrowserApp;
use crate::page_source::load_initial_page;
use crate::render_worker::start_render_worker;
use render_browser::compositor::shared_presenter;
use render_browser::compositor::start_compositor_worker;
use render_browser::font_backend::SystemFontBackend;
use render_net::FetchConfig;
use render_net::HttpProxyConfig;
use render_net::HttpTransport;
use render_net::NetworkWorker;
use render_net::{CompletionWake, NetworkWorkerConfig};
use std::sync::Arc;
use winit::event_loop::ControlFlow;
use winit::event_loop::EventLoop;

const INITIAL_WIDTH: u32 = 1_180;

const INITIAL_HEIGHT: u32 = 780;

const SCROLL_LINE_PIXELS: f32 = 40.0;

const ACTIVE_PAGE_TURN_BUDGET: usize = 8;

const BACKGROUND_PAGE_TURN_BUDGET: usize = 2;

#[derive(Clone, Copy, Debug)]
enum UserEvent {
    RenderReady,
    CompositorReady,
    PipelineWake(Option<std::time::Instant>),
}

fn main() {
    #[cfg(target_os = "macos")]
    {
        if let Err(message) = browser_main() {
            eprintln!("error: {message}");
            std::process::exit(1);
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        // The interpreter and parser recurse deeply on minified real-world
        // scripts; the default main-thread stack overflows. Run the entire
        // event loop on a dedicated thread with a generous stack.
        let child = std::thread::Builder::new()
            .stack_size(512 * 1024 * 1024)
            .spawn(browser_main)
            .expect("spawn browser main thread");
        match child.join() {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                eprintln!("error: {message}");
                std::process::exit(1);
            }
            Err(panic_payload) => std::panic::resume_unwind(panic_payload),
        }
    }
}

fn browser_main() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    use winit::platform::windows::EventLoopBuilderExtWindows as _;
    #[cfg(target_os = "linux")]
    use winit::platform::x11::EventLoopBuilderExtX11 as _;
    let launch = load_initial_page().map_err(|error| error.to_string())?;
    let Some(initial) = launch.page else {
        return Ok(());
    };
    let fonts = Arc::new(SystemFontBackend::load().map_err(|error| error.to_string())?);
    let event_loop = {
        let mut builder = EventLoop::<UserEvent>::with_user_event();
        // The event loop lives on our dedicated big-stack thread for the
        // whole program lifetime; no other thread touches it. winit refuses to
        // build an event loop off the main thread on Linux unless told
        // otherwise, and the X11 and Wayland builders share that flag.
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        builder.with_any_thread(true);
        #[cfg(target_os = "macos")]
        if launch.screenshot.is_some() {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS as _};
            // No Dock icon and no activation for a measurement run.
            builder.with_activation_policy(ActivationPolicy::Accessory);
        }
        builder.build().map_err(|error| error.to_string())?
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = crate::profile::ProfileProxy::open(crate::profile::profile_directory());
    let transport = match proxy.setting() {
        None => HttpTransport::new(FetchConfig::default()),
        Some(crate::profile::ProxySetting::Direct) => {
            HttpTransport::with_http_proxy(FetchConfig::default(), None)
        }
        Some(crate::profile::ProxySetting::Address(address)) => {
            match HttpProxyConfig::parse(address) {
                Ok(config) => {
                    eprintln!("render-browser proxy: saved HTTP proxy applied");
                    HttpTransport::with_http_proxy(FetchConfig::default(), Some(config))
                }
                Err(error) => {
                    eprintln!(
                        "render-browser saved proxy is invalid ({error}); using a direct connection"
                    );
                    HttpTransport::with_http_proxy(FetchConfig::default(), None)
                }
            }
        }
    };
    let wake = CompletionWake::new({
        let proxy = event_loop.create_proxy();
        let trace = std::env::var_os("RENDER_PIPELINE_WAKE_TRACE").is_some();
        move || {
            let posted = trace.then(std::time::Instant::now);
            let _event_loop_closed = proxy.send_event(UserEvent::PipelineWake(posted));
        }
    });
    let network =
        NetworkWorker::start_with_config_and_wake(transport, NetworkWorkerConfig::default(), wake)
            .map_err(|error| error.to_string())?;
    let render_worker = start_render_worker(Arc::clone(&fonts), event_loop.create_proxy())
        .map_err(|error| error.to_string())?;
    let presenter = shared_presenter();
    let compositor_worker = match start_compositor_worker(Arc::clone(&fonts), {
        let proxy = event_loop.create_proxy();
        move || {
            let _event_loop_closed = proxy.send_event(UserEvent::CompositorReady);
        }
    }) {
        Ok(worker) => Some(worker),
        Err(error) => {
            eprintln!("render-browser dedicated compositor disabled: {error}");
            None
        }
    };
    let mut app = BrowserApp::new(
        initial,
        fonts,
        network,
        render_worker,
        compositor_worker,
        presenter,
        proxy,
    );
    if let Some((path, delay)) = launch.screenshot {
        app.schedule_screenshot(path, delay);
    }
    let run_result = event_loop
        .run_app(&mut app)
        .map_err(|error| error.to_string());
    run_result?;
    // Without this, a platform failure that stopped the event loop before the
    // deadline (for example when no window surface could be created) would
    // leave no PNG but still exit successfully.
    if app.screenshot.is_some() {
        return Err("the event loop stopped before the screenshot was written".to_owned());
    }
    Ok(())
}
