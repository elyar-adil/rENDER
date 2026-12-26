//! Temporary validation-only generation trace. No page text, URL, selector,
//! event properties, node identities or external data are logged.
use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use render_browser::worker::RenderIdentity;

static ENABLED: OnceLock<bool> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
static RECORDS: AtomicUsize = AtomicUsize::new(0);
const MAX_RECORDS: usize = 20_000;

pub(super) fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("RENDER_CLICK_GENERATION_TRACE").is_some())
}

pub(super) fn mark(event: &'static str, fields: fmt::Arguments<'_>) {
    if !enabled() {
        return;
    }
    let seq = RECORDS.fetch_add(1, Ordering::Relaxed);
    if seq >= MAX_RECORDS {
        if seq == MAX_RECORDS {
            eprintln!("UX_GEN_TRACE_LIMIT");
        }
        return;
    }
    let elapsed = START.get_or_init(Instant::now).elapsed().as_micros();
    eprintln!("UX_GEN_TRACE seq={seq} t_us={elapsed} event={event} {fields}");
}

pub(super) fn identity(event: &'static str, id: RenderIdentity, fields: fmt::Arguments<'_>) {
    mark(event, format_args!(
        "tab={} generation={} document={} revision={} external={} viewport={}x{} {}",
        id.tab_id, id.generation, id.document_serial, id.dom_revision,
        id.external_styles_generation, id.viewport.width, id.viewport.height, fields));
}

pub(super) fn event_label(label: &str) -> &'static str {
    match label {
        "pointerdown" => "pointerdown",
        "pointerup" => "pointerup",
        "mousedown" => "mousedown",
        "mouseup" => "mouseup",
        "click" => "click",
        "dblclick" => "dblclick",
        "pointermove" => "pointermove",
        "mousemove" => "mousemove",
        "submit" => "submit",
        _ => "other",
    }
}
