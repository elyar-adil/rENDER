//! Legacy font-free reference entry point. The browser WPT gate uses the same
//! runner with the real platform font backend; it does not treat missing
//! glyph masks as pixel matches.

use render_core::document::DocumentBackends;
use render_core::layout::SimpleTextMeasurer;
use render_core::paint::{NoGlyphMasks, ReferenceTextShaper};
use url::Url;

#[path = "support/wpt_reftests.rs"]
mod runner;

#[test]
#[ignore = "requires an official pinned WPT checkout and manifest"]
fn official_wpt_reftests() {
    runner::run_official_wpt_reftests(
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        "reference-no-fonts",
    );
}
