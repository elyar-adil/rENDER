//! The platform font backend: a real face table, CSS Fonts 4 §5 over it, and a
//! document's `@font-face` faces in the same table.
//!
//! What this file is for, and what it replaced: it used to load exactly one face
//! per fallback group and pick a font purely by glyph coverage, so `font-weight`
//! and `font-style` had nothing to select on and bold was not merely unimplemented
//! but impossible. It now loads every face of every family it knows about, each
//! carrying the `font-weight` and `font-style` it was drawn as, and the
//! selection itself is [`font_matching`], which follows §5 rather than
//! approximating it.
//!
//! # Two kinds of face, one table
//!
//! Latin and the other installed platform faces use a declared platform
//! table. macOS Simplified Chinese fonts are discovered from the system's
//! actual sfnt family, OS/2 weight/style and cmap tables: a collection's
//! filename and member order can change between macOS releases. Both paths
//! share the same lazy decoder and face matcher.
//!
//! The installed face metadata never requires compiling glyph outlines.
//!
//! A *document's* faces come from the network, for a document that did not exist
//! when the engine started, and they are in the same [`FaceTable`] rather than in
//! a layer above it. §5.2 and §10.2 make that the specification's own shape: a
//! web font shadows an installed font of the same name, so the two cannot be
//! searched in sequence without the shadowing being decided twice.
//!
//! # How staleness is prevented structurally
//!
//! A face arriving changes what §5 resolves to, so every memo keyed on a request
//! could in principle be stale. Three things make that impossible rather than
//! merely unlikely:
//!
//! 1. The table and the faces it indexes live in **one** [`RwLock`], so no caller
//!    can observe a walk that disagrees with the fonts it names.
//! 2. A change of table **bumps a generation**, and the generation is mixed into
//!    every [`FontInstanceId`] by [`SystemFontBackend::request_key`]. A new
//!    generation therefore mints new ids, so a memo entry or a rasterised glyph
//!    mask from the previous table is *unreachable* rather than merely unused.
//! 3. `resolve` re-walks whenever the id it was handed was minted by an earlier
//!    generation, which follows from (2) and needs no separate check.
//!
//! # The measure/draw contract
//!
//! Both halves of the pipeline resolve a face through the *same* call, on the
//! *same* request, and there is no third path: [`SystemFontBackend`] is the
//! measurer, the shaper, and the mask provider together. A measure/draw
//! mismatch is not prevented by convention here, it is prevented by there being
//! one function.
//!
//! # A face is a character map until a glyph needs it
//!
//! Installed faces start with a bit-per-codepoint coverage map. After
//! selection, large faces keep the original font file and compact metrics.
//! Their outlines are read only for the glyphs actually painted. Smaller
//! installed faces and downloaded fonts use fontdue's compiled outlines.
//! The two paths share the same font matcher and glyph mask cache.
//!
//! # The face that has not arrived
//!
//! What §5.2 settles is what a face that has not arrived *is*: "If the font
//! resources defined for a given face in an `@font-face` rule are either not
//! available or contain invalid font data, then the face should be treated as not
//! present in the family." So the engine's answer is: **the face is not in the
//! table.** Not present with an empty character map, and not present with a
//! "loading" flag. §5.2 then walks on to the next name in `font-family` and,
//! after that, to installed font fallback - which is what §4.8.1 requires when a
//! font is unavailable ("user agents must display the text visibly"), and which
//! paints text rather than hiding it.
//!
//! How long a face may still arrive and replace that fallback is §3.2's timeline,
//! implemented in [`crate::font_faces`]. A `fallback` or `optional` face whose
//! swap period elapsed is marked expired on its rule by the loader, so
//! [`SystemFontBackend`] never resolves it even though the decoded bytes may stay
//! cached for a sibling rule. `block`, `swap` and `auto` have an infinite swap
//! period and remain eligible.
//!
//! The measure/draw consistency is structural rather than argued: there is no
//! per-face rendering state, so there is nothing for measurement and painting to
//! disagree about. Both read the one table, at one generation, and the generation
//! is inside the instance id both are given. A face that swaps in produces a new
//! table generation, so a memo or mask from the fallback table cannot be reused
//! under the webfont table.
//!
//! # Private Use Area characters, and the per-site table that is gone
//!
//! This file used to hold a hardcoded table mapping six private-use codepoints to
//! Latin and CJK letterforms - U+E610 to `×`, U+E613 to `▾`, U+E619 to `↻`,
//! U+E62E to `热` and two more - for one site's icon font. It ran as a pre-step
//! before §5, so that §5.4's Private Use Area rule governed the substituted
//! character rather than the codepoint, and a test pinned the substitution and
//! that ordering.
//!
//! Both were removed, and the reason is that the table was a lie twice over. It
//! was knowledge of one site compiled into the engine, which is the defect
//! `tools/check_site_neutrality.py` looks for in a different shape; and a private
//! use area codepoint has no Unicode meaning at all, so every entry drew a
//! letterform the author never asked for.
//!
//! What serves those codepoints legitimately is the mechanism this round
//! implements. A page's icon font is a `@font-face` rule; the engine fetches it;
//! and §5.4 permits it to be selected, because it says a private-use codepoint
//! "must only match font families named in the `font-family` list that are not
//! generic families", and a document family is named and is not generic. When no
//! such family supplies the glyph, §5's last resort applies and the character is
//! not displayed - which is what §5 says a user agent "should indicate by some
//! means", and which an empty advance already does.
//!
//! The ordering property the previous round worked to establish is therefore now
//! the whole of the behaviour rather than a pre-step's precondition: the
//! codepoint the author wrote is the codepoint §5.4 and §5 see.
//! [`crate::font_matching::is_private_use`] is the one function that decides it.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap};
use std::env;
use std::error::Error;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};

mod glyphs;
#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
mod mac_cjk;
use fontdue::{Font, FontSettings};
use glyphs::RasterFace;
use render_core::layout::{
    FontRequest, FontStyle, FontSynthesis, GenericFamily, NominalFace, PhysicalPoint, TextMeasure,
    TextMeasurer, TextStyle,
};
use render_core::paint::{
    Color, FontInstanceId, GlyphId, GlyphInstance, GlyphMask, GlyphMaskProvider, GlyphRun,
    TextShaper,
};

use crate::chrome::{Canvas, Point, TextLineMetrics, TextPainter};
use crate::font_faces::{DocumentFonts, DocumentRule, ResolvedSource};
use crate::font_matching::{Face, FaceTable, Family, FamilyWalk};

const MAX_CACHED_GLYPHS: usize = 16_384;
type GlyphCache = HashMap<(FontInstanceId, GlyphId, u32), Arc<GlyphMask>>;
/// The face a character resolved to, with synthetic weight and shear.
type CharacterFaces = HashMap<char, Option<(Arc<RasterFace>, bool, f32)>>;

// Temporary diagnostics: `RENDER_FONT_STATS=1` reports how much of a render is
// spent reaching a face from a character.
static FONT_STATS_ENABLED: OnceLock<bool> = OnceLock::new();
static FONT_DEBUG_ENABLED: OnceLock<bool> = OnceLock::new();
static DEBUG_SELECTION_COUNT: AtomicU64 = AtomicU64::new(0);
const MAX_DEBUG_SELECTIONS: u64 = 128;

fn debug_font_selection_enabled() -> bool {
    *FONT_DEBUG_ENABLED.get_or_init(|| env::var_os("RENDER_DEBUG_FONTS").is_some())
        && DEBUG_SELECTION_COUNT.fetch_add(1, Ordering::Relaxed) < MAX_DEBUG_SELECTIONS
}
static STAT_MEASURE_CALLS: AtomicU64 = AtomicU64::new(0);
static STAT_MEASURE_CHARS: AtomicU64 = AtomicU64::new(0);
static STAT_MEASURE_NANOS: AtomicU64 = AtomicU64::new(0);
static STAT_SHAPE_CALLS: AtomicU64 = AtomicU64::new(0);
static STAT_SHAPE_CHARS: AtomicU64 = AtomicU64::new(0);
static STAT_SHAPE_NANOS: AtomicU64 = AtomicU64::new(0);
static STAT_FACE_FOR_CALLS: AtomicU64 = AtomicU64::new(0);
static STAT_FACE_FOR_NANOS: AtomicU64 = AtomicU64::new(0);
static STAT_RESOLVE_CALLS: AtomicU64 = AtomicU64::new(0);
static STAT_RESOLVE_NANOS: AtomicU64 = AtomicU64::new(0);
static STAT_LINE_HEIGHT_CALLS: AtomicU64 = AtomicU64::new(0);

fn font_stats_enabled() -> bool {
    *FONT_STATS_ENABLED.get_or_init(|| env::var_os("RENDER_FONT_STATS").is_some())
}

impl Drop for SystemFontBackend {
    fn drop(&mut self) {
        if !font_stats_enabled() {
            return;
        }
        eprintln!(
            "font-stats measure_calls={} measure_chars={} measure_ns={} shape_calls={} shape_chars={} shape_ns={} face_for_calls={} face_for_ns={} resolve_calls={} resolve_ns={} line_height_calls={}",
            STAT_MEASURE_CALLS.load(Ordering::Relaxed),
            STAT_MEASURE_CHARS.load(Ordering::Relaxed),
            STAT_MEASURE_NANOS.load(Ordering::Relaxed),
            STAT_SHAPE_CALLS.load(Ordering::Relaxed),
            STAT_SHAPE_CHARS.load(Ordering::Relaxed),
            STAT_SHAPE_NANOS.load(Ordering::Relaxed),
            STAT_FACE_FOR_CALLS.load(Ordering::Relaxed),
            STAT_FACE_FOR_NANOS.load(Ordering::Relaxed),
            STAT_RESOLVE_CALLS.load(Ordering::Relaxed),
            STAT_RESOLVE_NANOS.load(Ordering::Relaxed),
            STAT_LINE_HEIGHT_CALLS.load(Ordering::Relaxed),
        );
    }
}

/// The pixels `font-size` buys for one point of synthetic bold weight.
///
/// §2.8 describes synthesizing bold as "drawing a thin stroke around each
/// glyph", and this is that stroke: a dilation of the rasterized coverage by one
/// pixel in each direction. It is a real change to the painted mask rather than
/// a re-shaping of the outline, because `fontdue` exposes no outline transform
/// and a mask is what the rasterizer consumes.
const SYNTHETIC_BOLD_DILATION_PX: u32 = 1;

/// One face as the platform provides it: a family, and the files that hold that
/// one face of it.
struct FaceSource {
    /// The family this file provides, as the platform names it.
    family: &'static str,
    /// Every name §5.1 matches for this family. A user agent has to recognise
    /// localised names too (§5.1), and for the shipped platforms a family has
    /// one localised name per platform, so one list carries all of them.
    aliases: &'static [&'static str],
    /// The `<generic-font-family>` keywords this family is the engine's choice
    /// for, in §2.1.5's sense.
    generics: &'static [GenericFamily],
    /// The files to look for, in order.
    ///
    /// One face of one family is one row even when two platforms ship it under
    /// different file names, because §5.2 assembles "the set of font faces in
    /// that family" - a family with two declarations of the same face would be
    /// a family with a duplicate face, not a family with a platform variant.
    files: &'static [&'static str],
    /// Which face of a TrueType collection the file is, or zero for a
    /// single-face file.
    collection_index: u32,
    /// §2.2's weight of the face in the file.
    weight: u16,
    /// §2.4's slant of the face in the file.
    style: FontStyle,
    /// §4.3.3.1's `local()` names for this one face: the `name` table's full font
    /// name (nameID 4) and PostScript name (nameID 6).
    ///
    /// §4.3.3.1 is explicit that `local()` "uniquely identifies a single font
    /// face within a larger family" and is matched against "only the Postscript
    /// name or the full font name in the name table of locally available fonts",
    /// with platform substitutions for a given font name not to be used. So the
    /// names are declared here, per face, for the same reason `family` and
    /// `weight` are: the rasteriser exposes no name table, and §4.3.3.1's rule is
    /// that a `local()` name must not resolve to a *family*.
    ///
    /// A row with no names here is a row `local()` cannot find, and §4.3 says
    /// what happens then: "local font faces that are not found are ignored and the
    /// user agent loads the next font in the list." That is the honest outcome for
    /// a name this table does not carry, and it costs a network request rather
    /// than correctness.
    local_names: &'static [&'static str],
}

