//! Actual static WPT reftests through the browser's production font backend.
//! The same font table supplies measurement, shaping and real glyph masks.
//! No test runs a remote script or reads a resource outside the pinned tree.

use render_browser::font_backend::SystemFontBackend;
use render_core::document::DocumentBackends;
use render_net::Url;

#[path = "../../render-core/tests/support/wpt_reftests.rs"]
mod runner;

#[test]
#[ignore = "requires an official pinned WPT checkout and manifest"]
fn official_wpt_reftests() {
    let fonts = SystemFontBackend::load().expect("real system fonts must be present for WPT");
    runner::run_official_wpt_reftests(
        DocumentBackends {
            text_measurer: &fonts,
            text_shaper: &fonts,
            glyph_masks: &fonts,
            // The selected static runner continues to report webfont and
            // image resources as unsupported rather than using fake glyphs.
            font_face_installer: None,
        },
        "system-fonts",
    );
}