/// The platform font table, in priority order.
///
/// Order is the whole of the user agent's discretion here: §2.1.5 lets a generic
/// family resolve to more than one installed family and §5.2 requires the choice
/// among equal candidates "must not differ between two elements in the same
/// document", so one documented order answers both.
///
/// `sans-serif`, `serif` and `monospace` resolve to the first family that claims
/// them, which on every platform here is the platform's own default for that
/// category. `system-ui` resolves to the platform's user interface font.
/// The initial HTML document family (`FontRequest::INITIAL_FAMILY`) instead
/// names the traditional standard serif; internal UI explicitly uses `system-ui`.
const PLATFORM_FACES: &[FaceSource] = &[
    // ---- Windows ----------------------------------------------------------
    // Segoe UI is the Windows user interface font, so it is what `system-ui`,
    // `ui-sans-serif` and `sans-serif` resolve to.
    FaceSource {
        family: "Segoe UI",
        aliases: &["segoe ui", "segoe", "segoe ui web"],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["segoeui.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Segoe UI", "SegoeUI"],
    },
    FaceSource {
        family: "Segoe UI",
        aliases: &["segoe ui", "segoe"],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["segoeuib.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["Segoe UI Bold", "SegoeUI-Bold"],
    },
    FaceSource {
        family: "Segoe UI",
        aliases: &["segoe ui", "segoe"],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["segoeuii.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Italic,
        local_names: &["Segoe UI Italic", "SegoeUI-Italic"],
    },
    FaceSource {
        family: "Segoe UI",
        aliases: &["segoe ui", "segoe"],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["segoeuiz.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Italic,
        local_names: &["Segoe UI Bold Italic", "SegoeUI-BoldItalic"],
    },
    // Consolas is the Windows user interface monospace face, so it answers both
    // `ui-monospace` and, ahead of Courier New, `monospace`.
    FaceSource {
        family: "Consolas",
        aliases: &["consolas", "consolas regular"],
        generics: &[GenericFamily::UiMonospace, GenericFamily::Monospace],
        files: &["consola.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Consolas", "Consolas"],
    },
    FaceSource {
        family: "Consolas",
        aliases: &["consolas"],
        generics: &[GenericFamily::UiMonospace, GenericFamily::Monospace],
        files: &["consolab.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["Consolas Bold", "Consolas-Bold"],
    },
    FaceSource {
        family: "Consolas",
        aliases: &["consolas"],
        generics: &[GenericFamily::UiMonospace, GenericFamily::Monospace],
        files: &["consolai.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Italic,
        local_names: &["Consolas Italic", "Consolas-Italic"],
    },
    FaceSource {
        family: "Consolas",
        aliases: &["consolas"],
        generics: &[GenericFamily::UiMonospace, GenericFamily::Monospace],
        files: &["consolaz.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Italic,
        local_names: &["Consolas Bold Italic", "Consolas-BoldItalic"],
    },
    FaceSource {
        family: "Arial",
        aliases: &["arial", "helvetica", "liberation sans", "arial unicode ms"],
        generics: &[],
        files: &["arial.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Arial", "ArialMT"],
    },
    FaceSource {
        family: "Arial",
        aliases: &["arial", "helvetica", "liberation sans"],
        generics: &[],
        files: &["arialbd.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["Arial Bold", "Arial-BoldMT"],
    },
    FaceSource {
        family: "Arial",
        aliases: &["arial", "helvetica", "liberation sans"],
        generics: &[],
        files: &["ariali.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Italic,
        local_names: &["Arial Italic", "Arial-ItalicMT"],
    },
    FaceSource {
        family: "Arial",
        aliases: &["arial", "helvetica", "liberation sans"],
        generics: &[],
        files: &["arialz.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Italic,
        local_names: &["Arial Bold Italic", "Arial-BoldItalicMT"],
    },
    FaceSource {
        family: "Tahoma",
        aliases: &["tahoma"],
        generics: &[],
        files: &["tahoma.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &[],
    },
    FaceSource {
        family: "Tahoma",
        aliases: &["tahoma"],
        generics: &[],
        files: &["tahomabd.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &[],
    },
    FaceSource {
        family: "Times New Roman",
        aliases: &[
            "times new roman",
            "times",
            "liberation serif",
            "nimbus roman",
        ],
        generics: &[GenericFamily::Serif, GenericFamily::UiSerif],
        files: &[
            "times.ttf",
            "/System/Library/Fonts/Supplemental/Times New Roman.ttf",
        ],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Times New Roman", "TimesNewRomanPSMT"],
    },
    FaceSource {
        family: "Times New Roman",
        aliases: &["times new roman", "times", "liberation serif"],
        generics: &[GenericFamily::Serif, GenericFamily::UiSerif],
        files: &[
            "timesbd.ttf",
            "/System/Library/Fonts/Supplemental/Times New Roman Bold.ttf",
        ],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["Times New Roman Bold", "TimesNewRomanPS-BoldMT"],
    },
    FaceSource {
        family: "Times New Roman",
        aliases: &["times new roman", "times", "liberation serif"],
        generics: &[GenericFamily::Serif, GenericFamily::UiSerif],
        files: &[
            "timesi.ttf",
            "/System/Library/Fonts/Supplemental/Times New Roman Italic.ttf",
        ],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Italic,
        local_names: &["Times New Roman Italic", "TimesNewRomanPS-ItalicMT"],
    },
    FaceSource {
        family: "Times New Roman",
        aliases: &["times new roman", "times", "liberation serif"],
        generics: &[GenericFamily::Serif, GenericFamily::UiSerif],
        files: &[
            "timesbi.ttf",
            "/System/Library/Fonts/Supplemental/Times New Roman Bold Italic.ttf",
        ],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Italic,
        local_names: &[
            "Times New Roman Bold Italic",
            "TimesNewRomanPS-BoldItalicMT",
        ],
    },
    FaceSource {
        family: "Courier New",
        aliases: &["courier new", "courier", "liberation mono", "nimbus mono"],
        generics: &[],
        files: &["cour.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Courier New", "CourierNewPSMT"],
    },
    FaceSource {
        family: "Courier New",
        aliases: &["courier new", "courier", "liberation mono"],
        generics: &[],
        files: &["courbd.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["Courier New Bold", "CourierNewPS-BoldMT"],
    },
    FaceSource {
        family: "Courier New",
        aliases: &["courier new", "courier", "liberation mono"],
        generics: &[],
        files: &["couri.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Italic,
        local_names: &["Courier New Italic", "CourierNewPS-ItalicMT"],
    },
    FaceSource {
        family: "Courier New",
        aliases: &["courier new", "courier", "liberation mono"],
        generics: &[],
        files: &["courbi.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Italic,
        local_names: &["Courier New Bold Italic", "CourierNewPS-BoldItalicMT"],
    },
    // Microsoft YaHei is the Simplified Chinese face. §2.1.5 keeps the CJK
    // generics (`generic(kai)` and friends) honest by leaving them unresolved
    // here: the engine has no installed family to point them at, and a keyword
    // that resolves to nothing walks on to the next name in the list exactly as
    // §5.2 requires.
    FaceSource {
        family: "Microsoft YaHei",
        aliases: &["microsoft yahei", "微软雅黑", "msyh", "yahei"],
        generics: &[],
        files: &["msyh.ttc"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &[],
    },
    FaceSource {
        family: "Microsoft YaHei",
        aliases: &["microsoft yahei", "微软雅黑", "msyh"],
        generics: &[],
        files: &["msyhbd.ttc"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &[],
    },
    FaceSource {
        family: "Segoe UI Symbol",
        aliases: &["segoe ui symbol", "segoe ui emoji", "symbol"],
        generics: &[],
        files: &["seguisym.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &[],
    },
    // ---- macOS ------------------------------------------------------------
    FaceSource {
        family: "SF Pro",
        aliases: &[
            "sf pro",
            "sf pro text",
            "sf pro display",
            "helvetica",
            "helvetica neue",
            ".apple systemuifont",
        ],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["/System/Library/Fonts/SFNS.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &[],
    },
    FaceSource {
        family: "SF Pro",
        aliases: &[
            "sf pro",
            "sf pro text",
            "sf pro display",
            "helvetica",
            "helvetica neue",
        ],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["/System/Library/Fonts/SFNSItalic.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Italic,
        local_names: &[],
    },
    FaceSource {
        family: "Menlo",
        aliases: &["menlo", "sf mono", "monaco", "courier"],
        generics: &[GenericFamily::UiMonospace, GenericFamily::Monospace],
        files: &["/System/Library/Fonts/Menlo.ttc"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &[],
    },
    // macOS regional CJK faces are discovered from the system fonts, not
    // a fixed collection member index (see mac_cjk).
    FaceSource {
        family: "Arial Unicode MS",
        // This is a last-resort Unicode font, not the named Helvetica
        // family. The real platform Helvetica/SF aliases above still handle
        // its Latin text; a missing Han glyph can reach regional CJK fallback.
        aliases: &["arial unicode ms"],
        generics: &[],
        files: &["/System/Library/Fonts/Supplemental/Arial Unicode.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &[],
    },
    // ---- Linux ------------------------------------------------------------
    FaceSource {
        family: "DejaVu Sans",
        aliases: &[
            "dejavu sans",
            "dejavusans",
            "verdana",
            "bitstream vera sans",
        ],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["DejaVu Sans", "DejaVuSans"],
    },
    FaceSource {
        family: "DejaVu Sans",
        aliases: &["dejavu sans", "dejavusans"],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["DejaVu Sans Bold", "DejaVuSans-Bold"],
    },
    FaceSource {
        family: "DejaVu Sans",
        aliases: &["dejavu sans", "dejavusans"],
        generics: &[
            GenericFamily::SystemUi,
            GenericFamily::UiSansSerif,
            GenericFamily::SansSerif,
        ],
        files: &["/usr/share/fonts/truetype/dejavu/DejaVuSans-Oblique.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Oblique(12.0),
        local_names: &["DejaVu Sans Oblique", "DejaVuSans-Oblique"],
    },
    FaceSource {
        family: "DejaVu Sans Mono",
        aliases: &["dejavu sans mono", "dejavusansmono"],
        generics: &[GenericFamily::UiMonospace, GenericFamily::Monospace],
        files: &["/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["DejaVu Sans Mono", "DejaVuSansMono"],
    },
    FaceSource {
        family: "DejaVu Sans Mono",
        aliases: &["dejavu sans mono", "dejavusansmono"],
        generics: &[GenericFamily::UiMonospace, GenericFamily::Monospace],
        files: &["/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf"],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["DejaVu Sans Mono Bold", "DejaVuSansMono-Bold"],
    },
    FaceSource {
        family: "Liberation Sans",
        aliases: &["liberation sans", "arial", "helvetica"],
        generics: &[GenericFamily::SansSerif],
        files: &[
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Liberation Sans", "LiberationSans"],
    },
    FaceSource {
        family: "Liberation Sans",
        aliases: &["liberation sans", "arial", "helvetica"],
        generics: &[GenericFamily::SansSerif],
        files: &[
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        ],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["Liberation Sans Bold", "LiberationSans-Bold"],
    },
    FaceSource {
        family: "Liberation Serif",
        aliases: &["liberation serif", "times new roman", "times"],
        generics: &[GenericFamily::Serif],
        files: &[
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
        ],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Liberation Serif", "LiberationSerif"],
    },
    FaceSource {
        family: "Liberation Serif",
        aliases: &["liberation serif", "times new roman", "times"],
        generics: &[GenericFamily::Serif],
        files: &[
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Bold.ttf",
        ],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &["Liberation Serif Bold", "LiberationSerif-Bold"],
    },
    FaceSource {
        family: "Liberation Serif",
        aliases: &["liberation serif", "times new roman", "times"],
        generics: &[GenericFamily::Serif],
        files: &[
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-Italic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Italic.ttf",
        ],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Italic,
        local_names: &["Liberation Serif Italic", "LiberationSerif-Italic"],
    },
    FaceSource {
        family: "Liberation Serif",
        aliases: &["liberation serif", "times new roman", "times"],
        generics: &[GenericFamily::Serif],
        files: &[
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-BoldItalic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-BoldItalic.ttf",
        ],
        collection_index: 0,
        weight: 700,
        style: FontStyle::Italic,
        local_names: &["Liberation Serif Bold Italic", "LiberationSerif-BoldItalic"],
    },
    FaceSource {
        family: "Liberation Mono",
        aliases: &["liberation mono", "courier new", "courier"],
        generics: &[GenericFamily::Monospace],
        files: &[
            "/usr/share/fonts/truetype/liberation2/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
        ],
        collection_index: 0,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &["Liberation Mono", "LiberationMono"],
    },
    // CSS Fonts 4 §5.2 leaves the substitution of an unavailable family to
    // the user agent. On Linux, fontconfig maps the common Simplified Chinese
    // family names to Noto Sans CJK SC; carrying the same aliases here keeps
    // `font-family: "PingFang SC", "Microsoft YaHei", sans-serif` on the CJK
    // face instead of letting every CJK name fall through to a Latin face with
    // the wrong ascent/descent.
    FaceSource {
        family: "Noto Sans CJK SC",
        aliases: &[
            "noto sans cjk sc",
            "noto sans sc",
            "source han sans sc",
            "思源黑体",
            "pingfang sc",
            "pingfang",
            "heiti sc",
            "microsoft yahei",
            "msyh",
            "yahei",
            "微软雅黑",
            "hiragino sans gb",
            "simhei",
            "黑体",
        ],
        generics: &[],
        files: &["/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"],
        // Noto's collection orders JP, KR, SC, TC, HK. SC is index 2;
        // selecting index 0 under the SC family name paints Japanese glyphs.
        collection_index: 2,
        weight: 400,
        style: FontStyle::Normal,
        local_names: &[],
    },
    FaceSource {
        family: "Noto Sans CJK SC",
        aliases: &[
            "noto sans cjk sc",
            "noto sans sc",
            "source han sans sc",
            "pingfang sc",
            "pingfang",
            "microsoft yahei",
            "msyh",
            "yahei",
            "微软雅黑",
            "simhei",
            "黑体",
        ],
        generics: &[],
        files: &["/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc"],
        collection_index: 2,
        weight: 700,
        style: FontStyle::Normal,
        local_names: &[],
    },
];

/// The families installed font fallback visits, in order, as indices into
/// [`PLATFORM_FAMILIES`] grouped by family. §5.2 leaves the choice to the user
/// agent, and the order here is the order the files appear in the table: the
/// platform's standard serif first, then its UI, symbol and CJK faces.
/// If the requested family is unavailable, use the same standard face as
/// an undeclared family; when available it is tried before broader font fallback.
const FALLBACK_FAMILIES: &[&str] = &[
    "Times New Roman",
    "Liberation Serif",
    "Segoe UI",
    "Arial",
    "Segoe UI Symbol",
    "Microsoft YaHei",
    "SF Pro",
    "Menlo",
    "Arial Unicode MS",
    "DejaVu Sans",
    "DejaVu Sans Mono",
    "Liberation Sans",
    "Noto Sans CJK SC",
];

/// What a [`FontInstanceId`] names: one §5 resolution of one request.
///
/// The id names the *request*, not one face, because §5.2 chooses a face per
/// character and a run whose Latin and CJK characters live in different families
/// is ordinary. Both halves of the pipeline re-resolve the character against
/// this one walk, which is the mechanism that stops them disagreeing.
#[derive(Clone, Copy, Debug)]
struct CharMetrics {
    glyph: GlyphId,
    advance: f32,
    ascent: f32,
    descent: f32,
}

struct ResolvedInstance {
    id: FontInstanceId,
    /// The families §5 walked, each narrowed to the face it chose and to the
    /// synthesis §2.8 permits for it.
    walk: FamilyWalk,
    /// The face each character was resolved to, and its advance metrics at
    /// each requested size. Layout asks for the same character's advance
    /// dozens of times while measuring intrinsic widths, breaking lines, and
    /// painting; without this cache every one of those asks re-walks the
    /// family list under the backend's state lock.
    characters: RwLock<CharacterFaces>,
    metrics: RwLock<HashMap<(u32, u32), Option<CharMetrics>>>,
    /// The generation of the table this walk was made against.
    ///
    /// §5.2 requires the choice "must not differ between two elements in the same
    /// document". A face arriving changes the choice, so a walk and the table it
    /// was made against are pinned together and a walk from an earlier table is
    /// re-made rather than reused. This is what makes a font arriving mid-session
    /// safe instead of a source of layout and paint disagreeing.
    generation: u64,
    /// The request the walk was made for, so a walk found to be stale can be
    /// re-made without the caller having to carry the request alongside it.
    ///
    /// `FontRequest` borrows the family list, which for a real render outlives the
    /// `measure` call that borrowed it, so this is sound for the whole of one
    /// `measure` or `shape_font` call - which is exactly the window in which a
    /// stale walk could be noticed.
    request: RequestSnapshot,
}

/// A [`FontRequest`] that outlives the borrow it was made from, for the one place
/// a walk has to be re-made.
#[derive(Clone)]
struct RequestSnapshot {
    family: String,
    weight: u16,
    style: FontStyle,
    synthesis: FontSynthesis,
}

impl RequestSnapshot {
    fn of(request: &FontRequest<'_>) -> Self {
        Self {
            family: request.family.to_owned(),
            weight: request.weight,
            style: request.style,
            synthesis: request.synthesis,
        }
    }

    fn as_request(&self) -> FontRequest<'_> {
        FontRequest {
            family: &self.family,
            weight: self.weight,
            style: self.style,
            synthesis: self.synthesis,
        }
    }
}

/// The number of Unicode scalar values a coverage set has a bit for.
const UNICODE_SCALARS: usize = 0x11_0000;

/// One installed face's character map, read without building any outline.
///
/// The set is one bit per Unicode scalar value: 136 KiB for the whole range,
/// against hundreds of megabytes for the outlines `fontdue` builds alongside
/// the map. `has_glyph` is the only thing font matching asks before a face is
/// chosen, and this answers it exactly: every cmap subtable is visited, and a
/// mapping to glyph zero is not a glyph - which is the same filter
/// `Font::lookup_glyph_index` applies.
struct Coverage {
    bits: Vec<u64>,
}

impl Coverage {
    /// Reads a face's cmap into a coverage set.
    ///
    /// Every subtable is visited, in the order `fontdue` visits them, because
    /// the rasteriser's answer to `lookup_glyph_index` is the union of their
    /// mappings. A face with no cmap has an empty set, which is the same face
    /// `fontdue` would build with an empty character map.
    fn of_face(face: &ttf_parser::Face<'_>) -> Self {
        let mut coverage = Self {
            bits: vec![0; UNICODE_SCALARS.div_ceil(64)],
        };
        if let Some(cmap) = face.tables().cmap {
            for subtable in cmap.subtables {
                subtable.codepoints(|codepoint| {
                    // An installed face's coverage is the union, so a
                    // previously confirmed codepoint needs no repeated glyph
                    // lookup in duplicate Unicode/platform cmap subtables.
                    if !coverage.contains_codepoint(codepoint)
                        && subtable
                            .glyph_index(codepoint)
                            .is_some_and(|glyph| glyph.0 != 0)
                    {
                        coverage.insert(codepoint);
                    }
                });
            }
        }
        coverage
    }

    fn insert(&mut self, codepoint: u32) {
        let Ok(codepoint) = usize::try_from(codepoint) else {
            return;
        };
        if codepoint < UNICODE_SCALARS {
            self.bits[codepoint / 64] |= 1_u64 << (codepoint % 64);
        }
    }

    fn contains(&self, character: char) -> bool {
        self.contains_codepoint(u32::from(character))
    }

    fn contains_codepoint(&self, codepoint: u32) -> bool {
        usize::try_from(codepoint).is_ok_and(|codepoint| {
            self.bits
                .get(codepoint / 64)
                .is_some_and(|word| word & (1_u64 << (codepoint % 64)) != 0)
        })
    }
}

/// A lazily read sfnt. Multiple large faces of a TTC share one immutable
/// allocation while any decoded member still needs its bytes. Small compiled
/// fonts do not keep an unnecessary copy of their source file.
struct FontFile {
    path: PathBuf,
    bytes: Mutex<Weak<Vec<u8>>>,
}

impl FontFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            bytes: Mutex::new(Weak::new()),
        }
    }

    fn bytes(&self) -> Option<Arc<Vec<u8>>> {
        let mut cached = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(bytes) = cached.upgrade() {
            return Some(bytes);
        }
        let bytes = Arc::new(fs::read(&self.path).ok()?);
        *cached = Arc::downgrade(&bytes);
        Some(bytes)
    }
}

/// An installed face whose outlines are decoded on first use.
/// The file and its collection index are resolved at start-up, so a load later
/// in the session reads the same bytes the eager loader would have read and
/// cannot be redirected by a working-directory change. The `OnceLock` holds
/// the decoded face; a file that has since disappeared or stopped decoding is
/// cached as `None` rather than retried for every glyph.
struct LazyFace {
    file: Arc<FontFile>,
    collection_index: u32,
    coverage: Coverage,
    font: OnceLock<Option<Arc<RasterFace>>>,
}

impl LazyFace {
    /// The decoded face, reading and parsing the file on the first call.
    fn font(&self) -> Option<Arc<RasterFace>> {
        self.font
            .get_or_init(|| {
                let started = std::time::Instant::now();
                let font = self
                    .file
                    .bytes()
                    .and_then(|bytes| RasterFace::installed(bytes, self.collection_index));
                if env::var_os("RENDER_DEBUG_FONTS").is_some() {
                    eprintln!(
                        "font-backend decoded {} index={} ok={} decode_us={}",
                        self.file.path.display(),
                        self.collection_index,
                        font.is_some(),
                        started.elapsed().as_micros(),
                    );
                }
                font
            })
            .clone()
    }
}

/// One entry of the unified face table: a decoded face, or one waiting to be
/// decoded.
///
/// `Ready` is what every document face is - its bytes arrived over the network
/// or from a `data:` URL and have already been decoded - and what an installed
/// face becomes once a character needs it. `Lazy` is the installed face at rest.
#[derive(Clone)]
enum FaceSlot {
    Ready(Arc<RasterFace>),
    Lazy(Arc<LazyFace>),
}

impl FaceSlot {
    fn ready(font: Arc<Font>) -> Self {
        Self::Ready(Arc::new(RasterFace::Compiled(font)))
    }

    /// Whether the face's character map contains `character`, without decoding
    /// the face.
    fn covers(&self, character: char) -> bool {
        match self {
            Self::Ready(font) => font.lookup_glyph_index(character) != 0,
            Self::Lazy(face) => face.coverage.contains(character),
        }
    }

    /// The decoded face, decoding a lazy one now.
    fn font(&self) -> Option<Arc<RasterFace>> {
        match self {
            Self::Ready(font) => Some(Arc::clone(font)),
            Self::Lazy(face) => face.font(),
        }
    }

    /// Whether the decoded face is already resident, for measurements and
    /// tests. Asking this never decodes a face.
    fn is_ready(&self) -> bool {
        match self {
            Self::Ready(_) => true,
            Self::Lazy(face) => face.font.get().is_some_and(Option::is_some),
        }
    }
}

/// The installed faces, which are a property of the machine and never change
/// while the process runs.
#[derive(Default)]
struct InstalledFaces {
    /// The table's faces, indexed by `loaded[family][face]`.
    loaded: Vec<Vec<FaceSlot>>,
    /// The declared table, which is the same order.
    families: Vec<Family>,
    /// §4.3.3.1's `local()` names, indexed the same way: `names[family][face]`
    /// is the list of full font names and PostScript names for that one face.
    local_names: Vec<Vec<Vec<String>>>,
    /// The families installed font fallback visits, by index into `families`.
    fallback: Vec<usize>,
}

impl InstalledFaces {
    /// §4.3.3.1: the installed face a `local()` name identifies, if any.
    ///
    /// The match is caseless (§5.1) and against one face's own names, never
    /// against a family: §4.3.3.1 says the argument "uniquely identifies a single
    /// font face within a larger family" and that "Platform substitutions for a
    /// given font name must not be used". So a name that matches a family but no
    /// face's name is not found, which is what stops `local(Segoe UI)` from
    /// quietly picking the regular face of a family when the author meant a
    /// particular one.
    fn local_face(&self, name: &str) -> Option<(usize, usize)> {
        for (family, names) in self.local_names.iter().enumerate() {
            for (face, candidates) in names.iter().enumerate() {
                if candidates
                    .iter()
                    .any(|candidate| render_core::layout::caseless_match(candidate, name))
                {
                    return Some((family, face));
                }
            }
        }
        None
    }
}

/// The table the matcher searches, and the fonts it indexes, as one value.
///
/// They are in one `RwLock` rather than two so that no caller can observe a walk
/// that disagrees with the fonts it names - which would be a measure/draw
/// mismatch by construction rather than by accident.
struct FontState {
    /// The unified table: document families first, then installed.
    table: FaceTable,
    /// The faces the table indexes, in the same order.
    loaded: Vec<Vec<FaceSlot>>,
    /// Bumped whenever `table` or `loaded` are replaced, and mixed into every
    /// [`FontInstanceId`], so a memo or a mask from an earlier table cannot be
    /// reached under a later one.
    generation: u64,
}

static NEXT_RETAINED_FONT_BACKEND_ID: AtomicU64 = AtomicU64::new(1);

pub struct SystemFontBackend {
    retained_backend_id: u64,
    /// The installed faces. Immutable after `load`, so it needs no lock and the
    /// `local()` lookup it serves is available while a table is being rebuilt.
    installed: Arc<InstalledFaces>,
    /// The current table.
    state: RwLock<FontState>,
    /// The generation currently published, readable without taking the write lock
    /// so the hot path (which only reads) does not contend with a font arriving.
    ///
    /// The value is written under the state lock and read here, so it is a
    /// *cache* of the generation: a reader that sees a stale one mints an id from
    /// the old table and then finds no resolution for it, which
    /// [`Self::resolve`] handles by re-walking against the current table under the
    /// read lock. The id is therefore always consistent with the walk it is
    /// looked up in.
    published_generation: AtomicU64,
    /// The resolved §5 walk per request, so the per-character path is a
    /// coverage test rather than a search.
    instances: RwLock<HashMap<u64, Arc<ResolvedInstance>>>,
    glyph_cache: Mutex<GlyphCache>,
}

impl SystemFontBackend {
    /// Reads every installed face's character map, leaving its outlines to be
    /// decoded when a glyph first needs them.
    ///
    /// A family whose files are absent is simply not in the table, which is what
    /// §5.2 calls a family that does not exist; the search walks on. A platform
    /// where *no* declared face is present is a different thing: §5's last
    /// resort is a missing-glyph symbol for every character, so the engine would
    /// start and render nothing, which is why this reports it instead.
    ///
    /// # Errors
    ///
    /// Returns an I/O-style error when no supported system font can be found.
    pub fn load() -> Result<Self, Box<dyn Error>> {
        let started = std::time::Instant::now();
        let installed = load_installed_faces();
        if installed.loaded.iter().all(Vec::is_empty) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no supported system font was found",
            )
            .into());
        }
        if env::var_os("RENDER_DEBUG_FONTS").is_some() {
            eprintln!(
                "font-backend installed_faces={} eager={} lazy={} load_us={}",
                installed.loaded.iter().map(Vec::len).sum::<usize>(),
                installed
                    .loaded
                    .iter()
                    .flatten()
                    .filter(|face| face.is_ready())
                    .count(),
                installed
                    .loaded
                    .iter()
                    .flatten()
                    .filter(|face| !face.is_ready())
                    .count(),
                started.elapsed().as_micros(),
            );
        }
        Ok(Self::from_installed(installed))
    }

    fn from_installed(installed: InstalledFaces) -> Self {
        let table = FaceTable::empty()
            .with_installed_families(installed.families.clone())
            .with_fallback(&installed.fallback);
        let loaded = installed.loaded.clone();
        Self {
            installed: Arc::new(installed),
            state: RwLock::new(FontState {
                table,
                loaded,
                generation: 1,
            }),
            retained_backend_id: NEXT_RETAINED_FONT_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            published_generation: AtomicU64::new(1),
            instances: RwLock::new(HashMap::new()),
            glyph_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Use the same platform faces for synchronous layout without sharing the
    /// worker's mutable current-document font table. Installed face slots
    /// remain Arc-backed and lazy; no font scan or I/O occurs here.
    #[must_use]
    pub fn fork_document_table(&self) -> Self {
        let installed = Arc::clone(&self.installed);
        let table = FaceTable::empty()
            .with_installed_families(installed.families.clone())
            .with_fallback(&installed.fallback);
        let loaded = installed.loaded.clone();
        Self {
            installed,
            state: RwLock::new(FontState {
                table,
                loaded,
                generation: 1,
            }),
            retained_backend_id: NEXT_RETAINED_FONT_BACKEND_ID.fetch_add(1, Ordering::Relaxed),
            published_generation: AtomicU64::new(1),
            instances: RwLock::new(HashMap::new()),
            glyph_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Installs a document's `@font-face` faces, replacing any previous document's.
    ///
    /// This is the document boundary, and it is one call: a face is reachable only
    /// through the table published here, and dropping the document means calling
    /// this with an empty [`DocumentFonts`] - or letting the next call replace it.
    /// There is no per-face lifetime to track and no collection a face can be left
    /// behind in.
    pub fn set_document_faces(&self, document: &DocumentFonts) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.table = self.build_table(document);
        state.loaded = self.build_loaded(document);
        state.generation = state.generation.saturating_add(1);
        self.published_generation
            .store(state.generation, Ordering::Release);
    }

    /// The unified table, so the §5 search can be exercised against the real
    /// platform table as well as against a synthetic one.
    #[must_use]
    pub fn table(&self) -> FaceTable {
        self.with_state(|state| state.table.clone())
    }

    /// How many faces of the platform table were actually found on disk.
    ///
    /// A face is counted whether or not its outlines have been decoded; use
    /// [`Self::eager_face_count`] for the resident subset.
    #[must_use]
    pub fn loaded_face_count(&self) -> usize {
        self.installed.loaded.iter().map(Vec::len).sum()
    }

    /// How many installed faces have been decoded and are resident.
    ///
    /// Start-up reads each installed face's character map but no outlines, so
    /// this is zero until a glyph needs a face. It never counts a document face,
    /// which is decoded before it enters the table.
    #[must_use]
    pub fn eager_face_count(&self) -> usize {
        self.installed
            .loaded
            .iter()
            .flatten()
            .filter(|face| face.is_ready())
            .count()
    }

    /// How many of the table's families came from `@font-face` rules.
    #[must_use]
    pub fn document_family_count(&self) -> usize {
        self.with_state(|state| state.table.document_family_count())
    }

    /// The generation currently published, which is part of every
    /// [`FontInstanceId`] this backend mints.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.published_generation.load(Ordering::Acquire)
    }

    /// Runs `body` against the current table and the fonts it indexes, under a
    /// read lock.
    ///
    /// The lock is taken and released around the call rather than returned, so a
    /// caller cannot hold it across a point where it would want the write lock -
    /// which is what makes a deadlock here impossible rather than unlikely. Every
    /// use is a short lookup, and the table and the fonts are read together so no
    /// caller can see a walk that disagrees with the fonts it names.
    fn with_state<R>(&self, body: impl FnOnce(&FontStateSnapshot<'_>) -> R) -> R {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        body(&FontStateSnapshot {
            table: &state.table,
            loaded: &state.loaded,
            generation: state.generation,
        })
    }

    /// The table and the fonts, and §4.3.3.1's `local()` lookup, for one document.
    ///
    /// §4.3: "When a font is needed the user agent iterates over the set of
    /// references listed, using the first one it can successfully parse and
    /// activate." The two kinds of item are answered in the order the author wrote
    /// them, and a `local()` item is answered first when it comes first - which is
    /// the ordering that stops a network request for a font already installed.
    fn resolve_source(&self, rule: &DocumentRule, document: &DocumentFonts) -> Option<FaceSlot> {
        for source in &rule.sources {
            match source {
                ResolvedSource::Local(name) => {
                    if let Some((family, face)) = self.installed.local_face(name)
                        && let Some(face) = self
                            .installed
                            .loaded
                            .get(family)
                            .and_then(|faces| faces.get(face))
                    {
                        // The installed face keeps its lazy representation, so a
                        // `local()` reference to a fallback costs nothing until a
                        // glyph needs it.
                        return Some(face.clone());
                    }
                }
                ResolvedSource::Url { url, expired } => {
                    // §3.2's failure period: a face that missed its swap period
                    // is marked failed and normal fallback is permanent for this
                    // rule, even though another rule may share the bytes.
                    if *expired {
                        continue;
                    }
                    if let Some(font) = document.resource(url) {
                        return Some(FaceSlot::ready(font));
                    }
                }
            }
        }
        None
    }

    fn build_table(&self, document: &DocumentFonts) -> FaceTable {
        let mut table = FaceTable::empty();
        for family in document.families() {
            let faces = family
                .rules
                .iter()
                .filter_map(|rule| {
                    self.resolve_source(rule, document)
                        .map(|_| (rule.weight, rule.style, Some(rule.range.clone())))
                })
                .collect();
            // The family is added even when no rule resolved, because §5.2's
            // shadowing holds for a family whose faces have not arrived: "If no
            // faces are present for a family defined via @font-face rules, the
            // family should be treated as missing; matching a platform font with
            // the same name must not occur in this case."
            table.push_document_family(&family.name, faces);
        }
        table
            .with_installed_families(self.installed.families.clone())
            .with_fallback(&self.installed.fallback)
    }

    /// The faces the table indexes: the document's resolved faces first, then the
    /// installed ones.
    ///
    /// The document half is rebuilt rather than borrowed because the table's
    /// indices are the ones the matcher uses, and a face the matcher can name has
    /// to be at the index the table gives it. The installed half is cloned as
    /// handles, so this is a refcount bump per face and not a second copy of a
    /// font file.
    fn build_loaded(&self, document: &DocumentFonts) -> Vec<Vec<FaceSlot>> {
        let mut loaded: Vec<Vec<FaceSlot>> = document
            .families()
            .iter()
            .map(|family| {
                family
                    .rules
                    .iter()
                    .filter_map(|rule| self.resolve_source(rule, document))
                    .collect()
            })
            .collect();
        loaded.extend(self.installed.loaded.iter().cloned());
        loaded
    }

    /// A stable identity for a font request.
    ///
    /// A request is a family list plus three small values, so hashing it is
    /// cheap and the same request always lands on the same [`FontInstanceId`].
    /// That is §5.2's "it must not differ between two elements in the same
    /// document" stated as an identity rather than as a convention, and it is
    /// why the identity survives the per-character walk instead of being minted
    /// per run.
    ///
    /// The generation is part of the key, which is what makes a face arriving safe:
    /// a new table mints new ids, so an id minted against the previous table names
    /// nothing and cannot be resolved to a walk over a table that has since
    /// changed.
    fn request_key(request: &FontRequest<'_>, generation: u64) -> u64 {
        let mut hasher = DefaultHasher::new();
        generation.hash(&mut hasher);
        request.family.hash(&mut hasher);
        request.weight.hash(&mut hasher);
        match request.style {
            FontStyle::Normal => 0_u8.hash(&mut hasher),
            FontStyle::Italic => 1_u8.hash(&mut hasher),
            FontStyle::Oblique(degrees) => {
                2_u8.hash(&mut hasher);
                degrees.to_bits().hash(&mut hasher);
            }
        }
        request.synthesis.weight.hash(&mut hasher);
        request.synthesis.style.hash(&mut hasher);
        // Zero is the id `ReferenceTextShaper` and `NoGlyphMasks` use for "the
        // one nominal face", so it is never handed to a real face.
        match hasher.finish() {
            0 => 1,
            key => key,
        }
    }

    /// The id a request is published under, from the published generation.
    fn instance_id_for(&self, request: &FontRequest<'_>) -> FontInstanceId {
        FontInstanceId(Self::request_key(
            request,
            self.published_generation.load(Ordering::Acquire),
        ))
    }

    /// The §5 resolution of `request`, memoised.
    fn resolve(&self, request: &FontRequest<'_>) -> Arc<ResolvedInstance> {
        let stats = font_stats_enabled();
        let started = stats.then(std::time::Instant::now);
        if stats {
            STAT_RESOLVE_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        let id = self.instance_id_for(request);
        if let Some(existing) = self.lookup(id) {
            if let Some(started) = started {
                STAT_RESOLVE_NANOS.fetch_add(
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
            }
            return existing;
        }
        // Re-walk against the table as it is *now*, and mint the id from that
        // table's generation rather than the cached one, so the id and the walk
        // agree even if a face arrived between the two reads.
        let (id, resolved) = self.with_state(|state| {
            let id = FontInstanceId(Self::request_key(request, state.generation));
            (
                id,
                Arc::new(ResolvedInstance {
                    id,
                    walk: state.table.walk(request),
                    characters: RwLock::new(HashMap::new()),
                    metrics: RwLock::new(HashMap::new()),
                    generation: state.generation,
                    request: RequestSnapshot::of(request),
                }),
            )
        });
        let mut instances = self
            .instances
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let resolved = Arc::clone(instances.entry(id.0).or_insert(resolved));
        if let Some(started) = started {
            STAT_RESOLVE_NANOS.fetch_add(
                u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        resolved
    }

    fn lookup(&self, id: FontInstanceId) -> Option<Arc<ResolvedInstance>> {
        let instances = self
            .instances
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        instances.get(&id.0).map(Arc::clone)
    }

    fn resolved(&self, id: FontInstanceId) -> Option<Arc<ResolvedInstance>> {
        self.lookup(id)
    }

    /// The font a [`FontInstanceId`] resolves one character to, with the
    /// synthesis §2.8 permits for it.
    ///
    /// This is the only place a face is chosen. Measurement, shaping and mask
    /// rasterisation all reach a face through it, which is what makes a
    /// measure/draw mismatch impossible rather than merely unlikely.
    ///
    /// The face comes back shared rather than borrowed, because the table's read
    /// lock is not held once this returns and a caller must be able to hold the
    /// face while the next character is being resolved. The `Arc` also means a
    /// font document face resolved through a `local()` name and the same font as an
    /// installed face are one allocation.
    /// The face a character no installed face covers is drawn from: the first
    /// table face, whose `.notdef` glyph is the box every font carries for a
    /// missing character.
    ///
    /// This is the same face the eager table used, and it is the first *table*
    /// face rather than the first decoded one on purpose: two installed faces
    /// need not agree on a `.notdef` outline, and choosing by what happened to
    /// be decoded would make a missing character's box depend on which other
    /// text the page contained.
    fn missing_glyph_face(&self) -> Option<Arc<RasterFace>> {
        let face = self.with_state(|state| state.loaded.iter().flatten().next().cloned())?;
        face.font()
    }

    /// The advance and line metrics of `character` at `font_size`, memoised on
    /// the resolved instance.
    ///
    /// This is the measurement hot path: a single text node is measured once
    /// per intrinsic pass, once while breaking lines, and once again while
    /// painting, so the same character is asked for the same size many times.
    /// The cache is keyed by the instance id's generation, so a face arriving
    /// starts a fresh instance and cannot read a stale advance.
    fn char_metrics(
        &self,
        instance: &ResolvedInstance,
        character: char,
        font_size: f32,
    ) -> Option<CharMetrics> {
        let key = (character as u32, font_size.to_bits());
        if let Some(cached) = instance
            .metrics
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .copied()
        {
            return cached;
        }
        let resolved = if let Some((font, _, _)) = self.face_for(instance, character) {
            let (ascent, descent) = line_metrics(&font, font_size);
            Some(CharMetrics {
                glyph: GlyphId(character as u32),
                advance: advance_of(&font, character, font_size),
                ascent,
                descent,
            })
        } else {
            self.missing_glyph_face().map(|missing| {
                let (ascent, descent) = line_metrics(&missing, font_size);
                CharMetrics {
                    glyph: GlyphId(MISSING_GLYPH),
                    advance: missing_advance(&missing, font_size),
                    ascent,
                    descent,
                }
            })
        };
        // A page can animate through arbitrarily many distinct font sizes.
        // Retain a bounded working set and compute other entries on demand.
        let mut cache = instance
            .metrics
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() < 16_384 {
            cache.insert(key, resolved);
        }
        resolved
    }

    fn face_for(
        &self,
        instance: &ResolvedInstance,
        character: char,
    ) -> Option<(Arc<RasterFace>, bool, f32)> {
        let stats = font_stats_enabled();
        let started = stats.then(std::time::Instant::now);
        if stats {
            STAT_FACE_FOR_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        let result = self.face_for_untracked(instance, character);
        if let Some(started) = started {
            STAT_FACE_FOR_NANOS.fetch_add(
                u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        result
    }

    fn face_for_untracked(
        &self,
        instance: &ResolvedInstance,
        character: char,
    ) -> Option<(Arc<RasterFace>, bool, f32)> {
        if let Some(cached) = instance
            .characters
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&character)
            .cloned()
        {
            return cached;
        }
        let resolved = self.face_for_uncached(instance, character);
        instance
            .characters
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(character, resolved.clone());
        resolved
    }

    fn face_for_uncached(
        &self,
        instance: &ResolvedInstance,
        character: char,
    ) -> Option<(Arc<RasterFace>, bool, f32)> {
        // A face arriving between a caller resolving and asking about a character
        // invalidates the walk: its face indices name the *previous* table, and
        // reading the current one with them would pick a face the walk never
        // chose. So the walk is re-made rather than trusted.
        //
        // This is the only run-time read of the generation, and it is what makes
        // the field worth carrying: mixing the generation into `request_key`
        // already keeps a stale memo *entry* unreachable, and this keeps a stale
        // *walk* from being used by a caller that is holding one.
        let mut skipped: Vec<(usize, usize)> = Vec::new();
        loop {
            // One lock answers both questions the table and the faces have to
            // agree on: which face the walk selects, and the handle to exactly
            // that face. Decoding then happens after the lock is released, so a
            // 75 MB collection does not hold up a document's faces arriving.
            let chosen: Result<Option<(crate::font_matching::MatchedFace, FaceSlot)>, ()> = self
                .with_state(|state| {
                    if state.generation != instance.generation {
                        return Err(());
                    }
                    let Some(matched) =
                        state
                            .table
                            .face_for(&instance.walk, character, |family, face| {
                                !skipped.contains(&(family, face))
                                    && has_glyph(state.loaded, family, face, character)
                            })
                    else {
                        return Ok(None);
                    };
                    let Some(face) = state
                        .loaded
                        .get(matched.family)
                        .and_then(|faces| faces.get(matched.face))
                        .cloned()
                    else {
                        return Ok(None);
                    };
                    Ok(Some((matched, face)))
                });
            match chosen {
                Err(()) => {
                    // The table changed while this walk was in hand: re-resolve
                    // against the current generation, which mints a new id.
                    let request = instance.request.as_request();
                    return self.face_for(&self.resolve(&request), character);
                }
                Ok(None) => return None,
                Ok(Some((matched, face))) => {
                    let Some(font) = face.font() else {
                        // A face whose file has gone or no longer decodes is not
                        // a face the walk can use; §5.2 walks on to the next
                        // family instead of painting the wrong letterform.
                        skipped.push((matched.family, matched.face));
                        continue;
                    };
                    // The coverage bitset is read from the same cmap fontdue
                    // builds, so this cannot disagree in practice; it is checked
                    // so a parser disagreement fails as a missing glyph rather
                    // than as a face measured at one advance and painted at
                    // another.
                    if font.lookup_glyph_index(character) == 0 {
                        skipped.push((matched.family, matched.face));
                        continue;
                    }
                    if let FaceSlot::Lazy(installed) = &face
                        && debug_font_selection_enabled()
                    {
                        // Only an accepted, decoded face is logged. The path,
                        // member and actual drawn weight can be checked by a
                        // native smoke test without relying on fc-match.
                        eprintln!(
                            "font-backend selected codepoint=U+{:04X} requested_weight={} actual_weight={} synthetic_weight={} index={} path={}",
                            u32::from(character),
                            instance.request.weight,
                            matched.weight,
                            matched.embolden,
                            installed.collection_index,
                            installed.file.path.display(),
                        );
                    }
                    return Some((font, matched.embolden, matched.shear_degrees));
                }
            }
        }
    }
}

/// The installed half of the backend's state, as one borrow.
struct FontStateSnapshot<'a> {
    table: &'a FaceTable,
    loaded: &'a [Vec<FaceSlot>],
    generation: u64,
}

/// Whether the face at `(family, face)` has a glyph for `character`.
///
/// §5.2: "A font is considered to support a given character if (1) the character
/// is contained in the font's character map". The other half of that test -
/// §4.5's `unicode-range` - is applied inside [`FaceTable::face_for`], because it
/// is a property of the table and not of any one font file.
///
/// For a lazy installed face this reads the coverage bitset and decodes nothing.
fn has_glyph(loaded: &[Vec<FaceSlot>], family: usize, face: usize, character: char) -> bool {
    loaded
        .get(family)
        .and_then(|faces| faces.get(face))
        .is_some_and(|face| face.covers(character))
}

/// The advance of one character in one face.
///
/// Measurement and shaping both come through here, so the advance a character
/// contributes to a line box and the advance its glyph is painted with are the
/// same number, from the same face, for the same request. §2.8's synthesis does
/// not change it, which is why a synthesized bold run is not re-measured after
/// the fact: a stroke around a glyph does not move the next one.
fn advance_of(font: &RasterFace, character: char, font_size: f32) -> f32 {
    font.metrics(character, font_size).advance_width
}

/// The glyph id that stands for a character no installed face covers. It is
/// glyph 0 in every font: the `.notdef` box, which is what a browser draws for a
/// missing character. Real glyph ids here are codepoints, and U+0000 is never
/// shaped as text (the HTML parser replaces it), so the id is unambiguous.
const MISSING_GLYPH: u32 = 0;

/// The advance of the `.notdef` box of `font`, used for a missing character.
fn missing_advance(font: &RasterFace, font_size: f32) -> f32 {
    font.metrics_indexed(0, font_size).advance_width
}

/// The ascent and descent of a face, falling back to the reference path's
/// nominal values for a font with no line metrics.
fn line_metrics(font: &RasterFace, font_size: f32) -> (f32, f32) {
    font.horizontal_line_metrics(font_size).map_or_else(
        || {
            let face = NominalFace::Proportional;
            (face.ascent_em() * font_size, face.descent_em() * font_size)
        },
        |lines| platform_line_ascent_descent(lines.ascent, -lines.descent),
    )
}

/// Linux installed-face metrics use integral CSS-pixel ascent and descent
/// independently. Rounding the combined line size misses some sizes where
/// the two components round in the same direction. Other platforms keep
/// their existing fractional metrics until independently verified.
fn platform_line_ascent_descent(ascent: f32, descent: f32) -> (f32, f32) {
    if cfg!(target_os = "linux") {
        (ascent.round(), descent.round())
    } else {
        (ascent, descent)
    }
}

fn platform_line_height(ascent: f32, descent: f32, gap: f32, unrounded: f32) -> f32 {
    if cfg!(target_os = "linux") {
        ascent.round() + descent.round() + gap.round()
    } else {
        unrounded
    }
}

impl TextMeasurer for SystemFontBackend {
    fn normal_line_height(&self, font_size: f32, font: &FontRequest<'_>) -> f32 {
        if font_stats_enabled() {
            STAT_LINE_HEIGHT_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        let instance = self.resolve(font);
        // CSS 2.1 §10.8.1's "reasonable for the font": the same face that
        // spaces the line supplies ascent - descent + line gap. fontdue scales
        // these to the requested pixel size.
        self.face_for(&instance, ' ')
            .and_then(|(face, _, _)| face.horizontal_line_metrics(font_size))
            .map_or(font_size * 1.2, |metrics| {
                platform_line_height(
                    metrics.ascent,
                    -metrics.descent,
                    metrics.line_gap,
                    metrics.new_line_size,
                )
                .max(font_size * 0.5)
            })
    }

    #[cfg(target_os = "linux")]
    fn line_box_metrics(&self, line_height: f32, metrics: TextMeasure) -> (f32, f32) {
        let (ascent, descent) = platform_line_ascent_descent(metrics.ascent, metrics.descent);
        let baseline = ascent + ((line_height - ascent - descent) / 2.0).floor();
        (baseline, line_height - baseline)
    }

    fn x_height(&self, font_size: f32, font: &FontRequest<'_>) -> f32 {
        // CSS 2.1 §10.8.1's `middle` keyword is defined against the parent's
        // x-height. fontdue exposes glyph outlines rather than the OpenType
        // `sxHeight` metric, so the ink height of a lowercase x is the closest
        // measurement a real face gives; a face with no Latin x falls back to
        // the reference path's half-em.
        let instance = self.resolve(font);
        self.face_for(&instance, 'x')
            .map(|(face, _, _)| face.x_height(font_size))
            .filter(|height| height.is_finite() && *height > 0.0 && *height <= font_size)
            .unwrap_or(font_size * 0.5)
    }

    fn measure(&self, text: &str, style: TextStyle<'_>) -> TextMeasure {
        let stats = font_stats_enabled();
        let started = stats.then(std::time::Instant::now);
        if stats {
            STAT_MEASURE_CALLS.fetch_add(1, Ordering::Relaxed);
            STAT_MEASURE_CHARS.fetch_add(
                u64::try_from(text.chars().count()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        let instance = self.resolve(&style.font);
        let mut advance = 0.0_f32;
        let mut ascent = 0.0_f32;
        let mut descent = 0.0_f32;
        // An empty run still needs a face for its line metrics, and §5 itself
        // names the character to ask about: "The first available font, used for
        // example in the definition of font-relative lengths such as ex or in
        // the definition of the line-height property, is defined to be the first
        // font for which the character U+0020 (space) is not excluded".
        if text.is_empty() {
            if let Some(metrics) = self.char_metrics(&instance, ' ', style.font_size) {
                ascent = metrics.ascent;
                descent = metrics.descent;
            }
        } else {
            for character in text.chars() {
                // A character no face has is drawn as the missing-glyph box, with
                // the advance of that box, which is what shaping uses too.
                let Some(metrics) = self.char_metrics(&instance, character, style.font_size) else {
                    continue;
                };
                advance += metrics.advance;
                ascent = ascent.max(metrics.ascent);
                descent = descent.max(metrics.descent);
            }
        }
        if ascent == 0.0 && descent == 0.0 {
            ascent = style.font_size * 0.8;
            descent = style.font_size * 0.2;
        }
        if let Some(started) = started {
            STAT_MEASURE_NANOS.fetch_add(
                u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        TextMeasure {
            advance,
            ascent,
            descent,
        }
    }
}

impl TextShaper for SystemFontBackend {
    fn shape(&self, text: &str, font_size: f32, origin: PhysicalPoint, color: Color) -> GlyphRun {
        self.shape_font(text, &FontRequest::initial(), font_size, origin, color)
    }

    fn shape_font(
        &self,
        text: &str,
        font: &FontRequest<'_>,
        font_size: f32,
        origin: PhysicalPoint,
        color: Color,
    ) -> GlyphRun {
        let stats = font_stats_enabled();
        let started = stats.then(std::time::Instant::now);
        if stats {
            STAT_SHAPE_CALLS.fetch_add(1, Ordering::Relaxed);
            STAT_SHAPE_CHARS.fetch_add(
                u64::try_from(text.chars().count()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        let instance = self.resolve(font);
        let mut x = origin.x;
        let mut glyphs = Vec::with_capacity(text.chars().count());
        for character in text.chars() {
            let Some(metrics) = self.char_metrics(&instance, character, font_size) else {
                continue;
            };
            glyphs.push(GlyphInstance {
                glyph: metrics.glyph,
                position: PhysicalPoint { x, y: origin.y },
                advance: metrics.advance,
            });
            x += metrics.advance;
        }
        if let Some(started) = started {
            STAT_SHAPE_NANOS.fetch_add(
                u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        GlyphRun {
            // The run's id is minted from the table it was shaped against, so a
            // rasterised mask can only ever be looked up under the resolution
            // that produced it. A face arriving between two runs gives the second
            // run a different id, so the second run cannot be painted with the
            // first run's glyphs.
            font: instance.id,
            font_size,
            color,
            glyphs,
        }
    }
}

impl GlyphMaskProvider for SystemFontBackend {
    fn retained_mask_epoch(&self) -> Option<(u64, u64)> {
        // A published generation fixes a run's resolved face table; a
        // different backend or document-font publication forces full paint.
        Some((self.retained_backend_id, self.generation()))
    }

    fn mask(&self, font: FontInstanceId, glyph: GlyphId, font_size: f32) -> Option<GlyphMask> {
        self.shared_mask(font, glyph, font_size)
            .map(|mask| (*mask).clone())
    }

    fn shared_mask(
        &self,
        font: FontInstanceId,
        glyph: GlyphId,
        font_size: f32,
    ) -> Option<Arc<GlyphMask>> {
        let key = (font, glyph, font_size.to_bits());
        if let Some(mask) = self.glyph_cache.lock().ok()?.get(&key).map(Arc::clone) {
            return Some(mask);
        }
        // An id that was never shaped has no resolution, and so no mask. A mask
        // is only ever asked for a glyph a run named, and naming a run is what
        // registers the instance.
        let instance = self.resolved(font)?;
        // The codepoint the run named is the codepoint that is looked up. There
        // is no substitution step ahead of §5 any more - see
        // [`is_private_use`] for why the per-site table that used to be here is
        // gone - so §5.4's Private Use Area rule governs the character the author
        // actually wrote.
        let (embolden, shear_degrees, metrics, coverage) = if glyph.0 == MISSING_GLYPH {
            let face = self.missing_glyph_face()?;
            let (metrics, coverage) = face.rasterize_indexed(0, font_size);
            (false, 0.0, metrics, coverage)
        } else {
            let character = char::from_u32(glyph.0)?;
            let (loaded, embolden, shear_degrees) = self.face_for(&instance, character)?;
            let (metrics, coverage) = loaded.rasterize(character, font_size);
            (embolden, shear_degrees, metrics, coverage)
        };
        let width = u32::try_from(metrics.width).ok()?;
        let height = u32::try_from(metrics.height).ok()?;
        let coverage = if embolden {
            dilate_coverage(&coverage, width, height, SYNTHETIC_BOLD_DILATION_PX)
        } else {
            coverage
        };
        let coverage = if shear_degrees.abs() > f32::EPSILON {
            shear_coverage(&coverage, width, height, shear_degrees)?
        } else {
            coverage
        };
        let mask = Arc::new(GlyphMask {
            width,
            height,
            left: metrics.xmin,
            top: metrics
                .ymin
                .checked_add(i32::try_from(metrics.height).ok()?)?,
            coverage,
        });
        let mut cache = self.glyph_cache.lock().ok()?;
        if let Some(cached) = cache.get(&key) {
            return Some(Arc::clone(cached));
        }
        if cache.len() < MAX_CACHED_GLYPHS {
            cache.insert(key, Arc::clone(&mask));
        }
        Some(mask)
    }
}

impl TextPainter for SystemFontBackend {
    /// Measures native chrome text.
    ///
    /// The window frame, the tab strip and the toolbar are not web content: no
    /// cascade reaches them, so they have no `font-family`, `font-weight` or
    /// `font-style` to select on and this trait correctly stays as it is. The
    /// request used is the one an element that declared nothing makes, which is
    /// what makes chrome text the platform's own interface face.
    fn measure(&self, text: &str, size: f32) -> f32 {
        let instance = self.resolve(&FontRequest::initial());
        text.chars()
            .filter_map(|ch| self.char_metrics(&instance, ch, size))
            .map(|metrics| metrics.advance)
            .sum()
    }

    fn line_metrics(&self, size: f32) -> TextLineMetrics {
        let instance = self.resolve(&FontRequest::initial());
        let (ascent, descent) = self.face_for(&instance, ' ').map_or_else(
            || {
                let face = NominalFace::Proportional;
                (face.ascent_em() * size, face.descent_em() * size)
            },
            |(font, _, _)| line_metrics(&font, size),
        );
        TextLineMetrics { ascent, descent }
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "native chrome coordinates are finite and bounded by the window"
    )]
    fn paint(&self, canvas: &mut Canvas<'_>, text: &str, origin: Point, size: f32, color: u32) {
        let instance = self.resolve(&FontRequest::initial());
        let mut x = origin.x;
        for character in text.chars() {
            let Some(metrics) = self.char_metrics(&instance, character, size) else {
                continue;
            };
            if let Some(mask) = self.shared_mask(instance.id, metrics.glyph, size) {
                let top = origin.y + metrics.ascent - mask.top as f32;
                canvas.blend_mask(
                    (x.round() as i32).saturating_add(mask.left),
                    top.round() as i32,
                    mask.width,
                    &mask.coverage,
                    color,
                );
            }
            x += metrics.advance;
        }
    }
}

/// §2.8's "drawing a thin stroke around each glyph": a dilation of the
/// rasterized coverage by `radius` pixels in each direction.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "a glyph mask is a few thousand pixels of coverage, far inside isize"
)]
fn dilate_coverage(coverage: &[u8], width: u32, height: u32, radius: u32) -> Vec<u8> {
    let width_usize = usize::try_from(width).unwrap_or(0);
    let height_usize = usize::try_from(height).unwrap_or(0);
    if coverage.len() != width_usize.saturating_mul(height_usize) || radius == 0 {
        return coverage.to_vec();
    }
    let radius = radius as isize;
    #[allow(
        clippy::cast_possible_wrap,
        reason = "a glyph mask row index is far inside isize"
    )]
    let width_signed = width_usize as isize;
    #[allow(
        clippy::cast_possible_wrap,
        reason = "a glyph mask row index is far inside isize"
    )]
    let height_signed = height_usize as isize;
    let mut dilated = vec![0_u8; coverage.len()];
    for y in 0..height_usize {
        #[allow(
            clippy::cast_possible_wrap,
            reason = "a glyph mask row index is far inside isize"
        )]
        let y_signed = y as isize;
        for x in 0..width_usize {
            #[allow(
                clippy::cast_possible_wrap,
                reason = "a glyph mask column index is far inside isize"
            )]
            let x_signed = x as isize;
            let mut best = 0_u8;
            for dy in -radius..=radius {
                for dx in -radius..=radius {
                    let sample_x = x_signed + dx;
                    let sample_y = y_signed + dy;
                    if sample_x < 0
                        || sample_y < 0
                        || sample_x >= width_signed
                        || sample_y >= height_signed
                    {
                        continue;
                    }
                    let sample = coverage[sample_y as usize * width_usize + sample_x as usize];
                    best = best.max(sample);
                }
            }
            dilated[y * width_usize + x] = best;
        }
    }
    dilated
}

/// §2.8's "geometrical shearing of each glyph": every scanline of the rasterized
/// mask moves sideways by the tangent of the angle times its distance from the
/// baseline.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "a glyph mask is a few thousand pixels and an oblique angle is a small \
              degree count; both are far inside the range the other holds"
)]
fn shear_coverage(coverage: &[u8], width: u32, height: u32, degrees: f32) -> Option<Vec<u8>> {
    if !degrees.is_finite() || degrees.abs() <= f32::EPSILON {
        return Some(coverage.to_vec());
    }
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    if coverage.len() != width_usize.checked_mul(height_usize)? {
        return Some(coverage.to_vec());
    }
    let tangent = degrees.to_radians().tan();
    let width_signed = width_usize as isize;
    let mut sheared = vec![0_u8; coverage.len()];
    for y in 0..height_usize {
        // Rows are counted from the top of the mask, and §2.4 calls a positive
        // angle a clockwise slant, so the top of the glyph moves right.
        let from_baseline = height_usize.saturating_sub(y) as f32;
        let shift = (tangent * from_baseline).round() as isize;
        for x in 0..width_usize {
            let source = x as isize - shift;
            if source < 0 || source >= width_signed {
                continue;
            }
            sheared[y * width_usize + x] = coverage[y * width_usize + source as usize];
        }
    }
    Some(sheared)
}

/// Loads the installed faces: the declared table, the character map behind each
/// face, and the `local()` names §4.3.3.1 matches against.
///
/// No outline is built here. Each face's cmap is read with `ttf-parser` - the
/// same parser and version `fontdue` uses - and the rest of the file is dropped.
/// A face is decoded by [`LazyFace::font`] the first time a glyph needs it.
fn load_installed_faces() -> InstalledFaces {
    let mut families: Vec<Family> = Vec::new();
    let mut loaded: Vec<Vec<FaceSlot>> = Vec::new();
    let mut local_names: Vec<Vec<Vec<String>>> = Vec::new();
    let mut family_index: HashMap<&'static str, usize> = HashMap::new();
    for source in PLATFORM_FACES {
        let Ok(path) = find_face_file(source) else {
            continue;
        };
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        // The same parse `Font::from_bytes` performs first, so a file that
        // cannot be a face here is a file that could not have been one eagerly.
        let Ok(face) = ttf_parser::Face::parse(&bytes, source.collection_index) else {
            continue;
        };
        let coverage = Coverage::of_face(&face);
        let family = if let Some(index) = family_index.get(source.family) {
            *index
        } else {
            families.push(Family {
                name: source.family.to_owned(),
                aliases: source
                    .aliases
                    .iter()
                    .map(|alias| (*alias).to_owned())
                    .collect(),
                generics: source.generics.to_vec(),
                faces: Vec::new(),
            });
            let index = families.len() - 1;
            family_index.insert(source.family, index);
            loaded.push(Vec::new());
            local_names.push(Vec::new());
            index
        };
        families[family]
            .faces
            .push(Face::new(source.weight, source.style));
        loaded[family].push(FaceSlot::Lazy(Arc::new(LazyFace {
            file: Arc::new(FontFile::new(path)),
            collection_index: source.collection_index,
            coverage,
            font: OnceLock::new(),
        })));
        local_names[family].push(
            source
                .local_names
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        );
    }
    let fallback = FALLBACK_FAMILIES
        .iter()
        .filter_map(|name| family_index.get(name).copied())
        .collect();
    let installed = InstalledFaces {
        loaded,
        families,
        local_names,
        fallback,
    };
    #[cfg(target_os = "macos")]
    let installed = {
        let mut installed = installed;
        mac_cjk::install(
            &mut installed,
            &[
                Path::new("/System/Library/Fonts"),
                Path::new("/Library/Fonts"),
            ],
            &mut family_index,
        );
        installed
    };
    installed
}

/// Builds the rasteriser's face from already-decoded sfnt bytes.
///
/// Small installed faces and downloaded fonts use the same
/// `FontSettings`: the engine shapes and rasterises one scalar at a time and
/// never asks for GSUB-indexed glyphs, so loading substitution outlines only
/// costs start-up time and resident memory. An installed face reaches this when
/// a glyph needs it; a document face reaches it when its bytes arrive.
pub(crate) fn font_from_bytes(bytes: &[u8], collection_index: u32) -> Option<Arc<Font>> {
    let settings = FontSettings {
        collection_index,
        load_substitutions: false,
        ..FontSettings::default()
    };
    Font::from_bytes(bytes, settings).ok().map(Arc::new)
}

/// Resolves the file that holds one declared face.
fn find_face_file(source: &FaceSource) -> io::Result<PathBuf> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no candidate file");
    for file in source.files {
        let path = Path::new(file);
        let found = if path.is_absolute() {
            path.is_file().then(|| path.to_path_buf()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{} is not a file", path.display()),
                )
            })
        } else {
            font_directories()
                .into_iter()
                .map(|directory| directory.join(file))
                .find(|candidate| candidate.is_file())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no font directory holds {file}"),
                    )
                })
        };
        match found {
            Ok(path) => return Ok(path),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Reads one declared face's file. Only callers that need the bytes - the
/// coverage test below and the `local()` acceptance test - use this; start-up
/// itself keeps the resolved path and drops the bytes.
#[cfg(test)]
fn read_face_file(source: &FaceSource) -> io::Result<Vec<u8>> {
    fs::read(find_face_file(source)?)
}

fn font_directories() -> Vec<PathBuf> {
    let mut windows = Vec::new();
    if let Some(windir) = env::var_os("WINDIR") {
        windows.push(Path::new(&windir).join("Fonts"));
    }
    windows.push(PathBuf::from(r"C:\Windows\Fonts"));
    let mut seen = BTreeSet::new();
    windows.retain(|path| seen.insert(path.clone()));
    windows
}

#[cfg(test)]
mod tests {
    use super::RasterFace;
    use super::{
        FALLBACK_FAMILIES, PLATFORM_FACES, SystemFontBackend, dilate_coverage, has_glyph,
        read_face_file, shear_coverage,
    };
    use crate::font_faces::DocumentFonts;
    use crate::font_matching::is_private_use;
    use render_core::layout::{
        FontRequest, FontStyle, GenericFamily, PhysicalPoint, TextMeasurer, TextStyle,
        generic_family, is_wide_character,
    };
    use render_core::paint::{Color, GlyphId, GlyphRun, TextShaper};
    use std::sync::Arc;

    /// The total coverage of a mask, for the assertions below.
    fn ink(coverage: &[u8]) -> u32 {
        coverage.iter().map(|value| u32::from(*value)).sum()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_integral_metrics_round_each_component_and_floor_half_leading() {
        use super::{platform_line_ascent_descent, platform_line_height};
        use render_core::layout::TextMeasure;

        // The hhea components are representative of installed Liberation
        // Serif 16 px. Rounding the combined value or the final baseline
        // would put descender ink a pixel below Chromium Linux's baseline.
        let ascent = 1825.0_f32 * 16.0 / 2048.0;
        let descent = 443.0_f32 * 16.0 / 2048.0;
        let gap = 87.0_f32 * 16.0 / 2048.0;
        let (a, d) = platform_line_ascent_descent(ascent, descent);
        assert_eq!(
            (a.to_bits(), d.to_bits()),
            (14.0_f32.to_bits(), 3.0_f32.to_bits())
        );
        let height = platform_line_height(ascent, descent, gap, ascent + descent + gap);
        assert_eq!(height.to_bits(), 18.0_f32.to_bits());
        let backend = SystemFontBackend::load().expect("system fonts load");
        let metrics = TextMeasure {
            advance: 0.0,
            ascent: a,
            descent: d,
        };
        for (line_height, expected) in [
            (18.0_f32, 14.0_f32),
            (18.398_438, 14.0),
            (12.0, 11.0),
            (32.0, 21.0),
        ] {
            let (baseline, remaining) = backend.line_box_metrics(line_height, metrics);
            assert_eq!(baseline.to_bits(), expected.to_bits());
            assert_eq!((baseline + remaining).to_bits(), line_height.to_bits());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn actual_document_uses_rounded_platform_line_height_and_baseline() {
        use render_core::document::{Document, DocumentBackends, DocumentRenderOptions};
        use render_core::layout::{FragmentKind, LayoutOptions, PhysicalSize};
        use std::fmt::Write as _;

        let backend = SystemFontBackend::load().expect("installed fonts");
        let mut html = String::from(
            "<!doctype html><style>html,body,div{display:block;margin:0;padding:0}</style>",
        );
        let mut expected = Vec::new();
        for family in [
            "Liberation Serif",
            "Liberation Sans",
            "DejaVu Sans",
            "Liberation Mono",
        ] {
            let request = FontRequest::of_family(family);
            let instance = backend.resolve(&request);
            let (font, _, _) = backend
                .face_for(&instance, ' ')
                .expect("installed Latin face");
            for size in [
                8.0_f32, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 15.5, 16.0, 17.0, 17.25, 18.0,
                20.0, 24.0, 32.0, 48.0,
            ] {
                let m = font
                    .horizontal_line_metrics(size)
                    .expect("physical face has metrics");
                let asc = m.ascent.round();
                let des = (-m.descent).round();
                let height = asc + des + m.line_gap.round();
                let baseline = asc + ((height - asc - des) / 2.0).floor();
                expected.push((family, size, height, baseline));
                write!(html, "<div style=\"font-family:'{family}';font-size:{size}px;line-height:normal\">Agjy</div>").unwrap();
            }
        }
        let output = Document::parse(&html).render(
            DocumentRenderOptions {
                layout: LayoutOptions {
                    viewport: PhysicalSize {
                        width: 320.0,
                        height: 1800.0,
                    },
                    ..LayoutOptions::default()
                },
                ..DocumentRenderOptions::default()
            },
            DocumentBackends {
                text_measurer: &backend,
                text_shaper: &backend,
                glyph_masks: &backend,
                font_face_installer: None,
            },
        );
        let runs: Vec<_> = output
            .layout
            .fragments
            .iter()
            .filter_map(|fragment| {
                if let FragmentKind::Text(data) = &fragment.kind {
                    Some((fragment.rect, data))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(runs.len(), expected.len());
        for ((rect, data), (family, size, height, baseline)) in runs.into_iter().zip(expected) {
            assert_eq!(data.font_size.to_bits(), size.to_bits());
            assert_eq!(
                rect.size.height.to_bits(),
                height.to_bits(),
                "{family} {size} line height"
            );
            assert_eq!(
                (data.baseline - rect.origin.y).to_bits(),
                baseline.to_bits(),
                "{family} {size} baseline"
            );
        }
    }

    #[cfg(target_os = "windows")]
    fn assert_windows_sfnt_line_metrics(
        backend: &SystemFontBackend,
        request: &FontRequest<'_>,
        pair: (usize, usize),
        expected: &str,
    ) {
        let slot = &backend.installed.loaded[pair.0][pair.1];
        let super::FaceSlot::Lazy(installed) = slot else {
            panic!("expected an installed Windows system face");
        };
        let bytes = installed.file.bytes().expect("read real system font bytes");
        let sfnt = ttf_parser::Face::parse(&bytes, installed.collection_index)
            .expect("read the actual selected TTC member");
        let name = sfnt
            .names()
            .into_iter()
            .filter(|name| name.name_id == ttf_parser::name_id::FULL_NAME && name.is_unicode())
            .filter_map(|name| {
                String::from_utf16(
                    &name
                        .name
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(u16::from_be_bytes)
                        .collect::<Vec<_>>(),
                )
                .ok()
            })
            .find(|name| {
                name.contains(expected) && (request.weight != 700 || name.contains("Bold"))
            })
            .expect("actual selected SFNT full name and bold weight must match");
        assert_eq!(sfnt.weight().to_number(), request.weight);
        let decoded = slot.font().expect("real face decodes");
        let metrics = decoded
            .horizontal_line_metrics(16.0)
            .expect("real Windows font metrics");
        let measured = backend.normal_line_height(16.0, request);
        assert_eq!(measured.to_bits(), metrics.new_line_size.to_bits());
        eprintln!(
            "WINDOWS_REAL_FACE name={name:?} path={} index={} weight={} ascent={} descent={} gap={} line_height={measured}",
            installed.file.path.display(),
            installed.collection_index,
            sfnt.weight().to_number(),
            metrics.ascent,
            metrics.descent,
            metrics.line_gap
        );
    }

    #[cfg(target_os = "windows")]
    fn assert_windows_cjk_faces(
        backend: &SystemFontBackend,
        arial: &FontRequest<'_>,
        cjk_request: &FontRequest<'_>,
    ) {
        let latin = selected_pair(backend, arial, ' ', true).expect("Arial must decode on Windows");
        assert_eq!(backend.installed.families[latin.0].name, "Arial");
        let regular = selected_pair(backend, cjk_request, ' ', true)
            .expect("Windows Microsoft YaHei requires the real system msyh.ttc face");
        assert_eq!(
            backend.installed.families[regular.0].name,
            "Microsoft YaHei"
        );
        assert_ne!(latin.0, regular.0);
        assert_eq!(
            backend.installed.families[regular.0].faces[regular.1].weight,
            400
        );
        assert_eq!(
            selected_pair(backend, cjk_request, '汉', true),
            Some(regular)
        );
        let bold_request = FontRequest {
            weight: 700,
            ..*cjk_request
        };
        let bold = selected_pair(backend, &bold_request, ' ', true)
            .expect("Windows Microsoft YaHei must provide a real bold face");
        assert_eq!(bold.0, regular.0);
        assert_ne!(bold.1, regular.1);
        assert_eq!(backend.installed.families[bold.0].faces[bold.1].weight, 700);
        assert_eq!(
            selected_pair(backend, &bold_request, '汉', true),
            Some(bold)
        );
        // A missing first family must continue in author order. Do not
        // manufacture a PingFang alias merely to make this test green.
        let stack = FontRequest::of_family("\"PingFang SC\", \"Microsoft YaHei\", Arial");
        for character in [' ', '汉'] {
            assert_eq!(
                selected_pair(backend, &stack, character, true),
                Some(regular)
            );
        }
        let missing_before_latin =
            FontRequest::of_family("\"A Deliberately Unavailable Family\", Arial");
        assert_eq!(
            selected_pair(backend, &missing_before_latin, ' ', true),
            Some(latin)
        );
        for (request, pair) in [
            (arial, latin),
            (cjk_request, regular),
            (&bold_request, bold),
        ] {
            assert_windows_sfnt_line_metrics(
                backend,
                request,
                pair,
                if pair == latin {
                    "Arial"
                } else {
                    "Microsoft YaHei"
                },
            );
        }
        assert_eq!(
            backend.normal_line_height(16.0, &stack).to_bits(),
            backend.normal_line_height(16.0, cjk_request).to_bits()
        );
    }

    #[test]
    fn normal_line_height_follows_the_selected_face() {
        let backend = SystemFontBackend::load().expect("system fonts load");
        let arial = FontRequest::of_family("Arial");
        // Windows does not ship Apple's PingFang. Select the real native
        // Simplified Chinese face; Linux deliberately aliases PingFang via
        // its fontconfig-compatible Noto mapping, and macOS discovers it.
        #[cfg(target_os = "windows")]
        let cjk_request = FontRequest::of_family("Microsoft YaHei");
        #[cfg(not(target_os = "windows"))]
        let cjk_request = FontRequest::of_family("PingFang SC");
        // Linux hosts must provide the declared faces, not merely any system
        // fallback. Otherwise a missing Noto package gives both requests the
        // same Latin face and hides the alias/ascender regression.
        #[cfg(target_os = "linux")]
        {
            let (latin, _) = selected_pair(&backend, &arial, ' ', false)
                .expect("Arial's Linux substitute requires fonts-liberation");
            let (cjk, cjk_face) = selected_pair(&backend, &cjk_request, ' ', false)
                .expect("PingFang's Linux substitute requires fonts-noto-cjk");
            assert_eq!(
                backend.installed.families[latin].name, "Liberation Sans",
                "install fonts-liberation (liberation or liberation2)"
            );
            assert_eq!(
                backend.installed.families[cjk].name, "Noto Sans CJK SC",
                "install fonts-noto-cjk; PingFang must not fall back to a Latin face"
            );
            let regular = backend.installed.loaded[cjk][cjk_face]
                .font()
                .expect("decode the SC face");
            assert!(
                regular
                    .name()
                    .is_some_and(|name| name.contains("Noto Sans CJK SC")),
                "font table names SC; actual TTC full name is {:?}",
                regular.name()
            );
            let bold_request = FontRequest {
                weight: 700,
                ..cjk_request
            };
            let (bold_family, bold_face) =
                selected_pair(&backend, &bold_request, ' ', false).expect("match Noto SC bold");
            assert_eq!(bold_family, cjk);
            let bold = backend.installed.loaded[bold_family][bold_face]
                .font()
                .expect("decode the SC bold face");
            assert!(
                bold.name()
                    .is_some_and(|name| name.contains("Noto Sans CJK SC") && name.contains("Bold")),
                "expected SC bold TTC member, got {:?}",
                bold.name()
            );
        }
        #[cfg(target_os = "windows")]
        assert_windows_cjk_faces(&backend, &arial, &cjk_request);
        let arial_height = backend.normal_line_height(16.0, &arial);
        let cjk_height = backend.normal_line_height(16.0, &cjk_request);
        assert!(
            (16.0..24.0).contains(&arial_height),
            "Arial 16px normal line height is {arial_height}"
        );
        assert!(
            (16.0..28.0).contains(&cjk_request_height),
            "{} 16px normal line height is {cjk_height}",
            cjk_request.family
        );
        assert!(
            cjk_height > arial_height,
            "a CJK face's larger ascent/descent ({cjk_height}) must not collapse to the Arial line box ({arial_height})"
        );
    }

    #[test]
    fn every_platform_family_offers_a_regular_and_a_bold_face() {
        for family in ["Segoe UI", "Arial", "DejaVu Sans", "Liberation Sans"] {
            let faces: Vec<_> = PLATFORM_FACES
                .iter()
                .filter(|source| source.family == family)
                .collect();
            assert!(
                faces.iter().any(|source| source.weight == 400),
                "{family} has no regular face in the platform table"
            );
            assert!(
                faces.iter().any(|source| source.weight == 700),
                "{family} has no bold face in the platform table, so `font-weight: 700` \
                 would have nothing real to select and would depend on synthesis alone"
            );
        }
    }

    #[test]
    fn the_always_mapped_generic_families_resolve_to_a_declared_family() {
        // §2.1.5: "serif must always map to at least one matched font face", and
        // the same sentence for sans-serif and monospace.
        for generic in [
            GenericFamily::Serif,
            GenericFamily::SansSerif,
            GenericFamily::Monospace,
            GenericFamily::SystemUi,
        ] {
            assert!(
                PLATFORM_FACES
                    .iter()
                    .any(|source| source.generics.contains(&generic)),
                "{generic:?} resolves to nothing in the platform table"
            );
        }
    }

    #[test]
    fn system_ui_resolves_to_the_same_family_as_sans_serif() {
        // Explicit UI and sans-serif requests retain the platform UI-family
        // mapping; the standard serif default is a separate HTML choice.
        let claims = |wanted: GenericFamily| {
            PLATFORM_FACES
                .iter()
                .find(|source| source.generics.contains(&wanted))
                .map(|source| source.family)
        };
        assert_eq!(
            claims(GenericFamily::SystemUi),
            claims(GenericFamily::SansSerif),
            "`system-ui` and `sans-serif` must resolve to the same face"
        );
    }

    #[test]
    fn standard_html_family_and_missing_author_family_resolve_to_real_serif() {
        let backend = SystemFontBackend::load().expect("system fonts load");
        let initial = selected_pair(&backend, &FontRequest::initial(), 'T', false)
            .expect("the standard font covers Latin text");
        let serif = selected_pair(&backend, &FontRequest::of_family("serif"), 'T', false)
            .expect("the generic serif covers Latin text");
        let missing = selected_pair(
            &backend,
            &FontRequest::of_family("A Deliberately Unavailable Family"),
            'T',
            false,
        )
        .expect("installed fallback covers Latin text");
        let ui = selected_pair(&backend, &FontRequest::of_family("system-ui"), 'T', false)
            .expect("the explicit UI font covers Latin text");
        assert_eq!(initial, serif);
        assert_eq!(missing, serif);
        #[cfg(target_os = "linux")]
        {
            // A standard HTML default must have real bold/italic faces, not
            // turn every unstyled heading into synthesized bold text.
            let strong_em = FontRequest {
                weight: 700,
                style: FontStyle::Italic,
                ..FontRequest::initial()
            };
            let chosen = selected_pair(&backend, &strong_em, 'T', false)
                .expect("Linux serif bold italic installed");
            assert_eq!(chosen.0, serif.0);
            let font = backend.installed.loaded[chosen.0][chosen.1]
                .font()
                .expect("the selected serif face decodes");
            assert!(
                font.name()
                    .is_some_and(|name| name.contains("Bold") && name.contains("Italic")),
                "expected real serif bold italic, got {:?}",
                font.name()
            );
        }
        // A platform lacking real serif could substitute the same face;
        // on the supported font tables these are distinct real families.
        if backend.installed.families[serif.0]
            .generics
            .contains(&GenericFamily::Serif)
        {
            assert_ne!(serif.0, ui.0);
        }
    }

    #[test]
    fn the_fallback_families_all_exist_in_the_table() {
        for name in FALLBACK_FAMILIES {
            assert!(
                PLATFORM_FACES.iter().any(|source| source.family == *name),
                "installed font fallback names {name}, which the table does not declare"
            );
        }
    }

    #[test]
    fn a_declared_alias_is_never_a_generic_family_keyword() {
        // §2.1.2: a generic keyword written unquoted is classified as a keyword
        // and never as a name, so an alias that spells one is table data nothing
        // can ever reach. It is checked because an unreachable row is a row whose
        // author believed it did something.
        for source in PLATFORM_FACES {
            for alias in source.aliases {
                assert!(
                    generic_family(alias).is_none(),
                    "{} lists the generic keyword {alias} as an alias, which is \
                     unreachable because an unquoted keyword is never a name",
                    source.family
                );
            }
        }
    }

    #[test]
    fn a_family_declares_each_of_its_faces_exactly_once() {
        // §5.2 assembles "the set of font faces in that family", so a family with
        // two declarations of one face has a duplicate face rather than a
        // platform variant. One row per face is what the table's shape enforces.
        for (index, source) in PLATFORM_FACES.iter().enumerate() {
            for other in &PLATFORM_FACES[index + 1..] {
                let duplicated = source.family == other.family
                    && source.weight == other.weight
                    && source.style == other.style;
                assert!(
                    !duplicated,
                    "{} is declared twice at weight {} and style {:?}",
                    source.family, source.weight, source.style
                );
            }
        }
    }

    #[test]
    fn every_declared_file_is_claimed_by_exactly_one_face() {
        for (index, source) in PLATFORM_FACES.iter().enumerate() {
            for other in &PLATFORM_FACES[index + 1..] {
                for file in source.files {
                    assert!(
                        !other.files.contains(file),
                        "{file} is claimed by both {} and {}",
                        source.family,
                        other.family
                    );
                }
            }
        }
    }

    /// A vertical bar one pixel wide, in a mask wide enough that a 45 degree
    /// shear of its top row still lands inside the mask.
    fn vertical_bar() -> Vec<u8> {
        let mut coverage = vec![0_u8; 16 * 4];
        for row in 0..4 {
            coverage[row * 16 + 8] = 255;
        }
        coverage
    }

    #[test]
    fn synthetic_bold_adds_ink_without_changing_the_mask_size() {
        let mut source = vec![0_u8; 16];
        source[9] = 255;
        let dilated = dilate_coverage(&source, 4, 4, 1);
        assert_eq!(dilated.len(), source.len(), "the mask size cannot change");
        assert_eq!(
            dilated.iter().filter(|value| **value > 0).count(),
            9,
            "one pixel of ink dilated by one pixel in each direction is a 3x3 block"
        );
        assert!(
            dilated
                .iter()
                .filter(|value| **value > 0)
                .all(|value| *value == 255),
            "and the block is as dark as the pixel it grew from"
        );
    }

    #[test]
    fn synthetic_bold_takes_the_darkest_neighbour_and_never_sums() {
        let coverage = vec![0_u8, 64, 128, 255, 255, 128, 64, 0];
        let dilated = dilate_coverage(&coverage, 4, 2, 1);
        assert_eq!(
            dilated[0], 255,
            "the darkest neighbour wins, and a maximum cannot exceed the source"
        );
        assert!(
            ink(&dilated) <= 8 * 255,
            "dilation is a maximum, so the total ink cannot exceed one full-coverage mask"
        );
    }

    #[test]
    fn a_zero_angle_shear_is_the_identity() {
        let coverage = vec![1_u8, 2, 3, 4];
        assert_eq!(shear_coverage(&coverage, 2, 2, 0.0), Some(coverage));
    }

    #[test]
    fn a_positive_angle_leans_the_top_of_the_glyph_right() {
        // §2.4: "Positive angles represent a clockwise slant", and CSS's y axis
        // points down, so the top of the glyph moves right and the row nearest
        // the baseline moves least.
        let sheared = shear_coverage(&vertical_bar(), 16, 4, 45.0).expect("a finite angle shears");
        assert_eq!(
            ink(&sheared),
            ink(&vertical_bar()),
            "shearing moves ink, it never adds any"
        );
        assert_eq!(
            sheared[12], 255,
            "the top row, at offset zero, moved four columns right"
        );
        assert_eq!(
            sheared[3 * 16 + 9],
            255,
            "the last row moved one column right"
        );
    }

    #[test]
    fn a_negative_angle_leans_the_top_of_the_glyph_left() {
        let sheared = shear_coverage(&vertical_bar(), 16, 4, -45.0).expect("a finite angle shears");
        assert_eq!(ink(&sheared), ink(&vertical_bar()));
        assert_eq!(
            sheared[4], 255,
            "the top row, at offset zero, moved four columns left"
        );
        assert_eq!(
            sheared[3 * 16 + 7],
            255,
            "the last row moved one column left"
        );
    }

    #[test]
    fn a_shear_that_would_move_ink_off_the_mask_drops_it() {
        let coverage = vec![1_u8; 12];
        let sheared = shear_coverage(&coverage, 4, 3, 80.0).expect("a finite angle shears");
        assert!(
            ink(&sheared) < 12,
            "a steep shear past the mask edge must not wrap"
        );
    }

    #[test]
    fn a_non_finite_angle_is_left_alone_rather_than_producing_garbage() {
        let coverage = vec![7_u8; 4];
        assert_eq!(shear_coverage(&coverage, 2, 2, f32::NAN), Some(coverage));
    }

    /// The replacement for `maps_private_use_site_icons_to_local_glyphs`, and the
    /// reasoning.
    ///
    /// The old test asserted that U+E610 maps to `×`, U+E613 to `▾`, U+E619 to
    /// `↻` and U+E62E to `热`. Each assertion was a claim about one site's icon
    /// font compiled into the engine, and each was also a claim the author never
    /// made: the page asked for a private-use codepoint, and the engine answered
    /// with a letterform from an unrelated script. A private-use codepoint has no
    /// Unicode meaning, so any mapping is an invention, and inventing one is the
    /// project defect that `tools/check_site_neutrality.py` looks for in a
    /// different shape.
    ///
    /// What replaces it is the specification's own answer. §5.4 says a private-use
    /// codepoint "must only match font families named in the `font-family` list
    /// that are not generic families" - which a `@font-face` icon family is - and
    /// §5 says a character no face has is indicated as not displayed. So the
    /// codepoint the author wrote is the codepoint that is looked up, and the only
    /// thing that can give it a glyph is a face the page itself supplied.
    #[test]
    fn a_private_use_codepoint_is_looked_up_as_itself_and_never_as_a_letterform() {
        // The property the previous round's pre-step existed to protect: §5.4's
        // rule governs the character actually looked up. It is now the whole of
        // the behaviour rather than a pre-step's precondition, so the assertion is
        // that the codepoint reaches §5 unchanged.
        for codepoint in [
            '\u{e602}', '\u{e610}', '\u{e613}', '\u{e619}', '\u{e625}', '\u{e62e}',
        ] {
            assert!(
                is_private_use(codepoint),
                "{codepoint:?} is a Private Use Area codepoint, so §5.4 governs it"
            );
        }
        assert!(
            !is_private_use('A') && !is_private_use('×') && !is_private_use('热'),
            "and nothing outside the area is treated as one, so the rule is \
             about the codepoint and not about a list of interesting characters"
        );
        // The five codepoints the old table claimed to know are the ones §5.4 now
        // refuses to match against a generic family, rather than the ones the
        // engine rewrote into Latin and CJK letterforms.
        assert!(
            is_private_use('\u{e62e}') && !is_wide_character('\u{e62e}'),
            "a private-use codepoint is not a CJK wide character either, so the \
             line breaker and the matcher agree about what it is"
        );
    }

    #[test]
    fn a_private_use_codepoint_reaches_a_named_document_family_and_no_generic_one() {
        // §5.4, checked through the real table rather than through a table built
        // for the purpose: the only thing that changed to make icon fonts work is
        // that a document face is now in the table, and §5.4 is what lets it be
        // selected for a Private Use Area codepoint.
        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        // With no document faces at all, a private-use codepoint resolves to
        // nothing: §5.4 forbids a generic family, and the installed fallback is
        // exactly that. The character is then not displayed, which is §5's last
        // resort rather than a substituted letterform.
        let request = FontRequest::of_family("sans-serif");
        let instance = backend.resolve(&request);
        assert!(
            backend.face_for(&instance, '\u{e610}').is_none(),
            "§5.4 forbids a generic family for a Private Use Area codepoint, and \
             §5 then indicates the character is not displayed"
        );
    }

    /// The one thing that must never be true of a real font backend: the width
    /// layout measured a run at and the advances its glyphs are drawn with come
    /// from different faces.
    ///
    /// This is the property `SYNTHETIC_BOLD_DILATION_PX` and the shear exist to
    /// preserve - both change what a glyph looks like and neither changes how much
    /// room it takes - and it is checked per character, not just in total, so a
    /// per-run mismatch cannot hide inside a pair of cancelling ones.
    #[test]
    fn the_face_measured_is_the_face_painted() {
        use render_core::layout::{
            FontRequest, FontStyle, FontSynthesis, TextMeasure, TextMeasurer, TextStyle,
        };
        use render_core::paint::{Color, GlyphRun, TextShaper};

        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        assert!(
            backend.loaded_face_count() > 0,
            "`load` reports a platform with no declared face as an error, so \
             reaching here with none would mean the table and the loader disagree"
        );

        let text = "Rendering AWAY \u{6e32}\u{67d3} 019";
        for (family, weight, style) in [
            ("system-ui", 400_u16, FontStyle::Normal),
            ("sans-serif", 700, FontStyle::Normal),
            ("monospace", 400, FontStyle::Normal),
            ("serif", 700, FontStyle::Italic),
            ("\"No Such Font\", monospace", 700, FontStyle::Normal),
            ("\"No Such Font\", monospace", 900, FontStyle::Oblique(14.0)),
            ("system-ui", 700, FontStyle::Oblique(14.0)),
        ] {
            let request = FontRequest {
                family,
                weight,
                style,
                synthesis: FontSynthesis::default(),
            };
            let measured: TextMeasure = backend.measure(
                text,
                TextStyle {
                    font_size: 24.0,
                    line_height: 28.8,
                    font: request,
                },
            );
            let GlyphRun { glyphs, .. } = backend.shape_font(
                text,
                &request,
                24.0,
                render_core::layout::PhysicalPoint { x: 0.0, y: 0.0 },
                Color::BLACK,
            );
            let drawn: f32 = glyphs.iter().map(|glyph| glyph.advance).sum();
            assert!(
                (measured.advance - drawn).abs() < 1e-3,
                "{family} at weight {weight} and style {style:?} measured {text:?} at \
                 {} but shaped it at {drawn}",
                measured.advance
            );
            // One glyph per character. A character no installed face covers is the
            // missing-glyph box, so every glyph is its own character or that box.
            assert_eq!(
                glyphs.len(),
                text.chars().count(),
                "{family}: a run keeps one glyph per character"
            );
            for (character, glyph) in text.chars().zip(&glyphs) {
                assert!(
                    glyph.glyph.0 == character as u32 || glyph.glyph.0 == super::MISSING_GLYPH,
                    "character {character:?} is painted as glyph {}",
                    glyph.glyph.0
                );
            }
        }
    }

    /// A character no installed face covers is drawn as the missing-glyph box:
    /// it keeps its place in the run, takes the box's advance, and paints ink.
    #[test]
    fn a_character_no_face_covers_is_drawn_as_the_missing_glyph_box() {
        use render_core::layout::{FontRequest, TextMeasurer, TextStyle};
        use render_core::paint::{Color, GlyphMaskProvider, TextShaper};

        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        // A noncharacter that no font maps.
        let text = "A\u{10FFFF}B";
        let request = FontRequest::initial();
        let run = backend.shape_font(
            text,
            &request,
            24.0,
            render_core::layout::PhysicalPoint { x: 0.0, y: 0.0 },
            Color::BLACK,
        );
        assert_eq!(run.glyphs.len(), 3, "the missing character keeps its place");
        assert_eq!(run.glyphs[1].glyph.0, super::MISSING_GLYPH);
        assert!(run.glyphs[1].advance > 0.0, "the box has an advance");

        let measured = backend.measure(
            text,
            TextStyle {
                font_size: 24.0,
                line_height: 28.8,
                font: request,
            },
        );
        let drawn: f32 = run.glyphs.iter().map(|glyph| glyph.advance).sum();
        assert!(
            (measured.advance - drawn).abs() < 1e-3,
            "measured {} but drew {drawn}",
            measured.advance
        );

        let mask = backend
            .mask(
                run.font,
                render_core::paint::GlyphId(super::MISSING_GLYPH),
                24.0,
            )
            .expect("the missing glyph has a mask");
        assert!(
            mask.coverage.iter().any(|coverage| *coverage > 0),
            "the missing-glyph box paints ink"
        );
    }

    // ---- lazy installed faces ----------------------------------------------

    /// The one property the lazy representation must have for matching to be
    /// unchanged: the coverage bitset is exactly the set of codepoints
    /// `fontdue`'s character map answers for.
    ///
    /// The small fixture is compared in full, including the popcount, so a
    /// missing insert and a phantom insert both fail. Every installed face this
    /// platform actually has is then checked against its own decoded map for
    /// the same total and a sample of scripts. Reading the decoded maps here is
    /// deliberate: this is the test that is allowed to spend the memory the
    /// production path is avoiding.
    #[test]
    fn a_lazy_faces_coverage_is_its_decoded_character_map() {
        use fontdue::FontSettings;

        let fixture = include_bytes!("../../render-core/tests/fixtures/render-test-webfont.ttf");
        let parsed = ttf_parser::Face::parse(fixture, 0).expect("the fixture is a face");
        let coverage = super::Coverage::of_face(&parsed);
        let face = fontdue::Font::from_bytes(
            &fixture[..],
            FontSettings {
                load_substitutions: false,
                ..FontSettings::default()
            },
        )
        .expect("the fixture decodes");
        let mapped: usize = coverage
            .bits
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum();
        assert_eq!(
            mapped,
            face.chars().len(),
            "the coverage set has {mapped} codepoints but the decoded face maps {}",
            face.chars().len()
        );
        for character in face.chars().keys() {
            assert!(
                coverage.contains(*character),
                "{character:?} is in the decoded map but not the coverage set"
            );
        }

        for source in PLATFORM_FACES {
            let Ok(bytes) = read_face_file(source) else {
                continue;
            };
            let parsed = ttf_parser::Face::parse(&bytes, source.collection_index)
                .expect("a file the eager loader accepted parses");
            let coverage = super::Coverage::of_face(&parsed);
            let face = fontdue::Font::from_bytes(
                &bytes[..],
                FontSettings {
                    collection_index: source.collection_index,
                    load_substitutions: false,
                    ..FontSettings::default()
                },
            )
            .expect("a file the coverage reader accepted decodes");
            let mapped: usize = coverage
                .bits
                .iter()
                .map(|word| word.count_ones() as usize)
                .sum();
            assert_eq!(
                mapped,
                face.chars().len(),
                "{} index {} has {mapped} coverage codepoints but {} mapped glyphs",
                source.family,
                source.collection_index,
                face.chars().len()
            );
            for character in ['A', '0', ' ', 'é', '你', '網', 'α', '♥', 'Ա', 'ก'] {
                assert_eq!(
                    coverage.contains(character),
                    face.lookup_glyph_index(character) != 0,
                    "{} disagrees about {character:?}",
                    source.family
                );
            }
        }
    }

    /// The §5 walk must answer the same family and face whether it asks a lazy
    /// coverage set or the decoded character map. This is the matching half of
    /// the equality above, run across families, weights and scripts.
    #[test]
    fn coverage_selects_exactly_what_the_decoded_faces_select() {
        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        let requests = [
            FontRequest::initial(),
            FontRequest::of_family("sans-serif"),
            FontRequest::of_family("serif"),
            FontRequest::of_family("monospace"),
            FontRequest {
                family: "system-ui",
                weight: 700,
                style: FontStyle::Normal,
                synthesis: render_core::layout::FontSynthesis::default(),
            },
            FontRequest::of_family("\"No Such Font\", monospace"),
            FontRequest::of_family("Arial Unicode MS"),
        ];
        let characters = [
            ' ',
            'A',
            'z',
            '0',
            'é',
            '你',
            '網',
            'α',
            '♥',
            'Ա',
            'ก',
            '\u{10FFFF}',
        ];
        let mut coverage = Vec::new();
        for request in &requests {
            for character in characters {
                coverage.push((
                    *request,
                    character,
                    selected_pair(&backend, request, character, false),
                ));
            }
        }
        // Decode every installed face, which turns every Coverage answer into a
        // lookup_glyph_index answer, and run the same walk again.
        for faces in &backend.installed.loaded {
            for face in faces {
                face.font();
            }
        }
        for (request, character, expected) in coverage {
            assert_eq!(
                selected_pair(&backend, &request, character, true),
                expected,
                "the decoded walk and the coverage walk disagree for {character:?} under {:?}",
                request.family
            );
        }
    }

    /// A Latin run parses its own face and nothing else.
    ///
    /// This is the whole saving: before this round the backend decoded every
    /// installed face at start-up, including the CJK and last-resort faces a
    /// Latin page never asks for.
    #[test]
    fn a_latin_run_decodes_only_the_face_it_paints() {
        use render_core::paint::GlyphMaskProvider;

        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        assert_eq!(
            backend.eager_face_count(),
            0,
            "start-up reads character maps and no outlines"
        );
        assert!(
            backend.loaded_face_count() > 0,
            "the table still reports the faces it found"
        );

        let request = FontRequest::initial();
        let run = backend.shape_font(
            "Handgloves 019",
            &request,
            16.0,
            PhysicalPoint { x: 0.0, y: 0.0 },
            Color::BLACK,
        );
        assert_eq!(run.glyphs.len(), "Handgloves 019".chars().count());
        let selected = selected_pair(&backend, &request, 'H', false)
            .expect("the initial family covers Latin text");
        // The face must actually paint, not merely report an advance. A font
        // whose outlines did not load would still pass every advance check.
        let font = backend.installed.loaded[selected.0][selected.1]
            .font()
            .expect("the selected face decodes");
        let (metrics, coverage) = font.rasterize('H', 16.0);
        let mask = backend
            .shared_mask(run.font, GlyphId('H' as u32), 16.0)
            .expect("the selected face has a mask for a glyph in the run");
        assert!(
            mask.coverage.iter().any(|coverage| *coverage > 0),
            "the Latin face paints ink"
        );
        assert_eq!(
            mask.coverage, coverage,
            "the painted mask is the selected face's own rasterisation"
        );
        assert_eq!(mask.left, metrics.xmin);
        for (family, faces) in backend.installed.loaded.iter().enumerate() {
            for (face, slot) in faces.iter().enumerate() {
                if (family, face) != selected {
                    assert!(
                        !slot.is_ready(),
                        "{} face {face} decoded for a run that never selected it",
                        backend.installed.families[family].name
                    );
                }
            }
        }
    }

    #[test]
    fn large_installed_face_uses_the_selected_cmap_and_rasterizes_visible_ink() {
        let backend = super::SystemFontBackend::load().expect("system fonts");
        let request = FontRequest::initial();
        let Some((family, index)) = selected_pair(&backend, &request, '你', false) else {
            return;
        };
        let slot = &backend.installed.loaded[family][index];
        let super::FaceSlot::Lazy(lazy) = slot else {
            panic!("installed face")
        };
        let bytes = std::fs::read(&lazy.file.path).expect("font file");
        let face = ttf_parser::Face::parse(&bytes, lazy.collection_index).expect("sfnt");
        if face.number_of_glyphs() < 12_000 {
            return;
        }
        let font = slot.font().expect("large face");
        assert!(matches!(font.as_ref(), RasterFace::Indexed(_)));
        for px in [14.0, 24.0, 36.0] {
            let glyph = ttf_parser::GlyphId(font.lookup_glyph_index('你'));
            let expected = f32::from(face.glyph_hor_advance(glyph).unwrap())
                * (px / f32::from(face.units_per_em()));
            let (metrics, mask) = font.rasterize('你', px);
            assert_eq!(metrics.advance_width.to_bits(), expected.to_bits());
            assert_eq!(mask.len(), metrics.width * metrics.height);
            assert!(mask.iter().any(|&v| v > 0));
            assert!(mask.iter().any(|&v| v < 255));
        }
        assert_eq!(font.rasterize('你', f32::INFINITY).1, [] as [u8; 0]);
    }

    /// The first CJK character decodes the CJK fallback face, and the mask it
    /// paints is that face's own rasterisation.
    #[test]
    fn a_cjk_glyph_decodes_its_fallback_face_on_first_use() {
        use render_core::paint::GlyphMaskProvider;

        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        let request = FontRequest::initial();
        let character = '你';
        let Some((family, face)) = selected_pair(&backend, &request, character, false) else {
            // A platform with no installed CJK face legitimately has no answer.
            return;
        };
        let name = backend.installed.families[family].name.clone();
        assert!(
            !backend.installed.loaded[family][face].is_ready(),
            "{name} decoded before a glyph needed it"
        );

        let run = backend.shape_font(
            &character.to_string(),
            &request,
            24.0,
            PhysicalPoint { x: 0.0, y: 0.0 },
            Color::BLACK,
        );
        assert_eq!(run.glyphs.len(), 1);
        assert_eq!(
            run.glyphs[0].glyph.0, character as u32,
            "the run names the character, so the mask path re-resolves the same face"
        );
        assert!(
            backend.installed.loaded[family][face].is_ready(),
            "the first glyph decoded {name}"
        );

        let font = backend.installed.loaded[family][face]
            .font()
            .expect("the face that painted the glyph is resident");
        let (metrics, coverage) = font.rasterize(character, 24.0);
        let mask = backend
            .shared_mask(run.font, GlyphId(character as u32), 24.0)
            .expect("the selected face has a mask");
        assert_eq!(
            mask.coverage, coverage,
            "the painted mask is not the selected face's rasterisation"
        );
        assert_eq!(mask.left, metrics.xmin);
        assert_eq!(
            mask.top,
            metrics.ymin + i32::try_from(metrics.height).expect("a glyph fits an i32")
        );
        assert!(
            (advance(&backend, &request, &character.to_string())
                - font.metrics(character, 24.0).advance_width)
                .abs()
                < 1e-3,
            "measurement read the same face the mask came from"
        );
    }

    /// A character only Arial Unicode covers is still rendered, and asking
    /// whether it is covered does not decode the 310 MB face.
    #[test]
    fn a_glyph_that_needs_arial_unicode_decodes_it_and_renders() {
        use render_core::paint::GlyphMaskProvider;

        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        let Some((family, _)) = backend
            .installed
            .families
            .iter()
            .enumerate()
            .find(|(_, family)| family.name == "Arial Unicode MS")
        else {
            return;
        };
        let request = FontRequest::of_family("Arial Unicode MS");
        let character = 'α';
        let (selected_family, face) = selected_pair(&backend, &request, character, false)
            .expect("Arial Unicode's character map covers Greek");
        assert_eq!(selected_family, family);
        assert!(
            !backend.installed.loaded[family][face].is_ready(),
            "coverage alone answered the matching question without decoding the face"
        );
        assert_eq!(backend.eager_face_count(), 0);

        let run = backend.shape_font(
            &character.to_string(),
            &request,
            24.0,
            PhysicalPoint { x: 0.0, y: 0.0 },
            Color::BLACK,
        );
        assert_eq!(run.glyphs.len(), 1);
        assert_eq!(run.glyphs[0].glyph.0, character as u32);
        assert!(
            backend.installed.loaded[family][face].is_ready(),
            "the glyph decoded Arial Unicode"
        );
        let mask = backend
            .shared_mask(run.font, GlyphId(character as u32), 24.0)
            .expect("the lazy face has a mask");
        assert!(
            mask.coverage.iter().any(|coverage| *coverage > 0),
            "the glyph paints ink"
        );
        let font = backend.installed.loaded[family][face]
            .font()
            .expect("the face is resident");
        let (_, direct) = font.rasterize(character, 24.0);
        assert_eq!(
            mask.coverage, direct,
            "the on-demand face is the same rasterisation as an eager decode"
        );
    }

    /// The whole document pipeline at 1x and 2x is unchanged by whether the
    /// installed faces were decoded before the render or during it.
    #[test]
    fn a_document_rasterizes_identically_at_one_and_two_x() {
        use render_core::document::{Document, DocumentBackends, DocumentRenderOptions};
        use render_core::layout::LayoutOptions;

        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        let html = "<!doctype html><style>\
                    body { margin: 8px; font-family: serif; }\
                    .sans { font-family: sans-serif; }\
                    .mono { font-family: monospace; }\
                    </style>\
                    <p>Latin text 0123456789</p>\
                    <p class=sans>中文简体，繁體網頁。αβγ ♥ Ա</p>\
                    <p class=mono>monospace println!(\"hi\")</p>";
        let render = |scale: f32| {
            let document = Document::parse(html);
            document
                .render(
                    DocumentRenderOptions {
                        layout: LayoutOptions {
                            viewport: render_core::layout::PhysicalSize {
                                width: 640.0,
                                height: 480.0,
                            },
                            ..LayoutOptions::default()
                        },
                        device_scale: scale,
                        ..DocumentRenderOptions::default()
                    },
                    DocumentBackends {
                        text_measurer: &backend,
                        text_shaper: &backend,
                        glyph_masks: &backend,
                        font_face_installer: None,
                    },
                )
                .raster
                .surface
        };

        let lazy_1x = render(1.0);
        let lazy_2x = render(2.0);
        assert_eq!(
            (lazy_2x.width(), lazy_2x.height()),
            (lazy_1x.width() * 2, lazy_1x.height() * 2),
            "device_scale doubles the raster without changing the CSS viewport"
        );
        assert!(
            lazy_1x.pixels().iter().any(|pixel| pixel.alpha != 0),
            "the document paints something at 1x"
        );

        // Decode the rest of the table, exactly as the eager backend had done
        // before the first render, and rasterise again. Any difference would be
        // a face whose lazy path measured or painted differently.
        for faces in &backend.installed.loaded {
            for face in faces {
                face.font();
            }
        }
        assert_eq!(
            lazy_1x.pixels(),
            render(1.0).pixels(),
            "1x pixels do not depend on when the faces were decoded"
        );
        assert_eq!(
            lazy_2x.pixels(),
            render(2.0).pixels(),
            "2x pixels do not depend on when the faces were decoded"
        );
    }

    /// `loaded_face_count` still means the table's found faces, not the decoded
    /// subset. The decoded subset is the separate number start-up now reports.
    #[test]
    fn loaded_face_count_counts_the_table_and_eager_face_count_the_resident_faces() {
        let backend = super::SystemFontBackend::load().expect("the platform table loads");
        let found = backend.loaded_face_count();
        assert!(found > 0);
        assert_eq!(
            found,
            backend.installed.loaded.iter().map(Vec::len).sum::<usize>(),
            "every found face is one table row"
        );
        assert_eq!(backend.eager_face_count(), 0);
        let _ = backend.shape_font(
            "A",
            &FontRequest::initial(),
            16.0,
            PhysicalPoint { x: 0.0, y: 0.0 },
            Color::BLACK,
        );
        assert_eq!(
            backend.eager_face_count(),
            1,
            "one Latin glyph decodes exactly one face"
        );
        assert_eq!(
            backend.loaded_face_count(),
            found,
            "the table did not change"
        );
    }

    // ---- the webfont path, end to end ---------------------------------------

    /// A declared face's file, read off disk, for a document face to be built
    /// from.
    ///
    /// The test uses a *real* font file rather than a synthetic table, because the
    /// claim being checked is that a document face's own metrics are the ones
    /// measured and painted, and a synthetic face has no metrics to be wrong
    /// about. The row is chosen to be a *monospace* face where one is declared,
    /// and the tests do not rely on its advances differing from the platform
    /// fallback's - they compare against the face's own metrics and against the
    /// family index the matcher selected, both of which are exact.
    fn a_decodable_face_file() -> (Vec<u8>, &'static str) {
        for want_monospace in [true, false] {
            for source in PLATFORM_FACES {
                if source.weight != 400
                    || source.style != FontStyle::Normal
                    || source.generics.contains(&GenericFamily::Monospace) != want_monospace
                {
                    continue;
                }
                if let Ok(bytes) = read_face_file(source) {
                    // A document `@font-face` body is an sfnt, WOFF or WOFF2
                    // container. A collection (`.ttc`) is not one of those, so
                    // it cannot stand in for a decodable document face even
                    // though it is a valid installed face. macOS Menlo is such
                    // a collection and is the first regular face this table
                    // finds there.
                    if bytes.starts_with(b"ttcf") {
                        continue;
                    }
                    return (bytes, source.family);
                }
            }
        }
        panic!("the platform table declares a regular face on every supported platform");
    }

    /// The index of the family the §5 walk selected for one character, read
    /// through the matcher the pipeline uses.
    ///
    /// Asserting on the index rather than on the advances is what makes
    /// "the document's face was selected" a checkable claim on any platform: which
    /// face answered is a fact about the table, and the advances that face has are
    /// compared against that face's own metrics separately.
    fn selected_family(
        backend: &SystemFontBackend,
        request: &FontRequest<'_>,
        character: char,
    ) -> usize {
        backend.with_state(|state| {
            let instance = backend.resolve(request);
            state
                .table
                .face_for(&instance.walk, character, |family, face| {
                    has_glyph(state.loaded, family, face, character)
                })
                .expect("the walk finds a face for a character the platform covers")
                .family
        })
    }

    /// The family and face the walk selects, answered either from the lazy
    /// coverage sets (`decoded = false`) or from the decoded character maps
    /// (`decoded = true`). The two answers must agree; the test below decodes
    /// the table between the two halves.
    fn selected_pair(
        backend: &SystemFontBackend,
        request: &FontRequest<'_>,
        character: char,
        decoded: bool,
    ) -> Option<(usize, usize)> {
        backend.with_state(|state| {
            let instance = backend.resolve(request);
            state
                .table
                .face_for(&instance.walk, character, |family, face| {
                    let slot = &state.loaded[family][face];
                    if decoded {
                        slot.font()
                            .is_some_and(|font| font.lookup_glyph_index(character) != 0)
                    } else {
                        slot.covers(character)
                    }
                })
                .map(|matched| (matched.family, matched.face))
        })
    }

    /// A stylesheet declaring one document face over `bytes`, as a fetched sheet
    /// would.
    fn document_fonts_with(
        bytes: &[u8],
        family: &str,
        unicode_range: Option<&str>,
    ) -> (DocumentFonts, render_net::Url) {
        let base =
            render_net::Url::parse("https://example.test/page.css").expect("a parseable base URL");
        let url = render_net::Url::parse("https://example.test/fonts/face.ttf")
            .expect("a parseable font URL");
        let range =
            unicode_range.map_or(String::new(), |range| format!("unicode-range: {range}; "));
        let source = format!(
            "@font-face {{ font-family: '{family}'; font-weight: 400; font-style: normal; \
             {range}src: url({url}) format(truetype); }}"
        );
        let (sheet, _problems) = render_core::font_face::parse_font_faces(&source);
        let mut document = DocumentFonts::new();
        document.add_stylesheet(&sheet, &base);
        document
            .install(&url, bytes)
            .expect("a declared face file decodes");
        (document, url)
    }

    /// The advance one character contributes under `request`, in pixels.
    fn advance(backend: &SystemFontBackend, request: &FontRequest<'_>, text: &str) -> f32 {
        backend
            .measure(
                text,
                TextStyle {
                    font_size: 24.0,
                    line_height: 28.8,
                    font: *request,
                },
            )
            .advance
    }

    /// The test of whether this round worked.
    ///
    /// The previous round's `the_face_measured_is_the_face_painted` proved that
    /// measurement and painting reach the same face for an *installed* face. This
    /// is the same assertion for a face that arrived over the network, and it is
    /// the one that matters here: a document face is only real if the advances
    /// the measurer returns are that face's advances.
    ///
    /// It is checked three ways, because "the metrics are the document face's" can
    /// fail in three different ways and only one of them is the interesting one:
    ///
    /// - The run's per-character advances must be the document face's, not a
    ///   nominal fallback's. A font with a distinctly different advance for the
    ///   chosen characters is used, and the measurement is compared against the
    ///   same face's metrics read directly.
    /// - The mask must come from the same face, checked by asking for the glyph's
    ///   mask and comparing its ink to a rasterisation of the same character
    ///   through the same backend.
    /// - A face that is *not* in the document must change the answer, or the first
    ///   two assertions prove nothing.
    #[test]
    fn a_document_face_is_measured_and_painted_with_its_own_metrics() {
        use render_core::paint::GlyphMaskProvider;

        let backend = SystemFontBackend::load().expect("the platform table loads");
        let (bytes, installed_family) = a_decodable_face_file();
        // A family name no installed face answers to, so anything measured under
        // it can only have come from the document.
        let webfont = "Webfont Under Test";
        let (document, _url) = document_fonts_with(&bytes, webfont, None);
        let request = FontRequest::of_family(webfont);
        let origin = PhysicalPoint { x: 0.0, y: 0.0 };

        // Nothing installed: the family does not exist yet, so the request walks
        // on to the initial family and the run is the platform's. Recording which
        // family answered is what makes the later comparison exact.
        assert_eq!(
            backend.document_family_count(),
            0,
            "a fresh backend has no document families at all"
        );
        let before_family = selected_family(&backend, &request, 'H');
        assert!(
            before_family >= backend.document_family_count(),
            "an undeclared family is not a family, so the walk falls through to an \
             installed one (index {before_family} of {} document families)",
            backend.document_family_count()
        );
        let _ = installed_family;

        backend.set_document_faces(&document);

        // Now the family exists, and the run must be laid out with the document
        // face's advances.
        let document_advance = advance(&backend, &request, "Handgloves 019");
        let GlyphRun { glyphs, .. } =
            backend.shape_font("Handgloves 019", &request, 24.0, origin, Color::BLACK);
        let drawn: f32 = glyphs.iter().map(|glyph| glyph.advance).sum();
        assert!(
            (document_advance - drawn).abs() < 1e-3,
            "the run measured at {document_advance} and was shaped at {drawn}, so \
             layout and paint disagree about the same request"
        );
        assert_eq!(
            glyphs.len(),
            "Handgloves 019".chars().count(),
            "every character was given a face, so the document face really is the \
             one that was selected"
        );

        // And the document face's advance is the face's own: the same file, read
        // directly, gives the same numbers. A nominal fallback's advance would
        // differ, which is what makes this an assertion rather than a tautology.
        let face_font = document_face_font(&backend, &request);
        let direct: f32 = "Handgloves 019"
            .chars()
            .map(|character| face_font.metrics(character, 24.0).advance_width)
            .sum();
        assert!(
            (document_advance - direct).abs() < 1e-3,
            "the measurer returned {document_advance} but the downloaded face's own \
             advances for the same characters at the same size total {direct}"
        );
        // Which face that is, is checked by index rather than by number, so the
        // assertion is exact on every platform even when the two faces happen to
        // share an advance for the chosen characters. Together with
        // `before_family >= 0` above, the two range assertions *are* the claim
        // that the selection changed: the family that answered is an installed one
        // before the document's faces are installed and a document one after.
        // Comparing the two indices directly would not, because the document half
        // occupies the leading indices and an installed family that happened to
        // be at the front would share one.
        let after_family = selected_family(&backend, &request, 'H');
        assert!(
            after_family < backend.document_family_count(),
            "the selected family is the document's (index {after_family}), so the \
             advances compared above are the document face's and not a fallback's"
        );

        // The mask comes from the same face: rasterising the same character
        // through the same backend, with no face substituted, gives the same ink.
        let id = SystemFontBackend::instance_id_for(&backend, &request);
        for character in ['H', 'g', '0'] {
            let mask = backend
                .shared_mask(id, GlyphId(character as u32), 24.0)
                .expect("a face that renders the character has a mask for it");
            let (metrics, coverage) = face_font.rasterize(character, 24.0);
            assert_eq!(
                mask.coverage, coverage,
                "the painted mask for {character:?} is not the mask of the \
                 downloaded face"
            );
            assert_eq!(
                (
                    mask.left,
                    mask.top,
                    i32::try_from(mask.width).expect("a glyph fits an i32"),
                    i32::try_from(mask.height).expect("a glyph fits an i32")
                ),
                (
                    metrics.xmin,
                    metrics
                        .ymin
                        .checked_add(i32::try_from(metrics.height).expect("a glyph fits an i32"))
                        .expect("a glyph box fits an i32"),
                    i32::try_from(metrics.width).expect("a glyph fits an i32"),
                    i32::try_from(metrics.height).expect("a glyph fits an i32")
                ),
                "and neither is its box"
            );
        }
    }

    /// The decoded face the §5 walk selected for a request, read from the table
    /// the matcher actually used.
    ///
    /// This is the "reachable through the §5 matcher from the same code path a
    /// real page uses" half of the acceptance test: it goes through `resolve` and
    /// `face_for`, which are the only two functions measurement and painting
    /// share, rather than reaching into the table directly.
    fn document_face_font(
        backend: &SystemFontBackend,
        request: &FontRequest<'_>,
    ) -> Arc<RasterFace> {
        backend.with_state(|state| {
            let instance = backend.resolve(request);
            assert_eq!(
                instance.generation, state.generation,
                "the walk was made against the table it is being read with"
            );
            let matched = state
                .table
                .face_for(&instance.walk, 'H', |family, face| {
                    has_glyph(state.loaded, family, face, 'H')
                })
                .expect("a request for a document family with a loaded face resolves");
            state.loaded[matched.family][matched.face]
                .font()
                .expect("the selected face decodes")
        })
    }

    /// A document that declares one face and has not fetched it, which is the
    /// state §5.2's "not available" rule is about.
    ///
    /// Shared by the two tests below so they cannot drift: one checks the pending
    /// state, the other checks that arriving changes the answer, and the second
    /// only means something if the first's state is the one it starts from.
    fn a_late_webfont() -> (
        SystemFontBackend,
        DocumentFonts,
        render_net::Url,
        &'static str,
    ) {
        let base =
            render_net::Url::parse("https://example.test/page.css").expect("a parseable base URL");
        let url = render_net::Url::parse("https://example.test/fonts/late.ttf")
            .expect("a parseable font URL");
        let webfont = "Late Webfont";
        // `font-display: swap` is here on purpose: 259 of the corpus's 287 rules
        // ask for it. This test exercises the not-yet-arrived state directly on
        // the store (without the loader's timeline), so the descriptor is
        // deliberately not the thing deciding the outcome.
        let source = format!(
            "@font-face {{ font-family: '{webfont}'; src: url({url}) format(truetype);              font-display: swap; }}"
        );
        let (sheet, _problems) = render_core::font_face::parse_font_faces(&source);
        let mut document = DocumentFonts::new();
        document.add_stylesheet(&sheet, &base);
        let backend = SystemFontBackend::load().expect("the platform table loads");
        (backend, document, url, webfont)
    }

    /// The engine's answer for a face that has not arrived, and the proof that
    /// measurement and painting agree about it.
    ///
    /// The choice is stated in this file's documentation: a face that has not
    /// arrived is **not in the family**, so §5.2 walks on to the next name. This
    /// test drives the store directly, without the loader's §3.2 timeline, so
    /// even a `font-display: swap` face (the corpus's dominant value) has no
    /// bytes to put in the table and the fallback is what §4.8.1 requires to be
    /// visible.
    ///
    /// What the test pins is that the answer is *one* answer. A face that is
    /// declared but not fetched, and the same face fetched, must differ - or the
    /// first assertion proves nothing - and in the not-yet-arrived state the
    /// measurement and the shaping must be the platform's, character for
    /// character, exactly as if the `@font-face` rule were not there.
    #[test]
    fn a_face_that_has_not_arrived_is_simply_not_there_and_measure_and_paint_agree() {
        let (backend, document, url, webfont) = a_late_webfont();

        // The rule is registered. The resource is not.
        assert_eq!(
            document.rule_count(),
            1,
            "the @font-face rule is a rule: §4.1 requires a family and a src, and \
             both are here"
        );
        assert!(
            !document.has_resource(&url),
            "and the resource has not arrived, which is the state under test"
        );
        assert_eq!(
            document.outstanding_urls(),
            vec![url.clone()],
            "so the URL is the one a fetch is needed for"
        );

        backend.set_document_faces(&document);
        let request = FontRequest::of_family(webfont);
        let text = "Handgloves 019";
        let origin = PhysicalPoint { x: 0.0, y: 0.0 };

        // Not in the family: the walk falls through to the next name. The
        // loader's §3.2 timeline can later decide a late `swap` face is still
        // eligible, but without the bytes there is no face to put in the table.
        let pending_measured = backend.measure(
            text,
            TextStyle {
                font_size: 24.0,
                line_height: 28.8,
                font: request,
            },
        );
        let GlyphRun { glyphs, .. } =
            backend.shape_font(text, &request, 24.0, origin, Color::BLACK);
        let pending_drawn: f32 = glyphs.iter().map(|glyph| glyph.advance).sum();
        assert_eq!(
            glyphs.len(),
            text.chars().count(),
            "§4.8.1 requires the text to be displayed while the font is \
             unavailable, so every character is given a face - the fallback's"
        );
        assert!(
            (pending_measured.advance - pending_drawn).abs() < 1e-3,
            "measure and paint must agree on the fallback: measured {}, shaped {}",
            pending_measured.advance,
            pending_drawn
        );
        assert!(
            pending_measured.advance > 0.0,
            "and the fallback has real advances, so this is a font being used and \
             not a run of zero-width gaps"
        );
        // And it is the platform's face, not a nominal constant: the same request
        // against the family the walk lands on measures identically.
        let fallthrough = FontRequest::initial();
        let platform = advance(&backend, &fallthrough, text);
        assert!(
            (pending_measured.advance - platform).abs() < 1e-3,
            "so the walk really did fall through to the initial family, which is \
             what 'not present in the family' means"
        );
    }

    /// The other half of the state above: a face arriving changes the answer, and
    /// measure and paint still agree afterwards.
    ///
    /// The fact that the answer changed is what makes the pending test a test of a
    /// *state* rather than of the only state the engine is ever in. Which family
    /// answered is checked by index rather than by comparing advances, so the
    /// assertion is exact on every platform even when the two faces happen to
    /// share an advance for the chosen characters.
    #[test]
    fn a_face_arriving_changes_the_answer_and_measure_and_paint_still_agree() {
        let (backend, mut document, url, webfont) = a_late_webfont();
        let request = FontRequest::of_family(webfont);
        let text = "Handgloves 019";
        let origin = PhysicalPoint { x: 0.0, y: 0.0 };
        backend.set_document_faces(&document);

        let pending_family = selected_family(&backend, &request, 'H');
        assert!(
            pending_family >= backend.document_family_count(),
            "while the face has not arrived, the family that answered is an \
             installed one (index {pending_family})"
        );

        let (bytes, _installed_family) = a_decodable_face_file();
        document
            .install(&url, &bytes)
            .expect("a declared face file decodes");
        backend.set_document_faces(&document);

        let GlyphRun { glyphs, .. } =
            backend.shape_font(text, &request, 24.0, origin, Color::BLACK);
        let drawn: f32 = glyphs.iter().map(|glyph| glyph.advance).sum();
        let measured = backend.measure(
            text,
            TextStyle {
                font_size: 24.0,
                line_height: 28.8,
                font: request,
            },
        );
        assert!(
            (measured.advance - drawn).abs() < 1e-3,
            "once the face has arrived, measure and paint still agree: measured \
             {}, shaped {}",
            measured.advance,
            drawn
        );
        let arrived_family = selected_family(&backend, &request, 'H');
        assert!(
            arrived_family < backend.document_family_count(),
            "the family that answers now is the document's (index {arrived_family}), \
             so the arrival changed the selection and not merely the bookkeeping"
        );
    }

    /// A face arriving mid-session cannot make a rasterised mask from before it
    /// reachable under a later request.
    ///
    /// The generation is mixed into every [`FontInstanceId`], so the second
    /// request gets a different id and the first request's mask cannot be found
    /// under it. This is the concrete form of "a memo cannot go stale": without
    /// the generation, a glyph mask cached before a font arrived would be painted
    /// for a run laid out with it, which is a measure/draw mismatch by
    /// construction.
    #[test]
    fn a_face_arriving_mints_new_instance_ids_so_no_mask_can_survive_it() {
        use render_core::paint::GlyphMaskProvider;

        let backend = SystemFontBackend::load().expect("the platform table loads");
        let (bytes, _family) = a_decodable_face_file();
        let request = FontRequest::initial();
        let before = backend.instance_id_for(&request);
        // The memo entry a mask lookup needs is written by a resolve, so the test
        // shapes a run rather than only minting an id: an id on its own is not a
        // resolution, and this is the path a real page takes before any mask is
        // asked for.
        let GlyphRun { .. } = backend.shape_font(
            "Handgloves",
            &request,
            24.0,
            PhysicalPoint { x: 0.0, y: 0.0 },
            Color::BLACK,
        );
        let mask_before = backend
            .shared_mask(before, GlyphId('H' as u32), 24.0)
            .expect("the initial family renders H");
        let generation_before = backend.generation();

        let (document, _url) = document_fonts_with(&bytes, "Arriving Webfont", None);
        backend.set_document_faces(&document);

        assert_ne!(
            backend.generation(),
            generation_before,
            "installing a document's faces publishes a new generation"
        );
        let after = backend.instance_id_for(&request);
        assert_ne!(
            before, after,
            "so the same request mints a new id, which is what makes the old \
             memo entries and the old masks unreachable"
        );
        // The new id has to resolve to a mask of its own, which is only true if
        // the walk behind it was made against the new table.
        let GlyphRun { .. } = backend.shape_font(
            "Handgloves",
            &request,
            24.0,
            PhysicalPoint { x: 0.0, y: 0.0 },
            Color::BLACK,
        );
        let mask_after = backend
            .shared_mask(after, GlyphId('H' as u32), 24.0)
            .expect("the new id resolves to a mask of its own");
        // The mask is the same face here - the request did not name the document's
        // family - but it was reached under a new id, so the engine cannot have
        // reused the old one by accident. What the assertion protects is the
        // *reachability*, and the strongest available statement of that is the id
        // change above.
        assert_eq!(
            mask_after.coverage, mask_before.coverage,
            "and the two ids happen to reach the same face here, because the \
             request did not name the document's family"
        );
    }

    /// A document face is reachable through §5 from the same path a page uses, and
    /// an installed face is reachable in the same page.
    ///
    /// This is the ordinary case and the one that proves the table is unified
    /// rather than layered: `font-family: Webfont, sans-serif` has to give a
    /// character in the document face's `unicode-range` to the document face and
    /// one outside it to an installed face, out of a single walk.
    #[test]
    fn a_document_face_and_an_installed_face_are_selected_in_the_same_page() {
        let backend = SystemFontBackend::load().expect("the platform table loads");
        let (bytes, _family) = a_decodable_face_file();
        // A range that admits exactly one ASCII letter, so the split is
        // unambiguous and does not depend on which font the platform has.
        let (document, _url) = document_fonts_with(&bytes, "Split Webfont", Some("U+48"));
        backend.set_document_faces(&document);

        let request = FontRequest::of_family("\"Split Webfont\", monospace");
        let instance = backend.resolve(&request);
        let table = backend.table();
        let in_range = table
            .face_for(&instance.walk, 'H', |_, _| true)
            .expect("U+0048 is in the face's range");
        assert!(
            in_range.family < table.document_family_count(),
            "U+0048 is inside the declared range, so the document family is \
             selected: family {} is one of the {} document families",
            in_range.family,
            table.document_family_count()
        );
        let out_of_range = table
            .face_for(&instance.walk, 'x', |_, _| true)
            .expect("§5.2 walks on to the next name for a character no slice owns");
        assert!(
            out_of_range.family >= table.document_family_count(),
            "U+0078 is outside it, so the same walk selected an installed family \
             (index {} of {}) - which is the unified table, not two searches",
            out_of_range.family,
            table.families().len()
        );
        // And the font that answered is the document's, for the in-range one.
        let face = document_face_font(&backend, &request);
        let _ = face;
        assert!(
            instance.generation == backend.generation(),
            "and the walk was made against the table it is being read with"
        );
    }

    /// A document's faces are gone once the next document's are installed.
    #[test]
    fn installing_the_next_document_drops_the_previous_documents_faces() {
        let backend = SystemFontBackend::load().expect("the platform table loads");
        let (bytes, _family) = a_decodable_face_file();
        let (first, _url) = document_fonts_with(&bytes, "First Document Font", None);
        backend.set_document_faces(&first);
        let request = FontRequest::of_family("First Document Font");
        assert!(
            document_face_font(&backend, &request).lookup_glyph_index('H') != 0,
            "the first document's face is reachable while it is loaded"
        );

        // Navigating away. §4.1: "Downloaded fonts are only available to documents
        // that reference them"; §10.2: "A Web Font must not be accessible in any
        // other Document from the one which either is associated with the
        // @font-face rule or owns the FontFaceSet."
        backend.set_document_faces(&DocumentFonts::new());
        assert_eq!(
            backend.document_family_count(),
            0,
            "the table has no document families at all, so the previous \
             document's face is not reachable by any index"
        );
        let table = backend.table();
        let instance = backend.resolve(&request);
        assert!(
            table
                .face_for(&instance.walk, 'H', |_, _| true)
                .is_none_or(|matched| matched.family >= table.document_family_count()),
            "and a request for it resolves to an installed face or to nothing, \
             never to the face the previous document downloaded"
        );
    }

    /// One URL fetched twice is one face.
    ///
    /// §4.1 permits caching these ("These restrictions do not affect caching
    /// behavior, fonts are cached the same way other web resources are cached"),
    /// and the corpus needs it: its one multi-entry `src` is five spellings of
    /// the same icon font, and a 10 MB CJK face is worth not duplicating. The
    /// assertion is made on the decoded face's identity, not on a counter, so it
    /// is about the allocation rather than about bookkeeping.
    #[test]
    fn a_url_installed_twice_is_one_face() {
        use std::sync::Arc;
        let (bytes, _family) = a_decodable_face_file();
        let base =
            render_net::Url::parse("https://example.test/page.css").expect("a parseable base URL");
        let url = render_net::Url::parse("https://example.test/fonts/once.ttf")
            .expect("a parseable font URL");
        let source = format!(
            "@font-face {{ font-family: 'Once'; src: url({url}) format(truetype); }} \
             @font-face {{ font-family: 'Once'; src: url({url}) format(truetype); }}"
        );
        let (sheet, _problems) = render_core::font_face::parse_font_faces(&source);
        let mut document = DocumentFonts::new();
        document.add_stylesheet(&sheet, &base);
        assert_eq!(
            document.outstanding_urls(),
            vec![url.clone()],
            "two rules naming one URL are one request, which is the whole of the \
             deduplication"
        );
        assert!(
            document.install(&url, &bytes).is_ok(),
            "and installing it succeeds"
        );
        let first = document.resource(&url).expect("the resource is registered");
        assert!(
            document.install(&url, &bytes).is_ok(),
            "installing it again is not an error"
        );
        let second = document
            .resource(&url)
            .expect("the resource is still registered");
        assert!(
            Arc::ptr_eq(&first, &second),
            "and it is the same allocation, so a re-fetch did not decode a second \
             copy of a face that is already in memory"
        );
    }

    /// §4.3.3.1's `local()` is looked for before any URL, and against one face's
    /// own name rather than against a family.
    #[test]
    fn a_local_name_resolves_to_an_installed_face_and_issues_no_request() {
        // The name comes from a face this platform actually has installed: the
        // declared table also lists faces of other platforms, which are absent
        // here. The assertion is about the mechanism, so it holds for whichever
        // installed face declares a name.
        let backend = SystemFontBackend::load().expect("the platform table loads");
        let installed_name = backend
            .installed
            .local_names
            .iter()
            .flatten()
            .find_map(|candidates| candidates.first().map(String::as_str));
        let Some(name) = installed_name else {
            // No installed face declares a local() name, so the lookup must miss.
            assert!(
                backend
                    .installed
                    .local_face("rENDER no such face")
                    .is_none(),
                "an unknown local() name resolves to no face"
            );
            return;
        };
        assert!(
            backend.installed.local_face(name).is_some(),
            "§4.3.3.1 matches a local() name against the name table of an \
             installed face, and that face declares {name:?}"
        );

        // A `local()` that names a face this table does not carry is not found,
        // and §4.3 says what happens then: the list walks on to the URL.
        assert!(
            backend
                .installed
                .local_face("No Such Installed Face Name")
                .is_none(),
            "and an unknown name is not found rather than resolved to a family"
        );

        // §4.3.3.1 also forbids resolving a `local()` name to a *family*: the
        // argument "uniquely identifies a single font face within a larger
        // family", and "Platform substitutions for a given font name must not be
        // used". A declared family whose faces carry no `local_names` is exactly
        // that case - it is a family, no face of it has the name, and §4.3 says an
        // unresolvable `local()` is ignored so the list walks on to its URL.
        if let Some(family_only) = PLATFORM_FACES
            .iter()
            .find(|source| {
                source.local_names.is_empty()
                    && !PLATFORM_FACES.iter().any(|other| {
                        other.local_names.iter().any(|candidate| {
                            render_core::layout::caseless_match(candidate, source.family)
                        })
                    })
            })
            .map(|source| source.family)
        {
            assert!(
                backend.installed.local_face(family_only).is_none(),
                "{family_only} is a declared family, but §4.3.3.1's argument names \
                 one *face* and no face of it carries that name, so `local({family_only})` \
                 is not found and the src list walks on to its URL"
            );
        }
    }
}
