//! A revision-preserving HTML-to-pixels pipeline.
//!
//! Parsing and rendering are deliberately separate. Script bindings mutate the
//! [`Dom`] owned by [`Document`], then render that same tree at its new
//! revision; ordinary DOM updates never require reparsing the HTML source.

#![allow(clippy::too_many_lines)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use url::Url;

use crate::css::animation::{AnimationTimeline, sample_animations};
use crate::css::cascade::{
    CascadeInput, CascadeOrigin, media_query_list_is_supported, media_query_list_matches,
};
use crate::css::computed::{
    ComputationDiagnostic, ComputationLimits, ComputedStyle, PropertyRegistry,
    compute_document_styles_with_hints_from_root, compute_starting_styles,
    recompute_document_styles_with_hints_from_roots,
};
use crate::css::container::{ContainerContext, ContainerType, container_geometry_for_style};
use crate::css::length::{LengthContext, resolve_length_expr};
use crate::css::properties::{
    Display, DisplayInside, DisplayOutside, LengthPercentage, LengthUnit, Size, TypedPropertyValue,
};
use crate::css::selector::{ColorScheme, HoverDependencies, InteractionState, MatchContext};
use crate::css::stylesheet::{Declaration, StyleSheet, StyleSheetDiagnostic, parse_stylesheet};
use crate::css::transition::{
    TransitionEvent, TransitionState, sample_transitions_in_rendered_document,
};
use crate::dom::{Dom, DomRevision, ElementData, Namespace, Node, NodeId, NodeKind};
use crate::font_face::{FontFaceSheet, FontFaceSource, parse_font_faces};
use crate::html::{HtmlParseError, QuirksMode, parse_document_with_scripting, serialize_html_node};
use crate::image::inline_svg::used_size::{
    Discovery as SvgDiscovery, FixedSizeDiagnostics, RasterPlan,
};
use crate::image::inline_svg::{
    InlineSvgDiagnostic, InlineSvgDiscovery, discover_inline_svgs_with_colors_at_scale,
    svg_geometry,
};
use crate::image::{ImageLimits, ImageResources};
use crate::layout::{
    FormattingDiagnostic, FormattingLimits, FormattingTree, FragmentKind, ImageResourceProvider,
    LayoutDiagnostic, LayoutOptions, LayoutOutput, PhysicalPoint, PhysicalRect, TextMeasurer,
    build_formatting_tree_from_root, layout_formatting_tree_with_images_and_containers,
};
use crate::paint::{
    ClipFillRule, ClipPathResolver, ClipShape, Color, CpuRasterOutput, CpuRasterizer,
    DisplayListBuildOutput, DisplayListBuilderOptions, DisplayListDiagnostic, GlyphMaskProvider,
    NoRasterCancellation, PaintScene, RasterCancelled, RasterControl, RasterDiagnostic,
    RasterRequest, RetainedFrame, SystemPalette, TextShaper, build_display_list_with_nested_scroll,
};

/// The HTML user-agent style sheet.
///
/// Source: WHATWG HTML Standard, "Rendering" chapter
/// (<https://html.spec.whatwg.org/multipage/rendering.html>): §15.2 states
/// that "the CSS rules given in these subsections are ... expected to be used
/// as part of the user-agent level style sheet defaults for all documents that
/// contain HTML elements", and §15.3.1-§15.3.12 plus §15.5.4-§15.5.6 give the
/// per-element suggestions this sheet follows. Presentational *attribute*
/// mappings from the same chapter stay in [`presentational_hint_declarations`]
/// below, which cascades them per element at the same origin.
///
/// Longhands are intentional: shorthand expansion is a separate CSS feature.
///
/// Adaptations to this engine, each of which is a capability gap rather than a
/// preference:
///
/// * The spec writes logical properties (`margin-block`,
///   `padding-inline-start`, `inset-inline-start`, `border-inline-width`, ...).
///   The layout solver consumes physical longhands only, so every logical
///   property below is written out physically. This sheet is therefore
///   left-to-right; the block direction and RTL mirror need `direction` support
///   in the layout solver (render-layout) first.
/// * `font-weight`, `font-style` and `font-family` reach layout and paint through
///   the layout solver's `TextStyle` and the text fragment it is measured into,
///   so a heading renders at its own weight, emphasis at its own slant, and
///   `pre`/`code` in a monospace face. What is still missing is everything
///   `font-synthesis` and `@font-face` would add on top; see
///   `docs/visual_fidelity_gaps.md` S1.
/// * `small-caps`, `text-transform`, `letter-spacing`, `text-indent` and
///   `vertical-align` reach the computed style. `text-transform`,
///   `letter-spacing`, `text-indent` and `vertical-align` have consumers;
///   `small-caps` does not yet.
/// * `q` has no rule here on purpose: §15.3.4 styles it through
///   `q::before { content: open-quote }` and `q::after { content: close-quote }`,
///   and this engine does not generate content. Substituting a font change
///   would be a different specification, not a smaller one.
/// * Quirks-mode rules (§15.3.9 margin collapsing quirks, the `li` inside
///   `list-style-position` default, and the table font reset) are not applied;
///   this sheet is the no-quirks rendering.
/// * `dialog` uses physical `left`/`right` instead of the spec's logical
///   `inset-inline-*` pairs for the same reason as above.
const UA_STYLE_SHEET: &str = r#"
/* §15.3.1 Hidden elements. */
head, area, base, basefont, datalist, link, meta, noembed, noframes, param,
rp, script, style, template, title, track, [hidden] { display: none; }
input[type="hidden" i] { display: none; }

/* §15.3.2 The page. */
html, body { display: block; }
/* HTML video rendering fits the object inside its playback area by default. */
video { object-fit: contain; }
/* DOM §4.2.2.2 and HTML §15.3.1: a slot generates no box of its own; its flat
   tree children are the nodes assigned to it. */
slot { display: contents; }
body { margin-top: 8px; margin-right: 8px; margin-bottom: 8px; margin-left: 8px; }
/* HTML §3.2.6.2 and §15.3.1: the `dir` attribute's `ltr` and `rtl` states are
   presentational hints for `direction`. `dir=auto` needs the element's first
   strong character and is not mapped yet, and `unicode-bidi: isolate` is not
   implemented. */
[dir="ltr" i] { direction: ltr; }
[dir="rtl" i] { direction: rtl; }

/* §15.3.3 Flow content. The block margins of the elements with default
   margins are declared through `:where` for the reason given at
   [`QUIRKS_STYLE_SHEET`]: the quirks-mode margin-collapsing rules of §15.3.9
   are user-agent rules too, and a type selector would outrank them. */
html, body, address, article, aside, blockquote, center, details, dialog, div,
dd, dl, dt, fieldset, figcaption, figure, footer, form, header, hgroup, hr,
legend, listing, main, menu, nav, ol, p, plaintext, pre, search, section, ul,
xmp, h1, h2, h3, h4, h5, h6 { display: block; }
center { text-align: -webkit-center; }
:where(blockquote, listing, p, plaintext, pre, xmp) {
  margin-top: 1em; margin-bottom: 1em;
}
blockquote, figure { margin-left: 40px; margin-right: 40px; }
address { font-style: italic; }
listing, plaintext, pre, xmp { font-family: monospace; white-space: pre; }
dialog:not([open]) { display: none; }
dialog {
  position: absolute;
  left: 0; right: 0;
  padding: 1em;
  border: 1px solid;
  background-color: canvas;
  color: canvastext;
}

/* §15.3.4 Phrasing content. */
cite, dfn, em, i, var { font-style: italic; }
b, strong { font-weight: bolder; }
code, kbd, samp, tt { font-family: monospace; }
big { font-size: larger; }
small { font-size: smaller; }
sub { vertical-align: sub; }
sup { vertical-align: super; }
sub, sup { line-height: normal; font-size: smaller; }
ruby { display: ruby; }
rb { display: ruby-base; }
rtc { display: ruby-text-container; }
rt { display: ruby-text; }
a:link { color: #0000ee; text-decoration-line: underline; }
a:visited { color: #551a8b; text-decoration-line: underline; }
mark { background-color: yellow; color: black; }
abbr[title], acronym[title] {
  text-decoration-line: underline;
  text-decoration-style: dotted;
}
ins, u { text-decoration-line: underline; }
del, s, strike { text-decoration-line: line-through; }
nobr { white-space: nowrap; }

/* §15.3.6 Sections and headings. */
article, aside, hgroup, nav, section { display: block; }
h1, h2, h3, h4, h5, h6 { font-weight: bold; }
h1 { font-size: 2em; }
h2 { font-size: 1.5em; }
h3 { font-size: 1.17em; }
h4 { font-size: 1em; }
h5 { font-size: 0.83em; }
h6 { font-size: 0.67em; }
:where(h1) { margin-top: 0.67em; margin-bottom: 0.67em; }
:where(h2) { margin-top: 0.83em; margin-bottom: 0.83em; }
:where(h3) { margin-top: 1em; margin-bottom: 1em; }
:where(h4) { margin-top: 1.33em; margin-bottom: 1.33em; }
:where(h5) { margin-top: 1.67em; margin-bottom: 1.67em; }
:where(h6) { margin-top: 2.33em; margin-bottom: 2.33em; }

/* §15.3.7 Lists. */
dir, dd, dl, dt, menu, ol, ul { display: block; }
li { display: list-item; }
:where(dir, dl, menu, ol, ul) { margin-top: 1em; margin-bottom: 1em; }
:where(dl menu, dl ol, dl ul, ol ol, ol ul, ul menu, ul ol, ul ul) {
  margin-top: 0; margin-bottom: 0;
}
dd { margin-left: 40px; }
dir, menu, ol, ul { padding-left: 40px; }
ol { list-style-type: decimal; }
dir, menu, ul { list-style-type: disc; }
ul ul, ul menu, ol ul, ol menu, menu ul, menu menu {
  list-style-type: circle;
}
ul ul ul, ul ul menu, ul menu ul, ul menu menu,
ol ul ul, ol ul menu, ol menu ul, ol menu menu,
menu ul ul, menu ul menu, menu menu ul, menu menu menu {
  list-style-type: square;
}

/* §15.3.8 Tables. */
table { display: table; }
caption { display: table-caption; }
colgroup { display: table-column-group; }
col { display: table-column; }
thead { display: table-header-group; }
tbody { display: table-row-group; }
tfoot { display: table-footer-group; }
tr { display: table-row; }
td, th { display: table-cell; }
th { font-weight: bold; }
caption { text-align: center; }
/* The engine cascades presentational attributes at the user-agent origin with
   zero specificity (HTML5 §15.3) instead of the author origin the standard
   specifies (§15.2), so a UA rule only yields to `cellpadding`/`cellspacing`
   when it too has zero specificity. These two declarations therefore use
   `:where`; moving the hints to their specified origin removes the need. */
:where(td, th) { padding: 1px; }
:where(table) { box-sizing: border-box; border-spacing: 2px; }
/* §15.3.8, in the "presentational hints" block: a cell with a `nowrap`
   attribute does not wrap. Declared through `:where` so that the quirks-mode
   override in `presentational_hint_declarations` - which the specification
   says must override this rule, and which sits at the same zero specificity -
   wins on order. */
:where(td[nowrap], th[nowrap]) { white-space: nowrap; }

/* §15.3.10 Form controls.

   Chromium's html.css carries two rendering branches around
   `@supports blink-feature(AppearanceBase)`. Inside the modern branch,
   `-internal-auto-base(A, B)` selects the native `appearance: auto` arm
   (A) or the opt-in `appearance: base` arm (B). An unstyled control has
   `appearance: auto`, so the used boxes below are Chromium's A arm and
   HTML's current §15.3.10 rules: a 13.3333px Arial UI face with normal line
   height, content-box for text inputs and textareas, border-box for search
   inputs, buttons and selects, and the native field/button borders and
   padding. The B arm (transparent background, 0 padding, 1px currentColor
   border, border-box everywhere) belongs to authors who write
   `appearance: base`; this engine implements checkbox appearance but no base
   widget painting, so it does not mix those values into the UA defaults.

   Chromium paints `2px inset` on text fields and `2px outset` on buttons.
   The rasterizer paints solid borders only, so the same width and colour are
   declared solid rather than leaving UA controls with no border. `Field`,
   `FieldText`, `ButtonFace` and `ButtonText` are likewise spelled as their
   light-theme sRGB values because those system-colour keywords are not
   defined here. */
button, input, select, textarea {
  margin: 0;
  font-family: Arial;
  font-size: 13.3333px;
  font-weight: normal;
  font-style: normal;
  line-height: normal;
  letter-spacing: normal;
  word-spacing: normal;
  text-transform: none;
  text-indent: 0;
  text-shadow: none;
  color: #000000;
  display: inline-block;
  text-align: start;
}
/* A single-line input and a button centre their text vertically in the box
   (HTML §15.5). The value is the input's only child, so a centred flex box
   places it without changing any other content. */
input:not([type="hidden" i]) { display: inline-flex; align-items: center; }
/* Chromium's native text-field box: 1px 2px padding and a 2px border around
   a content-box width. The 169.33px content width is the 20-character default
   of Chromium/desktop (177.33px border box); without a width an empty field
   would collapse to its padding because this engine has no native editor.
   The height is one normal line box, which is what that editor contributes
   to an empty field. */
input {
  padding: 1px 2px;
  border: 2px solid #767676;
  background-color: #ffffff;
  box-sizing: content-box;
}
input:not([type="hidden" i], [type="submit" i], [type="reset" i],
         [type="button" i], [type="image" i], [type="file" i],
         [type="checkbox" i], [type="radio" i], [type="range" i],
         [type="color" i], [type="search" i]) {
  width: 169.33px;
  height: 1lh;
}
/* HTML §15.3.10 lists search, the button-ish inputs, color, checkbox and
   radio as border-box controls; the text field stays content-box. */
input:is([type="search" i], [type="submit" i], [type="reset" i],
         [type="button" i], [type="color" i], [type="checkbox" i],
         [type="radio" i]) {
  box-sizing: border-box;
}
/* Search is the one text-entry box Chromium sizes with border-box, so its
   content width is 8px smaller than the text field's at the same outer size. */
input[type="search" i] {
  width: 177.33px;
  height: calc(1lh + 6px);
}
/* File, image and range controls clear the text-field border and padding, as
   Chromium's `appearance: none` reset does. */
input[type="file" i], input[type="image" i], input[type="range" i] {
  padding: 0;
  border: 0;
  background-color: transparent;
}
/* The controls outside the text/button/textarea/select group get platform
   intrinsic sizes Chromium models in its theme, not in html.css. These are the
   desktop values for range and color; the file control keeps the engine's
   previous field width so it stays visible without a native file-chooser
   widget. */
input[type="range" i] { width: 129px; height: 16px; }
input[type="color" i] { width: 44px; height: 23px; }
input[type="file" i] { width: 180px; height: 1lh; }
/* Native checkbox and radio: a small bordered control, not a text field. */
input[type="checkbox" i], input[type="radio" i] {
  padding: 0;
  margin: 3px 3px 3px 4px;
  border: 1px solid #767676;
  background-color: #ffffff;
  width: 13px;
  height: 13px;
}
/* Only the checkbox native widget is implemented; appearance:none opts
   out and leaves the existing ordinary CSS box available to authors. */
input[type="checkbox" i] { appearance: auto; }
input[type="radio" i] { border-radius: 50%; }
/* Chromium's `input[type=button|submit|reset]` and `button` rule: border-box,
   1px 6px padding, a 2px ButtonBorder ring and ButtonFace fill. The flex
   display stands in for the native button's `-internal-align-content-block:
   center`, which this engine does not have. */
button, input:is([type="reset" i], [type="button" i], [type="submit" i]) {
  box-sizing: border-box;
  padding: 1px 6px;
  border: 2px solid #767676;
  background-color: #efefef;
  color: #000000;
  text-align: center;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  cursor: default;
}
/* Native textarea: content-box, 2px padding, 1px border, monospace face and
   pre-wrap. The intrinsic size comes from `rows`/`cols`, whose defaults are
   2 and 20; `1ch` is the monospace advance the effective-width algorithm
   calls the average character width, and `1lh` is the used line height. */
textarea {
  box-sizing: content-box;
  padding: 2px;
  border: 1px solid #767676;
  background-color: #ffffff;
  font-family: monospace;
  white-space: pre-wrap;
}
:where(textarea) {
  width: calc(20 * 1ch);
  height: calc(2 * 1lh);
}
/* Native drop-down select: border-box with a 1px border and the theme's
   internal 1px/4px text inset. */
select {
  box-sizing: border-box;
  padding: 1px 4px;
  border: 1px solid #767676;
  background-color: #ffffff;
  white-space: pre;
  border-radius: 0;
}

/* A frame's viewport clips its document: the nested document paints into the
   frame's content box, and content beyond it must not escape into the
   embedding page. The box itself is sized as a replaced element by the
   layout solver (HTML dimension attributes, or 300x150 by default). */
iframe { overflow: hidden; }

/* §15.3.11 The hr element. */
hr {
  color: gray;
  border-style: inset;
  border-width: 1px;
  margin-top: 0.5em; margin-bottom: 0.5em;
  margin-left: auto; margin-right: auto;
  overflow: hidden;
}

/* §15.3.12 The fieldset and legend elements. `ThreeDFace` is a system colour
   this engine does not define, so the system button face is spelled out. */
fieldset {
  border: 2px groove;
  border-color: #c0c0c0;
  padding-top: 0.35em; padding-bottom: 0.625em;
  padding-left: 0.75em; padding-right: 0.75em;
}
legend { padding-left: 2px; padding-right: 2px; }

/* §15.5.5 The details and summary elements. */
details > summary:first-of-type { display: list-item; }

/* Inline SVG (SVG 2 §3.2.1, §3.11 and §4.2).

   `width` and `height` on an `svg` element are presentation attributes for the
   CSS properties of the same name (SVG 2 §4.2), so the element is sized by its
   own geometry attributes rather than by its contents; the presentational-hint
   path below supplies them, falling back to the `viewBox` extent.

   `display: inline-block` is this engine's choice and not a quotation. The
   initial value of `display` is `inline`, and a character-level inline box has
   no geometry, so with the initial value every inline icon would have no box
   to paint into. `inline-block` is the closest value this engine has to the
   replaced element a browser treats an `svg` as, it is what
   `image::inline_svg` registers a raster against, and any author `display`
   overrides it.

   `overflow: hidden` is SVG 2 §3.11 verbatim: "In the User Agent style sheet,
   overflow is overridden for the 'svg' element when it is not the root element
   of a stand-alone document ... to be hidden by default." It is the clip that
   keeps a `foreignObject`'s HTML inside the icon's box.

   §3.2.1's never-rendered element types have no direct representation in the
   rendering tree whatever their `display` value. The list is also declared, as
   data, in `image::inline_svg::NEVER_RENDERED_SVG_ELEMENTS`, and a test there
   asserts that constant against the specification text, so this rule and that
   list cannot drift apart. Hiding them here is also what keeps a `<title>`'s
   text and a `<style>`'s CSS out of the page's text layout. The rule matches
   by local name, which is the case the SVG namespace uses. */
/* A zero-specificity default lets SVG presentation attributes win. */
:where(svg) { display: inline-block; overflow: hidden; }
clipPath, defs, desc, linearGradient, marker, mask, metadata, pattern,
radialGradient, script, style, title { display: none; }
"#;

/// The part of the user-agent sheet that depends on the document's scripting
/// mode.
///
/// §15.3.1's list of elements a user agent is expected to render with
/// `display: none` names `head`, `link`, `meta`, `script`, `style`, `template`,
/// `title` and the rest, and pointedly does **not** name `noscript`: whether
/// a `noscript` element's contents are the fallback a page serves to a user
/// without scripting, or inert text the parser never turned into elements, is
/// decided by the scripting mode (HTML 13.2.4.5, and the `noscript` rules at
/// 13.2.6.4.4 and 13.2.6.4.5).
///
/// So the rule is conditional, in the same way the parse is:
///
/// * **Scripting enabled.** The parser treats `noscript` contents as raw text,
///   so the element holds a single text node and nothing under it can load or
///   apply anything. The rule is still correct - a browser hides `noscript` -
///   and hiding it is what keeps that text out of the rendering.
/// * **Scripting disabled.** The contents are real markup, and the fallback is
///   the point: `<noscript><link rel=stylesheet href=fallback.css></noscript>`
///   must fetch and apply, and `<noscript><img src=a.png></noscript>` must
///   draw. Hiding the element would suppress exactly the content the page
///   intends this user to see.
const NOSCRIPT_HIDDEN_WHILE_SCRIPTING: &str = "noscript { display: none; }\n";

/// Whether a document's mode selects the quirks-mode rendering path.
///
/// This answers `Quirks` only, which is what the browser's own selector
/// context does (`render-browser`'s render worker tests
/// `document.quirks_mode() == QuirksMode::Quirks`). `LimitedQuirks` is
/// deliberately not included: the headless and browser paths must agree, and
/// changing which of the two modes counts is a decision about
/// limited-quirks-mode rules that the HTML standard specifies separately and
/// that neither path implements yet. See [`QUIRKS_STYLE_SHEET`] for what the
/// quirks path does apply.
const fn is_quirks_mode(mode: QuirksMode) -> bool {
    matches!(mode, QuirksMode::Quirks)
}

/// The part of the user-agent sheet that applies only to a quirks-mode
/// document.
///
/// **Citation.** Every rule below is quoted from the WHATWG HTML Living
/// Standard, "Rendering" chapter (<https://html.spec.whatwg.org/multipage/rendering.html>),
/// version of 25 September 2026, from the block each section gives under its
/// own "In quirks mode" heading. Each comment names the sub-item it is, so a
/// reviewer can check coverage against the document rather than against this
/// file's claims.
///
/// **What is *not* here, and why.** The standard's quirks-mode rules that are
/// not user-agent-sheet rules are the box-model changes in the original CSS 2
/// §9.2.1.1 list: unitless `line-height` is inherited as a number rather than
/// as a computed length, and percentage `height`/`margin`/`padding` are
/// treated as `auto` on table cells and on non-replaced inline boxes. Those are
/// solver behaviour in `render-layout`, not style-sheet rules, and they are
/// **not implemented** - see `docs/visual_fidelity_gaps.md`. They are also not
/// currently citable: CSS 2.1 has no quirks-mode section at all (§9.2.1.1
/// there is "Anonymous block boxes"), and the CSS 2 URLs now serve the CSS 2.1
/// text, so the list this comment describes could not be read from the
/// specification while writing it. An implementer must read the source
/// document first rather than take this paragraph as the rule.
///
/// The `list-style-position` rules of §15.3.7 are quoted in the specification
/// and are also **not implemented**, because `list-style-position` is not in
/// the property registry: a rule for a property nothing reads would be a
/// declaration of support the engine does not have.
///
/// §15.3.9 ("Margin collapsing quirks") is quoted in the specification as four
/// user-agent style sheet rules whose *conditions* are stated over the DOM -
/// "has no substantial previous siblings", "is blank" - so they are not
/// expressible as a selector. They are implemented in
/// [`quirks_margin_declarations`] instead, which is the same user-agent
/// origin and zero specificity the rules describe.
const QUIRKS_STYLE_SHEET: &str = r#"
/* §15.3.3 Flow content, "In quirks mode": a form's block-end margin. */
form { margin-bottom: 1em; }

/* §15.3.8 Tables, "In quirks mode": a table element's font, line height,
   white-space and text alignment all reset to their initial values, so they
   are inherited from no ancestor. All five have a consumer, and the three font
   properties are the ones `docs/visual_fidelity_gaps.md` S1 gave consumers. */
table {
  font-weight: initial;
  font-style: initial;
  font-size: initial;
  line-height: initial;
  white-space: initial;
  text-align: initial;
}

/* §15.3.10 Form controls, "In quirks mode": a text control's box is sized
   including its padding and border. */
input:not([type=image i]), textarea { box-sizing: border-box; }
"#;
fn ua_style_sheet(
    quirks_mode: QuirksMode,
    scripting_enabled: bool,
) -> std::borrow::Cow<'static, str> {
    let base = if scripting_enabled {
        std::borrow::Cow::Owned(format!("{UA_STYLE_SHEET}{NOSCRIPT_HIDDEN_WHILE_SCRIPTING}"))
    } else {
        std::borrow::Cow::Borrowed(UA_STYLE_SHEET)
    };
    if is_quirks_mode(quirks_mode) {
        std::borrow::Cow::Owned(format!("{base}{QUIRKS_STYLE_SHEET}"))
    } else {
        base
    }
}

/// HTML presentational attributes expressed as user-agent-origin CSS
/// declarations (HTML5 rendering §15.3). These let classic markup
/// (`bgcolor`, `width`, `align`, `cellpadding`, ...) style pages without a
/// stylesheet while remaining overridable by any author rule.
///
/// An `svg` element's `width`/`height` join them, for the same reason: SVG 2
/// §4.2 defines every presentation attribute by reference to its corresponding
/// CSS property, and an `svg` element's size comes from those two attributes
/// and its `viewBox` rather than from layout, which cannot measure foreign
/// content.
///
/// In a quirks-mode document this is also where §15.3.9's margin-collapsing
/// rules live, because their conditions are stated over the DOM rather than
/// over selectors.
fn presentational_hint_declarations(
    dom: &Dom,
    node: NodeId,
    quirks_mode: QuirksMode,
) -> Vec<Declaration> {
    fn declaration(name: &str, value: String) -> Declaration {
        Declaration {
            name: name.to_owned(),
            value,
            important: false,
        }
    }
    fn px_or_percent(raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.ends_with('%') {
            trimmed.to_owned()
        } else {
            let digits = trimmed
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<String>();
            format!("{digits}px")
        }
    }
    let Some(NodeKind::Element(element)) = dom.node(node).map(Node::kind) else {
        return Vec::new();
    };
    let attribute = |name: &str| {
        dom.attribute(node, name)
            .ok()
            .flatten()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let tag = element.local_name.as_str();
    let mut hints = Vec::new();

    // bgcolor: background painting on the classic set of elements.
    if matches!(
        tag,
        "body" | "table" | "thead" | "tbody" | "tfoot" | "tr" | "td" | "th" | "col" | "colgroup"
    ) && let Some(bgcolor) = attribute("bgcolor")
    {
        hints.push(declaration("background-color", bgcolor.to_owned()));
    }

    // width/height presentational sizes.
    if matches!(
        tag,
        "table" | "td" | "th" | "img" | "video" | "col" | "colgroup" | "iframe" | "object"
    ) && let Some(width) = attribute("width")
    {
        hints.push(declaration("width", px_or_percent(width)));
    }
    if matches!(
        tag,
        "table" | "td" | "th" | "img" | "video" | "iframe" | "object"
    ) && let Some(height) = attribute("height")
    {
        hints.push(declaration("height", px_or_percent(height)));
    }
    // HTML §15.5.17: `cols` and `rows` give a textarea's effective width and
    // height in character cells. They are not pixel dimensions, so they map to
    // `ch` (the zero advance the effective-width algorithm calls the average
    // character width) and `lh` (the used line height) instead of the pixel
    // path above.
    if tag == "textarea" {
        let positive_integer = |name: &str| {
            attribute(name)
                .and_then(|raw| raw.parse::<u32>().ok())
                .filter(|value| *value > 0)
        };
        if let Some(cols) = positive_integer("cols") {
            hints.push(declaration("width", format!("calc({cols} * 1ch)")));
        }
        if let Some(rows) = positive_integer("rows") {
            hints.push(declaration("height", format!("calc({rows} * 1lh)")));
        }
    }

    // align: text alignment for cell/block content, geometry for
    // table/images.
    if let Some(align) = attribute("align") {
        let align = align.to_ascii_lowercase();
        match tag {
            "table" => match align.as_str() {
                "center" => {
                    hints.push(declaration("margin-left", "auto".to_owned()));
                    hints.push(declaration("margin-right", "auto".to_owned()));
                }
                "left" => hints.push(declaration("float", "left".to_owned())),
                "right" => hints.push(declaration("float", "right".to_owned())),
                _ => {}
            },
            "img" | "video" | "object" | "embed" => match align.as_str() {
                "left" => hints.push(declaration("float", "left".to_owned())),
                "right" => hints.push(declaration("float", "right".to_owned())),
                "center" => {
                    hints.push(declaration("margin-left", "auto".to_owned()));
                    hints.push(declaration("margin-right", "auto".to_owned()));
                    hints.push(declaration("display", "block".to_owned()));
                }
                _ => {}
            },
            // HTML's legacy alignment for these containers affects
            // over-constrained descendant block margins as well as text.
            "div" | "td" | "th" | "tr" | "thead" | "tbody" | "tfoot" => {
                let keyword = match align.as_str() {
                    "left" => Some("-webkit-left"),
                    "right" => Some("-webkit-right"),
                    "center" | "middle" => Some("-webkit-center"),
                    "justify" => Some("justify"),
                    _ => None,
                };
                if let Some(keyword) = keyword {
                    hints.push(declaration("text-align", keyword.to_owned()));
                }
            }
            "caption" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "legend" | "col"
            | "colgroup" => {
                if matches!(align.as_str(), "left" | "right" | "center" | "justify") {
                    hints.push(declaration("text-align", align));
                }
            }
            _ => {}
        }
    }

    // valign: vertical alignment inside table parts.
    if matches!(
        tag,
        "tr" | "td" | "th" | "thead" | "tbody" | "tfoot" | "col" | "colgroup"
    ) && let Some(valign) = attribute("valign")
    {
        let valign = valign.to_ascii_lowercase();
        if matches!(valign.as_str(), "top" | "middle" | "bottom" | "baseline") {
            hints.push(declaration("vertical-align", valign));
        }
    }

    // cellpadding applies to the cells of a table; cells look up the
    // nearest ancestor table themselves.
    if matches!(tag, "td" | "th") {
        let mut ancestor = dom.parent(node);
        while let Some(current) = ancestor {
            if let Some(NodeKind::Element(parent)) = dom.node(current).map(Node::kind) {
                if parent.local_name.as_str() == "table" {
                    if let Some(cellpadding) = dom
                        .attribute(current, "cellpadding")
                        .ok()
                        .flatten()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        let digits = cellpadding
                            .chars()
                            .take_while(char::is_ascii_digit)
                            .collect::<String>();
                        hints.push(declaration("padding", format!("{digits}px")));
                    }
                    break;
                }
                if parent.local_name.as_str() == "table" {
                    break;
                }
            }
            ancestor = dom.parent(current);
        }
    }

    // cellspacing →border spacing; a positive border attr draws the grid.
    if tag == "table" {
        if let Some(cellspacing) = attribute("cellspacing") {
            hints.push(declaration("border-spacing", px_or_percent(cellspacing)));
        }
        if let Some(border) = attribute("border") {
            let digits = border
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u32>()
                .unwrap_or(0);
            if digits > 0 {
                hints.push(declaration("border-style", "outset".to_owned()));
                hints.push(declaration("border-width", format!("{digits}px")));
            }
        }
    }

    // hspace/vspace margins on replaced elements.
    if matches!(tag, "img" | "video" | "object" | "embed") {
        if let Some(hspace) = attribute("hspace") {
            let value = px_or_percent(hspace);
            hints.push(declaration("margin-left", value.clone()));
            hints.push(declaration("margin-right", value));
        }
        if let Some(vspace) = attribute("vspace") {
            let value = px_or_percent(vspace);
            hints.push(declaration("margin-top", value.clone()));
            hints.push(declaration("margin-bottom", value));
        }
    }

    // An `svg` element is sized by its own geometry attributes. The resolution
    // is shared with the rasteriser so the box and the pixels agree.
    if element.namespace == Namespace::Svg && element.local_name == "svg" {
        if let Some(display) = attribute("display") {
            hints.push(declaration("display", display.to_owned()));
        }
        let geometry = svg_geometry(element);
        if let Some(width) = geometry.used_width() {
            hints.push(declaration("width", format!("{width}px")));
        }
        if let Some(height) = geometry.used_height() {
            hints.push(declaration("height", format!("{height}px")));
        }
    }

    // §15.3.8 Tables, "In quirks mode": a cell with a `nowrap` attribute that
    // also has a `width` attribute whose value parses as a *length* takes a
    // `white-space: normal` hint, overriding the `td[nowrap]` rule above. The
    // specification requires the width to be a length, so a percentage width -
    // which is the case that actually breaks a nowrap cell - does not qualify.
    //
    // `nowrap` is a boolean attribute, so its presence is read through the
    // unfiltered accessor: the `attribute` closure above drops an empty value,
    // and a boolean attribute's value *is* empty.
    if is_quirks_mode(quirks_mode)
        && matches!(tag, "td" | "th")
        && dom.attribute(node, "nowrap").ok().flatten().is_some()
        && attribute("width").is_some_and(|width| !width.trim().ends_with('%'))
    {
        hints.push(declaration("white-space", "normal".to_owned()));
    }

    if is_quirks_mode(quirks_mode) {
        hints.extend(quirks_margin_declarations(dom, node, element));
    }
    hints
}

/// HTML 15 §15.3.9 "Margin collapsing quirks", implemented rule by rule.
///
/// The specification states four user-agent style sheet rules whose conditions
/// are over the DOM, so they are expressed here as user-agent-origin
/// declarations of zero specificity - the same cascade position the rules
/// describe. `margin-block-start` and `margin-block-end` are written as the
/// physical `margin-top` and `margin-bottom` for the reason given at the top
/// of this file: the sheet is left-to-right because the layout solver consumes
/// physical longhands only.
///
/// The specification's two definitions, quoted:
///
/// > A node is substantial if it is a text node that is not inter-element
/// > whitespace, or if it is an element node.
///
/// > A node is blank if it is an element that contains no substantial nodes.
///
/// The conditions are deliberately not `:first-child`, `:last-child` or
/// `:empty`. A comment node before the paragraph makes the element the first
/// *child* while it still has no substantial previous siblings, and `:empty`
/// counts comments, so both would zero margins the specification keeps.
fn quirks_margin_declarations(dom: &Dom, node: NodeId, element: &ElementData) -> Vec<Declaration> {
    fn zero(name: &str) -> Declaration {
        Declaration {
            name: name.to_owned(),
            value: "0px".to_owned(),
            important: false,
        }
    }
    /// §15.3.9: "The elements with default margins are the following elements:
    /// blockquote, dir, dl, h1, h2, h3, h4, h5, h6, listing, menu, ol, p,
    /// plaintext, pre, ul, xmp." Note that `figure` is *not* among them, even
    /// though this crate's user-agent sheet gives it a block margin.
    const ELEMENTS_WITH_DEFAULT_MARGINS: [&str; 16] = [
        "blockquote",
        "dir",
        "dl",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "listing",
        "menu",
        "ol",
        "p",
        "plaintext",
        "pre",
        "ul",
    ];

    if !ELEMENTS_WITH_DEFAULT_MARGINS.contains(&element.local_name.as_str()) {
        return Vec::new();
    }
    let Some(parent_id) = dom.parent(node) else {
        return Vec::new();
    };
    let Some(NodeKind::Element(parent)) = dom.node(parent_id).map(Node::kind) else {
        return Vec::new();
    };
    let in_body = parent.local_name == "body";
    let in_cell = matches!(parent.local_name.as_str(), "td" | "th");
    if !in_body && !in_cell {
        return Vec::new();
    }

    let children = dom.children(parent_id).unwrap_or_default();
    let Some(position) = children.iter().position(|child| *child == node) else {
        return Vec::new();
    };
    let no_substantial_previous = children[..position]
        .iter()
        .all(|child| !is_substantial(dom, *child));
    let no_substantial_following = children[position + 1..]
        .iter()
        .all(|child| !is_substantial(dom, *child));
    let blank = is_blank(dom, node);

    let mut hints = Vec::new();
    // "In quirks mode, any element with default margins that is the child of a
    //  body, td, or th element and has no substantial previous siblings ...
    //  'margin-block-start' property to zero."
    if no_substantial_previous {
        hints.push(zero("margin-top"));
    }
    // "... and is blank, is expected to have a user-agent level style sheet
    //  rule that sets its 'margin-block-end' property to zero also."
    if no_substantial_previous && blank {
        hints.push(zero("margin-bottom"));
    }
    // "In quirks mode, any element with default margins that is the child of a
    //  td or th element, has no substantial following siblings, and is blank,
    //  is expected to have ... 'margin-block-start' ... to zero."
    if in_cell && no_substantial_following && blank {
        hints.push(zero("margin-top"));
    }
    // "In quirks mode, any p element that is the child of a td or th element
    //  and has no substantial following siblings, is expected to have ...
    //  'margin-block-end' ... to zero." Note this one is not conditioned on
    //  being blank, and names `p` rather than the whole default-margin set.
    if in_cell && element.local_name == "p" && no_substantial_following {
        hints.push(zero("margin-bottom"));
    }
    hints
}

/// §15.3.9: "A node is substantial if it is a text node that is not
/// inter-element whitespace, or if it is an element node."
///
/// A text node holding only ASCII whitespace is inter-element whitespace here:
/// that is the case the definition exists to exclude, and it is why
/// `<body>\n<p>` still has a paragraph with no substantial previous sibling.
fn is_substantial(dom: &Dom, node: NodeId) -> bool {
    match dom.node(node).map(Node::kind) {
        Some(NodeKind::Element(_)) => true,
        Some(NodeKind::Text(data)) => !data
            .chars()
            .all(|character| character.is_ascii_whitespace()),
        _ => false,
    }
}

/// §15.3.9: "A node is blank if it is an element that contains no substantial
/// nodes." The element itself is not one of the nodes it contains, so this
/// walks descendants only.
fn is_blank(dom: &Dom, node: NodeId) -> bool {
    let mut stack = dom.children(node).unwrap_or_default().to_vec();
    while let Some(current) = stack.pop() {
        let Some(current_ref) = dom.node(current) else {
            continue;
        };
        if is_substantial(dom, current) {
            return false;
        }
        stack.extend(current_ref.children().iter().copied());
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentLimits {
    /// Bound the DOM walk performed solely to discover author style sources.
    pub max_style_discovery_nodes: usize,
    pub max_embedded_style_sheets: usize,
    pub max_embedded_style_bytes: usize,
    /// Bounds all `<style>` and stylesheet `<link>` slots discovered in DOM
    /// order, including currently ineligible slots.
    pub max_author_style_slots: usize,
    pub max_external_style_sheets: usize,
    pub max_external_style_url_bytes: usize,
}

impl Default for DocumentLimits {
    fn default() -> Self {
        Self {
            max_style_discovery_nodes: 1_000_000,
            max_embedded_style_sheets: 4_096,
            max_embedded_style_bytes: 16 * 1_024 * 1_024,
            max_author_style_slots: 8_192,
            max_external_style_sheets: 4_096,
            max_external_style_url_bytes: 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DocumentRenderOptions {
    pub document_limits: DocumentLimits,
    pub computation_limits: ComputationLimits,
    pub formatting_limits: FormattingLimits,
    pub layout: LayoutOptions,
    /// Document-space origin painted into the layout viewport. Layout itself
    /// always uses `layout.viewport`; this offset only affects compositing.
    pub scroll_offset: PhysicalPoint,
    /// Device pixel ratio used for rasterization. Layout, the display list,
    /// script geometry and hit testing stay in CSS pixels; the rasterizer
    /// receives a scaled copy of the list and a scaled paint origin. `1.0`
    /// keeps the historical CSS-pixel raster.
    pub device_scale: f32,
    /// How far into the CSS Animations timeline this frame samples, in seconds.
    /// `0.0` is the first frame; a caller with a clock passes the elapsed time.
    pub animation_time: f32,
    /// User preference for media queries and for elements supporting both
    /// light and dark schemes. Unstyled content uses the default light canvas.
    pub color_scheme: ColorScheme,
    pub display_list: DisplayListBuilderOptions,
    pub raster_background: Color,
    /// Preserve the augmented resource ID table for an embedder replaying the
    /// accepted display list. One-shot renders do not keep this extra table.
    pub retain_paint_images: bool,
    /// The document's scripting mode, as HTML 13.2.4.5 defines it.
    ///
    /// It is a property of the parse, not a rendering preference, so it must
    /// agree with the mode the DOM was built with: use
    /// [`Document::parse_with_scripting`] to parse as a user agent with
    /// scripting turned off and set this to `false` to match. The only
    /// user-agent rule that depends on it is `noscript { display: none }`
    /// (see [`NOSCRIPT_HIDDEN_WHILE_SCRIPTING`]), and the two modes disagree
    /// about real content - with scripting disabled a `noscript` subtree is
    /// the fallback markup the page is serving.
    ///
    /// The default is `true`, which is rENDER's mode: it has a script
    /// execution engine, so it is a scripting-enabled user agent, and
    /// `Document::parse` parses accordingly. Every existing caller therefore
    /// keeps today's behaviour without naming this field.
    pub scripting_enabled: bool,
}

impl Default for DocumentRenderOptions {
    fn default() -> Self {
        let display_list = DisplayListBuilderOptions::default();
        Self {
            document_limits: DocumentLimits::default(),
            computation_limits: ComputationLimits::default(),
            formatting_limits: FormattingLimits::default(),
            layout: LayoutOptions::default(),
            scroll_offset: PhysicalPoint::default(),
            device_scale: 1.0,
            animation_time: 0.0,
            color_scheme: ColorScheme::Light,
            raster_background: display_list.palette.canvas,
            display_list,
            scripting_enabled: true,
            retain_paint_images: false,
        }
    }
}

/// A sink for a document's `@font-face` rules, called after author
/// stylesheet discovery and before style computation or layout.
///
/// The hook exists because a webfont must be in the font table before the
/// first measurement: installing it after layout would make every line break
/// and box size wrong until the next frame. Implementations resolve and load
/// `src` resources, then publish the document's faces to the backend the
/// measurer and shaper read from.
///
/// CSS Fonts 4 §4.1 scopes the faces to the document that declares them, so an
/// implementation must replace the previous document's faces rather than
/// merging into a process-wide table.
pub trait FontFaceInstaller: Sync {
    fn install_font_faces(&self, sources: &[FontFaceSource]);
}

#[derive(Clone, Copy)]
pub struct DocumentBackends<'a> {
    pub text_measurer: &'a dyn TextMeasurer,
    pub text_shaper: &'a dyn TextShaper,
    pub glyph_masks: &'a dyn GlyphMaskProvider,
    /// Optional `@font-face` install hook. `None` keeps the reference pipelines
    /// font-free, which is what every unit test that does not name a webfont
    /// wants.
    pub font_face_installer: Option<&'a dyn FontFaceInstaller>,
}

impl std::fmt::Debug for DocumentBackends<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DocumentBackends { .. }")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentDiagnosticCode {
    ExternalStyleSheetUnsupported,
    ExternalStyleSheetUnresolved,
    InlineStyleUnsupported,
    MediaQueryUnsupported,
    NonCssStyleType,
    QuirksModeUnsupported,
    StyleDiscoveryNodeLimit,
    EmbeddedStyleLimit,
    EmbeddedStyleBytesLimit,
    AuthorStyleSlotLimit,
    ExternalStyleSheetLimit,
    ExternalStyleSheetUrlBytesLimit,
    FontFaceProblem,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentDiagnostic {
    pub node: Option<NodeId>,
    pub code: DocumentDiagnosticCode,
    pub message: String,
}

/// Why an author stylesheet slot is or is not applicable to the current
/// screen rendering environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorStyleEligibility {
    pub type_is_css: bool,
    pub media_matches: bool,
    /// False means some media query syntax could not yet be evaluated. Other
    /// valid entries in the comma-separated media list may still match.
    pub media_fully_supported: bool,
}

impl AuthorStyleEligibility {
    #[must_use]
    pub const fn is_eligible(self) -> bool {
        self.type_is_css && self.media_matches
    }
}

/// The source represented by an author style slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthorStyleSource {
    Embedded,
    External {
        href: String,
        /// URL resolved against the caller-supplied document base URL.
        resolved_url: Option<Url>,
    },
}

/// One `<style>` or `<link rel=stylesheet href>` in DOM tree order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorStyleSlot {
    pub owner: NodeId,
    /// The root of the node tree containing the slot: the document node, or
    /// the shadow root when the element lives in a shadow tree.
    pub tree_root: NodeId,
    pub source_order: usize,
    pub source: AuthorStyleSource,
    pub eligibility: AuthorStyleEligibility,
}

/// Revision-bound stylesheet discovery result. Callers can fetch eligible
/// external slots in parallel, then inject their parsed sheets by key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorStyleDiscovery {
    pub revision: DomRevision,
    pub slots: Vec<AuthorStyleSlot>,
    pub diagnostics: Vec<DocumentDiagnostic>,
}

/// Stable identity for fetched CSS. The URL is the resolved link request URL,
/// not the post-redirect response URL; redirect bookkeeping remains a caller
/// responsibility.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExternalStyleSheetKey {
    pub owner: NodeId,
    pub requested_url: Url,
}

impl ExternalStyleSheetKey {
    #[must_use]
    pub const fn new(owner: NodeId, requested_url: Url) -> Self {
        Self {
            owner,
            requested_url,
        }
    }
}

/// One fetched stylesheet, its parsed rules, its `@font-face` rules, and the
/// URL those rules resolve against.
#[derive(Clone, Debug)]
struct ExternalStyleSheetEntry {
    sheet: StyleSheet,
    font_faces: FontFaceSheet,
    /// CSS Fonts 4 §4.3.2: relative `src` URLs resolve against the stylesheet's
    /// own location. This is the post-redirect response URL when the loader
    /// knows it, because that is where the bytes actually came from.
    font_face_base: Url,
}

/// Parsed external stylesheets supplied by a network/document coordinator.
#[derive(Clone, Debug, Default)]
pub struct ExternalStyleSheets {
    entries: HashMap<ExternalStyleSheetKey, ExternalStyleSheetEntry>,
}

impl ExternalStyleSheets {
    pub fn insert(&mut self, key: ExternalStyleSheetKey, sheet: StyleSheet) -> Option<StyleSheet> {
        let font_face_base = key.requested_url.clone();
        self.entries
            .insert(
                key,
                ExternalStyleSheetEntry {
                    sheet,
                    font_faces: FontFaceSheet::default(),
                    font_face_base,
                },
            )
            .map(|entry| entry.sheet)
    }

    pub fn insert_css(&mut self, key: ExternalStyleSheetKey, source: &str) -> Option<StyleSheet> {
        let base_url = key.requested_url.clone();
        self.insert_css_with_base(key, base_url, source)
    }

    /// Inserts CSS parsed from `source`, recording the URL the sheet was
    /// actually served from so relative `@font-face` `src` URLs resolve against
    /// it rather than against the pre-redirect request URL.
    pub fn insert_css_with_base(
        &mut self,
        key: ExternalStyleSheetKey,
        font_face_base: Url,
        source: &str,
    ) -> Option<StyleSheet> {
        let sheet = parse_stylesheet(source);
        let (font_faces, _problems) = parse_font_faces(source);
        self.insert_parsed_with_base(key, sheet, font_faces, font_face_base)
    }

    /// Inserts an already-parsed sheet plus the `@font-face` rules parsed from
    /// the same source. The loader uses this to avoid parsing the CSS twice.
    pub fn insert_parsed_with_base(
        &mut self,
        key: ExternalStyleSheetKey,
        sheet: StyleSheet,
        font_faces: FontFaceSheet,
        font_face_base: Url,
    ) -> Option<StyleSheet> {
        self.entries
            .insert(
                key,
                ExternalStyleSheetEntry {
                    sheet,
                    font_faces,
                    font_face_base,
                },
            )
            .map(|entry| entry.sheet)
    }

    /// Copies a complete entry from `source` under `key`: the parsed rules,
    /// the `@font-face` rules, and the base URL they resolve against. A merge
    /// that copied only the [`StyleSheet`] would silently drop the document's
    /// webfonts on the frame that installs a fetched stylesheet.
    ///
    /// The entry is found by exact key first and by requested URL second, which
    /// is the same fallback [`Self::find_by_url`] provides for a link element
    /// that was replaced while its bytes were in flight.
    pub fn insert_cloned_from(&mut self, key: ExternalStyleSheetKey, source: &Self) -> bool {
        let found = source
            .entries
            .get(&key)
            .or_else(|| {
                source
                    .entries
                    .iter()
                    .find(|(candidate, _)| candidate.requested_url == key.requested_url)
                    .map(|(_, entry)| entry)
            })
            .cloned();
        match found {
            Some(entry) => {
                self.entries.insert(key, entry);
                true
            }
            None => false,
        }
    }

    #[must_use]
    pub fn get(&self, key: &ExternalStyleSheetKey) -> Option<&StyleSheet> {
        self.entries.get(key).map(|entry| &entry.sheet)
    }

    /// The `@font-face` rules of `key`'s sheet and the base its relative URLs
    /// resolve against, when the sheet was inserted with source-level
    /// information.
    #[must_use]
    pub fn font_faces(&self, key: &ExternalStyleSheetKey) -> Option<(&FontFaceSheet, &Url)> {
        self.entries
            .get(key)
            .map(|entry| (&entry.font_faces, &entry.font_face_base))
    }

    /// A sheet fetched for `url`, regardless of which `<link>` node owned the
    /// request. Dynamic pages routinely replace a link element with a new one
    /// carrying the same URL; the bytes are still valid for the new owner.
    #[must_use]
    pub fn find_by_url(&self, url: &Url) -> Option<&StyleSheet> {
        self.entries
            .iter()
            .find(|(key, _)| &key.requested_url == url)
            .map(|(_, entry)| &entry.sheet)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeStyleSheetDiagnostic {
    pub node: Option<NodeId>,
    pub diagnostic: StyleSheetDiagnostic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeComputationDiagnostic {
    pub node: NodeId,
    pub diagnostic: ComputationDiagnostic,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentRenderDiagnostics {
    pub document: Vec<DocumentDiagnostic>,
    pub style_sheets: Vec<NodeStyleSheetDiagnostic>,
    pub computed_styles: Vec<NodeComputationDiagnostic>,
    pub formatting: Vec<FormattingDiagnostic>,
    pub layout: Vec<LayoutDiagnostic>,
    pub display_list: Vec<DisplayListDiagnostic>,
    pub raster: Vec<RasterDiagnostic>,
    /// Inline `svg` elements that could not be rasterised or stored. The
    /// element then paints nothing, and this is where that is reported.
    pub inline_svg: Vec<InlineSvgDiagnostic>,
}

#[derive(Clone, Debug)]
pub struct Document {
    dom: Dom,
    html_errors: Vec<HtmlParseError>,
    quirks_mode: QuirksMode,
}

impl Document {
    /// Parse an HTML document once. Subsequent script-driven updates should use
    /// [`Self::dom_mut`] and render the resulting DOM revision directly.
    ///
    /// rENDER is a scripting-enabled user agent, so this parses as one. Use
    /// [`Self::parse_with_scripting`] for the scripting-disabled half, and
    /// pair it with
    /// [`DocumentRenderOptions::scripting_enabled`] set to the same value so
    /// the user-agent sheet agrees with the DOM.
    #[must_use]
    pub fn parse(html: &str) -> Self {
        Self::parse_with_scripting(html, true)
    }

    /// Parse an HTML document in an explicitly chosen scripting mode.
    ///
    /// With scripting disabled, a `noscript` element's contents are markup
    /// rather than raw text (13.2.4.5, 13.2.6.4.5 and 13.2.6.4.7), which is
    /// what makes the no-JS fallback a user agent without scripting receives
    /// real elements. Render it with `DocumentRenderOptions` whose
    /// `scripting_enabled` is `false`; see
    /// [`NOSCRIPT_HIDDEN_WHILE_SCRIPTING`].
    #[must_use]
    pub fn parse_with_scripting(html: &str, scripting_enabled: bool) -> Self {
        Self::from_parsed(parse_document_with_scripting(html, scripting_enabled))
    }

    /// Adopt a completed streaming parse without rebuilding its tree.
    #[must_use]
    pub fn from_parsed(parsed: crate::html::ParseOutput) -> Self {
        Self {
            dom: parsed.dom,
            html_errors: parsed.errors,
            quirks_mode: parsed.quirks_mode,
        }
    }

    #[must_use]
    pub const fn dom(&self) -> &Dom {
        &self.dom
    }

    pub const fn dom_mut(&mut self) -> &mut Dom {
        &mut self.dom
    }

    #[must_use]
    pub fn html_errors(&self) -> &[HtmlParseError] {
        &self.html_errors
    }

    #[must_use]
    pub const fn quirks_mode(&self) -> QuirksMode {
        self.quirks_mode
    }

    /// Execute style, layout, display-list construction, and CPU painting for
    /// the current DOM revision.
    #[must_use]
    pub fn render(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
    ) -> DocumentRenderOutput {
        let mut transitions = TransitionState::default();
        render_dom(
            &self.dom,
            self.dom.document(),
            self.quirks_mode,
            options,
            backends,
            RenderEnvironment {
                base_url: None,
                external: &ExternalStyleSheets::default(),
                images: None,
                interaction: &InteractionState::default(),
                frames: &FrameDocuments::new(),
                frame_depth: 0,
                element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
            },
            &mut transitions,
        )
    }

    #[must_use]
    pub fn render_with_images(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        images: &ImageResources,
    ) -> DocumentRenderOutput {
        let mut transitions = TransitionState::default();
        render_dom(
            &self.dom,
            self.dom.document(),
            self.quirks_mode,
            options,
            backends,
            RenderEnvironment {
                base_url: None,
                external: &ExternalStyleSheets::default(),
                images: Some(images),
                interaction: &InteractionState::default(),
                frames: &FrameDocuments::new(),
                frame_depth: 0,
                element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
            },
            &mut transitions,
        )
    }

    /// Render the page and every loaded nested browsing context it displays.
    ///
    /// This is the [`Page`](crate::page::Page) path: `frames` maps each iframe
    /// element to its child document root and base URL. The public
    /// [`Self::render`] keeps its old behaviour and paints no nested document,
    /// because a [`Document`] does not own the runtime state that records which
    /// child document a frame displays.
    #[must_use]
    pub(crate) fn render_with_images_and_frames(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        images: &ImageResources,
        frames: &FrameDocuments,
    ) -> DocumentRenderOutput {
        let mut transitions = TransitionState::default();
        render_dom(
            &self.dom,
            self.dom.document(),
            self.quirks_mode,
            options,
            backends,
            RenderEnvironment {
                base_url: None,
                external: &ExternalStyleSheets::default(),
                images: Some(images),
                interaction: &InteractionState::default(),
                frames,
                frame_depth: 0,
                element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
            },
            &mut transitions,
        )
    }

    /// Discovers embedded and external author stylesheet slots for the current
    /// DOM revision. This is a pure discovery step and performs no I/O.
    ///
    /// Discovery follows shadow-including tree order, so a `<style>` or
    /// stylesheet `<link>` inside a shadow root is reported with that shadow
    /// root as its [`AuthorStyleSlot::tree_root`].
    ///
    /// Media evaluation runs with no viewport, so a viewport-dependent media
    /// feature cannot match here. Use
    /// [`Self::discover_author_style_slots_with_context`] when the viewport is
    /// known, or [`Self::render_with_external_style_sheets`], which supplies it.
    #[must_use]
    pub fn discover_author_style_slots(
        &self,
        base_url: &Url,
        limits: DocumentLimits,
    ) -> AuthorStyleDiscovery {
        self.discover_author_style_slots_with_context(base_url, limits, &MatchContext::default())
    }

    /// [`Self::discover_author_style_slots`] with the media-evaluation
    /// environment supplied by the caller, so `@media (min-width: ...)` on a
    /// `media` attribute is answered against the real viewport instead of
    /// being treated as undecidable.
    #[must_use]
    pub fn discover_author_style_slots_with_context(
        &self,
        base_url: &Url,
        limits: DocumentLimits,
        context: &MatchContext,
    ) -> AuthorStyleDiscovery {
        discover_author_style_slots(
            &self.dom,
            self.dom.document(),
            Some(base_url),
            limits,
            context,
        )
    }

    /// Renders with parsed external stylesheets supplied by the caller. Slots
    /// are rediscovered for the current DOM revision and cascaded in DOM order.
    #[must_use]
    pub fn render_with_external_style_sheets(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        base_url: &Url,
        external: &ExternalStyleSheets,
    ) -> DocumentRenderOutput {
        let mut transitions = TransitionState::default();
        render_dom(
            &self.dom,
            self.dom.document(),
            self.quirks_mode,
            options,
            backends,
            RenderEnvironment {
                base_url: Some(base_url),
                external,
                images: None,
                interaction: &InteractionState::default(),
                frames: &FrameDocuments::new(),
                frame_depth: 0,
                element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
            },
            &mut transitions,
        )
    }

    #[must_use]
    pub fn render_with_external_style_sheets_and_images(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        base_url: &Url,
        external: &ExternalStyleSheets,
        images: &ImageResources,
    ) -> DocumentRenderOutput {
        self.render_with_interaction(
            options,
            backends,
            base_url,
            external,
            images,
            &InteractionState::default(),
        )
    }

    /// Renders with the host's current dynamic-pseudo-class state.
    ///
    /// `interaction` supplies `:hover`, `:active`, `:focus` (and its
    /// `-visible`/`-within` forms) and `:target`. The viewport, quirks mode,
    /// selection scope and pseudo-element stay owned by the render pipeline,
    /// so a frontend cannot accidentally override them.
    #[must_use]
    pub fn render_with_interaction(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        base_url: &Url,
        external: &ExternalStyleSheets,
        images: &ImageResources,
        interaction: &InteractionState,
    ) -> DocumentRenderOutput {
        let mut transitions = TransitionState::default();
        render_dom(
            &self.dom,
            self.dom.document(),
            self.quirks_mode,
            options,
            backends,
            RenderEnvironment {
                base_url: Some(base_url),
                external,
                images: Some(images),
                interaction,
                frames: &FrameDocuments::new(),
                frame_depth: 0,
                element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
            },
            &mut transitions,
        )
    }

    /// Renders with dynamic interaction and a document-scoped transition state.
    ///
    /// `transitions` must be the same value for every frame of one document:
    /// it holds the previous target values that let the sampler detect a
    /// change, plus the active transitions it is interpolating.
    #[must_use]
    #[allow(
        clippy::too_many_arguments,
        reason = "the transition-aware render needs the same environment as render_with_interaction plus its state"
    )]
    pub fn render_with_interaction_and_transitions(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        base_url: &Url,
        external: &ExternalStyleSheets,
        images: &ImageResources,
        interaction: &InteractionState,
        transitions: &mut TransitionState,
    ) -> DocumentRenderOutput {
        self.render_with_interaction_and_transitions_and_frames(
            options,
            backends,
            base_url,
            external,
            images,
            interaction,
            transitions,
            &FrameDocuments::new(),
        )
    }

    /// The full render environment with the loaded nested browsing contexts
    /// this document displays.
    ///
    /// `frames` is normally `JsRuntime::frame_documents()`. Each child root is
    /// laid out at its iframe's content-box size and rasterised into a separate
    /// surface; the parent list gains one image command per frame and no child
    /// nodes. Pass an empty map for a document that has no frames, which is
    /// exactly what [`Self::render_with_interaction_and_transitions`] does.
    #[must_use]
    #[allow(
        clippy::too_many_arguments,
        reason = "the frame-aware render needs the same environment as \
                  render_with_interaction_and_transitions plus the frame map"
    )]
    pub fn render_with_interaction_and_transitions_and_frames(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        base_url: &Url,
        external: &ExternalStyleSheets,
        images: &ImageResources,
        interaction: &InteractionState,
        transitions: &mut TransitionState,
        frames: &FrameDocuments,
    ) -> DocumentRenderOutput {
        self.render_with_nested_scroll(
            options,
            backends,
            base_url,
            external,
            images,
            interaction,
            transitions,
            frames,
            &render_js::ElementScrollOffsets::new(),
        )
    }

    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_nested_scroll(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        base_url: &Url,
        external: &ExternalStyleSheets,
        images: &ImageResources,
        interaction: &InteractionState,
        transitions: &mut TransitionState,
        frames: &FrameDocuments,
        element_scroll_offsets: &render_js::ElementScrollOffsets,
    ) -> DocumentRenderOutput {
        render_dom(
            &self.dom,
            self.dom.document(),
            self.quirks_mode,
            options,
            backends,
            RenderEnvironment {
                base_url: Some(base_url),
                external,
                images: Some(images),
                interaction,
                frames,
                frame_depth: 0,
                element_scroll_offsets,
            },
            transitions,
        )
    }

    /// Asynchronous host path: reuse only the committed frame's provably
    /// compatible direct paint, otherwise rerasterize with cancellation.
    ///
    /// # Errors
    /// Returns cancellation if the host supersedes this render.
    #[allow(clippy::too_many_arguments)]
    pub fn render_with_nested_scroll_retained(
        &self,
        options: DocumentRenderOptions,
        backends: DocumentBackends<'_>,
        base_url: &Url,
        external: &ExternalStyleSheets,
        images: &ImageResources,
        interaction: &InteractionState,
        transitions: &mut TransitionState,
        frames: &FrameDocuments,
        element_scroll_offsets: &render_js::ElementScrollOffsets,
        retained: Option<&RetainedFrame>,
        previous_layout: Option<&RetainedLayout>,
        retain_layout: bool,
        control: &dyn RasterControl,
    ) -> Result<DocumentRenderOutput, RasterCancelled> {
        render_dom_with_retained(
            &self.dom,
            self.dom.document(),
            self.quirks_mode,
            options,
            backends,
            RenderEnvironment {
                base_url: Some(base_url),
                external,
                images: Some(images),
                interaction,
                frames,
                frame_depth: 0,
                element_scroll_offsets,
            },
            transitions,
            retained,
            previous_layout,
            retain_layout,
            Some(control),
        )
    }

    /// Deterministic reference path suitable for conformance tests.
    #[must_use]
    pub fn render_reference(&self, options: DocumentRenderOptions) -> DocumentRenderOutput {
        self.render(
            options,
            DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
        )
    }

    /// Deterministic reference render with caller-supplied external CSS.
    #[must_use]
    pub fn render_reference_with_external_style_sheets(
        &self,
        options: DocumentRenderOptions,
        base_url: &Url,
        external: &ExternalStyleSheets,
    ) -> DocumentRenderOutput {
        self.render_with_external_style_sheets(
            options,
            DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
            base_url,
            external,
        )
    }
}

/// Wall-clock time one render spent in each pipeline stage, in microseconds.
///
/// The fields are measured independently: `style` is the whole cascade stage,
/// while `style_match`, `container_feedback`, `transitions` and `animations`
/// are the parts of it that are timed separately. A caller that only needs the
/// pipeline split can read `formatting`, `layout`, `display` and `raster`;
/// `total` covers the complete `render_dom` call and includes stage boundaries
/// that are not attributed to any field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStageTimings {
    pub ua_parse: u64,
    pub collect_sheets: u64,
    pub install_font_faces: u64,
    pub style: u64,
    pub style_match: u64,
    pub container_feedback: u64,
    /// Layout passes the container feedback loop ran. One means the first
    /// measured geometry already matched the context the cascade used; the
    /// loop stops rather than re-cascading.
    pub container_feedback_passes: u64,
    pub transitions: u64,
    pub animations: u64,
    pub inline_svg: u64,
    /// Count and pixel areas (legacy request versus actual decode) for the
    /// eligible actual-size raster path, excluding unchanged legacy rasters.
    pub inline_svg_used_size_icons: u64,
    pub inline_svg_legacy_pixels: u64,
    pub inline_svg_actual_pixels: u64,
    pub formatting: u64,
    pub layout: u64,
    /// Rendering the nested documents of `<iframe>` elements, which happens
    /// between the parent layout and the parent display list.
    pub nested_frames: u64,
    pub display: u64,
    pub raster: u64,
    /// Number of physical tiles touched by a proven retained raster update.
    pub retained_raster_tiles: Option<usize>,
    pub retained_layout: bool,
    pub retained_style_roots: Option<usize>,
    pub layout_reuse_check: u64,
    pub total: u64,
}

fn stage_micros(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[derive(Clone, Debug)]
pub struct DocumentRenderOutput {
    layout_cacheable: bool,
    cascade_proof: Option<RetainedCascadeProof>,
    pub revision: DomRevision,
    pub styles: BTreeMap<NodeId, ComputedStyle>,
    pub formatting: FormattingTree,
    pub layout: LayoutOutput,
    /// Effective, clamped document-space origin used for this raster.
    pub paint_viewport_origin: PhysicalPoint,
    pub display: DisplayListBuildOutput,
    /// Hand the embedder the immutable physical scene already used to
    /// rasterize this frame, instead of scaling/classifying it a second time.
    pub physical_paint_scene: Option<Arc<PaintScene>>,
    direct_damage_scene: Option<PaintScene>,
    /// Owned image table when rendering generated additional resources and
    /// the embedder requested retained replay. Otherwise the caller already
    /// owns the unchanged input table.
    pub augmented_paint_images: Option<ImageResources>,
    pub raster: CpuRasterOutput,
    pub diagnostics: DocumentRenderDiagnostics,
    /// Wall-clock split of the stages that produced this output.
    pub stage_timings: RenderStageTimings,
    /// Conservative invalidation summary derived from the exact parsed rules
    /// that participated in the cascade, including the UA stylesheet.
    pub hover_dependencies: HoverDependencies,
    /// `transitionend` events observed while this frame sampled the timeline.
    pub transition_events: Vec<TransitionEvent>,
    /// The nested documents displayed by direct-child `<iframe>` elements of
    /// this document, in frame tree order. Each child has its own styles,
    /// formatting tree, layout, display list and raster; the parent list paints
    /// its viewport as one surface image in the iframe's content box.
    pub frames: Vec<NestedFrameRender>,
}

impl DocumentRenderOutput {
    /// Reuse the already normalized direct-damage scene if its glyph table
    /// still satisfies the accepting host's epoch proof. The host otherwise
    /// builds a fresh direct scene using its existing validation path.
    pub fn take_direct_damage_scene(
        &mut self,
        accepted_glyph_epoch: Option<(u64, u64)>,
    ) -> Option<PaintScene> {
        self.direct_damage_scene.take().filter(|scene| {
            scene
                .glyph_epoch()
                .is_none_or(|epoch| Some(epoch) == accepted_glyph_epoch)
        })
    }
}

/// Bounded accepted style/layout snapshot for the native host. The caller
/// must supply only a same-document committed snapshot. Every subsequent
/// render re-cascades and rebuilds the formatting tree before reuse.
#[derive(Clone, Debug)]
pub struct RetainedLayout {
    cascade_proof: Option<RetainedCascadeProof>,
    options: DocumentRenderOptions,
    styles: BTreeMap<NodeId, ComputedStyle>,
    formatting: FormattingTree,
    layout: LayoutOutput,
}

#[derive(Clone, Debug)]
struct RetainedCascadeProof {
    root: NodeId,
    quirks_mode: QuirksMode,
    interaction: InteractionState,
    class_changes_local: bool,
    sheets: Vec<(NodeId, StyleSheet)>,
    // Some only for unchanged-DOM animation replay. Save original computed
    // styles just for elements whose keyframe values changed the last sample.
    animation_bases: Option<BTreeMap<NodeId, ComputedStyle>>,
}

#[derive(Clone, Copy)]
struct CascadeReuse<'a> {
    proof: &'a RetainedCascadeProof,
    options: DocumentRenderOptions,
    revision: crate::dom::DomRevision,
    styles: &'a BTreeMap<NodeId, ComputedStyle>,
}

impl CascadeReuse<'_> {
    fn attribute_delta_roots(
        &self,
        dom: &Dom,
        root: NodeId,
        quirks_mode: QuirksMode,
        options: DocumentRenderOptions,
        interaction: &InteractionState,
        sheets: &[(NodeId, StyleSheet)],
    ) -> Option<BTreeSet<NodeId>> {
        let proof = self.proof;
        if proof.animation_bases.is_some()
            || self.options != layout_cache_key(options)
            || proof.root != root
            || proof.quirks_mode != quirks_mode
            || proof.interaction != *interaction
            || proof.sheets != sheets
        {
            return None;
        }
        let batch = dom.mutations_since(self.revision).ok()?;
        let mut roots = BTreeSet::new();
        for record in batch.records {
            let crate::dom::MutationKind::Attribute { target, local_name } = record.kind else {
                return None;
            };
            if !(local_name == "style" || (local_name == "class" && proof.class_changes_local))
                || !self.styles.contains_key(&target)
            {
                return None;
            }
            roots.insert(target);
        }
        Some(roots)
    }

    fn animation_styles(
        &self,
        dom: &Dom,
        root: NodeId,
        quirks_mode: QuirksMode,
        options: DocumentRenderOptions,
        interaction: &InteractionState,
        sheets: &[(NodeId, StyleSheet)],
    ) -> Option<BTreeMap<NodeId, ComputedStyle>> {
        let proof = self.proof;
        let bases = proof.animation_bases.as_ref()?;
        if self.options != layout_cache_key(options)
            || proof.root != root
            || proof.quirks_mode != quirks_mode
            || proof.interaction != *interaction
            || proof.sheets != sheets
            || self.revision != dom.revision()
        {
            return None;
        }
        let mut styles = self.styles.clone();
        for (node, original) in bases {
            *styles.get_mut(node)? = original.clone();
        }
        Some(styles)
    }
}

/// Bounded snapshot for successive synchronous CSSOM style and geometry reads.
/// It carries the identical stylesheet and mutation proof used by retained
/// layout; failed proof checks fall back to the full shared cascade.
#[derive(Debug)]
pub struct RetainedCssomCascade {
    proof: RetainedCascadeProof,
    options: DocumentRenderOptions,
    revision: crate::dom::DomRevision,
    styles: BTreeMap<NodeId, ComputedStyle>,
}

impl RetainedCssomCascade {
    fn reuse(&self) -> CascadeReuse<'_> {
        CascadeReuse {
            proof: &self.proof,
            options: self.options,
            revision: self.revision,
            styles: &self.styles,
        }
    }
}

fn inline_delta_sheet_safe(sheet: &StyleSheet) -> bool {
    sheet.diagnostics.is_empty()
        && sheet.keyframes.is_empty()
        && sheet.rules.iter().all(|rule| {
            !rule.starting_style
                && !rule.selectors.references_style_attribute()
                && rule.scopes.iter().all(|scope| {
                    scope
                        .start
                        .iter()
                        .chain(scope.end.iter())
                        .all(|selectors| !selectors.references_style_attribute())
                })
        })
}

fn class_delta_sheet_safe(sheet: &StyleSheet) -> bool {
    sheet.rules.iter().all(|rule| {
        rule.selectors.class_change_stays_in_subtree()
            && rule.scopes.iter().all(|scope| {
                scope
                    .start
                    .iter()
                    .chain(scope.end.iter())
                    .all(|selectors| !selectors.references_class_attribute())
            })
    })
}

fn cascade_proof_bounded(sheets: &[(NodeId, StyleSheet)]) -> bool {
    sheets
        .iter()
        .map(|(_, sheet)| sheet.rules.len())
        .fold(0usize, usize::saturating_add)
        <= 2048
        && sheets
            .iter()
            .flat_map(|(_, sheet)| sheet.rules.iter())
            .flat_map(|rule| rule.declarations.iter())
            .map(|declaration| {
                declaration
                    .name
                    .len()
                    .saturating_add(declaration.value.len())
            })
            .fold(0usize, usize::saturating_add)
            <= 256 * 1024
}

fn animated_cascade_proof_bounded(sheets: &[(NodeId, StyleSheet)]) -> bool {
    let mut frames = 0_usize;
    let mut bytes = 0_usize;
    for (_, sheet) in sheets {
        for rule in &sheet.keyframes {
            frames = frames.saturating_add(rule.keyframes.len());
            bytes = bytes.saturating_add(rule.name.len());
            for frame in &rule.keyframes {
                for declaration in &frame.declarations {
                    bytes = bytes
                        .saturating_add(declaration.name.len())
                        .saturating_add(declaration.value.len());
                }
            }
        }
    }
    frames <= 256 && bytes <= 64 * 1024
}

fn layout_cache_key(mut options: DocumentRenderOptions) -> DocumentRenderOptions {
    // These inputs change paint sampling, not the layout contract; all
    // computed animated values are nevertheless compared after the cascade.
    options.animation_time = 0.0;
    options.display_list.palette.dark = options.color_scheme == ColorScheme::Dark;
    options.scroll_offset = PhysicalPoint::default();
    options
}

impl RetainedLayout {
    #[must_use]
    pub fn capture(
        output: &mut DocumentRenderOutput,
        options: DocumentRenderOptions,
    ) -> Option<Self> {
        if !output.layout_cacheable
            || output.styles.len() > 4096
            || output.formatting.iter().count() > 8192
            || output.layout.fragments.iter().count() > 8192
            || output
                .formatting
                .iter()
                .filter_map(|node| match &node.kind {
                    crate::layout::FormattingNodeKind::Text(text) => Some(text.len()),
                    _ => None,
                })
                .fold(0usize, usize::saturating_add)
                > 256 * 1024
            || output
                .layout
                .fragments
                .iter()
                .filter_map(|fragment| match &fragment.kind {
                    FragmentKind::Text(text) => Some(text.text.len()),
                    FragmentKind::Box(_) => None,
                })
                .fold(0usize, usize::saturating_add)
                > 256 * 1024
            || !output.formatting.diagnostics().is_empty()
            || !output.layout.diagnostics.is_empty()
        {
            return None;
        }
        Some(Self {
            cascade_proof: output.cascade_proof.take(),
            options: layout_cache_key(options),
            styles: output.styles.clone(),
            formatting: output.formatting.clone(),
            layout: output.layout.clone(),
        })
    }

    fn cascade_reuse(&self) -> Option<CascadeReuse<'_>> {
        Some(CascadeReuse {
            proof: self.cascade_proof.as_ref()?,
            options: self.options,
            revision: self.layout.fragments.dom_revision,
            styles: &self.styles,
        })
    }

    fn reuse(
        &self,
        dom: &Dom,
        options: DocumentRenderOptions,
        styles: &BTreeMap<NodeId, ComputedStyle>,
        formatting: &FormattingTree,
    ) -> Option<LayoutOutput> {
        if self.options != layout_cache_key(options)
            || styles.len() != self.styles.len()
            || !formatting.same_structure(&self.formatting)
            || !dom
                .mutations_since(self.layout.fragments.dom_revision)
                .is_ok_and(|batch| {
                    batch.records.iter().all(|record| {
                        matches!(&record.kind,
                    crate::dom::MutationKind::Attribute { local_name, .. } if matches!(local_name.as_str(), "style" | "class"))
                    })
                })
            || !styles.iter().all(|(node, style)| {
                self.styles
                    .get(node)
                    .is_some_and(|previous| style.equivalent_except_paint_properties(previous))
            })
        {
            return None;
        }
        let mut layout = self.layout.clone();
        layout.fragments.dom_revision = dom.revision();
        Some(layout)
    }
}

/// One nested browsing context's rendered viewport inside an iframe box.
#[derive(Clone, Debug)]
pub struct NestedFrameRender {
    /// The `<iframe>` element in the embedding document that displays this
    /// document.
    pub frame: NodeId,
    /// The child document root. It lives in the same DOM arena as the
    /// embedding document; node ids are never copied.
    pub document: NodeId,
    /// The iframe's content box in the embedding document's coordinate space.
    pub content_rect: PhysicalRect,
    /// The child document's complete render output. Its layout viewport is the
    /// content box size, so child coordinates begin at the content box origin.
    pub output: Box<DocumentRenderOutput>,
}

/// The loaded nested contexts a render should paint: iframe element ->
/// (child document root, the child document's base URL).
///
/// Both roots live in the same [`Dom`] arena. An embedding that renders a
/// clone of the document must copy this map into the worker alongside it; node
/// ids stay valid because [`Dom::clone`] preserves the arena layout.
pub type FrameDocuments = BTreeMap<NodeId, (NodeId, Url)>;

#[derive(Clone, Copy)]
struct RenderEnvironment<'a> {
    base_url: Option<&'a Url>,
    external: &'a ExternalStyleSheets,
    images: Option<&'a ImageResources>,
    interaction: &'a InteractionState,
    /// Loaded iframe documents, keyed by the embedding iframe element.
    frames: &'a FrameDocuments,
    element_scroll_offsets: &'a render_js::ElementScrollOffsets,
    /// How many nested browsing contexts enclose the document being rendered.
    /// Bounded so a pathological frame tree cannot exhaust the Rust stack.
    frame_depth: usize,
}

/// The deepest iframe nesting this renderer paints. A frame at the limit still
/// paints its box and background, but its nested document is not rendered; the
/// frame is explicit in [`NestedFrameRender`] only while it is within the
/// limit.
const MAX_FRAME_DEPTH: usize = 8;

/// Prints the fragment tree with each box's source element, rect and the
/// computed `position`/`z-index` that decide its paint layer
/// (`RENDER_DEBUG_FRAGMENT=1`). It answers whether an element has no box, or a
/// box in the wrong place, or a box hidden under a later-painted overlay.
fn dump_fragment_tree(
    dom: &Dom,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    fragments: &crate::layout::FragmentTree,
) {
    fn walk(
        dom: &Dom,
        styles: &BTreeMap<NodeId, ComputedStyle>,
        fragments: &crate::layout::FragmentTree,
        id: crate::layout::FragmentId,
        depth: usize,
        printed: &mut usize,
    ) {
        if *printed >= 200 {
            return;
        }
        let Some(fragment) = fragments.get(id) else {
            return;
        };
        *printed += 1;
        let source = fragment.source.map_or_else(String::new, |node| {
            let tag = dom
                .node(node)
                .map(|node| match node.kind() {
                    crate::dom::NodeKind::Element(element) => element.local_name.clone(),
                    _ => "#text".to_owned(),
                })
                .unwrap_or_default();
            let id = dom.attribute(node, "id").ok().flatten().unwrap_or_default();
            let class = dom
                .attribute(node, "class")
                .ok()
                .flatten()
                .unwrap_or_default();
            format!("<{tag} id={id} class={class}>")
        });
        let style = fragment.source.and_then(|node| styles.get(&node));
        let property = |name: &str| {
            style
                .and_then(|style| style.get(name))
                .map(|value| value.css_text().to_owned())
                .unwrap_or_default()
        };
        eprintln!(
            "{:indent$}frag {} {} rect={:?} position={} z={} display={} children={}",
            "",
            id.as_u32(),
            source,
            fragment.rect,
            property("position"),
            property("z-index"),
            property("display"),
            fragment.children.len(),
            indent = depth * 2
        );
        for child in &fragment.children {
            walk(dom, styles, fragments, *child, depth + 1, printed);
        }
    }
    let mut printed = 0usize;
    walk(dom, styles, fragments, fragments.root(), 0, &mut printed);
}

/// Whether any stylesheet in `sources` has a rule gated by `@container`, or a
/// declaration that uses a container-relative unit.
///
/// Both features need geometry that only layout can produce. The feedback pass
/// costs an extra layout, so it only runs when a container condition or a
/// `cq*` unit could change the result. A page with `@container` but no
/// matching block, or a mention inside a comment-like string, is merely
/// charged one extra pass; missing a real use would be incorrect.
fn sheets_use_container_features(sources: &[CascadeInput<'_>], dom: &Dom) -> bool {
    let uses_in_sheet = |sheet: &StyleSheet| {
        sheet.rules.iter().any(|rule| {
            !rule.container.is_empty()
                || rule
                    .declarations
                    .iter()
                    .any(|declaration| text_mentions_container_unit(&declaration.value))
        }) || sheet.keyframes.iter().any(|keyframes| {
            keyframes.keyframes.iter().any(|frame| {
                frame
                    .declarations
                    .iter()
                    .any(|declaration| text_mentions_container_unit(&declaration.value))
            })
        })
    };
    sources.iter().any(|source| uses_in_sheet(source.sheet))
        || dom
            .nodes()
            // An inline `style` attribute is not part of any stylesheet the
            // cascade inputs carry, but it can use a `cq*` unit just as well.
            .any(|(node, _)| {
                matches!(dom.node(node).map(Node::kind), Some(NodeKind::Element(_)))
                    && dom
                        .attribute(node, "style")
                        .ok()
                        .flatten()
                        .is_some_and(text_mentions_container_unit)
            })
}

/// Whether `text` contains a `<length>` with one of the container-relative
/// units of CSS Containment 3 §5.1.
///
/// The token is matched only where a dimension can start (after a digit or a
/// decimal point) and only when its final character is not another identifier
/// character. That keeps `--cqw-theme` or the letters inside a URL from
/// forcing an extra layout while still finding the unit in `calc(50cqw + 1px)`
/// and `-10CQMAX`.
fn text_mentions_container_unit(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax"]
        .into_iter()
        .any(|unit| {
            let mut searched = 0;
            while let Some(offset) = lower[searched..].find(unit) {
                let start = searched + offset;
                let end = start + unit.len();
                let before = lower[..start].chars().next_back();
                let after = lower[end..].chars().next();
                let starts_dimension = before.is_some_and(|c| c.is_ascii_digit() || c == '.');
                let continues_identifier =
                    after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if starts_dimension && !continues_identifier {
                    return true;
                }
                searched = end;
            }
            false
        })
}

/// Measure every `container-type` element from the layout that just ran.
///
/// The content box is what CSS Containment 3 §4 queries: padding and borders
/// are not part of the size a query sees. Only the first fragment of a split
/// box is recorded; a fragmented container is not a case this layout creates
/// yet, and choosing one fragment is at least deterministic.
/// The root font size before any stylesheet has been applied. `rem` in a
/// container query resolves against the real root once the first layout runs;
/// this seed only avoids an extra document-wide pass when the page keeps the
/// initial size, which is the common case.
const INITIAL_ROOT_FONT_SIZE: f32 = 16.0;

/// Query containers whose measured geometry changed between two layout passes.
///
/// `None` means the change is document-wide (the viewport or the root font
/// size moved), so every element may need a new cascade. Otherwise the
/// returned roots are the containers whose size, names, type or font changed;
/// only their subtrees can see a different `@container` result or `cq*` unit,
/// and the caller re-cascades just those.
fn changed_container_roots(
    previous: &ContainerContext,
    measured: &ContainerContext,
) -> Option<BTreeSet<NodeId>> {
    if previous.viewport_width.to_bits() != measured.viewport_width.to_bits()
        || previous.viewport_height.to_bits() != measured.viewport_height.to_bits()
        || previous.root_font_size.to_bits() != measured.root_font_size.to_bits()
    {
        return None;
    }
    let mut changed = BTreeSet::new();
    for (node, geometry) in &measured.containers {
        if previous.containers.get(node) != Some(geometry) {
            changed.insert(*node);
        }
    }
    for node in previous.containers.keys() {
        if !measured.containers.contains_key(node) {
            changed.insert(*node);
        }
    }
    Some(changed)
}

fn build_container_context(
    dom: &Dom,
    root: NodeId,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    layout: &LayoutOutput,
) -> ContainerContext {
    let mut containers = BTreeMap::new();
    for fragment in layout.fragments.iter() {
        let Some(source) = fragment.source else {
            continue;
        };
        let FragmentKind::Box(geometry) = &fragment.kind else {
            continue;
        };
        if containers.contains_key(&source) {
            continue;
        }
        let Some(style) = styles.get(&source) else {
            continue;
        };
        let width = geometry.content_rect.size.width;
        let height = geometry.content_rect.size.height;
        if !width.is_finite() || !height.is_finite() || width < 0.0 || height < 0.0 {
            continue;
        }
        if let Some(container) = container_geometry_for_style(style, width, height) {
            containers.insert(source, container);
        }
    }
    ContainerContext {
        containers,
        viewport_width: layout.fragments.viewport.width,
        viewport_height: layout.fragments.viewport.height,
        root_font_size: root_font_size(dom, root, styles),
    }
}

/// The root element's used font size, which is the `rem` base for a container
/// query's lengths.
// A computed font size is a small finite length; the f32 style pipeline stores
// it in f32 deliberately, so the narrow cast is the representation boundary.
#[allow(clippy::cast_possible_truncation)]
fn root_font_size(dom: &Dom, root: NodeId, styles: &BTreeMap<NodeId, ComputedStyle>) -> f32 {
    let root = dom.children(root).and_then(|children| {
        children
            .iter()
            .copied()
            .find(|node| matches!(dom.node(*node).map(Node::kind), Some(NodeKind::Element(_))))
    });
    root.and_then(|node| styles.get(&node))
        .and_then(|style| style.get("font-size"))
        .and_then(|value| resolve_length_expr(value.css_text(), &LengthContext::default()).ok())
        .map_or(16.0, |value| value as f32)
}

/// The elements that have a box in this style change event.
///
/// `display: none` removes an element and its whole subtree from this set, and
/// so does an ancestor that is display none. The walk follows the flat tree,
/// exactly as style computation and inheritance do, so a slot's assigned nodes
/// are rendered where the slot is and a shadow tree's elements are reached
/// through its host.
///
/// CSS Transitions 2 §3.3 uses "was not rendered during the previous style
/// change event" as the condition without a before-change style; keeping the
/// set explicit is what makes the difference between a first render, a DOM
/// insertion and `display: none` to rendered observable to the sampler.
fn rendered_elements(
    dom: &Dom,
    root: NodeId,
    styles: &BTreeMap<NodeId, ComputedStyle>,
) -> BTreeSet<NodeId> {
    let mut rendered = BTreeSet::new();
    let mut stack = vec![(root, true)];
    while let Some((node, parent_rendered)) = stack.pop() {
        let is_element = matches!(dom.node(node).map(Node::kind), Some(NodeKind::Element(_)));
        let display_none = styles.get(&node).is_some_and(|style| {
            style
                .get("display")
                .is_some_and(|value| value.css_text().trim().eq_ignore_ascii_case("none"))
        });
        let node_rendered = parent_rendered && !display_none;
        if is_element && node_rendered {
            rendered.insert(node);
        }
        for child in dom.flat_children(node) {
            stack.push((child, node_rendered));
        }
    }
    rendered
}

struct PreparedLayout {
    layout_cacheable: bool,
    cascade_cacheable: bool,
    animation_bases: Option<BTreeMap<NodeId, ComputedStyle>>,
    ua_sheet: StyleSheet,
    collected: CollectedStyleSheets,
    styles: BTreeMap<NodeId, ComputedStyle>,
    formatting: FormattingTree,
    layout: LayoutOutput,
    inline_images: Option<ImageResources>,
    inline_svg_diagnostics: Vec<InlineSvgDiagnostic>,
    match_context: MatchContext,
    hover_dependencies: HoverDependencies,
    transition_events: Vec<TransitionEvent>,
    stages: RenderStageTimings,
}

#[allow(
    clippy::too_many_arguments,
    reason = "the style-only proof needs the exact cascade context"
)]
fn capture_cssom_cascade(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    interaction: &InteractionState,
    cacheable: bool,
    ua_sheet: &StyleSheet,
    collected: &CollectedStyleSheets,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    transitions: &TransitionState,
) -> Option<RetainedCssomCascade> {
    if !cacheable || transitions.has_active() || styles.len() > 4096 {
        return None;
    }
    let proof = RetainedCascadeProof {
        root,
        quirks_mode,
        interaction: interaction.clone(),
        class_changes_local: class_delta_sheet_safe(ua_sheet)
            && collected
                .sheets
                .iter()
                .all(|(_, sheet)| class_delta_sheet_safe(sheet)),
        sheets: collected.sheets.clone(),
        animation_bases: None,
    };
    Some(RetainedCssomCascade {
        proof,
        options: layout_cache_key(options),
        revision: dom.revision(),
        styles: styles.clone(),
    })
}

struct PreparedCascade {
    uses_containers: bool,
    cascade_cacheable: bool,
    animation_bases: Option<BTreeMap<NodeId, ComputedStyle>>,
    ua_sheet: StyleSheet,
    collected: CollectedStyleSheets,
    styles: BTreeMap<NodeId, ComputedStyle>,
    match_context: MatchContext,
    hover_dependencies: HoverDependencies,
    transition_events: Vec<TransitionEvent>,
    stages: RenderStageTimings,
}

/// The shared cascade, including any layout feedback required by container
/// queries. A CSSOM style read does not need the final formatting tree,
/// intrinsic-image realization, element metrics or viewport projection.
#[allow(
    clippy::too_many_arguments,
    reason = "the cascade needs the same stylesheet, viewport and interaction context as painting"
)]
fn prepare_cascade(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    environment: RenderEnvironment<'_>,
    transitions: &mut TransitionState,
    previous_cascade: Option<CascadeReuse<'_>>,
    retain_style: bool,
    retain_animation_bases: bool,
) -> PreparedCascade {
    let stage_timing = std::env::var_os("RENDER_STAGE_TIMING").is_some();
    let mut stages = RenderStageTimings::default();
    let mut stage_mark = std::time::Instant::now();
    let stage_elapsed = |name: &str, mark: &mut std::time::Instant| {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(*mark);
        if stage_timing {
            eprintln!("stage {name}: {elapsed:?}");
        }
        *mark = now;
        elapsed
    };
    let ua_sheet = parse_stylesheet(&ua_style_sheet(quirks_mode, options.scripting_enabled));
    stages.ua_parse = stage_micros(stage_elapsed("ua-parse", &mut stage_mark));
    // The same environment answers a stylesheet's `media` attribute, the
    // `@media` rules inside it, and selector matching, so the three cannot
    // disagree about which rules apply at this viewport or in this document
    // mode.
    //
    // `quirks_mode` is not decorative: the selector engine reads it for the
    // quirks-mode case-insensitive `id` and `class` matching of Selectors 4
    // §4.3 ("in quirks mode, class and ID selectors match ASCII
    // case-insensitively"), and the user-agent sheet below is built
    // differently for a quirks document.
    let mut match_context = MatchContext {
        viewport_width: Some(options.layout.viewport.width),
        viewport_height: Some(options.layout.viewport.height),
        resolution: Some(options.device_scale),
        quirks_mode: is_quirks_mode(quirks_mode),
        prefers_color_scheme: options.color_scheme,
        focused: environment.interaction.focused,
        focus_visible: environment.interaction.focus_visible,
        target: environment.interaction.target,
        hovered: environment.interaction.hovered.clone(),
        active: environment.interaction.active.clone(),
        ..MatchContext::default()
    };
    let collected = collect_author_style_sheets(
        dom,
        root,
        environment.base_url,
        environment.external,
        options.document_limits,
        &match_context,
    );
    stages.collect_sheets = stage_micros(stage_elapsed("collect-sheets", &mut stage_mark));
    // CSS Fonts 4 §5.2: a document face must be in the matcher's table before
    // the first measurement. The installer runs here, after discovery and
    // before any layout pass, so measured advances and painted glyphs both see
    // the same face.
    if let Some(installer) = backends.font_face_installer {
        installer.install_font_faces(&collected.font_faces);
    }
    stages.install_font_faces = stage_micros(stage_elapsed("install-font-faces", &mut stage_mark));
    let mut cascade_inputs = Vec::with_capacity(collected.sheets.len().saturating_add(1));
    cascade_inputs.push(CascadeInput {
        sheet: &ua_sheet,
        origin: CascadeOrigin::UserAgent,
    });
    cascade_inputs.extend(collected.sheets.iter().map(|(_, sheet)| CascadeInput {
        sheet,
        origin: CascadeOrigin::Author,
    }));

    let mut hover_dependencies = HoverDependencies::default();
    // A failed, limited or otherwise uncertain discovery/parse is not a proof
    // that no active-sensitive inputs exist. Keep only the new active fast
    // path conservative; the existing hover summary is unchanged.
    if !collected.diagnostics.is_empty() {
        hover_dependencies.require_active_render();
    }
    for input in &cascade_inputs {
        if !input.sheet.diagnostics.is_empty() {
            hover_dependencies.require_active_render();
        }
        let shadow = input.sheet.tree_root.is_some_and(|tree| tree != root);
        for rule in &input.sheet.rules {
            hover_dependencies.include(&rule.selectors, shadow || !rule.scopes.is_empty());
            for scope in &rule.scopes {
                for selectors in scope.start.iter().chain(scope.end.iter()) {
                    hover_dependencies.include(selectors, true);
                }
            }
        }
    }

    // CSS Transitions 2 §3.3: only elements that did not have a before-change
    // style need a starting style, and computing one is a second cascade. The
    // candidates are the elements the previous style change event did not
    // render; the rendered set for *this* event is only known after the
    // cascade, so a candidate that is still `display: none` costs a style
    // computation but no transition.
    let starting_candidates: BTreeSet<NodeId> = if cascade_inputs
        .iter()
        .any(|input| input.sheet.rules.iter().any(|rule| rule.starting_style))
    {
        dom.nodes()
            .filter(|(node, _)| {
                matches!(dom.node(*node).map(Node::kind), Some(NodeKind::Element(_)))
                    && !transitions.rendered().contains(node)
            })
            .map(|(node, _)| node)
            .collect()
    } else {
        BTreeSet::new()
    };

    let cascade_match_started = std::time::Instant::now();
    let property_registry = PropertyRegistry::standard_baseline();
    let uses_containers = sheets_use_container_features(&cascade_inputs, dom);
    if uses_containers {
        // Seed the first pass with the viewport and the initial root font size.
        // Sizes measured later can replace the seed; without it the first pass
        // treated every `cq*` unit as zero and the feedback loop had to
        // re-cascade the whole document once just to learn the viewport.
        match_context.containers = std::sync::Arc::new(ContainerContext {
            viewport_width: options.layout.viewport.width,
            viewport_height: options.layout.viewport.height,
            root_font_size: INITIAL_ROOT_FONT_SIZE,
            containers: BTreeMap::new(),
        });
    }
    let base_cacheable = retain_style
        && !uses_containers
        && !transitions.has_active()
        && collected.diagnostics.is_empty()
        && collected.font_faces.iter().all(FontFaceSource::is_empty)
        && cascade_proof_bounded(&collected.sheets);
    let cascade_cacheable = base_cacheable
        && cascade_inputs
            .iter()
            .all(|input| inline_delta_sheet_safe(input.sheet));
    // Keyframes are sampled *after* the static cascade. Reuse that cascade
    // only for an identical DOM/options/sheets/interaction snapshot; any
    // attribute mutation or active transition takes the existing full path.
    let animation_cacheable = base_cacheable
        && retain_animation_bases
        && starting_candidates.is_empty()
        && cascade_inputs
            .iter()
            .any(|input| !input.sheet.keyframes.is_empty())
        && cascade_inputs.iter().all(|input| {
            input.sheet.diagnostics.is_empty()
                && input.sheet.rules.iter().all(|rule| !rule.starting_style)
        })
        && animated_cascade_proof_bounded(&collected.sheets);
    let animation_styles = animation_cacheable
        .then_some(previous_cascade)
        .flatten()
        .and_then(|previous| {
            previous.animation_styles(
                dom,
                root,
                quirks_mode,
                options,
                environment.interaction,
                &collected.sheets,
            )
        });
    let delta = cascade_cacheable
        .then_some(previous_cascade)
        .flatten()
        .and_then(|previous| {
            previous
                .attribute_delta_roots(
                    dom,
                    root,
                    quirks_mode,
                    options,
                    environment.interaction,
                    &collected.sheets,
                )
                .map(|roots| (previous, roots))
        });
    let mut styles = if let Some(styles) = animation_styles {
        stages.retained_style_roots = Some(0);
        styles
    } else if let Some((previous, roots)) = delta {
        let mut styles = previous.styles.clone();
        recompute_document_styles_with_hints_from_roots(
            dom,
            &cascade_inputs,
            &property_registry,
            &options.computation_limits,
            &match_context,
            &|node| presentational_hint_declarations(dom, node, quirks_mode),
            &mut styles,
            &roots,
        );
        stages.retained_style_roots = Some(roots.len());
        styles
    } else {
        compute_document_styles_with_hints_from_root(
            dom,
            root,
            &cascade_inputs,
            &property_registry,
            &options.computation_limits,
            &match_context,
            &|node| presentational_hint_declarations(dom, node, quirks_mode),
        )
    };
    stages.style_match = stage_micros(cascade_match_started.elapsed());
    if stage_timing {
        eprintln!("stage cascade-match: {:?}", cascade_match_started.elapsed());
    }
    // Container queries and container-relative units need geometry that only
    // layout can produce, and the styles that geometry then changes can move
    // the containers. Feed the measured content boxes back until they stop
    // changing, bounded so a page whose containers chase each other cannot
    // spin. No container feature means no extra layout at all.
    if uses_containers {
        let container_started = std::time::Instant::now();
        let mut feedback_passes = 0_u64;
        for pass in 0..3 {
            // When the current cascade has no size containers, measurement
            // can only return the viewport seed and the root font size. Keep
            // feedback for changes to either and for disappearing containers.
            if match_context.containers.containers.is_empty()
                && root_font_size(dom, root, &styles).to_bits()
                    == match_context.containers.root_font_size.to_bits()
                && !styles
                    .values()
                    .any(|style| ContainerType::from_style(style) != ContainerType::Normal)
            {
                break;
            }
            feedback_passes = feedback_passes.saturating_add(1);
            let formatting =
                build_formatting_tree_from_root(dom, root, &styles, &options.formatting_limits);
            let layout = layout_formatting_tree_with_images_and_containers(
                dom,
                &formatting,
                &styles,
                root_layout_options(root, dom, &styles, options.layout),
                backends.text_measurer,
                environment.images,
                Some(match_context.containers.as_ref()),
            );
            let measured = build_container_context(dom, root, &styles, &layout);
            let measured = std::sync::Arc::new(measured);
            if stage_timing {
                eprintln!(
                    "stage container-feedback pass {pass}: containers={} viewport={}x{} root_font_size={}",
                    measured.containers.len(),
                    measured.viewport_width,
                    measured.viewport_height,
                    measured.root_font_size,
                );
            }
            if measured == match_context.containers {
                break;
            }
            let previous = std::sync::Arc::clone(&match_context.containers);
            match_context.containers = std::sync::Arc::clone(&measured);
            // The last allowed measurement cannot be laid out again. Keep the
            // styles that produced it instead of re-cascading into a style/layout
            // mismatch that could never be committed as a pair.
            if pass == 2 {
                break;
            }
            match changed_container_roots(&previous, &measured) {
                // The viewport or root font size changed, which every `cq*`
                // unit and media-dependent length can observe: re-cascade all.
                None => {
                    styles = compute_document_styles_with_hints_from_root(
                        dom,
                        root,
                        &cascade_inputs,
                        &property_registry,
                        &options.computation_limits,
                        &match_context,
                        &|node| presentational_hint_declarations(dom, node, quirks_mode),
                    );
                }
                Some(changed) if !changed.is_empty() => {
                    recompute_document_styles_with_hints_from_roots(
                        dom,
                        &cascade_inputs,
                        &property_registry,
                        &options.computation_limits,
                        &match_context,
                        &|node| presentational_hint_declarations(dom, node, quirks_mode),
                        &mut styles,
                        &changed,
                    );
                }
                Some(_) => break,
            }
        }
        stages.container_feedback_passes = feedback_passes;
        stages.container_feedback = stage_micros(container_started.elapsed());
        if stage_timing {
            eprintln!(
                "stage container-feedback: {:?}",
                container_started.elapsed()
            );
        }
    }
    let transitions_started = std::time::Instant::now();
    // CSS Transitions 2 §3.3: elements that were not rendered at the previous
    // style change event have no before-change style. Their starting style —
    // the after-change style with `@starting-style` rules applied in addition —
    // supplies the values their entry transitions start from.
    let rendered = rendered_elements(dom, root, &styles);
    let starting_styles = if starting_candidates.is_empty() {
        BTreeMap::new()
    } else {
        let entering: BTreeSet<NodeId> = starting_candidates
            .iter()
            .copied()
            .filter(|node| {
                rendered.contains(node)
                    && styles
                        .get(node)
                        .is_some_and(crate::css::transition::may_start_transition)
            })
            .collect();
        if stage_timing {
            eprintln!(
                "stage starting-style-candidates: entering={} eligible={}",
                starting_candidates.len(),
                entering.len()
            );
        }
        // Starting styles are only origins for new entry transitions. The
        // sampler cancels old transitions independently, and consults the
        // after-change duration before starting a new one. Do not run another
        // full cascade on elements that cannot start a transition.
        compute_starting_styles(
            dom,
            &cascade_inputs,
            &PropertyRegistry::standard_baseline(),
            &options.computation_limits,
            &match_context,
            &|node| presentational_hint_declarations(dom, node, quirks_mode),
            &styles,
            &entering,
        )
    };
    let transition_events = sample_transitions_in_rendered_document(
        &mut styles,
        &starting_styles,
        Some(&rendered),
        transitions,
        options.animation_time,
    );
    stages.transitions = stage_micros(transitions_started.elapsed());
    if stage_timing {
        eprintln!("stage transitions: {:?}", transitions_started.elapsed());
    }
    let animations_started = std::time::Instant::now();
    // Generated ::before/::after boxes have synthetic style IDs, not DOM
    // nodes. They participate when their host is rendered and they generate
    // content; do not suppress visible CSS spinner/decoration animations.
    let mut rendered = rendered;
    rendered.retain(|node| styles.contains_key(node));
    for (&node, style) in &styles {
        if let Some(host) = crate::css::pseudo::originating_element(node)
            && rendered.contains(&host)
            && !style
                .get("display")
                .is_some_and(|value| value.css_text().trim().eq_ignore_ascii_case("none"))
            && crate::css::pseudo::generated_content_for(style, dom, host).is_some()
        {
            rendered.insert(node);
        }
    }
    let animation_bases = apply_animations(
        &mut styles,
        &cascade_inputs,
        &match_context,
        options.animation_time,
        animation_cacheable && !transitions.has_active(),
        &rendered,
        &mut transitions.animations,
    );
    stages.animations = stage_micros(animations_started.elapsed());
    if stage_timing {
        eprintln!("stage animations: {:?}", animations_started.elapsed());
    }
    stages.style = stage_micros(stage_elapsed("cascade", &mut stage_mark));
    PreparedCascade {
        uses_containers,
        cascade_cacheable,
        animation_bases,
        ua_sheet,
        collected,
        styles,
        match_context,
        hover_dependencies,
        transition_events,
        stages,
    }
}

/// Run exactly the style and layout phases used by full painting.
#[allow(
    clippy::too_many_arguments,
    reason = "optional bounded retained-layout proof belongs to the same style/layout phase"
)]
fn prepare_layout(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    environment: RenderEnvironment<'_>,
    transitions: &mut TransitionState,
    previous_layout: Option<&RetainedLayout>,
    previous_cssom: Option<&RetainedCssomCascade>,
    retain_layout: bool,
    retain_style: bool,
) -> PreparedLayout {
    let PreparedCascade {
        uses_containers,
        cascade_cacheable,
        animation_bases,
        ua_sheet,
        collected,
        styles,
        match_context,
        hover_dependencies,
        transition_events,
        mut stages,
    } = prepare_cascade(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        environment,
        transitions,
        previous_cssom
            .map(RetainedCssomCascade::reuse)
            .or_else(|| previous_layout.and_then(RetainedLayout::cascade_reuse)),
        retain_style,
        retain_layout,
    );
    let stage_timing = std::env::var_os("RENDER_STAGE_TIMING").is_some();
    let mut stage_mark = std::time::Instant::now();
    let stage_elapsed = |name: &str, mark: &mut std::time::Instant| {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(*mark);
        if stage_timing {
            eprintln!("stage {name}: {elapsed:?}");
        }
        *mark = now;
        elapsed
    };
    let layout_cacheable = retain_layout
        && !uses_containers
        && collected.diagnostics.is_empty()
        // Generated content and attr() can consume authored attribute text
        // even when the computed token value itself has not changed. Keep the
        // initial cache path independent of that dependency (including
        // currently unsupported forms that future CSS support may implement).
        && collected.sheets.iter().all(|(_, sheet)| sheet.rules.iter().all(|rule|
            rule.declarations.iter().all(|declaration|
                !declaration.name.eq_ignore_ascii_case("content")
                    && !declaration.value.to_ascii_lowercase().contains("attr")
                    && !declaration.value.contains('\\'))))
        && collected.font_faces.iter().all(FontFaceSource::is_empty)
        && environment.images.is_none_or(ImageResources::is_empty)
        && environment.frames.is_empty()
        && dom.node_count() <= 8192
        && dom.nodes().all(|(id, node)| match node.kind() {
            NodeKind::Element(element) => {
                element.namespace == Namespace::Html
                    && dom.attribute(id, "style").ok().flatten().is_none_or(|style| {
                        let style = style.to_ascii_lowercase();
                        !style.contains("attr") && !style.contains("content") && !style.contains('\\')
                    })
                    && !matches!(
                        element.local_name.as_str(),
                        "img"
                            | "picture"
                            | "video"
                            | "audio"
                            | "canvas"
                            | "iframe"
                            | "object"
                            | "embed"
                            | "input"
                            | "textarea"
                            | "select"
                            | "button"
                    )
            }
            NodeKind::ShadowRoot(_) => false,
            _ => true,
        });
    let mut prebuilt_formatting = None;
    if layout_cacheable && let Some(previous) = previous_layout {
        let formatting =
            build_formatting_tree_from_root(dom, root, &styles, &options.formatting_limits);
        stages.formatting = stage_micros(stage_elapsed("formatting", &mut stage_mark));
        let started = std::time::Instant::now();
        let cached = previous.reuse(dom, options, &styles, &formatting);
        stages.layout_reuse_check = stage_micros(started.elapsed());
        if let Some(layout) = cached {
            stages.retained_layout = true;
            if stage_timing {
                eprintln!(
                    "stage layout-reuse: {} equivalent fragments",
                    layout.fragments.iter().count()
                );
            }
            return PreparedLayout {
                layout_cacheable,
                cascade_cacheable: cascade_cacheable && !transitions.has_active(),
                animation_bases,
                ua_sheet,
                collected,
                styles,
                formatting,
                layout,
                inline_images: None,
                inline_svg_diagnostics: Vec::new(),
                match_context,
                hover_dependencies,
                transition_events,
                stages,
            };
        }
        prebuilt_formatting = Some(formatting);
        stage_mark = std::time::Instant::now();
    }
    // An inline `svg` is rasterised from its own markup, so it needs no fetch
    // and is discovered here, after the cascade has given every `svg` element
    // its `color` for `currentColor`. The rasters are layered over the
    // caller's images, so layout and paint find them by element like any
    // other image resource.
    let limits = ImageLimits::default();
    let color = |node| computed_text_color(&styles, node);
    let mut fixed_size_diagnostics = stage_timing.then(FixedSizeDiagnostics::default);
    let discovery = RasterPlan::discover_with_size_diagnostics(
        dom,
        &styles,
        environment.images,
        limits,
        color,
        options.device_scale,
        fixed_size_diagnostics.as_mut(),
    );
    let discovery_time = stage_elapsed("inline-svg-discovery", &mut stage_mark);
    let formatting = if let Some(formatting) = prebuilt_formatting {
        formatting
    } else {
        let formatting =
            build_formatting_tree_from_root(dom, root, &styles, &options.formatting_limits);
        stages.formatting = stage_micros(stage_elapsed("formatting", &mut stage_mark));
        formatting
    };
    let layout_options = root_layout_options(root, dom, &styles, options.layout);
    let legacy_path = |discovery: Option<InlineSvgDiscovery>| {
        let svg_started = std::time::Instant::now();
        let discovery = discovery.unwrap_or_else(|| {
            discover_inline_svgs_with_colors_at_scale(dom, limits, color, options.device_scale)
        });
        let (images, diagnostics) = with_inline_svgs(environment.images, &discovery);
        let svg_elapsed = svg_started.elapsed();
        let layout_started = std::time::Instant::now();
        let ratios = if uses_containers {
            BTreeMap::new()
        } else {
            natural_svg_block_ratios(
                dom,
                &styles,
                &discovery,
                &diagnostics,
                images.as_ref(),
                true,
            )
        };
        let layout = layout_with_natural_svg_blocks(
            dom,
            &formatting,
            &styles,
            layout_options,
            backends.text_measurer,
            images.as_ref().or(environment.images),
            match_context.containers.as_ref(),
            &ratios,
        );
        (
            (layout, images, diagnostics),
            svg_elapsed,
            layout_started.elapsed(),
        )
    };
    let mut svg_time = discovery_time;
    let mut layout_time = std::time::Duration::ZERO;
    let (layout, inline_images, inline_svg_diagnostics) = match discovery {
        SvgDiscovery::Ready(discovery) => {
            let (result, svg_elapsed, layout_elapsed) = legacy_path(Some(discovery));
            // Old path has no extra layout and no preflight re-decode.
            svg_time += svg_elapsed;
            layout_time += layout_elapsed;
            result
        }
        SvgDiscovery::RetryLegacy => {
            let (result, svg_elapsed, layout_elapsed) = legacy_path(None);
            svg_time += svg_elapsed;
            layout_time += layout_elapsed;
            result
        }
        SvgDiscovery::Deferred(plan) => {
            let ready = plan.ready_discovery();
            let ratios = if uses_containers {
                BTreeMap::new()
            } else {
                natural_svg_block_ratios(dom, &styles, ready, &ready.diagnostics, None, false)
            };
            let layout = layout_with_natural_svg_blocks(
                dom,
                &formatting,
                &styles,
                layout_options,
                backends.text_measurer,
                Some(&plan.layout_images(environment.images)),
                match_context.containers.as_ref(),
                &ratios,
            );
            layout_time += stage_elapsed("layout-metadata", &mut stage_mark);
            let resolved = plan.finish(
                dom,
                &layout,
                limits,
                color,
                options.device_scale,
                options.scroll_offset,
            );
            let installed = resolved.and_then(|(discovery, stats)| {
                let (images, diagnostics) = with_inline_svgs(environment.images, &discovery);
                let ready_still_installed = ratios.is_empty() || {
                    let installed_ratios = natural_svg_block_ratios(
                        dom,
                        &styles,
                        &discovery,
                        &diagnostics,
                        images.as_ref(),
                        true,
                    );
                    ratios
                        .keys()
                        .all(|owner| installed_ratios.contains_key(owner))
                };
                (diagnostics == discovery.diagnostics && ready_still_installed).then_some((
                    images,
                    diagnostics,
                    stats,
                ))
            });
            svg_time += stage_elapsed("inline-svg-realize", &mut stage_mark);
            if let Some((images, diagnostics, stats)) = installed {
                stages.inline_svg_used_size_icons = stats.icons;
                stages.inline_svg_legacy_pixels = stats.legacy_pixels;
                stages.inline_svg_actual_pixels = stats.actual_pixels;
                if stage_timing {
                    eprintln!(
                        "stage inline-svg-used-size: icons={} legacy_pixels={} actual_pixels={}",
                        stats.icons, stats.legacy_pixels, stats.actual_pixels
                    );
                }
                (layout, images, diagnostics)
            } else {
                // No metadata-only geometry is committed after a failed decode
                // or store operation. Recover the exact old path in full.
                let (result, svg_elapsed, layout_elapsed) = legacy_path(None);
                svg_time += svg_elapsed;
                layout_time += layout_elapsed;
                result
            }
        }
    };
    stages.inline_svg = stage_micros(svg_time);
    stages.layout = stage_micros(layout_time);
    if let Some(report) = fixed_size_diagnostics {
        report.report(dom, &layout, options.device_scale, options.scroll_offset);
    }
    if stage_timing {
        eprintln!("stage inline-svg: {svg_time:?}");
        eprintln!("stage layout: {layout_time:?}");
    }
    if std::env::var_os("RENDER_DEBUG_FRAGMENT").is_some() && layout.fragments.iter().count() > 20 {
        eprintln!(
            "fragment tree: {} fragments",
            layout.fragments.iter().count()
        );
        dump_fragment_tree(dom, &styles, &layout.fragments);
    }
    PreparedLayout {
        layout_cacheable,
        cascade_cacheable: cascade_cacheable && !transitions.has_active(),
        animation_bases,
        ua_sheet,
        collected,
        styles,
        formatting,
        layout,
        inline_images,
        inline_svg_diagnostics,
        match_context,
        hover_dependencies,
        transition_events,
        stages,
    }
}

fn render_dom(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    environment: RenderEnvironment<'_>,
    transitions: &mut TransitionState,
) -> DocumentRenderOutput {
    render_dom_with_retained(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        environment,
        transitions,
        None,
        None,
        false,
        None,
    )
    .expect("infallible reference raster")
}

#[allow(clippy::too_many_arguments)]
fn render_dom_with_retained(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    environment: RenderEnvironment<'_>,
    transitions: &mut TransitionState,
    retained: Option<&RetainedFrame>,
    previous_layout: Option<&RetainedLayout>,
    retain_layout: bool,
    control: Option<&dyn RasterControl>,
) -> Result<DocumentRenderOutput, RasterCancelled> {
    if control.is_some_and(RasterControl::is_cancelled) {
        return Err(RasterCancelled);
    }
    let stage_timing = std::env::var_os("RENDER_STAGE_TIMING").is_some();
    let render_started = std::time::Instant::now();
    let mut options = options;
    // Each element resolves its own supported schemes against this preference.
    options.display_list.palette.dark = options.color_scheme == ColorScheme::Dark;
    let PreparedLayout {
        layout_cacheable,
        cascade_cacheable,
        animation_bases,
        ua_sheet,
        collected,
        styles,
        formatting,
        layout,
        inline_images,
        inline_svg_diagnostics,
        match_context,
        hover_dependencies,
        transition_events,
        mut stages,
    } = prepare_layout(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        environment,
        transitions,
        previous_layout,
        None,
        retain_layout,
        retain_layout,
    );
    let images = inline_images.as_ref().or(environment.images);
    let mut stage_mark = std::time::Instant::now();
    let stage_elapsed = |name: &str, mark: &mut std::time::Instant| {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(*mark);
        if stage_timing {
            eprintln!("stage {name}: {elapsed:?}");
        }
        *mark = now;
        elapsed
    };
    // A frame's content box is known only after the embedding layout has run,
    // so nested documents are rendered here, between the two parent stages.
    // Their viewports become surface images in `image_resources`, and the
    // parent display list then paints each one through its ordinary image
    // command. Node ids stay shared, but no child item joins the parent list.
    let frames_started = std::time::Instant::now();
    let (frame_images, frames) = render_nested_frames(
        dom,
        quirks_mode,
        options,
        backends,
        &layout,
        images,
        &environment,
    );
    stages.nested_frames = stage_micros(frames_started.elapsed());
    let images = frame_images.as_ref().or(images);
    let clip_path_resolver = DomClipPathResolver::new(dom);
    let display = build_display_list_with_nested_scroll(
        Some(dom),
        &layout.fragments,
        &formatting,
        &styles,
        options.display_list,
        backends.text_shaper,
        images,
        Some(&clip_path_resolver),
        Some(match_context.containers.as_ref()),
        environment.element_scroll_offsets,
    );
    stages.display = stage_micros(stage_elapsed("display", &mut stage_mark));
    let paint_viewport_origin = layout.fragments.clamp_scroll_offset(options.scroll_offset);
    // Layout and the retained display list are CSS-pixel data. Rasterization
    // happens in device pixels, so the list is converted once here: every
    // geometric field is scaled, including glyph font sizes, and the rasterizer
    // therefore asks the mask provider for outlines at device resolution.
    let device_scale = if options.device_scale.is_finite() && options.device_scale > 0.0 {
        options.device_scale
    } else {
        1.0
    };
    let scaled_display = ((device_scale - 1.0).abs() > f32::EPSILON)
        .then(|| Arc::new(display.list.scaled(device_scale)));
    let raster_list = scaled_display.as_deref().unwrap_or(&display.list);
    let raster_viewport_origin = PhysicalPoint {
        x: paint_viewport_origin.x * device_scale,
        y: paint_viewport_origin.y * device_scale,
    };
    if control.is_some_and(RasterControl::is_cancelled) {
        return Err(RasterCancelled);
    }
    let matching_previous =
        retained.filter(|previous| previous.viewport_origin() == raster_viewport_origin);
    // Native Retina output needs a physical scene for scroll and animation
    // replay. Share the exact scaled list already used for the raster. At
    // DPR=1 without previous damage, let the host move its CSS list directly
    // into the shared scene, avoiding an extra clone.
    let physical_scene = (matching_previous.is_some()
        || (options.retain_paint_images && scaled_display.is_some()))
    .then(|| {
        Arc::new(PaintScene::from_shared_display_list(
            scaled_display
                .clone()
                .unwrap_or_else(|| Arc::new(display.list.clone())),
        ))
    });
    let retained_scene = matching_previous.and_then(|_| {
        physical_scene.as_ref()?.direct_damage_scene_with_glyphs(
            raster_viewport_origin,
            backends.glyph_masks.retained_mask_epoch(),
        )
    });
    let raster = if let (Some(scene), Some(previous)) = (&retained_scene, retained)
        && previous.is_compatible_with(scene, raster_viewport_origin, options.raster_background)
    {
        let damage = scene.damage_from(previous.scene());
        if let Some(tiles) = scene.tiles_for_damage(&damage, raster_viewport_origin) {
            stages.retained_raster_tiles = Some(tiles.len());
        }
        CpuRasterizer.rasterize_request(
            RasterRequest::new(scene, options.raster_background, backends.glyph_masks)
                .with_viewport_origin(raster_viewport_origin)
                .with_retained_damage(previous, &damage),
            control.unwrap_or(&NoRasterCancellation),
        )?
    } else if let Some(control) = control {
        CpuRasterizer.rasterize_viewport_cancellable(
            raster_list,
            options.raster_background,
            backends.glyph_masks,
            raster_viewport_origin,
            images,
            control,
        )?
    } else {
        CpuRasterizer.rasterize_viewport_with_images(
            raster_list,
            options.raster_background,
            backends.glyph_masks,
            raster_viewport_origin,
            images,
        )
    };
    stages.raster = stage_micros(stage_elapsed("raster", &mut stage_mark));
    stages.total = stage_micros(render_started.elapsed());

    let mut document_diagnostics = collected.diagnostics;
    if quirks_mode != QuirksMode::NoQuirks {
        document_diagnostics.insert(
            0,
            DocumentDiagnostic {
                node: None,
                code: DocumentDiagnosticCode::QuirksModeUnsupported,
                message: format!(
                    "{} CSS quirks are not implemented; standards-mode CSS semantics were used",
                    quirks_mode.as_str()
                ),
            },
        );
    }
    let diagnostics = DocumentRenderDiagnostics {
        document: document_diagnostics,
        style_sheets: std::iter::once((None, &ua_sheet))
            .chain(
                collected
                    .sheets
                    .iter()
                    .map(|(node, sheet)| (Some(*node), sheet)),
            )
            .flat_map(|(node, sheet)| {
                sheet
                    .diagnostics
                    .iter()
                    .cloned()
                    .map(move |diagnostic| NodeStyleSheetDiagnostic { node, diagnostic })
            })
            .collect(),
        computed_styles: styles
            .iter()
            .flat_map(|(node, style)| {
                style.diagnostics().iter().cloned().map(move |diagnostic| {
                    NodeComputationDiagnostic {
                        node: *node,
                        diagnostic,
                    }
                })
            })
            .collect(),
        formatting: formatting.diagnostics().to_vec(),
        layout: layout.diagnostics.clone(),
        display_list: display.diagnostics.clone(),
        raster: raster.diagnostics.clone(),
        inline_svg: inline_svg_diagnostics,
    };

    let augmented_paint_images = if options.retain_paint_images {
        frame_images.or(inline_images)
    } else {
        None
    };
    let cascade_proof = (layout_cacheable && (cascade_cacheable || animation_bases.is_some()))
        .then(|| RetainedCascadeProof {
            root,
            quirks_mode,
            interaction: environment.interaction.clone(),
            class_changes_local: class_delta_sheet_safe(&ua_sheet)
                && collected
                    .sheets
                    .iter()
                    .all(|(_, sheet)| class_delta_sheet_safe(sheet)),
            sheets: collected.sheets,
            animation_bases,
        });
    Ok(DocumentRenderOutput {
        layout_cacheable,
        cascade_proof,
        revision: dom.revision(),
        styles,
        formatting,
        layout,
        paint_viewport_origin,
        display,
        physical_paint_scene: options
            .retain_paint_images
            .then_some(physical_scene)
            .flatten(),
        direct_damage_scene: options
            .retain_paint_images
            .then_some(retained_scene)
            .flatten(),
        augmented_paint_images,
        raster,
        diagnostics,
        stage_timings: stages,
        // Child documents have separate viewports and can be styled through
        // interactions that this top-level summary cannot prove irrelevant.
        hover_dependencies: if frames.is_empty() {
            hover_dependencies
        } else {
            HoverDependencies::conservative()
        },
        transition_events,
        frames,
    })
}

/// CSSOM View values derived from the used box geometry. The viewport and
/// overflow clip are CSS pixel dimensions, without raster scale.
#[must_use]
pub fn element_metrics_from_layout(
    fragments: &crate::layout::FragmentTree,
) -> BTreeMap<u64, render_js::ElementMetrics> {
    use render_js::{ElementMetrics, ElementRect};
    let mut result = BTreeMap::new();
    for fragment in fragments.reachable_fragments() {
        for inline in fragments.inline_boxes(fragment.id) {
            let rect = ElementRect {
                x: inline.rect.origin.x,
                y: inline.rect.origin.y,
                width: inline.rect.size.width,
                height: inline.rect.size.height,
            };
            result
                .entry(inline.source.as_u64())
                .and_modify(|metrics: &mut ElementMetrics| metrics.add_border_fragment(rect))
                .or_insert(ElementMetrics {
                    border: rect,
                    non_replaced_inline: true,
                    ..ElementMetrics::default()
                });
        }
        let (FragmentKind::Box(geometry), Some(source)) = (&fragment.kind, fragment.source) else {
            continue;
        };
        let border = geometry.border_rect();
        let port = fragments.scrollport(fragment.id);
        let gutter = port.map_or_else(Default::default, |port| port.gutter);
        let padding = geometry.client_rect(gutter);
        let scroll = port.map_or(padding.size, |port| port.scrollable);
        let programmatic = port.map_or_else(
            PhysicalPoint::default,
            crate::layout::ScrollportGeometry::max_programmatic_offset,
        );
        let wheel = port.map_or_else(
            PhysicalPoint::default,
            crate::layout::ScrollportGeometry::max_scroll_offset,
        );
        let rect = ElementRect {
            x: border.origin.x,
            y: border.origin.y,
            width: border.size.width,
            height: border.size.height,
        };
        result
            .entry(source.as_u64())
            .and_modify(|metrics: &mut ElementMetrics| {
                metrics.add_border_fragment(rect);
            })
            .or_insert(ElementMetrics {
                border: rect,
                fragmented_borders: None,
                non_replaced_inline: false,
                client_width: padding.size.width,
                client_height: padding.size.height,
                client_left: geometry.border.left + gutter.left,
                client_top: geometry.border.top + gutter.top,
                scroll_width: scroll.width,
                scroll_height: scroll.height,
                programmatic_scroll_max: (programmatic.x, programmatic.y),
                wheel_scroll_max: (wheel.x, wheel.y),
                hit_clip: None,
            });
    }
    // CSSOM View: in standards mode, documentElement's client dimension is
    // the viewport's and its scroll dimension is the root scrolling area's.
    // Keep offset/border measurements on the actual document element.
    if let Some(root) = fragments.document_element()
        && let Some(metrics) = result.get_mut(&root.as_u64())
    {
        metrics.client_width = fragments.viewport.width;
        metrics.client_height = fragments.viewport.height;
        metrics.scroll_width = fragments.scrollable_content_size.width;
        metrics.scroll_height = fragments.scrollable_content_size.height;
    }
    result
}

/// Build the exact paint-relative CSSOM projection, leaving document-space metrics intact.
#[must_use]
pub fn viewport_geometry_projection(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    fragments: &crate::layout::FragmentTree,
) -> Option<std::sync::Arc<dyn render_js::ViewportGeometryProjection>> {
    crate::paint::viewport_projection::build(dom, formatting, styles, fragments)
}

/// The style map is moved out of the same preparation used for the layout;
/// CSSOM View offset geometry must not recompute styles or use a prior frame.
pub struct CssomLayoutSnapshot {
    pub layout: LayoutOutput,
    pub styles: BTreeMap<NodeId, ComputedStyle>,
    pub projection: Option<std::sync::Arc<dyn render_js::ViewportGeometryProjection>>,
}

/// Resolve the style snapshot for CSSOM from the same cascade as paint.
/// Container-query feedback is retained, but the final layout and raster
/// are not built merely because script reads a computed property.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "style queries share the exact render context"
)]
pub fn computed_document_styles_for_cssom(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    base_url: Option<&Url>,
    external: &ExternalStyleSheets,
    images: &ImageResources,
    interaction: &InteractionState,
    transitions: &mut TransitionState,
) -> BTreeMap<NodeId, ComputedStyle> {
    prepare_cascade(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        RenderEnvironment {
            base_url,
            external,
            images: Some(images),
            interaction,
            frames: &FrameDocuments::new(),
            frame_depth: 0,
            element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
        },
        transitions,
        None,
        false,
        false,
    )
    .styles
}

/// Resolve CSSOM styles and keep only a bounded, proven attribute-delta
/// snapshot for the next read. A style-sheet mutation, changed interaction,
/// unsupported selector, container query or active transition falls back.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "style queries share render context and the bounded cache"
)]
pub fn computed_document_styles_for_cssom_cached(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    base_url: Option<&Url>,
    external: &ExternalStyleSheets,
    images: &ImageResources,
    interaction: &InteractionState,
    transitions: &mut TransitionState,
    cache: &mut Option<RetainedCssomCascade>,
) -> BTreeMap<NodeId, ComputedStyle> {
    let prepared = prepare_cascade(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        RenderEnvironment {
            base_url,
            external,
            images: Some(images),
            interaction,
            frames: &FrameDocuments::new(),
            frame_depth: 0,
            element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
        },
        transitions,
        cache.as_ref().map(RetainedCssomCascade::reuse),
        true,
        false,
    );
    *cache = capture_cssom_cascade(
        dom,
        root,
        quirks_mode,
        options,
        interaction,
        prepared.cascade_cacheable,
        &prepared.ua_sheet,
        &prepared.collected,
        &prepared.styles,
        transitions,
    );
    prepared.styles
}

/// A synchronous layout snapshot for script geometry APIs, without display-list
/// construction, nested-frame painting, or viewport rasterization. The DOM is
/// borrowed from the executing realm, not reparsed or copied.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "the geometry query needs the same render context as painting"
)]
pub fn layout_document_geometry(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    base_url: Option<&Url>,
    external: &ExternalStyleSheets,
    images: &ImageResources,
    interaction: &InteractionState,
    transitions: &mut TransitionState,
) -> CssomLayoutSnapshot {
    layout_document_geometry_impl(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        base_url,
        external,
        images,
        interaction,
        transitions,
        None,
    )
}

/// Geometry query sharing the previous CSSOM cascade when its exact proof
/// still holds; final layout remains mandatory for the geometry read.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "geometry queries share render context and the bounded cache"
)]
pub fn layout_document_geometry_cached(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    base_url: Option<&Url>,
    external: &ExternalStyleSheets,
    images: &ImageResources,
    interaction: &InteractionState,
    transitions: &mut TransitionState,
    cache: &mut Option<RetainedCssomCascade>,
) -> CssomLayoutSnapshot {
    layout_document_geometry_impl(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        base_url,
        external,
        images,
        interaction,
        transitions,
        Some(cache),
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "the geometry query needs the same render context as painting"
)]
fn layout_document_geometry_impl(
    dom: &Dom,
    root: NodeId,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    base_url: Option<&Url>,
    external: &ExternalStyleSheets,
    images: &ImageResources,
    interaction: &InteractionState,
    transitions: &mut TransitionState,
    cache: Option<&mut Option<RetainedCssomCascade>>,
) -> CssomLayoutSnapshot {
    let retain_style = cache.is_some();
    let prepared = prepare_layout(
        dom,
        root,
        quirks_mode,
        options,
        backends,
        RenderEnvironment {
            base_url,
            external,
            images: Some(images),
            interaction,
            frames: &FrameDocuments::new(),
            frame_depth: 0,
            element_scroll_offsets: &render_js::ElementScrollOffsets::new(),
        },
        transitions,
        None,
        cache.as_ref().and_then(|entry| entry.as_ref()),
        false,
        retain_style,
    );
    if let Some(cache) = cache {
        *cache = capture_cssom_cascade(
            dom,
            root,
            quirks_mode,
            options,
            interaction,
            prepared.cascade_cacheable,
            &prepared.ua_sheet,
            &prepared.collected,
            &prepared.styles,
            transitions,
        );
    }
    let projection = viewport_geometry_projection(
        dom,
        &prepared.formatting,
        &prepared.styles,
        &prepared.layout.fragments,
    );
    CssomLayoutSnapshot {
        layout: prepared.layout,
        styles: prepared.styles,
        projection,
    }
}

/// Render every direct-child iframe of the document whose layout is `layout`.
///
/// The returned image store is a layer over `images` with each child viewport
/// installed under its iframe node. The parent display list then paints the
/// child as one surface image in the iframe's content box. `None` means no
/// frame produced a surface, so the caller keeps the unmodified image store.
fn render_nested_frames(
    dom: &Dom,
    quirks_mode: QuirksMode,
    options: DocumentRenderOptions,
    backends: DocumentBackends<'_>,
    layout: &LayoutOutput,
    images: Option<&ImageResources>,
    environment: &RenderEnvironment<'_>,
) -> (Option<ImageResources>, Vec<NestedFrameRender>) {
    let mut rendered = Vec::new();
    if environment.frame_depth >= MAX_FRAME_DEPTH {
        return (None, rendered);
    }
    // Only boxes the embedding layout actually produced can display a frame:
    // a `display: none` iframe has no fragment and its document is not
    // painted. The map may also name frames of other documents in the arena,
    // but those never appear in this layout.
    let mut boxes: BTreeMap<NodeId, PhysicalRect> = BTreeMap::new();
    for fragment in layout.fragments.iter() {
        let Some(source) = fragment.source else {
            continue;
        };
        if !environment.frames.contains_key(&source) {
            continue;
        }
        let FragmentKind::Box(geometry) = &fragment.kind else {
            continue;
        };
        boxes.entry(source).or_insert(geometry.content_rect);
    }
    if boxes.is_empty() {
        return (None, rendered);
    }
    let mut layered = images.cloned().unwrap_or_default();
    for (frame, content_rect) in boxes {
        let (document, base) = &environment.frames[&frame];
        if !content_rect.size.width.is_finite()
            || !content_rect.size.height.is_finite()
            || content_rect.size.width <= 0.0
            || content_rect.size.height <= 0.0
        {
            continue;
        }
        let mut child_options = options;
        child_options.layout.viewport = crate::layout::PhysicalSize {
            width: content_rect.size.width,
            height: content_rect.size.height,
        };
        child_options.scroll_offset = PhysicalPoint::default();
        // The frame's viewport is transparent; the iframe element's own
        // background paints beneath it and the child document paints only what
        // its own boxes cover. A child `body` background is a normal box and
        // still hides the embedding background, as browsers do.
        child_options.raster_background = Color::TRANSPARENT;
        child_options.retain_paint_images = false;
        // A child @font-face must not replace the embedding document's face
        // table mid-frame; webfonts inside frames remain unsupported. The
        // measurer and shaper still use whatever faces the embedding installed.
        let child_backends = DocumentBackends {
            font_face_installer: None,
            ..backends
        };
        let child_interaction = InteractionState::default();
        let mut child_transitions = TransitionState::default();
        let child = render_dom(
            dom,
            *document,
            quirks_mode,
            child_options,
            child_backends,
            RenderEnvironment {
                base_url: Some(base),
                external: environment.external,
                images: Some(&layered),
                interaction: &child_interaction,
                frames: environment.frames,
                frame_depth: environment.frame_depth + 1,
                element_scroll_offsets: environment.element_scroll_offsets,
            },
            &mut child_transitions,
        );
        let (width, height) = (child.raster.surface.width(), child.raster.surface.height());
        if width == 0 || height == 0 {
            continue;
        }
        let Ok(bitmap) = crate::image::DecodedImage::from_pixels(
            width,
            height,
            child.raster.surface.pixels().to_vec(),
        ) else {
            continue;
        };
        if layered
            .set_frame_bitmap(frame, child.revision, bitmap, ImageLimits::default())
            .is_err()
        {
            continue;
        }
        rendered.push(NestedFrameRender {
            frame,
            document: *document,
            content_rect,
            output: Box::new(child),
        });
    }
    if rendered.is_empty() {
        return (None, rendered);
    }
    (Some(layered), rendered)
}

/// Layout options for one document tree. A nested document's `rem` base is its
/// own root element's computed `font-size`, not the embedding document's.
fn root_layout_options(
    root: NodeId,
    dom: &Dom,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    mut options: LayoutOptions,
) -> LayoutOptions {
    // Both the outer document and nested documents resolve root-relative
    // lengths against their own computed root, not the default LayoutOptions.
    options.root_font_size = root_font_size(dom, root, styles);
    options
}

/// The colour `currentColor` resolves to on an `svg` element: its computed
/// `color`, resolved the same way the display list resolves `currentColor` on
/// a box. Black when the cascade left no colour, which is the initial value.
fn computed_text_color(styles: &BTreeMap<NodeId, ComputedStyle>, node: NodeId) -> Color {
    match styles.get(&node).and_then(|style| style.typed("color")) {
        Some(TypedPropertyValue::Color(value)) => {
            SystemPalette::default().resolve(value.clone(), Color::BLACK)
        }
        _ => Color::BLACK,
    }
}

/// The caller's image resources with this page's inline `svg` rasters
/// installed beside them, and every diagnostic the discovery and the install
/// reported.
///
/// `None` when no inline `svg` rasterised, so a page without icons neither
/// copies the caller's store nor allocates a second one.
/// Resolves `clip-path: url(#id)` against the document's inline SVG
/// `<clipPath>` definitions. Geometry is parsed from the serialized element so
/// it shares the SVG rasterizer's path and transform rules.
struct DomClipPathResolver<'a> {
    dom: &'a Dom,
    clip_paths: BTreeMap<String, NodeId>,
}

impl<'a> DomClipPathResolver<'a> {
    fn new(dom: &'a Dom) -> Self {
        let mut clip_paths = BTreeMap::new();
        for (node, _) in dom.nodes() {
            let Some(crate::dom::NodeKind::Element(element)) =
                dom.node(node).map(crate::dom::Node::kind)
            else {
                continue;
            };
            if element.namespace == Namespace::Svg
                && element.local_name == "clipPath"
                && let Some(id) = dom.attribute(node, "id").ok().flatten()
                && !id.is_empty()
            {
                clip_paths.entry(id.to_owned()).or_insert(node);
            }
        }
        Self { dom, clip_paths }
    }
}

impl ClipPathResolver for DomClipPathResolver<'_> {
    fn resolve_clip_path(
        &self,
        _node: NodeId,
        reference_box: PhysicalRect,
        id: &str,
    ) -> Option<ClipShape> {
        let owner = *self.clip_paths.get(id)?;
        let markup = serialize_html_node(self.dom, owner);
        let geometry = crate::image::svg::css_clip_path_geometry(markup.as_bytes())?;
        let contour = geometry.contours.first()?;
        let points = contour.iter().map(|(x, y)| {
            if geometry.object_bounding_box {
                PhysicalPoint {
                    x: reference_box.origin.x + x * reference_box.size.width,
                    y: reference_box.origin.y + y * reference_box.size.height,
                }
            } else {
                PhysicalPoint {
                    x: reference_box.origin.x + x,
                    y: reference_box.origin.y + y,
                }
            }
        });
        Some(ClipShape::polygon(
            points,
            if geometry.even_odd {
                ClipFillRule::EvenOdd
            } else {
                ClipFillRule::NonZero
            },
        ))
    }
}

/// Sample every element's active CSS animation at `time` seconds and replace
/// the animated properties on its computed style.
///
/// Keyframes from a `@media` block the cascade did not match are ignored. Later
/// definitions of the same name win, matching the cascade's order-of-appearance
/// rule for `@keyframes`.
fn apply_animations(
    styles: &mut BTreeMap<NodeId, ComputedStyle>,
    sheets: &[CascadeInput<'_>],
    context: &MatchContext,
    time: f32,
    capture_bases: bool,
    rendered: &BTreeSet<NodeId>,
    timeline: &mut AnimationTimeline,
) -> Option<BTreeMap<NodeId, ComputedStyle>> {
    let mut bases = capture_bases.then(BTreeMap::new);
    let mut rules = Vec::new();
    for input in sheets {
        for rule in &input.sheet.keyframes {
            if rule
                .media
                .iter()
                .all(|query| media_query_list_matches(query, context))
            {
                rules.push(rule.clone());
            }
        }
    }
    if rules.is_empty() {
        timeline.clear_sample();
        return bases;
    }
    // CSS Conditional 5 §5.4: `@keyframes` is a global, name-defining at-rule,
    // so a container query around it does not gate its visibility.
    let keyframes: BTreeMap<_, _> = rules
        .into_iter()
        .map(|rule| (rule.name.clone(), rule))
        .collect();
    timeline.begin_sample(rendered);
    for (node, style) in styles.iter_mut() {
        let sampled = if rendered.contains(node) {
            timeline.sample_style(*node, &keyframes, style, time)
        } else if crate::css::pseudo::is_generated_style_source(*node)
            || style
                .get("display")
                .is_some_and(|value| value.css_text().trim().eq_ignore_ascii_case("none"))
        {
            // An element with its own display:none, or a non-generated
            // pseudo box, has no animation effect.
            continue;
        } else {
            // No live animation exists below a display:none ancestor. The
            // CSSOM can nevertheless expose a dormant start sample (including
            // negative delays/backwards fill), as the browser style oracle
            // does. It never enters the clock or advances with wall time.
            sample_animations(&keyframes, style, 0.0)
        };
        if !sampled.is_empty() {
            if let Some(saved) = &mut bases {
                // Extra memory is bounded by a small number of animated
                // elements. A large animation fan-out still renders fully.
                if saved.len() >= 64 {
                    bases = None;
                } else {
                    saved.insert(*node, style.clone());
                }
            }
            for (property, value) in sampled {
                style.set_animated_property(&property, &value);
            }
        }
    }
    timeline.finish_sample();
    bases
}

/// A ratio-only SVG can have a natural ratio without natural dimensions.
/// In this first scoped normal-block path, the viewBox number is NEVER a
/// CSS width/height. Keep the already decoded resource and the original
/// computed style intact; only the normal block solver sees this metadata.
fn natural_svg_block_ratio(
    dom: &Dom,
    owner: NodeId,
    styles: &BTreeMap<NodeId, ComputedStyle>,
) -> Option<f32> {
    fn px(style: &ComputedStyle, name: &str) -> Option<f32> {
        match style.typed(name)? {
            TypedPropertyValue::Size(Size::LengthPercentage(LengthPercentage::Length(length)))
                if length.unit == LengthUnit::Px
                    && length.value.is_finite()
                    && length.value > 0.0 =>
            {
                Some(length.value)
            }
            _ => None,
        }
    }
    fn block(style: &ComputedStyle) -> bool {
        matches!(
            style.typed("display"),
            Some(TypedPropertyValue::Display(Display::Normal {
                outside: DisplayOutside::Block,
                inside: DisplayInside::Flow,
                list_item: false,
            }))
        )
    }
    fn plain(style: &ComputedStyle) -> bool {
        style.diagnostics().is_empty()
            && [
                ("float", &["none"][..]),
                ("position", &["static", "relative", "absolute"][..]),
                ("animation-name", &["none"][..]),
                ("animation-duration", &["0s"][..]),
                ("transition-duration", &["0s"][..]),
                ("transform", &["none"][..]),
                ("translate", &["none"][..]),
                ("rotate", &["none"][..]),
                ("scale", &["none"][..]),
                ("perspective", &["none"][..]),
                ("filter", &["none"][..]),
                ("backdrop-filter", &["none"][..]),
                ("clip-path", &["none"][..]),
                ("mask-image", &["none"][..]),
                ("opacity", &["1"][..]),
                ("zoom", &["normal", "1", "100%"][..]),
                ("visibility", &["visible"][..]),
                ("content-visibility", &["visible"][..]),
                ("contain", &["none"][..]),
                ("column-count", &["auto"][..]),
                ("column-width", &["auto"][..]),
                ("writing-mode", &["horizontal-tb"][..]),
                ("direction", &["ltr"][..]),
            ]
            .into_iter()
            .all(|(name, expected)| {
                style
                    .get(name)
                    .is_none_or(|value| expected.contains(&value.css_text()))
            })
    }
    let node = dom.node(owner)?;
    let NodeKind::Element(element) = node.kind() else {
        return None;
    };
    if element.namespace != Namespace::Svg
        || element.local_name != "svg"
        || element.shadow_root.is_some()
        || !matches!(dom.attribute(owner, "width"), Ok(None))
        || !matches!(dom.attribute(owner, "height"), Ok(None))
    {
        return None;
    }
    // Deliberately accept the unambiguous whitespace-separated number form
    // first; leave other valid spellings and all malformed forms unchanged.
    let raw = dom.attribute(owner, "viewBox").ok()??;
    let mut numbers = raw.split_ascii_whitespace().map(str::parse::<f32>);
    let x = numbers.next()?.ok()?;
    let y = numbers.next()?.ok()?;
    let width = numbers.next()?.ok()?;
    let height = numbers.next()?.ok()?;
    if numbers.next().is_some()
        || ![x, y, width, height].into_iter().all(f32::is_finite)
        || width <= 0.0
        || height <= 0.0
    {
        return None;
    }
    let view = svg_geometry(element).view_box?;
    if [view.0, view.1, view.2, view.3].map(f32::to_bits) != [x, y, width, height].map(f32::to_bits)
    {
        return None;
    }
    let ratio = width / height;
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    let style = styles.get(&owner)?;
    if !block(style)
        || !plain(style)
        || style
            .get("position")
            .is_some_and(|value| value.css_text() != "static")
        || style.specified_properties().iter().any(|name| {
            !matches!(
                name.as_str(),
                "width" | "height" | "display" | "color" | "fill" | "stroke"
            )
        })
    {
        return None;
    }
    let mut auto = false;
    for name in ["width", "height"] {
        if style.dimension_has_presentational_hint(name)
            || matches!(
                style.typed(name),
                Some(TypedPropertyValue::Size(Size::Auto))
            )
        {
            auto = true;
        } else if px(style, name).is_none() {
            return None;
        }
    }
    if !auto {
        return None;
    }
    // A shape that explicitly asks for width or height in CSS could depend
    // on the existing synthetic parent hint via inherit. Do not change such
    // an SVG's geometry until that broader CSS sizing seam is supported.
    if node.children().len() > 64 {
        return None;
    }
    for child in node.children() {
        let child_node = dom.node(*child)?;
        match child_node.kind() {
            NodeKind::Text(text) if text.trim().is_empty() => {}
            NodeKind::Comment(_) => {}
            NodeKind::Element(shape)
                if shape.namespace == Namespace::Svg
                    && matches!(
                        shape.local_name.as_str(),
                        "path" | "rect" | "circle" | "ellipse" | "line" | "polygon" | "polyline"
                    )
                    && shape.shadow_root.is_none()
                    && child_node.children().is_empty()
                    && styles.get(child).is_some_and(|style| {
                        !style.specified("width") && !style.specified("height") && plain(style)
                    }) => {}
            _ => return None,
        }
    }
    let parent_id = node.parent()?;
    let parent = dom.node(parent_id)?;
    if !matches!(parent.kind(), NodeKind::Element(element)
        if element.namespace == Namespace::Html && element.shadow_root.is_none())
    {
        return None;
    }
    let parent_style = styles.get(&parent_id)?;
    if px(parent_style, "width").is_none()
        || !block(parent_style)
        || !plain(parent_style)
        || parent.children().len() > 64
        || parent
            .children()
            .iter()
            .any(|&child| child != owner && is_substantial(dom, child))
    {
        return None;
    }
    // No special parent formatting context, shadow tree, or content-skipping
    // ancestor. A positioned HTML parent with definite width is fine: the
    // SVG itself is still a normal-flow block in that containing block.
    let mut ancestor = Some(parent_id);
    for _ in 0..64 {
        let Some(id) = ancestor else {
            return Some(ratio);
        };
        let entry = dom.node(id)?;
        match entry.kind() {
            NodeKind::Document => return Some(ratio),
            NodeKind::Element(element)
                if element.namespace == Namespace::Html
                    && element.shadow_root.is_none()
                    && styles
                        .get(&id)
                        .is_some_and(|style| block(style) && plain(style)) => {}
            _ => return None,
        }
        ancestor = entry.parent();
    }
    None
}

fn natural_svg_block_ratios(
    dom: &Dom,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    discovery: &InlineSvgDiscovery,
    diagnostics: &[InlineSvgDiagnostic],
    installed: Option<&ImageResources>,
    require_installed: bool,
) -> BTreeMap<NodeId, f32> {
    if diagnostics
        .iter()
        .any(|diagnostic| diagnostic.node.is_none())
    {
        return BTreeMap::new();
    }
    let rejected: BTreeSet<_> = diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.node)
        .collect();
    discovery
        .resources
        .iter()
        .filter_map(|resource| {
            if rejected.contains(&resource.owner) {
                return None;
            }
            if require_installed
                && !installed
                    .and_then(|images| images.get_for_node(resource.owner))
                    .is_some_and(|loaded| {
                        loaded.key == resource.key
                            && loaded.image.intrinsic_size() == resource.image.intrinsic_size()
                    })
            {
                return None;
            }
            natural_svg_block_ratio(dom, resource.owner, styles)
                .map(|ratio| (resource.owner, ratio))
        })
        .collect()
}

struct NaturalSvgLayoutImages<'a, I> {
    base: Option<&'a I>,
    ratios: &'a BTreeMap<NodeId, f32>,
}

impl<I: ImageResourceProvider> ImageResourceProvider for NaturalSvgLayoutImages<'_, I> {
    fn intrinsic_size_for_node(&self, node: NodeId) -> Option<(u32, u32)> {
        self.base?.intrinsic_size_for_node(node)
    }

    fn natural_image_aspect_ratio(&self, node: NodeId) -> Option<f32> {
        self.base?.natural_image_aspect_ratio(node)
    }

    fn natural_svg_block_ratios(&self) -> Option<&BTreeMap<NodeId, f32>> {
        Some(self.ratios)
    }
}

// Keep unmodified layout whenever the narrow corrected attempt reports a
// diagnostic. No new raster preparation or resource installation is involved.
#[allow(clippy::too_many_arguments)]
fn layout_with_natural_svg_blocks<I: ImageResourceProvider>(
    dom: &Dom,
    formatting: &FormattingTree,
    styles: &BTreeMap<NodeId, ComputedStyle>,
    options: LayoutOptions,
    text_measurer: &dyn TextMeasurer,
    images: Option<&I>,
    containers: &ContainerContext,
    ratios: &BTreeMap<NodeId, f32>,
) -> LayoutOutput {
    if !ratios.is_empty() {
        let corrected = layout_formatting_tree_with_images_and_containers(
            dom,
            formatting,
            styles,
            options,
            text_measurer,
            Some(&NaturalSvgLayoutImages {
                base: images,
                ratios,
            }),
            Some(containers),
        );
        if corrected.diagnostics.is_empty() {
            return corrected;
        }
    }
    layout_formatting_tree_with_images_and_containers(
        dom,
        formatting,
        styles,
        options,
        text_measurer,
        images,
        Some(containers),
    )
}

fn with_inline_svgs(
    images: Option<&ImageResources>,
    discovery: &InlineSvgDiscovery,
) -> (Option<ImageResources>, Vec<InlineSvgDiagnostic>) {
    let mut diagnostics = discovery.diagnostics.clone();
    if discovery.resources.is_empty() {
        return (None, diagnostics);
    }
    let mut layered = images.cloned().unwrap_or_default();
    let (_, installed) = discovery.install(&mut layered, ImageLimits::default());
    diagnostics.extend(installed);
    (Some(layered), diagnostics)
}

struct CollectedStyleSheets {
    sheets: Vec<(NodeId, StyleSheet)>,
    /// Every eligible author stylesheet's `@font-face` rules, in DOM order, so
    /// a font installer sees the same sheets the cascade does.
    font_faces: Vec<FontFaceSource>,
    diagnostics: Vec<DocumentDiagnostic>,
}

fn collect_author_style_sheets(
    dom: &Dom,
    root: NodeId,
    base_url: Option<&Url>,
    external: &ExternalStyleSheets,
    limits: DocumentLimits,
    context: &MatchContext,
) -> CollectedStyleSheets {
    let discovery = discover_author_style_slots(dom, root, base_url, limits, context);
    let mut collected = CollectedStyleSheets {
        sheets: Vec::new(),
        font_faces: Vec::new(),
        diagnostics: discovery.diagnostics,
    };
    let mut style_bytes = 0_usize;
    let mut embedded_sheet_count = 0_usize;

    for slot in discovery.slots {
        if !slot.eligibility.is_eligible() {
            continue;
        }
        match slot.source {
            AuthorStyleSource::Embedded => collect_style_element(
                dom,
                slot.owner,
                base_url,
                limits,
                context,
                &mut embedded_sheet_count,
                &mut style_bytes,
                &mut collected,
            ),
            AuthorStyleSource::External {
                resolved_url: Some(requested_url),
                ..
            } => {
                let key = ExternalStyleSheetKey::new(slot.owner, requested_url.clone());
                if let Some(sheet) = external.get(&key) {
                    // CSS Cascade 6 §3.5.4: an implicit @scope root comes from
                    // the parent of the stylesheet's owner element, and the
                    // owner of an external sheet is the <link> that loaded it.
                    // The tree context comes from the slot, so a sheet linked
                    // inside a shadow tree stays in that tree.
                    let mut sheet = sheet.clone();
                    sheet.scope_owner = Some(slot.owner);
                    sheet.tree_root = Some(slot.tree_root);
                    collected.sheets.push((slot.owner, sheet));
                } else {
                    collected.diagnostics.push(DocumentDiagnostic {
                        node: Some(slot.owner),
                        code: DocumentDiagnosticCode::ExternalStyleSheetUnsupported,
                        message: format!(
                            "external stylesheet bytes were not supplied for {requested_url}"
                        ),
                    });
                }
                // Font faces are collected even when the sheet's style rules
                // were empty, because a sheet may legitimately consist only of
                // `@font-face` rules.
                if let Some((faces, base)) = external.font_faces(&key) {
                    // CSS Cascade 5 §6/§7: a `@font-face` inside `@media` or
                    // `@supports` applies only when that condition holds. The
                    // same `MatchContext` that gates the sheet's style rules
                    // gates its faces, so a non-matching face is never planned
                    // for a fetch or installed.
                    let rules = faces.rules_matching(context);
                    if !rules.is_empty() {
                        collected
                            .font_faces
                            .push(FontFaceSource::new(Some(base.clone()), rules));
                    }
                }
            }
            AuthorStyleSource::External {
                resolved_url: None, ..
            } if base_url.is_none() => collected.diagnostics.push(DocumentDiagnostic {
                node: Some(slot.owner),
                code: DocumentDiagnosticCode::ExternalStyleSheetUnsupported,
                message: "external stylesheet requires a document base URL and supplied bytes"
                    .to_owned(),
            }),
            AuthorStyleSource::External { .. } => {}
        }
    }
    collected
}

fn discover_author_style_slots(
    dom: &Dom,
    root: NodeId,
    base_url: Option<&Url>,
    limits: DocumentLimits,
    context: &MatchContext,
) -> AuthorStyleDiscovery {
    let mut discovery = StyleDiscoveryState::new(context);
    let mut stack = vec![root];
    let mut visited_nodes = 0_usize;

    while let Some(node_id) = stack.pop() {
        if visited_nodes >= limits.max_style_discovery_nodes {
            discovery.diagnostics.push(DocumentDiagnostic {
                node: None,
                code: DocumentDiagnosticCode::StyleDiscoveryNodeLimit,
                message: "style-source discovery stopped at its DOM node limit".to_owned(),
            });
            break;
        }
        visited_nodes += 1;
        let Some(node) = dom.node(node_id) else {
            continue;
        };
        if let NodeKind::Element(element) = node.kind() {
            discovery.inspect_element(dom, node_id, element, base_url, limits);
        }
        if !matches!(node.kind(), NodeKind::Element(element) if element.local_name == "template") {
            // DOM §4.4 shadow-including tree order visits a host's shadow root
            // immediately after the host, before its light children. A shadow
            // root is not one of the host's children, so the ordinary child
            // walk never reaches it; push it last so it pops first.
            stack.extend(node.children().iter().rev().copied());
            if let Some(root) = dom.shadow_root(node_id) {
                stack.extend(dom.children(root).unwrap_or_default().iter().rev().copied());
            }
        }
    }
    discovery.finish(dom.revision())
}

/// One discovery pass over the DOM, accumulating style slots and the
/// diagnostics the limits and the media evaluator produce.
struct StyleDiscoveryState<'a> {
    slots: Vec<AuthorStyleSlot>,
    diagnostics: Vec<DocumentDiagnostic>,
    /// The media-evaluation environment every slot's `media` attribute is
    /// answered in, so one pass cannot score two slots against different
    /// viewports.
    context: &'a MatchContext,
    source_order: usize,
    external_count: usize,
    external_url_bytes: usize,
    slot_limit_reported: bool,
    external_limit_reported: bool,
    external_bytes_limit_reported: bool,
}

impl<'a> StyleDiscoveryState<'a> {
    const fn new(context: &'a MatchContext) -> Self {
        Self {
            slots: Vec::new(),
            diagnostics: Vec::new(),
            context,
            source_order: 0,
            external_count: 0,
            external_url_bytes: 0,
            slot_limit_reported: false,
            external_limit_reported: false,
            external_bytes_limit_reported: false,
        }
    }

    fn inspect_element(
        &mut self,
        dom: &Dom,
        node: NodeId,
        element: &ElementData,
        base_url: Option<&Url>,
        limits: DocumentLimits,
    ) {
        let tree_root = dom.root_node(node, false);
        if element.local_name == "style" {
            let eligibility = style_eligibility(node, element, &mut self.diagnostics, self.context);
            self.push_slot(
                AuthorStyleSlot {
                    owner: node,
                    tree_root,
                    source_order: self.source_order,
                    source: AuthorStyleSource::Embedded,
                    eligibility,
                },
                limits,
            );
            self.source_order = self.source_order.saturating_add(1);
        } else if element.local_name == "link"
            && is_stylesheet_link(element)
            && let Some(href) = attribute(element, "href")
        {
            self.discover_external(node, tree_root, element, href, base_url, limits);
        }
    }

    fn discover_external(
        &mut self,
        node: NodeId,
        tree_root: NodeId,
        element: &ElementData,
        href: &str,
        base_url: Option<&Url>,
        limits: DocumentLimits,
    ) {
        let source_order = self.source_order;
        self.source_order = self.source_order.saturating_add(1);
        let eligibility = style_eligibility(node, element, &mut self.diagnostics, self.context);
        if self.external_count >= limits.max_external_style_sheets {
            self.report_external_count_limit(node);
            return;
        }
        let Some(next_url_bytes) = self.external_url_bytes.checked_add(href.len()) else {
            self.report_external_bytes_limit(node);
            return;
        };
        if next_url_bytes > limits.max_external_style_url_bytes {
            self.report_external_bytes_limit(node);
            return;
        }

        self.external_count += 1;
        self.external_url_bytes = next_url_bytes;
        let resolved_url = resolve_style_url(base_url, href);
        if base_url.is_some() && resolved_url.is_none() && eligibility.is_eligible() {
            self.diagnostics.push(DocumentDiagnostic {
                node: Some(node),
                code: DocumentDiagnosticCode::ExternalStyleSheetUnresolved,
                message: format!("could not resolve external stylesheet URL {href:?}"),
            });
        }
        self.push_slot(
            AuthorStyleSlot {
                owner: node,
                tree_root,
                source_order,
                source: AuthorStyleSource::External {
                    href: href.to_owned(),
                    resolved_url,
                },
                eligibility,
            },
            limits,
        );
    }

    fn push_slot(&mut self, slot: AuthorStyleSlot, limits: DocumentLimits) {
        if self.slots.len() < limits.max_author_style_slots {
            self.slots.push(slot);
        } else if !self.slot_limit_reported {
            self.diagnostics.push(DocumentDiagnostic {
                node: Some(slot.owner),
                code: DocumentDiagnosticCode::AuthorStyleSlotLimit,
                message: "author stylesheet slot limit exceeded".to_owned(),
            });
            self.slot_limit_reported = true;
        }
    }

    fn report_external_count_limit(&mut self, node: NodeId) {
        if !self.external_limit_reported {
            self.diagnostics.push(DocumentDiagnostic {
                node: Some(node),
                code: DocumentDiagnosticCode::ExternalStyleSheetLimit,
                message: "external stylesheet discovery count limit exceeded".to_owned(),
            });
            self.external_limit_reported = true;
        }
    }

    fn report_external_bytes_limit(&mut self, node: NodeId) {
        if !self.external_bytes_limit_reported {
            self.diagnostics.push(DocumentDiagnostic {
                node: Some(node),
                code: DocumentDiagnosticCode::ExternalStyleSheetUrlBytesLimit,
                message: "external stylesheet URL byte limit exceeded".to_owned(),
            });
            self.external_bytes_limit_reported = true;
        }
    }

    fn finish(self, revision: DomRevision) -> AuthorStyleDiscovery {
        AuthorStyleDiscovery {
            revision,
            slots: self.slots,
            diagnostics: self.diagnostics,
        }
    }
}

/// Resolve one just-inserted link with the same media and type checks as discovery.
#[must_use]
pub fn streaming_stylesheet_url(node: NodeId, element: &ElementData, base: &Url) -> Option<Url> {
    let href = attribute(element, "href")?;
    if href.len() > DocumentLimits::default().max_external_style_url_bytes
        || !is_stylesheet_link(element)
        || !style_eligibility(node, element, &mut Vec::new(), &MatchContext::default())
            .is_eligible()
    {
        return None;
    }
    resolve_style_url(Some(base), href)
}

fn is_stylesheet_link(element: &ElementData) -> bool {
    attribute(element, "rel").is_some_and(|rel| {
        rel.split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("stylesheet"))
    })
}

fn style_eligibility(
    node: NodeId,
    element: &ElementData,
    diagnostics: &mut Vec<DocumentDiagnostic>,
    context: &MatchContext,
) -> AuthorStyleEligibility {
    let type_is_css = !attribute(element, "type").is_some_and(|kind| {
        !kind.trim().is_empty() && !kind.trim().eq_ignore_ascii_case("text/css")
    });
    if !type_is_css {
        diagnostics.push(DocumentDiagnostic {
            node: Some(node),
            code: DocumentDiagnosticCode::NonCssStyleType,
            message: "an author stylesheet slot with a non-CSS type was not applied".to_owned(),
        });
    }
    let media = evaluate_screen_media(attribute(element, "media"), context);
    if media.has_unsupported_query {
        diagnostics.push(DocumentDiagnostic {
            node: Some(node),
            code: DocumentDiagnosticCode::MediaQueryUnsupported,
            message: "the media list names a feature or syntax the media evaluator cannot answer"
                .to_owned(),
        });
    }
    AuthorStyleEligibility {
        type_is_css,
        media_matches: media.matches,
        media_fully_supported: !media.has_unsupported_query,
    }
}

fn resolve_style_url(base_url: Option<&Url>, href: &str) -> Option<Url> {
    let href = href.trim();
    match base_url {
        Some(base_url) => base_url.join(href).ok(),
        None => Url::parse(href).ok(),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "the arguments are the collection pass's existing state plus the match context the face conditions need"
)]
fn collect_style_element(
    dom: &Dom,
    node_id: NodeId,
    base_url: Option<&Url>,
    limits: DocumentLimits,
    context: &MatchContext,
    embedded_sheet_count: &mut usize,
    style_bytes: &mut usize,
    collected: &mut CollectedStyleSheets,
) {
    let Some(node) = dom.node(node_id) else {
        return;
    };
    if *embedded_sheet_count >= limits.max_embedded_style_sheets {
        collected.diagnostics.push(DocumentDiagnostic {
            node: Some(node_id),
            code: DocumentDiagnosticCode::EmbeddedStyleLimit,
            message: "embedded stylesheet count limit exceeded".to_owned(),
        });
        return;
    }

    let remaining_bytes = limits.max_embedded_style_bytes.saturating_sub(*style_bytes);
    let Some(css) = descendant_text_with_limit(dom, node, remaining_bytes) else {
        collected.diagnostics.push(style_bytes_diagnostic(node_id));
        return;
    };
    let Some(next_style_bytes) = style_bytes.checked_add(css.len()) else {
        collected.diagnostics.push(style_bytes_diagnostic(node_id));
        return;
    };
    *style_bytes = next_style_bytes;
    *embedded_sheet_count += 1;
    let mut sheet = parse_stylesheet(&css);
    // CSS Cascade 6 §3.5.4: an `@scope` with no `<scope-start>` is rooted at
    // the parent element of the stylesheet's owner node, which is this
    // `<style>` element. CSS Shadow 1 §3.2.1: the sheet belongs to the node
    // tree that contains it, recorded here so the cascade can keep document
    // and shadow-tree author sheets apart.
    sheet.scope_owner = Some(node_id);
    sheet.tree_root = Some(dom.root_node(node_id, false));
    collected.sheets.push((node_id, sheet));
    // CSS Fonts 4 §4.3.2: a `<style>` element's `@font-face` `src` URLs
    // resolve against the document's base URL, not against the `<style>`
    // element's own position.
    let (faces, problems) = parse_font_faces(&css);
    for problem in problems {
        collected.diagnostics.push(DocumentDiagnostic {
            node: Some(node_id),
            code: DocumentDiagnosticCode::FontFaceProblem,
            message: problem.to_string(),
        });
    }
    // CSS Cascade 5 §6/§7: the face's conditions are evaluated in the same
    // environment as the sheet's style rules. A face under a false `@media`,
    // `@supports` or `print` query is not a face for this render, so its URL is
    // never offered to the fetch planner.
    let rules = faces.rules_matching(context);
    if !rules.is_empty() {
        collected
            .font_faces
            .push(FontFaceSource::new(base_url.cloned(), rules));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MediaEvaluation {
    matches: bool,
    has_unsupported_query: bool,
}

/// Evaluate an author stylesheet's `media` attribute for a screen rendering.
///
/// Both answers come from the cascade's own evaluator, which is the only
/// evaluator that decides whether the sheet's rules apply. There is
/// deliberately no second parse here: a private copy that only understood
/// media *types* called every feature-bearing query unsupported - the next
/// word after `screen` is `and` - so `@media (min-width: 768px)` on a real
/// page produced a false `MediaQueryUnsupported` warning, and its sheet was
/// dropped rather than applied. One evaluator, one answer: a query reported
/// here as unsupported is one the cascade genuinely cannot evaluate, and a
/// query that matches here is one whose rules really were gathered.
fn evaluate_screen_media(media: Option<&str>, context: &MatchContext) -> MediaEvaluation {
    let Some(media) = media.map(str::trim).filter(|media| !media.is_empty()) else {
        return MediaEvaluation {
            matches: true,
            has_unsupported_query: false,
        };
    };
    MediaEvaluation {
        matches: media_query_list_matches(media, context),
        has_unsupported_query: !media_query_list_is_supported(media),
    }
}

fn descendant_text_with_limit(dom: &Dom, root: &Node, max_bytes: usize) -> Option<String> {
    let mut text = String::with_capacity(max_bytes.min(4_096));
    let mut stack = root.children().iter().rev().copied().collect::<Vec<_>>();
    while let Some(node) = stack.pop() {
        let Some(node) = dom.node(node) else {
            continue;
        };
        if let NodeKind::Text(data) = node.kind() {
            if text
                .len()
                .checked_add(data.len())
                .is_none_or(|length| length > max_bytes)
            {
                return None;
            }
            text.push_str(data);
        }
        stack.extend(node.children().iter().rev().copied());
    }
    Some(text)
}

fn attribute<'a>(element: &'a ElementData, name: &str) -> Option<&'a str> {
    element
        .attributes
        .iter()
        .find(|attribute| attribute.namespace.is_none() && attribute.local_name == name)
        .map(|attribute| attribute.value.as_str())
}

fn style_bytes_diagnostic(node: NodeId) -> DocumentDiagnostic {
    DocumentDiagnostic {
        node: Some(node),
        code: DocumentDiagnosticCode::EmbeddedStyleBytesLimit,
        message: "embedded stylesheet byte limit exceeded".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AuthorStyleSlot, AuthorStyleSource, Document, DocumentBackends, DocumentDiagnosticCode,
        DocumentLimits, DocumentRenderOptions, DocumentRenderOutput, ExternalStyleSheetKey,
        ExternalStyleSheets,
    };
    use crate::css::computed::ComputedValue;
    use crate::css::selector::{
        ColorScheme, InteractionState, MatchContext, parse_selector_list, select_all,
    };
    use crate::css::transition::TransitionState;
    use crate::dom::{Dom, NodeId, NodeKind, ShadowRootMode, SlotAssignmentMode};
    use crate::image::{DecodedImage, ImageLimits, ImageResources, discover_images};
    use crate::layout::{FragmentKind, PhysicalPoint, PhysicalSize};
    use crate::paint::{Color, DisplayCommand};
    use url::Url;

    #[test]
    fn html_legacy_alignment_hints_center_nested_tables_but_not_ordinary_css_blocks() {
        let document = Document::parse(
            "<!doctype html><style>html,body{margin:0}main{width:600px}table{width:300px} .narrow{width:200px;height:20px} #normal{text-align:center}</style><main><center><form><table id=legacy><tr><td>a</td></tr></table><div class=narrow id=centered></div></form></center><div align=right><div id=right class=narrow></div></div><div id=normal><div id=css class=narrow></div></div></main>",
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        for (selector, x) in [
            ("#legacy", 150.0),
            ("#centered", 200.0),
            ("#right", 400.0),
            ("#css", 0.0),
        ] {
            let node = target_id(document.dom(), selector);
            let rect = output
                .layout
                .fragments
                .iter()
                .find(|fragment| fragment.source == Some(node))
                .expect("box")
                .rect;
            assert!((rect.origin.x - x).abs() < 0.001, "{selector}: {rect:?}");
        }
    }

    #[test]
    fn active_dependency_summary_covers_inactive_rules_and_parse_uncertainty() {
        for css in [
            "@media (min-width: 99999px) { div:active { color: red } }",
            "div:is(.one, :active) { color: red }",
            "@scope (main) { div { color: red } }",
            "div:some-unknown-pseudo { color: red }",
            "div { broken }",
        ] {
            let document =
                Document::parse(&format!("<!doctype html><style>{css}</style><div>x</div>"));
            let output = document.render_reference(DocumentRenderOptions::default());
            assert!(output.hover_dependencies.active_may_affect(), "{css}");
        }
        let document =
            Document::parse("<!doctype html><style>div:hover { color: red }</style><div>x</div>");
        assert!(
            !document
                .render_reference(DocumentRenderOptions::default())
                .hover_dependencies
                .active_may_affect()
        );
    }

    #[test]
    #[allow(
        clippy::float_cmp,
        reason = "CSSOM must exactly preserve integral layout metrics and the stored scroll extents"
    )]
    fn layout_only_cssom_snapshot_matches_the_full_document_layout() {
        let document = Document::parse(
            r#"<!doctype html>
<style>
#outer { container-type:inline-size; width: 300px; }
#box { width: 50%; border: 4px solid black; padding: 8px; overflow: auto; height: 65px; }
@container (min-width: 200px) { #box { width: 65%; } }
#inside { width: 350px; height: 130px; }
</style>
<div id="outer"><div id="box"><div id="inside"></div></div></div>"#,
        );
        for (scrollbar_metrics, client_width, client_height) in [
            (
                crate::layout::ScrollbarMetrics {
                    normal: 0.0,
                    thin: 0.0,
                },
                211.0,
                81.0,
            ),
            (
                crate::layout::ScrollbarMetrics {
                    normal: 15.0,
                    thin: 10.0,
                },
                196.0,
                66.0,
            ),
        ] {
            let options = DocumentRenderOptions {
                layout: crate::layout::LayoutOptions {
                    scrollbar_metrics,
                    ..crate::layout::LayoutOptions::default()
                },
                ..DocumentRenderOptions::default()
            };
            let backends = DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            };
            let url = Url::parse("https://layout.example/").unwrap();
            let sheets = ExternalStyleSheets::default();
            let images = ImageResources::default();
            let interaction = InteractionState::default();
            let full = document.render_with_interaction_and_transitions(
                options,
                backends,
                &url,
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
            );
            let cssom = super::layout_document_geometry(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
            );
            let style_only = super::computed_document_styles_for_cssom(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
            );
            assert_eq!(
                style_only, full.styles,
                "container-dependent CSSOM values must retain layout feedback"
            );
            assert_eq!(cssom.layout.fragments, full.layout.fragments);
            assert_eq!(
                cssom.styles, full.styles,
                "CSSOM must use the exact cascade snapshot paired with layout"
            );
            let metrics = super::element_metrics_from_layout(&cssom.layout.fragments);
            let box_metrics = &metrics[&target_id(document.dom(), "#box").as_u64()];
            assert_eq!(box_metrics.client_width, client_width);
            assert_eq!(box_metrics.client_height, client_height);
            assert_eq!(box_metrics.border.width, 219.0);
            assert_eq!(box_metrics.client_left, 4.0);
            // Preserve the overlay oracle, and independently verify the classic
            // geometry against the browser's actual client/scroll metrics.
            assert_eq!(box_metrics.scroll_width, 366.0);
            assert_eq!(box_metrics.scroll_height, 146.0);
            let box_source = target_id(document.dom(), "#box");
            let painted_box = full
                .layout
                .fragments
                .reachable_fragments()
                .find(|fragment| fragment.source == Some(box_source))
                .unwrap();
            let scrollport = full.layout.fragments.scrollport(painted_box.id).unwrap();
            assert_eq!(box_metrics.scroll_width, scrollport.scrollable.width);
            assert_eq!(box_metrics.scroll_height, scrollport.scrollable.height);
        }
    }

    #[test]
    fn style_only_cssom_matches_paint_without_measuring_final_text_layout() {
        struct NoMeasure;
        impl crate::layout::TextMeasurer for NoMeasure {
            fn measure(
                &self,
                _: &str,
                _: crate::layout::TextStyle<'_>,
            ) -> crate::layout::TextMeasure {
                panic!("a non-container style query must not measure text")
            }
        }
        let document = Document::parse(
            r"<!doctype html><style>
            :root { --size: 17px; }
            #target { font-size: var(--size); color: blue; animation: ink 2s linear both; }
            #target::before { content:'prefix'; color: red; }
            @keyframes ink { from { opacity: .2 } to { opacity: 1 } }
            @media (min-width: 200px) { #target { margin-left: 5px } }
            </style><div id=target>live text</div>",
        );
        let options = DocumentRenderOptions {
            animation_time: 1.0,
            ..DocumentRenderOptions::default()
        };
        let backends = DocumentBackends {
            text_measurer: &crate::layout::SimpleTextMeasurer,
            text_shaper: &crate::paint::ReferenceTextShaper,
            glyph_masks: &crate::paint::NoGlyphMasks,
            font_face_installer: None,
        };
        let url = Url::parse("https://layout.example/").unwrap();
        let sheets = ExternalStyleSheets::default();
        let images = ImageResources::default();
        let interaction = InteractionState::default();
        let painted = document.render_with_interaction_and_transitions(
            options,
            backends,
            &url,
            &sheets,
            &images,
            &interaction,
            &mut TransitionState::default(),
        );
        let styles = super::computed_document_styles_for_cssom(
            document.dom(),
            document.dom().document(),
            document.quirks_mode(),
            options,
            DocumentBackends {
                text_measurer: &NoMeasure,
                ..backends
            },
            Some(&url),
            &sheets,
            &images,
            &interaction,
            &mut TransitionState::default(),
        );
        assert_eq!(styles, painted.styles);
    }

    #[test]
    fn cached_cssom_styles_match_full_cascade_across_attribute_and_context_changes() {
        let mut document = Document::parse(
            r"<!doctype html><style>
            #target{width:var(--size,10px)} #target.changed + #next{color:red}
            #target:hover{padding:4px} @media(min-width:500px){#next{width:80px}}
            </style><div id=target>one</div><div id=next>two</div>",
        );
        let target = target_id(document.dom(), "#target");
        let base_url = Url::parse("https://layout.example/").unwrap();
        let sheets = ExternalStyleSheets::default();
        let images = ImageResources::default();
        let mut interaction = InteractionState::default();
        let backends = DocumentBackends {
            text_measurer: &crate::layout::SimpleTextMeasurer,
            text_shaper: &crate::paint::ReferenceTextShaper,
            glyph_masks: &crate::paint::NoGlyphMasks,
            font_face_installer: None,
        };
        let mut options = DocumentRenderOptions::default();
        let mut cache = None;
        for step in 0..5 {
            match step {
                1 => document
                    .dom_mut()
                    .set_attribute(target, "style", "--size:31px")
                    .unwrap(),
                2 => document
                    .dom_mut()
                    .set_attribute(target, "class", "changed")
                    .unwrap(),
                3 => interaction.hovered = vec![target].into_iter().collect(),
                4 => options.layout.viewport.width = 300.0,
                _ => {}
            }
            let cached = super::computed_document_styles_for_cssom_cached(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&base_url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
                &mut cache,
            );
            let full = super::computed_document_styles_for_cssom(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&base_url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
            );
            assert_eq!(cached, full, "style step {step}");
            assert!(
                cache.is_some(),
                "bounded static document can retain exact style proof"
            );
            let reused_layout = super::layout_document_geometry_cached(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&base_url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
                &mut cache,
            );
            let layout = super::layout_document_geometry(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&base_url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
            );
            assert_eq!(
                reused_layout.styles, layout.styles,
                "layout style step {step}"
            );
            assert_eq!(
                reused_layout.layout.fragments, layout.layout.fragments,
                "layout step {step}"
            );
        }
    }

    #[test]
    fn cached_cssom_and_layout_resolve_responsive_fonts_after_each_viewport_change() {
        let document = Document::parse(
            "<!doctype html><html style='font-size:2vw'><style>html,body,div{margin:0;padding:0}#child{font-size:150%;line-height:1.5}</style><body><div id=child>Abc</div></body></html>",
        );
        let root = target_id(document.dom(), "html");
        let child = target_id(document.dom(), "#child");
        let base_url = Url::parse("https://layout.example/").unwrap();
        let sheets = ExternalStyleSheets::default();
        let images = ImageResources::default();
        let interaction = InteractionState::default();
        let backends = DocumentBackends {
            text_measurer: &crate::layout::SimpleTextMeasurer,
            text_shaper: &crate::paint::ReferenceTextShaper,
            glyph_masks: &crate::paint::NoGlyphMasks,
            font_face_installer: None,
        };
        let mut options = DocumentRenderOptions::default();
        let mut cache = None;
        for (width, root_size, child_size, height) in [
            (400.0, "8px", "12px", 18.0_f32),
            (800.0, "16px", "24px", 36.0),
            (1200.0, "24px", "36px", 54.0),
            (400.0, "8px", "12px", 18.0),
        ] {
            options.layout.viewport.width = width;
            options.layout.viewport.height = 690.0;
            let styles = super::computed_document_styles_for_cssom_cached(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&base_url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
                &mut cache,
            );
            assert_eq!(
                styles[&root].get("font-size").unwrap().css_text(),
                root_size
            );
            assert_eq!(
                styles[&child].get("font-size").unwrap().css_text(),
                child_size
            );
            let layout = super::layout_document_geometry_cached(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&base_url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
                &mut cache,
            );
            let full = super::layout_document_geometry(
                document.dom(),
                document.dom().document(),
                document.quirks_mode(),
                options,
                backends,
                Some(&base_url),
                &sheets,
                &images,
                &interaction,
                &mut TransitionState::default(),
            );
            assert_eq!(layout.styles, full.styles, "viewport {width}");
            assert_eq!(
                layout.layout.fragments, full.layout.fragments,
                "viewport {width}"
            );
            let metrics = super::element_metrics_from_layout(&layout.layout.fragments);
            assert_eq!(
                metrics[&child.as_u64()].border.height.to_bits(),
                height.to_bits(),
                "viewport {width}"
            );
        }
    }

    #[test]
    fn cssom_geometry_excludes_abandoned_fragments_and_unions_real_split_boxes() {
        use crate::layout::{
            BoxGeometry, EdgeSizes, Fragment, FragmentId, FragmentTree, PhysicalRect,
        };
        let document =
            Document::parse("<!doctype html><div id='live'></div><div id='orphan'></div>");
        let output = document.render_reference(DocumentRenderOptions::default());
        let formatting_node = output.formatting.root();
        let live = target_id(document.dom(), "#live");
        let orphan = target_id(document.dom(), "#orphan");
        let box_fragment = |index, source, rect, children| Fragment {
            id: FragmentId::from_index(index),
            formatting_node,
            source,
            rect,
            kind: FragmentKind::Box(BoxGeometry {
                margin: EdgeSizes::default(),
                border: EdgeSizes::default(),
                padding: EdgeSizes::default(),
                content_rect: rect,
            }),
            children,
        };
        let tree = FragmentTree::new(
            document.dom().revision(),
            PhysicalSize {
                width: 800.0,
                height: 600.0,
            },
            FragmentId::from_index(0),
            vec![
                box_fragment(
                    0,
                    None,
                    PhysicalRect::new(0.0, 0.0, 800.0, 600.0),
                    [3, 4, 5, 6]
                        .into_iter()
                        .map(FragmentId::from_index)
                        .collect(),
                ),
                box_fragment(
                    1,
                    Some(live),
                    PhysicalRect::new(500.0, 500.0, 90.0, 90.0),
                    vec![],
                ),
                box_fragment(
                    2,
                    Some(orphan),
                    PhysicalRect::new(900.0, 900.0, 10.0, 10.0),
                    vec![],
                ),
                box_fragment(
                    3,
                    Some(live),
                    PhysicalRect::new(10.0, 20.0, 30.0, 10.0),
                    vec![],
                ),
                box_fragment(
                    4,
                    Some(live),
                    PhysicalRect::new(20.0, 40.0, 40.0, 10.0),
                    vec![],
                ),
                box_fragment(
                    5,
                    Some(live),
                    PhysicalRect::new(200.0, 300.0, 0.0, 10.0),
                    vec![],
                ),
                box_fragment(
                    6,
                    None,
                    PhysicalRect::new(600.0, 600.0, 100.0, 100.0),
                    vec![],
                ),
            ],
        );
        // Unreachable abandoned fragments must not enlarge the scrollport.
        assert_eq!(
            tree.scrollable_content_size,
            crate::layout::PhysicalSize {
                width: 800.0,
                height: 700.0
            }
        );
        let metrics = super::element_metrics_from_layout(&tree);
        assert_eq!(metrics.len(), 1);
        let actual = &metrics[&live.as_u64()];
        assert_eq!(
            actual.border,
            render_js::ElementRect {
                x: 10.0,
                y: 20.0,
                width: 50.0,
                height: 30.0
            }
        );
        assert_eq!(actual.fragmented_borders.as_ref().map(Vec::len), Some(3));
        assert!(!metrics.contains_key(&orphan.as_u64()));
    }

    fn target_id(dom: &Dom, selector: &str) -> NodeId {
        let selectors = parse_selector_list(selector).expect("test selector must parse");
        select_all(dom, dom.document(), &selectors, &MatchContext::default())[0]
    }

    fn typed_css(
        document: &Document,
        render: &super::DocumentRenderOutput,
        selector: &str,
        property: &str,
    ) -> String {
        let node = target_id(document.dom(), selector);
        render.styles[&node]
            .typed(property)
            .unwrap_or_else(|| panic!("{property} must have a typed computed value"))
            .to_css()
    }

    /// The computed value for a node held directly, which is how tests assert
    /// on shadow-tree elements: `target_id` walks the document tree and a
    /// shadow root is deliberately not one of its host's children.
    fn node_typed_css(
        render: &super::DocumentRenderOutput,
        node: NodeId,
        property: &str,
    ) -> String {
        render.styles[&node]
            .typed(property)
            .unwrap_or_else(|| panic!("{property} must have a typed computed value"))
            .to_css()
    }

    /// The computed value as text, for properties with no typed representation.
    ///
    /// A typed value is the better assertion where one exists, because it is
    /// the value the consumers read. `white-space` has none, so the token-level
    /// computed value is the only thing there is to assert on.
    fn computed_css(
        document: &Document,
        render: &super::DocumentRenderOutput,
        selector: &str,
        property: &str,
    ) -> String {
        let node = target_id(document.dom(), selector);
        render.styles[&node]
            .get(property)
            .map_or_else(
                || panic!("{property} must have a computed value"),
                ComputedValue::css_text,
            )
            .to_owned()
    }

    fn external_key(slot: &AuthorStyleSlot) -> ExternalStyleSheetKey {
        let AuthorStyleSource::External {
            resolved_url: Some(url),
            ..
        } = &slot.source
        else {
            panic!("expected a resolved external stylesheet slot");
        };
        ExternalStyleSheetKey::new(slot.owner, url.clone())
    }

    #[test]
    fn embedded_author_css_flows_through_layout_and_paint() {
        let document = Document::parse(
            "<!doctype html><html><head><style>\
             #card { display:block; width:120px; height:40px; background-color:#2468ac }\
             </style></head><body><div id=card>hello</div></body></html>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());

        assert_eq!(render.revision, document.dom().revision());
        assert_eq!(render.display.list.dom_revision, render.revision);
        assert_eq!(render.raster.surface.width(), 1_280);
        assert!(render.display.list.items().iter().any(|item| {
            matches!(
                item.command,
                DisplayCommand::SolidRect { color, .. }
                    if color.red == 0x24 && color.green == 0x68 && color.blue == 0xac
            )
        }));
        assert_eq!(render.diagnostics.document, []);
    }

    #[test]
    fn classic_scrollbar_paint_uses_true_active_range_and_inherited_colors() {
        let document = Document::parse(
            "<!doctype html><style>html,body{margin:0} body{scrollbar-color:red blue} #a,#b{width:100px;height:100px;background:yellow;overflow:auto} #a div{height:200px;background:green} #b{scrollbar-gutter:stable} #b div{height:20px;background:green}</style><div id=a><div></div></div><div id=b><div></div></div>",
        );
        let output = document.render_reference(DocumentRenderOptions {
            layout: crate::layout::LayoutOptions {
                viewport: PhysicalSize {
                    width: 200.,
                    height: 250.,
                },
                scrollbar_metrics: crate::layout::ScrollbarMetrics {
                    normal: 15.,
                    thin: 10.,
                },
                ..crate::layout::LayoutOptions::default()
            },
            ..DocumentRenderOptions::default()
        });
        // Actual content is clipped to the 85px client width; active track is
        // blue, thumb red. Stable empty space keeps the box's own background.
        let pixel = |x, y| output.raster.surface.pixel(x, y);
        assert_eq!(pixel(80, 80), Some(Color::rgb(0, 128, 0)));
        assert_eq!(pixel(90, 80), Some(Color::rgb(0, 0, 255)));
        assert_eq!(pixel(90, 20), Some(Color::rgb(255, 0, 0)));
        assert_eq!(pixel(90, 110), Some(Color::rgb(255, 255, 0)));
    }

    #[test]
    fn overflow_clip_margin_paints_only_real_visible_descendant_intersection() {
        let document = Document::parse(
            "<!doctype html><style>html,body{margin:0} #clip{width:100px;height:100px;overflow:clip;overflow-clip-margin:50px} #clip div{width:300px;height:50px;background:green}</style><div id=clip><div></div></div>",
        );
        let output = document.render_reference(DocumentRenderOptions {
            layout: crate::layout::LayoutOptions {
                viewport: PhysicalSize {
                    width: 250.,
                    height: 150.,
                },
                ..crate::layout::LayoutOptions::default()
            },
            ..DocumentRenderOptions::default()
        });
        assert_eq!(
            output.raster.surface.pixel(125, 25),
            Some(Color::rgb(0, 128, 0))
        );
        assert_eq!(output.raster.surface.pixel(175, 25), Some(Color::WHITE));
        let metrics = super::element_metrics_from_layout(&output.layout.fragments);
        let node = target_id(document.dom(), "#clip");
        assert!((metrics[&node.as_u64()].client_width - 100.).abs() < 0.01);
    }

    /// CSS Cascade 6 §3.5.4: an `@scope` with no `<scope-start>` is rooted at
    /// the parent of the stylesheet's owner node. The document has to supply
    /// that owner when it collects a `<style>` element or the rule has no root
    /// and applies nowhere.
    #[test]
    fn implicit_scope_uses_the_style_elements_parent() {
        let document = Document::parse(
            "<!doctype html><div id=host>\
             <style>@scope { p { color: rgb(1, 1, 1) } }</style>\
             <p id=inside>x</p></div>\
             <p id=outside>y</p>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            typed_css(&document, &render, "#inside", "color"),
            "rgb(1, 1, 1)"
        );
        assert_ne!(
            typed_css(&document, &render, "#outside", "color"),
            "rgb(1, 1, 1)"
        );
    }

    /// CSS Shadow 1 §3.2.1: a `<style>` inside a shadow tree belongs to that
    /// tree. Its rules style the tree's own elements and never the document,
    /// while the document's author rules never reach into the tree.
    #[test]
    fn a_shadow_tree_style_sheet_applies_only_inside_its_tree() {
        let mut document = Document::parse(
            "<!doctype html><style>\
             html, body { display:block; margin:0 }\
             span { background-color: rgb(255, 0, 0) !important; color: rgb(9, 9, 9) }\
             </style><div id=host><span id=light>light</span></div>\
             <span id=outside>outside</span>",
        );
        let host = target_id(document.dom(), "#host");
        let light = target_id(document.dom(), "#light");
        let outside = target_id(document.dom(), "#outside");
        let dom = document.dom_mut();
        let root = dom
            .attach_shadow(host, ShadowRootMode::Open, false, SlotAssignmentMode::Named)
            .expect("a div can host a shadow root");
        let shadow_span = dom.create_element("span");
        dom.append_child(root, shadow_span)
            .expect("append the shadow span");
        let slot = dom.create_element("slot");
        dom.append_child(root, slot).expect("append the slot");
        let style = dom.create_element("style");
        dom.append_child(root, style)
            .expect("append the shadow style");
        let text = dom.create_text(
            "span { background-color: rgb(0, 128, 0) }\
                 #light { background-color: rgb(255, 0, 255); color: rgb(255, 0, 255) }",
        );
        dom.append_child(style, text)
            .expect("append the style text");

        let render = document.render_reference(DocumentRenderOptions::default());
        // The shadow sheet styles the shadow span.
        assert_eq!(
            node_typed_css(&render, shadow_span, "background-color"),
            "rgb(0, 128, 0)"
        );
        // The document sheet does not reach into the shadow tree.
        assert_eq!(
            node_typed_css(&render, outside, "background-color"),
            "rgb(255, 0, 0)"
        );
        // The shadow sheet's `#light` rule does not leak out to the light-DOM
        // element of the same id. Its selector is more specific than the
        // document's `span` rule, so a leak would win on colour.
        assert_eq!(
            node_typed_css(&render, light, "background-color"),
            "rgb(255, 0, 0)"
        );
        assert_eq!(node_typed_css(&render, light, "color"), "rgb(9, 9, 9)");
    }

    /// CSS Shadow 1 §3.2.1: nested shadow trees are separate trees. A sheet
    /// discovered inside an inner shadow root applies there and not to the
    /// outer tree's sheet's elements, and the outer sheet does not reach in.
    #[test]
    fn nested_shadow_tree_style_sheets_stay_in_their_own_trees() {
        let mut document = Document::parse(
            "<!doctype html><style>\
             html, body { display:block; margin:0 }\
             span { color: rgb(9, 9, 9) }\
             </style><div id=outer></div><span id=outside>outside</span>",
        );
        let outer = target_id(document.dom(), "#outer");
        let outside = target_id(document.dom(), "#outside");
        let dom = document.dom_mut();
        let outer_root = dom
            .attach_shadow(
                outer,
                ShadowRootMode::Open,
                false,
                SlotAssignmentMode::Named,
            )
            .expect("a div can host a shadow root");
        let inner_host = dom.create_element("div");
        dom.append_child(outer_root, inner_host).unwrap();
        let outer_span = dom.create_element("span");
        dom.append_child(outer_root, outer_span).unwrap();
        let outer_style = dom.create_element("style");
        dom.append_child(outer_root, outer_style).unwrap();
        let outer_text = dom.create_text("span { color: rgb(1, 1, 1) }");
        dom.append_child(outer_style, outer_text).unwrap();

        let inner_root = dom
            .attach_shadow(
                inner_host,
                ShadowRootMode::Open,
                false,
                SlotAssignmentMode::Named,
            )
            .expect("a div inside a shadow tree can host a shadow root too");
        let deep_span = dom.create_element("span");
        dom.append_child(inner_root, deep_span).unwrap();
        let inner_style = dom.create_element("style");
        dom.append_child(inner_root, inner_style).unwrap();
        let inner_text = dom.create_text("span { color: rgb(2, 2, 2) }");
        dom.append_child(inner_style, inner_text).unwrap();

        let render = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(node_typed_css(&render, deep_span, "color"), "rgb(2, 2, 2)");
        assert_eq!(node_typed_css(&render, outer_span, "color"), "rgb(1, 1, 1)");
        assert_eq!(node_typed_css(&render, outside, "color"), "rgb(9, 9, 9)");
    }

    /// CSS Shadow 1 §3.2.3: `:host` and `:host(<compound-selector>)` match the
    /// host when evaluated in its shadow tree, `:host-context()` looks up the
    /// shadow-including ancestor chain, and a document sheet's `:host` matches
    /// nothing.
    #[test]
    fn host_selectors_style_the_shadow_host() {
        let mut document = Document::parse(
            "<!doctype html><style>\
             html, body { display:block; margin:0 }\
             :host { background-color: rgb(255, 0, 0) }\
             </style><section class=theme><div id=host class=card></div></section>",
        );
        let host = target_id(document.dom(), "#host");
        let dom = document.dom_mut();
        let root = dom
            .attach_shadow(host, ShadowRootMode::Open, false, SlotAssignmentMode::Named)
            .expect("a div can host a shadow root");
        let inner = dom.create_element("span");
        dom.set_attribute(inner, "class", "inner").unwrap();
        dom.append_child(root, inner).unwrap();
        let style = dom.create_element("style");
        dom.append_child(root, style).unwrap();
        let text = dom.create_text(
            ":host { background-color: rgb(10, 20, 30); color: rgb(20, 30, 40) }\
                 :host(.card) { border-top-color: rgb(1, 2, 3) }\
                 :host(.missing) { border-bottom-color: rgb(4, 5, 6) }\
                 :host-context(.theme) { border-left-color: rgb(7, 8, 9) }\
                 :host(.card) .inner { border-right-color: rgb(11, 12, 13) }",
        );
        dom.append_child(style, text).unwrap();

        let render = document.render_reference(DocumentRenderOptions::default());
        // The shadow tree's `:host` applies, and the document's `:host` did not
        // match the same element.
        assert_eq!(
            node_typed_css(&render, host, "background-color"),
            "rgb(10, 20, 30)"
        );
        assert_eq!(node_typed_css(&render, host, "color"), "rgb(20, 30, 40)");
        assert_eq!(
            node_typed_css(&render, host, "border-top-color"),
            "rgb(1, 2, 3)"
        );
        assert_ne!(
            node_typed_css(&render, host, "border-bottom-color"),
            "rgb(4, 5, 6)"
        );
        assert_eq!(
            node_typed_css(&render, host, "border-left-color"),
            "rgb(7, 8, 9)"
        );
        // `:host(.card) .inner` reaches an element inside the tree.
        assert_eq!(
            node_typed_css(&render, inner, "border-right-color"),
            "rgb(11, 12, 13)"
        );
    }

    /// CSS Shadow 1 §3.2.4: `::slotted()` styles the light-DOM elements
    /// assigned to a slot in that shadow tree, and only those. CSS Cascade 5
    /// §6.1 context ordering makes a normal document declaration beat the
    /// shadow declaration, while an important shadow declaration wins.
    #[test]
    fn slotted_selectors_style_assigned_light_children_only() {
        let mut document = Document::parse(
            "<!doctype html><style>\
             html, body { display:block; margin:0 }\
             span { color: rgb(9, 9, 9); background-color: rgb(8, 8, 8) }\
             </style><div id=host>\
             <span id=light class=x>light</span>\
             <span id=other class=y>other</span>\
             </div><span id=outside class=x>outside</span>",
        );
        let host = target_id(document.dom(), "#host");
        let light = target_id(document.dom(), "#light");
        let other = target_id(document.dom(), "#other");
        let outside = target_id(document.dom(), "#outside");
        let dom = document.dom_mut();
        let root = dom
            .attach_shadow(host, ShadowRootMode::Open, false, SlotAssignmentMode::Named)
            .expect("a div can host a shadow root");
        let slot = dom.create_element("slot");
        dom.append_child(root, slot).unwrap();
        let fallback_slot = dom.create_element("slot");
        dom.set_attribute(fallback_slot, "name", "fallback")
            .unwrap();
        let fallback = dom.create_element("span");
        dom.set_attribute(fallback, "class", "x").unwrap();
        dom.append_child(fallback_slot, fallback).unwrap();
        dom.append_child(root, fallback_slot).unwrap();
        let style = dom.create_element("style");
        dom.append_child(root, style).unwrap();
        let text = dom.create_text(
            "::slotted(.x) { color: rgb(1, 2, 3); background-color: rgb(4, 5, 6) !important }\
                 ::slotted(.missing) { color: rgb(7, 8, 9) }\
                 slot span { color: rgb(3, 3, 3) }",
        );
        dom.append_child(style, text).unwrap();

        let render = document.render_reference(DocumentRenderOptions::default());
        // Normal context ordering: the document's `span` rule is in the outer
        // tree and wins over the more specific `::slotted(.x)` even though the
        // slotted selector has higher specificity.
        assert_eq!(node_typed_css(&render, light, "color"), "rgb(9, 9, 9)");
        // Important context ordering reverses: the shadow declaration wins.
        assert_eq!(
            node_typed_css(&render, light, "background-color"),
            "rgb(4, 5, 6)"
        );
        // A light child with another class is assigned to the same slot but
        // does not match the compound selector.
        assert_eq!(node_typed_css(&render, other, "color"), "rgb(9, 9, 9)");
        // An element outside the host is not assigned to a slot at all.
        assert_eq!(node_typed_css(&render, outside, "color"), "rgb(9, 9, 9)");
        // Fallback content is not "assigned", so ::slotted() must not match it;
        // the ordinary `slot span` rule in the shadow tree does.
        assert_eq!(node_typed_css(&render, fallback, "color"), "rgb(3, 3, 3)");
    }

    /// CSS Cascade 6 §3.5.4: a `<style>` inside a shadow tree has the shadow
    /// root as its parent, so an implicit `@scope` roots at the shadow host and
    /// contains the tree's elements without leaking into the document.
    #[test]
    fn an_implicit_scope_in_a_shadow_tree_roots_at_the_host() {
        let mut document = Document::parse(
            "<!doctype html><style>\
             html, body { display:block; margin:0 }\
             p { color: rgb(9, 9, 9) }\
             </style><div id=host><p id=outside>outside</p></div>",
        );
        let host = target_id(document.dom(), "#host");
        let outside = target_id(document.dom(), "#outside");
        let dom = document.dom_mut();
        let root = dom
            .attach_shadow(host, ShadowRootMode::Open, false, SlotAssignmentMode::Named)
            .expect("a div can host a shadow root");
        let slot = dom.create_element("slot");
        dom.append_child(root, slot).unwrap();
        let shadow_p = dom.create_element("p");
        dom.append_child(root, shadow_p).unwrap();
        let style = dom.create_element("style");
        dom.append_child(root, style).unwrap();
        let text = dom.create_text("@scope { p { color: rgb(1, 2, 3) } }");
        dom.append_child(style, text).unwrap();

        let render = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(node_typed_css(&render, shadow_p, "color"), "rgb(1, 2, 3)");
        // The scoped shadow rule does not reach the document's own paragraph.
        assert_eq!(node_typed_css(&render, outside, "color"), "rgb(9, 9, 9)");
    }

    /// A `<link rel=stylesheet>` inside a shadow tree is discovered with that
    /// tree's root and its supplied bytes style only that tree.
    #[test]
    fn an_external_shadow_tree_stylesheet_keeps_its_tree_context() {
        let mut document = Document::parse(
            "<!doctype html><style>\
             html, body { display:block; margin:0 }\
             span { background-color: rgb(255, 0, 0) }\
             </style><div id=host></div>",
        );
        let host = target_id(document.dom(), "#host");
        let dom = document.dom_mut();
        let root = dom
            .attach_shadow(host, ShadowRootMode::Open, false, SlotAssignmentMode::Named)
            .expect("a div can host a shadow root");
        let shadow_span = dom.create_element("span");
        dom.append_child(root, shadow_span).unwrap();
        let link = dom.create_element("link");
        dom.set_attribute(link, "rel", "stylesheet").unwrap();
        dom.set_attribute(link, "href", "shadow.css").unwrap();
        dom.append_child(root, link).unwrap();

        let base = Url::parse("https://example.test/pages/index.html").expect("base URL");
        let discovery = document.discover_author_style_slots(&base, DocumentLimits::default());
        let slot = discovery
            .slots
            .iter()
            .find(|slot| slot.owner == link)
            .expect("the shadow link must be discovered");
        assert_eq!(slot.tree_root, root);

        let mut external = ExternalStyleSheets::default();
        external.insert_css(
            external_key(slot),
            "span { background-color: rgb(0, 128, 0) }",
        );
        let render = document.render_reference_with_external_style_sheets(
            DocumentRenderOptions::default(),
            &base,
            &external,
        );
        assert_eq!(
            node_typed_css(&render, shadow_span, "background-color"),
            "rgb(0, 128, 0)"
        );
    }

    #[test]
    fn the_dir_attribute_maps_to_direction_and_inherits() {
        let document = Document::parse(
            "<!doctype html><div id='rtl' dir='rtl'><span id='child'></span></div>\
             <div id='ltr' dir='ltr'></div>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(typed_css(&document, &render, "#rtl", "direction"), "rtl");
        assert_eq!(typed_css(&document, &render, "#child", "direction"), "rtl");
        assert_eq!(typed_css(&document, &render, "#ltr", "direction"), "ltr");
    }

    #[test]
    fn per_element_color_scheme_selects_light_dark_and_system_colors() {
        let document = Document::parse(
            "<!doctype html><style>\
             html, body { margin:0 }\
             #light { display:block; width:10px; height:10px; color-scheme:light; \
                      background-color:light-dark(rgb(1 2 3), rgb(4 5 6)); \
                      border-top:2px solid canvas }\
             #dark { display:block; width:10px; height:10px; color-scheme:dark; \
                     border-top:2px solid canvas }\
             #child { display:block; width:10px; height:10px; \
                      background-color:light-dark(rgb(1 2 3), rgb(4 5 6)) }\
             </style><div id=light></div><div id=dark><span id=child></span></div>",
        );
        let render = document.render_reference(DocumentRenderOptions {
            color_scheme: ColorScheme::Dark,
            ..DocumentRenderOptions::default()
        });
        let backgrounds = render
            .display
            .list
            .items()
            .iter()
            .filter_map(|item| match item.command {
                DisplayCommand::SolidRect { color, .. } => Some(color),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            backgrounds.contains(&Color::rgb(1, 2, 3)),
            "light color-scheme selects the light light-dark() arm: {backgrounds:?}"
        );
        assert!(
            backgrounds.contains(&Color::rgb(4, 5, 6)),
            "dark color-scheme selects the dark light-dark() arm: {backgrounds:?}"
        );
        let borders = render
            .display
            .list
            .items()
            .iter()
            .filter_map(|item| match &item.command {
                DisplayCommand::Border(border) => Some(border.colors[0]),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            borders.contains(&Color::WHITE),
            "light canvas is white: {borders:?}"
        );
        assert!(
            borders.contains(&Color::rgb(18, 18, 18)),
            "dark canvas uses the system palette: {borders:?}"
        );
    }

    #[test]
    fn dark_preference_preserves_unstyled_ink_and_paints_opted_in_canvas() {
        let render = |css| {
            Document::parse(&format!("<!doctype html><style>{css}</style><p>Test</p>"))
                .render_reference(DocumentRenderOptions {
                    color_scheme: ColorScheme::Dark,
                    ..DocumentRenderOptions::default()
                })
        };
        for (css, background, ink) in [
            ("", Color::WHITE, Color::BLACK),
            (
                "html { color-scheme:light dark }",
                Color::rgb(18, 18, 18),
                Color::WHITE,
            ),
        ] {
            let frame = render(css);
            assert_eq!(frame.raster.surface.pixel(0, 0), Some(background));
            assert!(frame.display.list.items().iter().any(|item| {
                matches!(&item.command, DisplayCommand::GlyphRun(run) if run.color == ink && !run.glyphs.is_empty())
            }), "missing visible text with {css:?}");
        }
    }

    #[test]
    fn html_body_color_reaches_viewport_once_when_root_is_transparent() {
        let render = |css| {
            Document::parse(&format!(
                "<!doctype html><style>body {{margin:10px;height:50px;background:rgba(255,0,0,0.5)}}{css}</style><body></body>"
            )).render_reference(DocumentRenderOptions::default())
        };
        let frame = render("");
        let edge = frame.raster.surface.pixel(0, 0);
        assert_ne!(edge, Some(Color::WHITE));
        assert_eq!(edge, frame.raster.surface.pixel(20, 20));
        let frame = render("html {background:blue}");
        assert_eq!(
            frame.raster.surface.pixel(0, 0),
            Some(Color::rgb(0, 0, 255))
        );
        assert_ne!(
            frame.raster.surface.pixel(20, 20),
            frame.raster.surface.pixel(0, 0)
        );
    }

    /// Media queries read the preference even when the element uses normal.
    #[test]
    fn the_used_color_scheme_drives_media_and_light_dark() {
        let document = Document::parse(
            "<!doctype html><style>\
             html, body { margin:0 }\
             #a { display:block; width:10px; height:10px; color-scheme:light dark; \
                  background-color: light-dark(rgb(1 2 3), rgb(4 5 6)) }\
             #b { display:block; width:10px; height:10px; \
                  background-color: rgb(10 10 10) }\
             @media (prefers-color-scheme: dark) { \
               #b { background-color: rgb(20 20 20) } }\
             </style><div id=a></div><div id=b></div>",
        );
        let light = document.render_reference(DocumentRenderOptions::default());
        let dark = document.render_reference(DocumentRenderOptions {
            color_scheme: ColorScheme::Dark,
            ..DocumentRenderOptions::default()
        });
        let painted = |render: &super::DocumentRenderOutput| {
            render
                .display
                .list
                .items()
                .iter()
                .filter_map(|item| match item.command {
                    DisplayCommand::SolidRect { color, .. } => Some(color),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let light_colors = painted(&light);
        assert!(
            light_colors.contains(&Color::rgb(1, 2, 3)),
            "light arm of light-dark(): {light_colors:?}"
        );
        assert!(
            light_colors.contains(&Color::rgb(10, 10, 10)),
            "light prefers-color-scheme: {light_colors:?}"
        );
        let dark_colors = painted(&dark);
        assert!(
            dark_colors.contains(&Color::rgb(4, 5, 6)),
            "dark arm of light-dark(): {dark_colors:?}"
        );
        assert!(
            dark_colors.contains(&Color::rgb(20, 20, 20)),
            "dark prefers-color-scheme: {dark_colors:?}"
        );
    }

    /// The selector engine has always read `MatchContext`'s dynamic fields,
    /// but every rendering entry point used to build that context with only a
    /// viewport and quirks mode. This exercises the host seam end to end:
    /// the same document must paint the base declaration with no interaction,
    /// and each supplied state must reach the cascade under its pseudo-class.
    #[test]
    fn host_interaction_state_reaches_dynamic_pseudo_class_cascade() {
        let document = Document::parse(
            "<!doctype html><style>\
             #target { color: rgb(1, 1, 1) }\
             #target:hover { color: rgb(2, 2, 2) }\
             #target:active { color: rgb(3, 3, 3) }\
             #target:focus { color: rgb(4, 4, 4) }\
             #target:focus-visible { color: rgb(7, 7, 7) }\
             #target:target { color: rgb(5, 5, 5) }\
             #parent:focus-within #child { color: rgb(6, 6, 6) }\
             </style><div id=parent><div id=target tabindex=0></div>\
             <span id=child></span></div>",
        );
        let base_url = Url::parse("https://example.test/index.html").expect("base URL");
        let external = ExternalStyleSheets::default();
        let images = ImageResources::default();
        let target = target_id(document.dom(), "#target");
        let render = |interaction: &InteractionState| {
            document.render_with_interaction(
                DocumentRenderOptions::default(),
                DocumentBackends {
                    text_measurer: &crate::layout::SimpleTextMeasurer,
                    text_shaper: &crate::paint::ReferenceTextShaper,
                    glyph_masks: &crate::paint::NoGlyphMasks,
                    font_face_installer: None,
                },
                &base_url,
                &external,
                &images,
                interaction,
            )
        };

        let idle = InteractionState::default();
        assert_eq!(
            typed_css(&document, &render(&idle), "#target", "color"),
            "rgb(1, 1, 1)"
        );

        for (interaction, expected) in [
            (
                InteractionState {
                    hovered: [target].into_iter().collect(),
                    ..InteractionState::default()
                },
                "rgb(2, 2, 2)",
            ),
            (
                InteractionState {
                    active: [target].into_iter().collect(),
                    ..InteractionState::default()
                },
                "rgb(3, 3, 3)",
            ),
            (
                InteractionState {
                    focused: Some(target),
                    ..InteractionState::default()
                },
                "rgb(4, 4, 4)",
            ),
            (
                InteractionState {
                    focused: Some(target),
                    focus_visible: Some(target),
                    ..InteractionState::default()
                },
                "rgb(7, 7, 7)",
            ),
            (
                InteractionState {
                    target: Some(target),
                    ..InteractionState::default()
                },
                "rgb(5, 5, 5)",
            ),
        ] {
            assert_eq!(
                typed_css(&document, &render(&interaction), "#target", "color"),
                expected
            );
        }

        let focused = InteractionState {
            focused: Some(target),
            ..InteractionState::default()
        };
        assert_eq!(
            typed_css(&document, &render(&focused), "#child", "color"),
            "rgb(6, 6, 6)"
        );
    }

    #[test]
    fn video_ua_contain_does_not_change_img_or_author_object_fit() {
        let doc = Document::parse(
            "<!doctype html><video id=video></video><img id=image><video id=override style='object-fit:fill;object-position:right 10px bottom 20px'></video>",
        );
        let out = doc.render_reference(DocumentRenderOptions::default());
        assert_eq!(typed_css(&doc, &out, "#video", "object-fit"), "contain");
        assert_eq!(typed_css(&doc, &out, "#image", "object-fit"), "fill");
        assert_eq!(typed_css(&doc, &out, "#override", "object-fit"), "fill");
        assert_eq!(
            typed_css(&doc, &out, "#override", "object-position"),
            "calc(100% - 10px) calc(100% - 20px)"
        );
        assert_eq!(
            typed_css(&doc, &out, "#video", "object-position"),
            "50% 50%"
        );
    }

    #[test]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test image coordinates are small, finite, non-negative CSS pixel positions"
    )]
    fn decoded_image_preserves_ratio_and_paints_pixels() {
        let document = Document::parse(
            "<!doctype html><style>body{margin:0}img{width:8px}</style><img src=hero.png>",
        );
        let url = Url::parse("https://example.test/").unwrap();
        let key = discover_images(document.dom(), &url, ImageLimits::default()).resources[0]
            .key
            .clone();
        let image =
            DecodedImage::from_pixels(2, 1, vec![Color::rgb(255, 0, 0), Color::rgb(0, 0, 255)])
                .unwrap();
        let mut images = ImageResources::default();
        images.insert(key, image, ImageLimits::default()).unwrap();
        let render = document.render_with_images(
            DocumentRenderOptions::default(),
            super::DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
            &images,
        );
        let node = target_id(document.dom(), "img");
        let size = render
            .layout
            .fragments
            .iter()
            .find_map(
                |fragment| match (&fragment.kind, fragment.source == Some(node)) {
                    (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size),
                    _ => None,
                },
            )
            .unwrap();
        assert_eq!(
            size,
            PhysicalSize {
                width: 8.0,
                height: 4.0
            }
        );
        let destination = render
            .display
            .list
            .items()
            .iter()
            .find_map(|item| match item.command {
                DisplayCommand::Image(image) => Some(image.destination),
                _ => None,
            })
            .unwrap();
        let sample_y = destination.origin.y as u32 + 1;
        assert_eq!(
            render
                .raster
                .surface
                .pixel(destination.origin.x as u32 + 1, sample_y),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(
            render
                .raster
                .surface
                .pixel(destination.origin.x as u32 + 6, sample_y),
            Some(Color::rgb(0, 0, 255))
        );
    }

    #[test]
    fn dimensionless_svg_image_keeps_column_flex_default_height() {
        let document = Document::parse(
            "<!doctype html><style>body{margin:0}.container{display:flex;flex-direction:column;width:150px;height:0}img{background:green}</style><div class=container><img src=dimensionless.svg></div>",
        );
        let url = Url::parse("https://example.test/").unwrap();
        let key = discover_images(document.dom(), &url, ImageLimits::default()).resources[0]
            .key
            .clone();
        let image = crate::image::decode_image(
            br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
            crate::image::ImageFormat::Svg,
            ImageLimits::default(),
        )
        .unwrap();
        assert_eq!(image.intrinsic_size(), (300, 150));
        assert_eq!(image.natural_aspect_ratio(), None);
        let mut images = ImageResources::default();
        images.insert(key, image, ImageLimits::default()).unwrap();
        let render = document.render_with_images(
            DocumentRenderOptions::default(),
            super::DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
            &images,
        );
        let node = target_id(document.dom(), "img");
        let size = render
            .layout
            .fragments
            .iter()
            .find_map(
                |fragment| match (&fragment.kind, fragment.source == Some(node)) {
                    (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size),
                    _ => None,
                },
            )
            .unwrap();
        assert_eq!(
            size,
            PhysicalSize {
                width: 150.0,
                height: 150.0
            }
        );
    }

    #[test]
    fn unloaded_image_uses_html_or_default_dimensions() {
        let document = Document::parse(
            "<!doctype html><style>body{margin:0}</style><img id=a src=a width=40 height=20><img id=b src=b>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        let size = |selector| {
            let node = target_id(document.dom(), selector);
            render
                .layout
                .fragments
                .iter()
                .find_map(
                    |fragment| match (&fragment.kind, fragment.source == Some(node)) {
                        (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size),
                        _ => None,
                    },
                )
                .unwrap()
        };
        assert_eq!(
            size("#a"),
            PhysicalSize {
                width: 40.0,
                height: 20.0
            }
        );
        assert_eq!(
            size("#b"),
            PhysicalSize {
                width: 300.0,
                height: 150.0
            }
        );
    }

    #[test]
    fn unsupported_css_sources_are_never_silently_ignored() {
        let document = Document::parse(
            "<!doctype html><link rel=stylesheet href=theme.css>\
             <link rel=stylesheet>\
             <style media='screen and (device-posture: folded)'>body { color:red }</style>\
             <body style='color:blue'></body>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        let codes = render
            .diagnostics
            .document
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();

        assert!(codes.contains(&DocumentDiagnosticCode::ExternalStyleSheetUnsupported));
        assert!(codes.contains(&DocumentDiagnosticCode::MediaQueryUnsupported));
        assert_eq!(
            typed_css(&document, &render, "body", "color"),
            "rgb(0, 0, 255)"
        );
        assert_eq!(
            codes
                .iter()
                .filter(|code| **code == DocumentDiagnosticCode::ExternalStyleSheetUnsupported)
                .count(),
            1
        );
    }

    /// A media feature the cascade really can evaluate is neither reported as
    /// unsupported nor used to drop the sheet.
    ///
    /// It used to be both. A private media evaluator in this file only
    /// understood media *types*, and it marked any query carrying a feature
    /// unsupported because the next word after `screen` is `and` - so every
    /// `@media (min-width: 768px)` on a real page produced a false
    /// `MediaQueryUnsupported` warning while the same query was evaluated
    /// correctly by the cascade. That is the shape of defect this project has
    /// already paid for twice with stale unsupported-feature claims.
    #[test]
    fn a_feature_bearing_media_query_is_evaluated_and_not_reported_unsupported() {
        let document = Document::parse(
            "<!doctype html><style media='screen and (min-width: 768px)'>#query { color:red }</style>\
             <style media='(min-width: 100000px)'>#too-wide { color:red }</style>\
             <p id=query></p><p id=too-wide></p>",
        );
        let options = DocumentRenderOptions {
            layout: crate::layout::LayoutOptions {
                viewport: PhysicalSize {
                    width: 1_280.0,
                    height: 720.0,
                },
                ..crate::layout::LayoutOptions::default()
            },
            ..DocumentRenderOptions::default()
        };
        let render = document.render_reference(options);

        // The matching sheet is applied...
        assert_eq!(
            typed_css(&document, &render, "#query", "color"),
            "rgb(255, 0, 0)"
        );
        // ...and the non-matching one is not, from a real comparison rather
        // than from a parse that could not read it.
        assert_eq!(
            typed_css(&document, &render, "#too-wide", "color"),
            "canvastext"
        );
        assert!(
            !render.diagnostics.document.iter().any(|diagnostic| {
                diagnostic.code == DocumentDiagnosticCode::MediaQueryUnsupported
            }),
            "a media feature the cascade evaluates must not be reported unsupported"
        );
    }

    /// A 2x device keeps the layout viewport at CSS pixels and only doubles the
    /// raster surface. A width media query must therefore answer 1180, not the
    /// 2360 physical pixels the shell happens to present.
    #[test]
    fn device_scale_doubles_the_raster_without_changing_the_css_viewport() {
        let document = Document::parse(
            "<!doctype html><style>\
             body { margin:0 }\
             #target { color: rgb(0, 128, 0) }\
             @media (min-width: 2000px) { #target { color: rgb(255, 0, 0) } }\
             </style><p id=target>14px text</p>",
        );
        let options = DocumentRenderOptions {
            layout: crate::layout::LayoutOptions {
                viewport: PhysicalSize {
                    width: 1_180.0,
                    height: 684.0,
                },
                ..crate::layout::LayoutOptions::default()
            },
            device_scale: 2.0,
            ..DocumentRenderOptions::default()
        };
        let render = document.render_reference(options);
        assert_eq!(
            render.layout.fragments.viewport,
            PhysicalSize {
                width: 1_180.0,
                height: 684.0
            },
            "layout stays in CSS pixels"
        );
        assert_eq!(
            (
                render.raster.surface.width(),
                render.raster.surface.height()
            ),
            (2_360, 1_368),
            "the raster covers the physical surface"
        );
        assert_eq!(
            typed_css(&document, &render, "#target", "color"),
            "rgb(0, 128, 0)",
            "min-width:2000px must not match an 1180 CSS-px viewport"
        );
        assert_eq!(
            render.display.list.viewport,
            PhysicalSize {
                width: 1_180.0,
                height: 684.0
            },
            "the retained list stays in CSS pixels for hit testing and script geometry"
        );
    }

    /// The default viewport is narrow enough that a `min-width` query the
    /// cascade understands still gates its sheet, which is the other half of
    /// "evaluated": support and matching are different questions.
    #[test]
    fn a_feature_bearing_media_query_gates_its_sheet_against_the_viewport() {
        let document = Document::parse(
            "<!doctype html><style media='(min-width: 100000px)'>#target { color:red }</style>\
             <p id=target></p>",
        );
        let discovery = Url::parse("https://example.test/index.html").expect("base URL");
        let slots = document
            .discover_author_style_slots_with_context(
                &discovery,
                DocumentLimits::default(),
                &MatchContext {
                    viewport_width: Some(1_280.0),
                    viewport_height: Some(720.0),
                    ..MatchContext::default()
                },
            )
            .slots;

        assert_eq!(slots.len(), 1);
        assert!(slots[0].eligibility.media_fully_supported);
        assert!(!slots[0].eligibility.media_matches);
        assert!(!slots[0].eligibility.is_eligible());
    }

    #[test]
    fn ua_display_defaults_cover_html_structures_without_hiding_inline_content() {
        let document = Document::parse(
            "<!doctype html><html><head><title>x</title></head><body>\
             <main id=main><span id=inline></span></main>\
             <details><summary id=summary>summary</summary></details>\
             <table><colgroup><col id=column></colgroup></table>\
             <input id=control><input id=hidden-control type=hidden>\
             <div id=hidden hidden>hidden</div></body></html>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());

        assert_eq!(typed_css(&document, &render, "#main", "display"), "block");
        assert_eq!(
            typed_css(&document, &render, "#inline", "display"),
            "inline"
        );
        assert_eq!(
            typed_css(&document, &render, "#summary", "display"),
            "block flow list-item"
        );
        assert_eq!(
            typed_css(&document, &render, "#column", "display"),
            "table-column"
        );
        // A text input centres its value in an inline flex box (HTML §15.5).
        assert_eq!(
            typed_css(&document, &render, "#control", "display"),
            "inline flex"
        );
        assert_eq!(
            typed_css(&document, &render, "#hidden-control", "display"),
            "none"
        );
        assert_eq!(typed_css(&document, &render, "#hidden", "display"), "none");
    }

    #[test]
    fn inline_style_hides_template_text_and_wins_author_specificity() {
        let document = Document::parse(
            "<!doctype html><style>#template { display:block !important; color:red !important }</style>\
             <textarea id=template style='display:none !important; color:blue !important'><div>raw template</div></textarea>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());

        assert_eq!(
            typed_css(&document, &render, "#template", "display"),
            "none"
        );
        assert_eq!(
            typed_css(&document, &render, "#template", "color"),
            "rgb(0, 0, 255)"
        );
        let template = target_id(document.dom(), "#template");
        assert!(
            render
                .layout
                .fragments
                .iter()
                .all(|fragment| fragment.source != Some(template))
        );
    }

    #[test]
    fn simple_screen_media_is_evaluated_and_unsupported_queries_are_diagnosed() {
        let document = Document::parse(
            "<!doctype html><style media='only screen'>#screen { color: red }</style>\
             <style media=print>#print { color: red }</style>\
             <style media='not print'>#not-print { color: red }</style>\
             <style media=speech>#speech { color: red }</style>\
             <style media='screen and (device-posture: folded)'>#query { color: red }</style>\
             <style type=text/plain>#wrong-type { color: red }</style>\
             <p id=screen></p><p id=print></p><p id=not-print></p><p id=speech></p>\
             <p id=query></p><p id=wrong-type></p>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());

        assert_eq!(
            typed_css(&document, &render, "#screen", "color"),
            "rgb(255, 0, 0)"
        );
        assert_eq!(
            typed_css(&document, &render, "#print", "color"),
            "canvastext"
        );
        assert_eq!(
            typed_css(&document, &render, "#not-print", "color"),
            "rgb(255, 0, 0)"
        );
        assert_eq!(
            typed_css(&document, &render, "#speech", "color"),
            "canvastext"
        );
        assert_eq!(
            typed_css(&document, &render, "#query", "color"),
            "canvastext"
        );
        assert_eq!(
            typed_css(&document, &render, "#wrong-type", "color"),
            "canvastext"
        );
        assert!(render.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::MediaQueryUnsupported
        }));
        assert!(
            render
                .diagnostics
                .document
                .iter()
                .any(|diagnostic| { diagnostic.code == DocumentDiagnosticCode::NonCssStyleType })
        );
    }

    #[test]
    fn style_text_is_collected_again_after_dynamic_dom_mutation() {
        let mut document = Document::parse(
            "<!doctype html><style id=theme>#card { background-color: red }</style>\
             <div id=card>card</div>",
        );
        let first = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            typed_css(&document, &first, "#card", "background-color"),
            "rgb(255, 0, 0)"
        );

        let style = target_id(document.dom(), "#theme");
        let text = document.dom().children(style).expect("style children")[0];
        document
            .dom_mut()
            .set_character_data(text, "#card { background-color: blue }")
            .expect("style text mutation succeeds");
        let second = document.render_reference(DocumentRenderOptions::default());

        assert!(second.revision > first.revision);
        assert_eq!(
            typed_css(&document, &second, "#card", "background-color"),
            "rgb(0, 0, 255)"
        );
    }

    #[test]
    fn external_and_embedded_sheets_cascade_in_dom_slot_order() {
        let document = Document::parse(
            "<!doctype html><html><head>\
             <style>#target { color: #ff0000 }</style>\
             <link rel=stylesheet href=css/a.css>\
             <style>#target { color: #00ff00 }</style>\
             <link rel=stylesheet href=css/b.css>\
             </head><body><p id=target>target</p></body></html>",
        );
        let base = Url::parse("https://example.test/pages/index.html").expect("base URL");
        let discovery = document.discover_author_style_slots(&base, DocumentLimits::default());

        assert_eq!(discovery.revision, document.dom().revision());
        assert_eq!(discovery.slots.len(), 4);
        assert_eq!(
            discovery
                .slots
                .iter()
                .map(|slot| slot.source_order)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        let AuthorStyleSource::External {
            resolved_url: Some(first_url),
            ..
        } = &discovery.slots[1].source
        else {
            panic!("second slot must be external");
        };
        assert_eq!(first_url.as_str(), "https://example.test/pages/css/a.css");

        let mut external = ExternalStyleSheets::default();
        external.insert_css(
            external_key(&discovery.slots[1]),
            "#target { color: #0000ff }",
        );
        let without_last = document.render_reference_with_external_style_sheets(
            DocumentRenderOptions::default(),
            &base,
            &external,
        );
        assert_eq!(
            typed_css(&document, &without_last, "#target", "color"),
            "rgb(0, 255, 0)"
        );
        assert!(without_last.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.node == Some(discovery.slots[3].owner)
                && diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnsupported
        }));

        external.insert_css(
            external_key(&discovery.slots[3]),
            "#target { color: #000000 }",
        );
        let complete = document.render_reference_with_external_style_sheets(
            DocumentRenderOptions::default(),
            &base,
            &external,
        );
        assert_eq!(
            typed_css(&document, &complete, "#target", "color"),
            "rgb(0, 0, 0)"
        );
        assert!(!complete.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnsupported
                || diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnresolved
        }));
    }

    #[test]
    fn external_discovery_models_media_type_and_resolution_failures() {
        let document = Document::parse(
            "<!doctype html><head>\
             <link rel=stylesheet href=print.css media=print>\
             <link rel=stylesheet href=plain.css type=text/plain>\
             <link rel=stylesheet href=query.css media='screen and (device-posture: folded)'>\
             <link rel=stylesheet href=screen.css media='only screen'>\
             <link rel=stylesheet href='http://['>\
             <link rel=stylesheet href=wide.css media='(min-width: 100000px)'>\
             </head><body><p id=target></p></body>",
        );
        let base = Url::parse("https://example.test/base/page.html").expect("base URL");
        let discovery = document.discover_author_style_slots(&base, DocumentLimits::default());

        assert_eq!(discovery.slots.len(), 6);
        assert!(!discovery.slots[0].eligibility.media_matches);
        assert!(!discovery.slots[1].eligibility.type_is_css);
        assert!(!discovery.slots[2].eligibility.media_fully_supported);
        assert!(discovery.slots[3].eligibility.is_eligible());
        assert!(matches!(
            discovery.slots[4].source,
            AuthorStyleSource::External {
                resolved_url: None,
                ..
            }
        ));
        // A feature the engine evaluates is supported syntax even when the
        // environment cannot answer it: this discovery pass runs with no
        // viewport, so the query cannot match, but nothing is missing.
        assert!(discovery.slots[5].eligibility.media_fully_supported);
        assert!(!discovery.slots[5].eligibility.media_matches);
        assert!(discovery.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnresolved
        }));
        assert!(!discovery.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::MediaQueryUnsupported
                && diagnostic.node == Some(discovery.slots[5].owner)
        }));

        let mut external = ExternalStyleSheets::default();
        external.insert_css(
            external_key(&discovery.slots[3]),
            "#target { color: #ff0000 }",
        );
        let render = document.render_reference_with_external_style_sheets(
            DocumentRenderOptions::default(),
            &base,
            &external,
        );
        assert_eq!(
            typed_css(&document, &render, "#target", "color"),
            "rgb(255, 0, 0)"
        );
        assert!(!render.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnsupported
        }));
        assert!(render.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnresolved
        }));
    }

    #[test]
    fn external_style_discovery_limits_fail_closed() {
        let document = Document::parse(
            "<!doctype html><link rel=stylesheet href=a.css>\
             <link rel=stylesheet href=b.css><style>p { color:red }</style>",
        );
        let base = Url::parse("https://example.test/index.html").expect("base URL");
        let discovery = document.discover_author_style_slots(
            &base,
            DocumentLimits {
                max_external_style_sheets: 1,
                max_author_style_slots: 1,
                ..DocumentLimits::default()
            },
        );

        assert_eq!(discovery.slots.len(), 1);
        assert!(discovery.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetLimit
        }));
        assert!(
            discovery.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == DocumentDiagnosticCode::AuthorStyleSlotLimit
            })
        );
    }

    #[test]
    fn dynamically_inserted_and_retargeted_link_is_rediscovered() {
        let mut document = Document::parse(
            "<!doctype html><html><head id=head></head>\
             <body><p id=target>target</p></body></html>",
        );
        let base = Url::parse("https://example.test/index.html").expect("base URL");
        let initial_revision = document.dom().revision();
        assert_eq!(
            document
                .discover_author_style_slots(&base, DocumentLimits::default())
                .slots,
            []
        );

        let head = target_id(document.dom(), "#head");
        let link = document.dom_mut().create_element("link");
        document
            .dom_mut()
            .set_attribute(link, "rel", "stylesheet")
            .expect("set rel");
        document
            .dom_mut()
            .set_attribute(link, "href", "old.css")
            .expect("set href");
        document
            .dom_mut()
            .append_child(head, link)
            .expect("insert stylesheet link");
        let old_discovery = document.discover_author_style_slots(&base, DocumentLimits::default());
        assert!(old_discovery.revision > initial_revision);
        assert_eq!(old_discovery.slots.len(), 1);

        let mut external = ExternalStyleSheets::default();
        external.insert_css(
            external_key(&old_discovery.slots[0]),
            "#target { color: #ff0000 }",
        );
        let old_render = document.render_reference_with_external_style_sheets(
            DocumentRenderOptions::default(),
            &base,
            &external,
        );
        assert_eq!(
            typed_css(&document, &old_render, "#target", "color"),
            "rgb(255, 0, 0)"
        );

        document
            .dom_mut()
            .set_attribute(link, "href", "new.css")
            .expect("retarget href");
        let new_discovery = document.discover_author_style_slots(&base, DocumentLimits::default());
        assert!(new_discovery.revision > old_discovery.revision);
        let stale_render = document.render_reference_with_external_style_sheets(
            DocumentRenderOptions::default(),
            &base,
            &external,
        );
        assert_eq!(
            typed_css(&document, &stale_render, "#target", "color"),
            "canvastext"
        );
        assert!(stale_render.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.node == Some(link)
                && diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnsupported
        }));

        external.insert_css(
            external_key(&new_discovery.slots[0]),
            "#target { color: #0000ff }",
        );
        let new_render = document.render_reference_with_external_style_sheets(
            DocumentRenderOptions::default(),
            &base,
            &external,
        );
        assert_eq!(
            typed_css(&document, &new_render, "#target", "color"),
            "rgb(0, 0, 255)"
        );
        assert!(!new_render.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::ExternalStyleSheetUnsupported
        }));
    }

    /// §15.3.1's list of elements a user agent renders with `display: none`
    /// pointedly does not name `noscript`, because whether its contents are
    /// the fallback a page serves to a user without scripting or inert text
    /// the parser never turned into elements is decided by the scripting mode
    /// (HTML 13.2.4.5, and the `noscript` rules at 13.2.6.4.4 and 13.2.6.4.5).
    /// One DOM, two user agents, two answers.
    #[test]
    fn the_noscript_display_rule_follows_the_scripting_mode() {
        let document = Document::parse_with_scripting(
            "<!doctype html><body><noscript><img id=fallback src=fallback.png></noscript>",
            false,
        );
        let hidden = document.render_reference(DocumentRenderOptions {
            scripting_enabled: true,
            ..DocumentRenderOptions::default()
        });
        let shown = document.render_reference(DocumentRenderOptions {
            scripting_enabled: false,
            ..DocumentRenderOptions::default()
        });

        assert_eq!(typed_css(&document, &hidden, "noscript", "display"), "none");
        assert_eq!(
            typed_css(&document, &shown, "noscript", "display"),
            "inline"
        );
    }

    /// With scripting disabled a `noscript` element's contents are real markup,
    /// and that is the fallback the page is serving such a user. Hiding the
    /// element suppressed exactly the content it exists to provide.
    #[test]
    fn scripting_disabled_noscript_fallback_markup_is_laid_out() {
        let document = Document::parse_with_scripting(
            "<!doctype html><body><noscript><img id=fallback src=fallback.png \
             width=40 height=20></noscript>",
            false,
        );
        let render = document.render_reference(DocumentRenderOptions {
            scripting_enabled: false,
            ..DocumentRenderOptions::default()
        });
        let fallback = target_id(document.dom(), "#fallback");
        let size = render.layout.fragments.iter().find_map(|fragment| {
            match (&fragment.kind, fragment.source == Some(fallback)) {
                (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size),
                _ => None,
            }
        });

        assert_eq!(
            size,
            Some(PhysicalSize {
                width: 40.0,
                height: 20.0
            }),
            "a no-JS fallback image is content the page serves on purpose"
        );
    }

    /// With scripting enabled the same markup produces a `noscript` element
    /// holding one text node and no elements at all, so the `display: none`
    /// rule hides inert text. This is the fact the rule's default rests on,
    /// and it is asserted here rather than assumed: it is what made the
    /// unconditional form harmless and what makes it wrong for the other mode.
    #[test]
    fn scripting_enabled_noscript_contents_are_inert_text() {
        let document = Document::parse(
            "<!doctype html><body><noscript><img id=fallback src=fallback.png></noscript>",
        );
        let noscript = target_id(document.dom(), "noscript");
        let children = document
            .dom()
            .children(noscript)
            .expect("noscript children");

        assert!(
            children.iter().all(|child| {
                matches!(
                    document.dom().node(*child).map(crate::dom::Node::kind),
                    Some(NodeKind::Text(_))
                )
            }),
            "with scripting enabled a noscript element's contents are one text node"
        );
        assert!(
            parse_selector_list("#fallback")
                .map(|selectors| {
                    select_all(
                        document.dom(),
                        document.dom().document(),
                        &selectors,
                        &MatchContext::default(),
                    )
                    .is_empty()
                })
                .expect("valid selector")
        );
        assert_eq!(
            typed_css(
                &document,
                &document.render_reference(DocumentRenderOptions::default()),
                "noscript",
                "display"
            ),
            "none"
        );
    }

    #[test]
    fn retained_physical_scene_is_exact_scaled_raster_input() {
        let document = Document::parse(
            "<!doctype html><style>body{margin:0}div{width:120px;height:60px;background:blue;box-shadow:2px 3px 4px #777}</style><div>Text</div>",
        );
        let options = DocumentRenderOptions {
            device_scale: 2.0,
            retain_paint_images: true,
            ..DocumentRenderOptions::default()
        };
        let retained = document.render_reference(options);
        let scene = retained
            .physical_paint_scene
            .as_ref()
            .expect("physical replay scene");
        assert_eq!(scene.display_list(), &retained.display.list.scaled(2.0));
        let regular = document.render_reference(DocumentRenderOptions {
            retain_paint_images: false,
            ..options
        });
        assert!(regular.physical_paint_scene.is_none());
        assert_eq!(retained.raster.surface, regular.raster.surface);
        assert_eq!(retained.raster.diagnostics, regular.raster.diagnostics);
    }

    #[test]
    fn styles_in_template_contents_are_inert() {
        let mut document = Document::parse(
            "<!doctype html><template id=holder></template><p id=target>target</p>",
        );
        let template = target_id(document.dom(), "#holder");
        let style = document.dom_mut().create_element("style");
        let css = document.dom_mut().create_text("#target { color: red }");
        document
            .dom_mut()
            .append_child(style, css)
            .expect("style accepts text");
        document
            .dom_mut()
            .append_child(template, style)
            .expect("test DOM represents inert template contents");

        let render = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            typed_css(&document, &render, "#target", "color"),
            "canvastext"
        );
    }

    #[test]
    fn style_resource_limits_fail_closed_without_preallocating_oversized_css() {
        let document = Document::parse(
            "<!doctype html><style>xxxxxxxxxxxxxxxxxxxx</style>\
             <style>p{color:red}</style><p id=target>target</p>",
        );
        let options = DocumentRenderOptions {
            document_limits: DocumentLimits {
                max_embedded_style_bytes: 12,
                ..DocumentLimits::default()
            },
            ..DocumentRenderOptions::default()
        };
        let render = document.render_reference(options);

        assert_eq!(
            typed_css(&document, &render, "#target", "color"),
            "rgb(255, 0, 0)"
        );
        assert_eq!(
            render
                .diagnostics
                .document
                .iter()
                .filter(|diagnostic| {
                    diagnostic.code == DocumentDiagnosticCode::EmbeddedStyleBytesLimit
                })
                .count(),
            1
        );
    }

    #[test]
    fn non_applicable_styles_do_not_consume_sheet_limit() {
        let document = Document::parse(
            "<!doctype html><style type=text/plain>p { color: blue }</style>\
             <style>p { color: red }</style><style>p { color: green }</style><p id=target></p>",
        );
        let options = DocumentRenderOptions {
            document_limits: DocumentLimits {
                max_embedded_style_sheets: 1,
                ..DocumentLimits::default()
            },
            ..DocumentRenderOptions::default()
        };
        let render = document.render_reference(options);

        assert_eq!(
            typed_css(&document, &render, "#target", "color"),
            "rgb(255, 0, 0)"
        );
        assert!(
            render
                .diagnostics
                .document
                .iter()
                .any(|diagnostic| { diagnostic.code == DocumentDiagnosticCode::NonCssStyleType })
        );
        assert!(
            render.diagnostics.document.iter().any(|diagnostic| {
                diagnostic.code == DocumentDiagnosticCode::EmbeddedStyleLimit
            })
        );
    }

    /// The parse already computes the three-way mode, and the selector engine
    /// already reads `MatchContext::quirks_mode` (Selectors 4 §4.3: "in quirks
    /// mode, class and ID selectors match ASCII case-insensitively"). What was
    /// missing was the wiring: the headless render path built its
    /// `MatchContext` from `MatchContext::default()`, so a quirks document was
    /// matched with standards-mode semantics while `render-browser` - which
    /// does set the flag - matched it the other way. The two paths disagreed
    /// about the same DOM.
    #[test]
    fn quirks_mode_reaches_selector_matching_on_the_headless_path() {
        // No doctype, so the parser puts the document in quirks mode.
        let quirks = Document::parse(
            "<html><body><style>#Foo, .Bar { color: #ff0000 }</style>\
             <p id=foo class=bar>target</p></body></html>",
        );
        assert_eq!(quirks.quirks_mode().as_str(), "quirks");
        let standards = Document::parse(
            "<!doctype html><html><body><style>#Foo, .Bar { color: #ff0000 }</style>\
             <p id=foo class=bar>target</p></body></html>",
        );
        assert_eq!(standards.quirks_mode().as_str(), "no-quirks");

        assert_eq!(
            typed_css(
                &quirks,
                &quirks.render_reference(DocumentRenderOptions::default()),
                "p",
                "color"
            ),
            "rgb(255, 0, 0)",
            "quirks mode matches id and class selectors ASCII case-insensitively"
        );
        assert_eq!(
            typed_css(
                &standards,
                &standards.render_reference(DocumentRenderOptions::default()),
                "p",
                "color"
            ),
            "canvastext",
            "standards mode matches them case-sensitively"
        );
    }

    /// §15.3.8 Tables, "In quirks mode": a table element's inherited typography
    /// and text alignment reset to their initial values.
    #[test]
    fn quirks_mode_resets_a_table_elements_inherited_properties() {
        let markup = "<body><div style='text-align:right; white-space:pre'>\
             <table id=target><tr><td>cell</td></tr></table></div>";
        let quirks = Document::parse(markup);
        let standards = Document::parse(&format!("<!doctype html>{markup}"));

        assert_eq!(
            typed_css(
                &quirks,
                &quirks.render_reference(DocumentRenderOptions::default()),
                "#target",
                "text-align"
            ),
            "start"
        );
        assert_eq!(
            computed_css(
                &quirks,
                &quirks.render_reference(DocumentRenderOptions::default()),
                "#target",
                "white-space"
            ),
            "normal"
        );
        assert_eq!(
            typed_css(
                &standards,
                &standards.render_reference(DocumentRenderOptions::default()),
                "#target",
                "text-align"
            ),
            "right",
            "standards mode inherits text-align from the ancestor"
        );
    }

    /// §15.3.9's four margin-collapsing rules, each asserted against the
    /// standards-mode result for the same markup so the pair cannot both be
    /// wrong.
    #[test]
    fn quirks_mode_collapses_the_default_margins_of_edge_elements() {
        fn margins(document: &Document, selector: &str) -> (String, String) {
            let render = document.render_reference(DocumentRenderOptions::default());
            (
                typed_css(document, &render, selector, "margin-top"),
                typed_css(document, &render, selector, "margin-bottom"),
            )
        }
        let pair = |markup: &str| {
            (
                Document::parse(markup),
                Document::parse(&format!("<!doctype html>{markup}")),
            )
        };

        // Rule 1: first child of a body, no substantial previous siblings.
        let (document, standards) = pair("<body><p id=first>one</p><p id=second>two</p>");
        assert_ne!(
            margins(&document, "#first").0,
            margins(&standards, "#first").0,
            "a leading paragraph's block-start margin is zeroed in quirks mode"
        );
        assert_eq!(
            margins(&document, "#first").0,
            "0px",
            "§15.3.9 rule 1 zeroes the block-start margin"
        );
        assert_eq!(
            margins(&document, "#second").0,
            margins(&standards, "#second").0,
            "a later paragraph keeps its default margin"
        );

        // A comment before the paragraph makes it the first *child* but not a
        // paragraph with no substantial previous siblings, so `:first-child`
        // would be the wrong test and the rule must still fire.
        let (document, standards) = pair("<body><!--c--><p id=only>one</p></body>");
        assert_eq!(margins(&document, "#only").0, "0px");
        assert_ne!(
            margins(&document, "#only").0,
            margins(&standards, "#only").0
        );
        assert_eq!(
            margins(&document, "#only").1,
            margins(&standards, "#only").1
        );

        // Rule 2: the same, and blank, so the block-end margin goes too.
        let (document, standards) = pair("<body><p id=blank></p><p id=full>text</p></body>");
        assert_eq!(
            margins(&document, "#blank"),
            ("0px".to_owned(), "0px".to_owned())
        );
        assert_eq!(
            margins(&document, "#full").0,
            margins(&standards, "#full").0,
            "a paragraph with content keeps its default block-start margin"
        );

        // A leading element that is *not* in the default-margin set does not
        // make the following paragraph a first child in the rule's sense, and
        // it is substantial, so the margin stays.
        let (document, standards) = pair("<body><div>lead</div><p id=after>one</p></body>");
        assert_eq!(
            margins(&document, "#after").0,
            margins(&standards, "#after").0
        );

        // Rules 3 and 4. Both need the element to have no substantial
        // *following* siblings, and both fixtures lead with a `div` so that
        // rule 1 (no substantial *previous* siblings) does not also fire and
        // mask which rule did the work.
        //
        // Rule 4 names `p` and is not conditioned on being blank.
        let (document, standards) = pair(
            "<body><table><tr><td><div>lead</div><p id=cell-p>text</p></td></tr></table></body>",
        );
        assert_eq!(
            margins(&document, "#cell-p").1,
            "0px",
            "§15.3.9 rule 4 zeroes a cell's last paragraph block-end margin"
        );
        assert_eq!(
            margins(&document, "#cell-p").0,
            margins(&standards, "#cell-p").0,
            "rule 4 is not conditioned on having no substantial previous siblings"
        );

        // Rule 3 names the whole default-margin set and is conditioned on the
        // element being blank, so a leading block-end margin survives.
        let (document, standards) = pair(
            "<body><table><tr><td><div>lead</div><ul id=cell-list></ul></td></tr></table></body>",
        );
        assert_eq!(
            margins(&document, "#cell-list").0,
            "0px",
            "§15.3.9 rule 3 zeroes a cell's last blank default-margin element"
        );
        assert_eq!(
            margins(&document, "#cell-list").1,
            margins(&standards, "#cell-list").1,
            "a cell's last default-margin element keeps its block-end margin unless blank"
        );

        // A cell's first *and* blank default-margin element takes both, from
        // rule 1 and rule 2 together.
        let (document, standards) =
            pair("<body><table><tr><td><p id=cell-blank></p></td></tr></table></body>");
        assert_eq!(
            margins(&document, "#cell-blank"),
            ("0px".to_owned(), "0px".to_owned())
        );
        assert_ne!(
            margins(&document, "#cell-blank").1,
            margins(&standards, "#cell-blank").1
        );

        // `figure` has a user-agent margin in this sheet and is deliberately
        // not in §15.3.9's list, so quirks mode leaves it alone.
        let (document, standards) = pair("<body><figure id=fig>x</figure></body>");
        assert_eq!(margins(&document, "#fig"), margins(&standards, "#fig"));
    }

    /// §15.3.8 Tables, "In quirks mode": a cell with `nowrap` and a `width`
    /// that parses as a length takes `white-space: normal`. A percentage width
    /// does not qualify, which is the case the specification singles out.
    #[test]
    fn quirks_mode_normalises_white_space_on_a_sized_nowrap_cell() {
        let markup = "<body><table><tr>\
             <td id=length nowrap width=100>length</td>\
             <td id=percent nowrap width='50%'>percent</td>\
             </tr></table></body>";
        let quirks = Document::parse(markup);
        let standards = Document::parse(&format!("<!doctype html>{markup}"));

        assert_eq!(
            computed_css(
                &quirks,
                &quirks.render_reference(DocumentRenderOptions::default()),
                "#length",
                "white-space"
            ),
            "normal"
        );
        assert_eq!(
            computed_css(
                &standards,
                &standards.render_reference(DocumentRenderOptions::default()),
                "#length",
                "white-space"
            ),
            "nowrap",
            "standards mode keeps td[nowrap]"
        );
        assert_eq!(
            computed_css(
                &quirks,
                &quirks.render_reference(DocumentRenderOptions::default()),
                "#percent",
                "white-space"
            ),
            "nowrap",
            "a percentage width is not a length, so the rule does not apply"
        );
    }

    /// §15.3.3 Flow content, "In quirks mode": a form's block-end margin.
    #[test]
    fn quirks_mode_gives_a_form_a_block_end_margin() {
        let markup = "<body><form id=target><input></form></body>";
        let quirks = Document::parse(markup);
        let standards = Document::parse(&format!("<!doctype html>{markup}"));

        assert_eq!(
            typed_css(
                &quirks,
                &quirks.render_reference(DocumentRenderOptions::default()),
                "#target",
                "margin-bottom"
            ),
            "1em"
        );
        assert_eq!(
            typed_css(
                &standards,
                &standards.render_reference(DocumentRenderOptions::default()),
                "#target",
                "margin-bottom"
            ),
            "0px"
        );
    }

    #[test]
    fn style_discovery_and_quirks_mode_have_explicit_diagnostics() {
        let document = Document::parse("<style>p { color: red }</style><p id=target></p>");
        let options = DocumentRenderOptions {
            document_limits: DocumentLimits {
                max_style_discovery_nodes: 1,
                ..DocumentLimits::default()
            },
            ..DocumentRenderOptions::default()
        };
        let render = document.render_reference(options);

        assert!(render.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::StyleDiscoveryNodeLimit
        }));
        assert!(render.diagnostics.document.iter().any(|diagnostic| {
            diagnostic.code == DocumentDiagnosticCode::QuirksModeUnsupported
        }));
        assert_eq!(
            typed_css(&document, &render, "#target", "color"),
            "canvastext"
        );
    }

    #[test]
    fn rerender_consumes_a_new_dom_revision_without_html_reparse() {
        let mut document = Document::parse(
            "<!doctype html><style>p { display:block }</style><p id=message>before</p>",
        );
        let first = document.render_reference(DocumentRenderOptions::default());
        let selector = parse_selector_list("#message").expect("selector must parse");
        let paragraph = select_all(
            document.dom(),
            document.dom().document(),
            &selector,
            &MatchContext::default(),
        )[0];
        let text = document
            .dom()
            .children(paragraph)
            .expect("paragraph children")
            .iter()
            .copied()
            .find(|node| {
                matches!(
                    document.dom().node(*node).map(crate::dom::Node::kind),
                    Some(NodeKind::Text(_))
                )
            })
            .expect("paragraph text");
        document
            .dom_mut()
            .set_character_data(text, "after mutation")
            .expect("text mutation must succeed");

        let second = document.render_reference(DocumentRenderOptions::default());
        let diff = second.display.list.diff(&first.display.list);
        assert!(second.revision > first.revision);
        assert_eq!(second.revision, document.dom().revision());
        assert!(!diff.full_repaint);
        assert!(!diff.changed.is_empty() || !diff.inserted.is_empty());
        assert_ne!(diff.dirty_rects, []);
    }

    #[test]
    fn scroll_extent_and_offset_do_not_change_the_layout_viewport() {
        let document = Document::parse(
            "<!doctype html><style>\
             html, body, div { display:block; margin-top:0; margin-right:0; margin-bottom:0; margin-left:0 }\
             .first { height:10px; background-color:#ff0000 }\
             .second { height:10px; background-color:#0000ff }\
             .third { height:10px; background-color:#00ff00 }\
             </style><body><div class=first></div><div class=second></div><div class=third></div></body>",
        );
        let base = DocumentRenderOptions {
            layout: crate::layout::LayoutOptions {
                viewport: PhysicalSize {
                    width: 8.0,
                    height: 10.0,
                },
                ..crate::layout::LayoutOptions::default()
            },
            raster_background: Color::WHITE,
            ..DocumentRenderOptions::default()
        };
        let top = document.render_reference(base);
        let scrolled = document.render_reference(DocumentRenderOptions {
            scroll_offset: PhysicalPoint { x: 0.0, y: 10.0 },
            ..base
        });

        assert_eq!(top.layout, scrolled.layout);
        assert!((top.layout.fragments.viewport.height - 10.0).abs() < f32::EPSILON);
        assert!(top.layout.fragments.scrollable_content_size.height >= 30.0);
        assert!((scrolled.paint_viewport_origin.y - 10.0).abs() < f32::EPSILON);
        assert_eq!(top.raster.surface.pixel(0, 0), Some(Color::rgb(255, 0, 0)));
        assert_eq!(
            scrolled.raster.surface.pixel(0, 0),
            Some(Color::rgb(0, 0, 255))
        );
        assert_eq!(scrolled.raster.surface.height(), 10);
    }

    /// The colour of the pixel at the centre of `node`'s laid-out content box.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test coordinates are small, finite, non-negative device pixels"
    )]
    fn centre_pixel(output: &DocumentRenderOutput, node: NodeId) -> Option<Color> {
        let content = output
            .layout
            .fragments
            .iter()
            .find_map(|fragment| match &fragment.kind {
                FragmentKind::Box(geometry) if fragment.source == Some(node) => {
                    Some(geometry.content_rect)
                }
                _ => None,
            })?;
        let x = (content.origin.x + content.size.width / 2.0) as u32;
        let y = (content.origin.y + content.size.height / 2.0) as u32;
        output.raster.surface.pixel(x, y)
    }

    fn svg_used_size_fixture(view: u32, path: &str) -> String {
        use std::fmt::Write as _;
        let mut html = String::from(
            "<!doctype html><style>body{margin:0;color:#1646ad;background:white}svg{display:block;position:absolute;width:24px;height:24px}</style>",
        );
        let mut positions = String::new();
        for index in 0..25 {
            let left = (index % 5) * 32;
            let top = (index / 5) * 32;
            write!(positions, "#i{index}{{left:{left}px;top:{top}px}}").unwrap();
            // A neutral set of geometric marks, independent of any page.
            write!(html, r#"<svg id="i{index}" viewBox="0 0 {view} {view}"><path d="{path}" fill="currentColor"/></svg>"#).unwrap();
        }
        html.replace("</style>", &format!("{positions}</style>"))
    }

    #[test]
    #[allow(
        clippy::float_cmp,
        reason = "integer fixture geometry and DPR must be exact"
    )]
    fn svg_used_size_many_paths_match_direct_device_vector() {
        let large = Document::parse(&svg_used_size_fixture(960, "M160 160H800V800H160Z"));
        let direct = Document::parse(&svg_used_size_fixture(24, "M4 4H20V20H4Z"));
        for device_scale in [1.0, 2.0] {
            let mut options = DocumentRenderOptions {
                device_scale,
                ..DocumentRenderOptions::default()
            };
            options.layout.viewport = crate::layout::PhysicalSize {
                width: 160.0,
                height: 160.0,
            };
            let actual = large.render_reference(options);
            let expected = direct.render_reference(options);
            assert_eq!(
                actual.diagnostics.inline_svg,
                expected.diagnostics.inline_svg
            );
            assert_eq!(actual.stage_timings.inline_svg_used_size_icons, 25);
            let scale = if device_scale == 1.0 { 1_u32 } else { 2 };
            assert_eq!(
                actual.stage_timings.inline_svg_legacy_pixels,
                25 * 960 * 960 * u64::from(scale).pow(2)
            );
            assert_eq!(
                actual.stage_timings.inline_svg_actual_pixels,
                25 * 24 * 24 * u64::from(scale).pow(2)
            );
            assert_eq!(expected.stage_timings.inline_svg_used_size_icons, 0);
            assert_eq!(
                actual.raster.surface.pixels(),
                expected.raster.surface.pixels()
            );
            assert_eq!(
                actual.raster.surface.pixel(8 * scale, 8 * scale),
                Some(Color::rgb(22, 70, 173))
            );
            let actual_boxes: Vec<_> = actual
                .layout
                .fragments
                .reachable_fragments()
                .filter_map(|fragment| match &fragment.kind {
                    FragmentKind::Box(geometry)
                        if fragment.source.is_some_and(|node| {
                            large
                                .dom()
                                .attribute(node, "id")
                                .ok()
                                .flatten()
                                .is_some_and(|id| id.starts_with('i'))
                        }) =>
                    {
                        Some(geometry.content_rect)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(actual_boxes.len(), 25);
            assert!(
                actual_boxes
                    .iter()
                    .all(|rect| rect.size.width == 24.0 && rect.size.height == 24.0)
            );
        }
    }

    #[test]
    fn svg_used_size_keeps_unrelated_legacy_warnings() {
        use crate::image::inline_svg::InlineSvgDiagnosticCode;
        // The unsupported reference retains its documented legacy fallback.
        // Two owners put warnings on either side of the independent clean icons.
        let with_warnings = |html: String| {
            let before = r#"<svg id="missing-first" width="24" height="24" viewBox="0 0 24 24" style="left:0;top:160px"><use href="icons.svg#missing"/></svg>"#;
            let after = r##"<svg id="missing-last" width="24" height="24" viewBox="0 0 24 24" style="left:32px;top:160px"><use href="#undefined"/></svg>"##;
            format!(
                "{}{after}",
                html.replace("</style>", &format!("</style>{before}"))
            )
        };
        let large = Document::parse(&with_warnings(svg_used_size_fixture(
            960,
            "M160 160H800V800H160Z",
        )));
        let direct = Document::parse(&with_warnings(svg_used_size_fixture(24, "M4 4H20V20H4Z")));
        for scale in [1_u32, 2] {
            let mut options = DocumentRenderOptions {
                device_scale: if scale == 1 { 1.0 } else { 2.0 },
                ..DocumentRenderOptions::default()
            };
            options.layout.viewport = crate::layout::PhysicalSize {
                width: 160.0,
                height: 200.0,
            };
            let actual = large.render_reference(options);
            let old = crate::image::inline_svg::used_size::with_legacy_for_test(|| {
                large.render_reference(options)
            });
            let vector = direct.render_reference(options);
            assert_eq!(actual.diagnostics.inline_svg, old.diagnostics.inline_svg);
            assert_eq!(actual.diagnostics.inline_svg, vector.diagnostics.inline_svg);
            assert_eq!(actual.diagnostics.inline_svg.len(), 2);
            for (diagnostic, selector) in actual
                .diagnostics
                .inline_svg
                .iter()
                .zip(["#missing-first", "#missing-last"])
            {
                assert_eq!(
                    diagnostic.code,
                    InlineSvgDiagnosticCode::UnsupportedReference
                );
                assert_eq!(diagnostic.node, Some(target_id(large.dom(), selector)));
            }
            assert_eq!(actual.layout, old.layout);
            assert_eq!(actual.raster.surface.pixels(), old.raster.surface.pixels());
            assert_eq!(
                actual.raster.surface.pixels(),
                vector.raster.surface.pixels()
            );
            assert_eq!(actual.stage_timings.inline_svg_used_size_icons, 25);
            assert_eq!(
                actual.stage_timings.inline_svg_legacy_pixels,
                25 * 960 * 960 * u64::from(scale).pow(2)
            );
            assert_eq!(
                actual.stage_timings.inline_svg_actual_pixels,
                25 * 24 * 24 * u64::from(scale).pow(2)
            );
            assert_eq!(old.stage_timings.inline_svg_used_size_icons, 0);
            assert_eq!(vector.stage_timings.inline_svg_used_size_icons, 0);
            assert_eq!(
                actual.raster.surface.pixel(8 * scale, 8 * scale),
                Some(Color::rgb(22, 70, 173))
            );
            assert_eq!(
                actual.raster.surface.pixel(8 * scale, 168 * scale),
                Some(Color::WHITE)
            );
        }
    }

    #[test]
    fn svg_used_size_follows_ancestor_size_and_current_color_changes() {
        let mut document = Document::parse(
            r#"<!doctype html><style>body{margin:0}svg{display:block;width:24px;height:24px;color:blue}.wide svg{width:32px;height:32px;color:red}</style><div id="host"><svg viewBox="0 0 960 960"><path d="M0 0H960V960H0Z" fill="currentColor"/></svg></div>"#,
        );
        let mut options = DocumentRenderOptions {
            device_scale: 2.0,
            ..DocumentRenderOptions::default()
        };
        options.layout.viewport = crate::layout::PhysicalSize {
            width: 64.0,
            height: 64.0,
        };
        let host = target_id(document.dom(), "#host");
        let first = document.render_reference(options);
        assert_eq!(first.stage_timings.inline_svg_used_size_icons, 1);
        assert_eq!(first.stage_timings.inline_svg_actual_pixels, 48 * 48);
        assert_eq!(
            first.raster.surface.pixel(16, 16),
            Some(Color::rgb(0, 0, 255))
        );
        // The SVG subtree itself is identical; its resolved box and color change.
        document
            .dom_mut()
            .set_attribute(host, "class", "wide")
            .unwrap();
        let second = document.render_reference(options);
        assert_eq!(second.stage_timings.inline_svg_used_size_icons, 1);
        assert_eq!(second.stage_timings.inline_svg_actual_pixels, 64 * 64);
        assert_eq!(
            second.raster.surface.pixel(16, 16),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(
            second.raster.surface.pixel(56, 56),
            Some(Color::rgb(255, 0, 0))
        );
    }

    #[test]
    fn svg_used_size_keeps_ambiguous_viewports_on_legacy_path() {
        for (css, markup) in [
            (
                "width:24px;height:24px;transform:scale(2)",
                r#"<path d="M0 0H960V960Z"/>"#,
            ),
            ("width:23.5px;height:23.5px", r#"<path d="M0 0H960V960Z"/>"#),
            ("width:24px;height:12px", r#"<path d="M0 0H960V960Z"/>"#),
            (
                "width:24px;height:24px;object-fit:contain",
                r#"<path d="M0 0H960V960Z"/>"#,
            ),
            (
                "width:24px;height:24px",
                r#"<g><path d="M0 0H960V960Z"/></g>"#,
            ),
            (
                "width:24px;height:24px",
                r#"<path d="M0 0H960V960Z" filter="url(#f)"/>"#,
            ),
            (
                "width:24px;height:24px;display:none",
                r#"<path d="M0 0H960V960Z"/>"#,
            ),
        ] {
            let document = Document::parse(&format!(
                r#"<style>body{{margin:0}}svg{{display:block;{css}}}</style><svg viewBox="0 0 960 960">{markup}</svg>"#,
            ));
            let mut options = DocumentRenderOptions::default();
            options.layout.viewport = crate::layout::PhysicalSize {
                width: 64.0,
                height: 64.0,
            };
            let output = document.render_reference(options);
            assert_eq!(
                output.stage_timings.inline_svg_used_size_icons, 0,
                "{css} {markup}"
            );
            let legacy = crate::image::inline_svg::used_size::with_legacy_for_test(|| {
                document.render_reference(options)
            });
            assert_eq!(output.layout, legacy.layout, "{css} {markup}");
            assert_eq!(output.diagnostics.inline_svg, legacy.diagnostics.inline_svg);
            assert_eq!(
                output.raster.surface.pixels(),
                legacy.raster.surface.pixels()
            );
        }
    }

    #[test]
    fn svg_used_size_resource_budget_and_decode_failure_fall_back() {
        use crate::image::inline_svg::used_size::{Discovery, RasterPlan};
        use crate::image::inline_svg::{
            InlineSvgDiagnosticCode, discover_inline_svgs_with_colors_at_scale,
        };
        use crate::image::{ImageLimits, ImageResources};
        let document = Document::parse(
            r#"<style>body{margin:0}svg{display:block;width:24px;height:24px}</style><svg viewBox="0 0 960 960"><path d="M0 0H960V960Z"/></svg>"#,
        );
        let mut options = DocumentRenderOptions::default();
        options.layout.viewport = crate::layout::PhysicalSize {
            width: 64.0,
            height: 64.0,
        };
        let rendered = document.render_reference(options);
        assert_eq!(rendered.stage_timings.inline_svg_used_size_icons, 1);
        let limits = ImageLimits {
            max_total_decoded_bytes: 24 * 24 * 4,
            ..ImageLimits::default()
        };
        assert!(matches!(
            RasterPlan::discover(
                document.dom(),
                &rendered.styles,
                None,
                limits,
                |_| Color::BLACK,
                1.0
            ),
            Discovery::RetryLegacy
        ));
        let legacy = discover_inline_svgs_with_colors_at_scale(
            document.dom(),
            limits,
            |_| Color::BLACK,
            1.0,
        );
        let (_, store_diagnostics) = legacy.install(&mut ImageResources::default(), limits);
        assert_eq!(store_diagnostics.len(), 1);
        assert_eq!(
            store_diagnostics[0].code,
            InlineSvgDiagnosticCode::StoreLimit
        );
        let limits = ImageLimits {
            max_resources: 0,
            ..ImageLimits::default()
        };
        assert!(matches!(
            RasterPlan::discover(
                document.dom(),
                &rendered.styles,
                None,
                limits,
                |_| Color::BLACK,
                1.0
            ),
            Discovery::RetryLegacy
        ));
        let limits = ImageLimits {
            max_encoded_bytes: 1,
            ..ImageLimits::default()
        };
        let Discovery::Deferred(plan) = RasterPlan::discover(
            document.dom(),
            &rendered.styles,
            None,
            limits,
            |_| Color::BLACK,
            1.0,
        ) else {
            panic!("eligible metadata should be deferred before the actual decode")
        };
        assert!(
            plan.finish(
                document.dom(),
                &rendered.layout,
                limits,
                |_| Color::BLACK,
                1.0,
                crate::layout::PhysicalPoint::default()
            )
            .is_none()
        );
        let legacy = discover_inline_svgs_with_colors_at_scale(
            document.dom(),
            limits,
            |_| Color::BLACK,
            1.0,
        );
        assert_eq!(legacy.diagnostics.len(), 1);
        assert_eq!(
            legacy.diagnostics[0].code,
            InlineSvgDiagnosticCode::EncodedBytesLimit
        );
    }

    /// Each ignored test invocation is a fresh process. The fixture is parsed
    /// once, rendered cold, then rendered a second time on the same document.
    /// Validation passes the exact legacy/actual arm only to this test binary.
    #[test]
    #[ignore = "explicit paired release benchmark, not part of ordinary workspace tests"]
    #[allow(
        clippy::cast_precision_loss,
        reason = "bounded exact benchmark dimensions"
    )]
    fn svg_used_size_release_benchmark() {
        use crate::image::inline_svg::used_size::with_legacy_for_test;
        let mode = std::env::var("SVG_USED_SIZE_BENCH_MODE").expect("legacy or actual arm");
        let dpr: u32 = std::env::var("SVG_USED_SIZE_BENCH_DPR")
            .unwrap()
            .parse()
            .unwrap();
        assert!([1, 2].contains(&dpr));
        let path =
            std::path::PathBuf::from(std::env::var_os("SVG_USED_SIZE_BENCH_OUTPUT").unwrap());
        let html = svg_used_size_fixture(960, "M160 160H800V800H160Z");
        let mut options = DocumentRenderOptions {
            device_scale: dpr as f32,
            ..DocumentRenderOptions::default()
        };
        options.layout.viewport = crate::layout::PhysicalSize {
            width: 160.0,
            height: 160.0,
        };
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("fixture.html"), &html).unwrap();
        let run = || {
            let parse_started = std::time::Instant::now();
            let document = Document::parse(&html);
            let parse_us = parse_started.elapsed().as_micros();
            println!("svg-used-size parse_us={parse_us}");
            for pass in 0..2 {
                let started = std::time::Instant::now();
                let output = document.render_reference(options);
                let wall = started.elapsed().as_micros();
                let stats = &output.stage_timings;
                assert_eq!(output.diagnostics.inline_svg, []);
                if mode == "actual" {
                    assert_eq!(stats.inline_svg_used_size_icons, 25);
                    assert_eq!(
                        stats.inline_svg_actual_pixels,
                        25 * 24 * 24 * u64::from(dpr).pow(2)
                    );
                    assert_eq!(
                        stats.inline_svg_legacy_pixels,
                        25 * 960 * 960 * u64::from(dpr).pow(2)
                    );
                } else {
                    assert_eq!(stats.inline_svg_used_size_icons, 0);
                }
                let surface = &output.raster.surface;
                assert_eq!((surface.width(), surface.height()), (160 * dpr, 160 * dpr));
                println!(
                    "svg-used-size mode={mode} dpr={dpr} pass={pass} wall_us={wall} svg_us={} layout_us={} raster_us={} icons={} legacy_pixels={} actual_pixels={}",
                    stats.inline_svg,
                    stats.layout,
                    stats.raster,
                    stats.inline_svg_used_size_icons,
                    stats.inline_svg_legacy_pixels,
                    stats.inline_svg_actual_pixels
                );
                let mut rgba = Vec::with_capacity(surface.pixels().len() * 4);
                for pixel in surface.pixels() {
                    rgba.extend_from_slice(&[pixel.red, pixel.green, pixel.blue, pixel.alpha]);
                }
                std::fs::write(path.join(format!("pass-{pass}.rgba")), rgba).unwrap();
                let mut boxes = Vec::new();
                for fragment in output.layout.fragments.reachable_fragments() {
                    if let (Some(node), FragmentKind::Box(geometry)) =
                        (fragment.source, &fragment.kind)
                        && let Some(id) = document.dom().attribute(node, "id").ok().flatten()
                        && id.starts_with('i')
                    {
                        let rect = geometry.content_rect;
                        boxes.push(format!(
                            "{id},{},{},{},{}",
                            rect.origin.x, rect.origin.y, rect.size.width, rect.size.height
                        ));
                    }
                }
                assert_eq!(boxes.len(), 25);
                boxes.sort();
                std::fs::write(path.join(format!("pass-{pass}.csv")), boxes.join("\n")).unwrap();
            }
        };
        match mode.as_str() {
            "legacy" => with_legacy_for_test(run),
            "actual" => run(),
            _ => panic!("unknown benchmark mode"),
        }
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "integer geometry with no margins")]
    fn svg_display_attribute_removes_sprite_from_flow_and_yields_to_author_css() {
        let document = Document::parse(
            "<!doctype html><style>body{margin:0} #visible{display:block}</style>
             <svg id=hidden display=none><symbol id=icon></symbol></svg>
             <svg id=visible display=none width=24 height=12></svg>",
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(typed_css(&document, &output, "#hidden", "display"), "none");
        let hidden = target_id(document.dom(), "#hidden");
        let visible = target_id(document.dom(), "#visible");
        let fragments = || output.layout.fragments.reachable_fragments();
        assert!(!fragments().any(|f| f.source == Some(hidden)));
        let icon = fragments().find(|f| f.source == Some(visible)).unwrap();
        assert_eq!(icon.rect.origin.y, 0.0);
        assert_eq!(icon.rect.size.width, 24.0);
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "exact integer neutral fixture geometry")]
    fn explicit_inline_svg_has_a_fixed_replaced_box_and_paints_at_both_dprs() {
        let document = Document::parse(
            r#"<!doctype html><style>body{margin:0;background:white}svg{display:inline;vertical-align:top;width:32px;height:24px;color:#1646ad}</style><svg id="icon" viewBox="0 0 96 72"><path d="M0 0H96V72H0Z" fill="currentColor"/></svg>"#,
        );
        let icon = target_id(document.dom(), "#icon");
        for scale in [1_u32, 2] {
            let mut options = DocumentRenderOptions {
                device_scale: if scale == 1 { 1.0 } else { 2.0 },
                ..DocumentRenderOptions::default()
            };
            options.layout.viewport = crate::layout::PhysicalSize {
                width: 64.0,
                height: 64.0,
            };
            let output = document.render_reference(options);
            let geometry = output
                .layout
                .fragments
                .reachable_fragments()
                .find_map(|fragment| match &fragment.kind {
                    FragmentKind::Box(geometry) if fragment.source == Some(icon) => {
                        Some(geometry.content_rect)
                    }
                    _ => None,
                })
                .expect("outer inline SVG has a replaced content box");
            assert_eq!(geometry.origin, PhysicalPoint::default());
            assert_eq!((geometry.size.width, geometry.size.height), (32.0, 24.0));
            let painted: Vec<_> = output
                .display
                .list
                .items()
                .iter()
                .filter(|item| item.source == Some(icon))
                .filter_map(|item| match &item.command {
                    DisplayCommand::Image(paint) => Some(paint.destination),
                    _ => None,
                })
                .collect();
            assert_eq!(painted, vec![geometry]);
            assert_eq!(output.diagnostics.inline_svg, []);
            assert_eq!(
                output.raster.surface.pixel(8 * scale, 8 * scale),
                Some(Color::rgb(22, 70, 173))
            );
            assert_eq!(
                output.raster.surface.pixel(38 * scale, 8 * scale),
                Some(Color::WHITE)
            );
        }
    }

    #[test]
    fn retained_paint_owns_generated_image_ids_only_when_requested() {
        let document = Document::parse(
            r#"<!doctype html><style>body{margin:0}svg{display:block}</style><svg width="16" height="16" viewBox="0 0 16 16"><rect width="16" height="16" fill="red"/></svg>"#,
        );
        let options = DocumentRenderOptions::default();
        assert!(
            document
                .render_reference(options)
                .augmented_paint_images
                .is_none()
        );
        let retained = document.render_reference(DocumentRenderOptions {
            retain_paint_images: true,
            ..options
        });
        let images = retained
            .augmented_paint_images
            .as_ref()
            .expect("generated inline image table retained");
        let commands: Vec<_> = retained
            .display
            .list
            .items()
            .iter()
            .filter_map(|item| match &item.command {
                DisplayCommand::Image(image) => Some(image.resource),
                _ => None,
            })
            .collect();
        assert_eq!(commands.len(), 1);
        assert!(images.get(commands[0]).is_some());
        let replay = crate::paint::CpuRasterizer.rasterize_viewport_with_images(
            &retained.display.list,
            options.raster_background,
            &crate::paint::NoGlyphMasks,
            PhysicalPoint::default(),
            Some(images),
        );
        assert_eq!(replay.surface.pixels(), retained.raster.surface.pixels());
        let ordinary = Document::parse("<!doctype html><p>no generated resources</p>");
        assert!(
            ordinary
                .render_reference(DocumentRenderOptions {
                    retain_paint_images: true,
                    ..options
                })
                .augmented_paint_images
                .is_none()
        );
    }

    /// An inline `svg` is laid out as a box and its raster is painted into that
    /// box, with no caller installing anything: the pipeline discovers it.
    #[test]
    fn an_inline_svg_is_painted_into_its_box_by_the_document_pipeline() {
        let document = Document::parse(
            r##"<!doctype html><style>body { margin:0 }</style>
               <svg id=icon width=16 height=16 viewBox="0 0 16 16">
               <rect width=16 height=16 fill="#ff0000"/></svg>"##,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let icon = target_id(document.dom(), "#icon");

        let painted: Vec<_> = output
            .display
            .list
            .items()
            .iter()
            .filter(|item| item.source == Some(icon))
            .filter_map(|item| match &item.command {
                DisplayCommand::Image(paint) => Some(paint.destination),
                _ => None,
            })
            .collect();
        let laid_out = output
            .layout
            .fragments
            .iter()
            .find_map(|fragment| match &fragment.kind {
                FragmentKind::Box(geometry) if fragment.source == Some(icon) => {
                    Some(geometry.content_rect)
                }
                _ => None,
            })
            .expect("the inline svg lays out a box");
        assert_eq!(
            (laid_out.size.width, laid_out.size.height),
            (16.0, 16.0),
            "the box did not come from the svg's width and height"
        );
        assert_eq!(painted, vec![laid_out]);
        assert_eq!(centre_pixel(&output, icon), Some(Color::rgb(255, 0, 0)));
        assert_eq!(output.diagnostics.inline_svg, []);
    }

    #[test]
    fn ratio_only_outer_normal_block_svg_uses_definite_parent_css_width() {
        for (parent_width, css, view, expected) in [
            (180, "", "0 0 75 50", (180.0, 120.0)),
            (180, "width:auto;height:auto", "0 0 75 50", (180.0, 120.0)),
            (180, "width:66px", "0 0 75 50", (66.0, 44.0)),
            (180, "height:44px", "0 0 75 50", (66.0, 44.0)),
            (180, "width:66px;height:auto", "0 0 75 50", (66.0, 44.0)),
            (180, "width:auto;height:44px", "0 0 75 50", (66.0, 44.0)),
            (90, "", "0 0 75 50", (90.0, 60.0)),
            (270, "", "0 0 75 50", (270.0, 180.0)),
            (24, "", "0 0 512 512", (24.0, 24.0)),
            (180, "", "10 5 75 50", (180.0, 120.0)),
            (180, "", "0 0 7.5 5.5", (180.0, 132.0)),
        ] {
            let document = Document::parse(&format!(
                r#"<!doctype html><style>body{{margin:0;background:white}}section{{width:{parent_width}px}}svg{{display:block;color:#1646ad;{css}}}</style><section><svg id="icon" viewBox="{view}"><path d="M-64 -64H640V640H-64Z" fill="currentColor"/></svg></section>"#
            ));
            let icon = target_id(document.dom(), "#icon");
            for scale in [1_u32, 2] {
                let output = document.render_reference(DocumentRenderOptions {
                    device_scale: if scale == 1 { 1.0 } else { 2.0 },
                    ..DocumentRenderOptions::default()
                });
                let geometry = output
                    .layout
                    .fragments
                    .reachable_fragments()
                    .find_map(|fragment| match &fragment.kind {
                        FragmentKind::Box(geometry) if fragment.source == Some(icon) => {
                            Some(geometry.content_rect)
                        }
                        _ => None,
                    })
                    .expect("outer ratio-only SVG content box");
                assert!(
                    (geometry.size.width - expected.0).abs() < 0.001,
                    "{parent_width} {css} {view} DPR {scale}: {geometry:?}"
                );
                assert!(
                    (geometry.size.height - expected.1).abs() < 0.001,
                    "{parent_width} {css} {view} DPR {scale}: {geometry:?}"
                );
                assert_eq!(output.diagnostics.inline_svg, []);
                assert_eq!(output.stage_timings.inline_svg_used_size_icons, 0);
                assert_eq!(
                    output.raster.surface.pixel(8 * scale, 8 * scale),
                    Some(Color::rgb(22, 70, 173))
                );
                let style = &output.styles[&icon];
                // Geometry changed, but the cascade/provenance values did not.
                assert_eq!(
                    style.dimension_has_presentational_hint("width"),
                    !css.contains("width:")
                );
                assert_eq!(
                    style.dimension_has_presentational_hint("height"),
                    !css.contains("height:")
                );
            }
        }
    }

    #[test]
    fn ratio_block_metadata_rejects_complex_or_author_inherited_geometry() {
        for (parent, root, attrs, shape) in [
            ("display:flex;width:180px", "display:block", "", ""),
            ("display:grid;width:180px", "display:block", "", ""),
            ("width:50%", "display:block", "", ""),
            ("width:180px", "display:inline", "", ""),
            ("width:180px", "display:none", "", ""),
            ("width:180px", "display:contents", "", ""),
            ("width:180px", "position:absolute;display:block", "", ""),
            ("width:180px", "display:block;width:50%", "", ""),
            ("width:180px", "display:block;max-width:100%", "", ""),
            ("width:180px", "display:block;aspect-ratio:1/1", "", ""),
            ("width:180px", "display:block;padding:2px", "", ""),
            (
                "width:180px",
                "display:block;width:66px;height:44px",
                "",
                "",
            ),
            ("width:180px", "display:block", "width=36 height=24", ""),
            ("width:180px", "display:block", "width=50% height=50%", ""),
            ("width:180px", "display:block", "", "width:inherit"),
            ("width:180px", "display:block", "", "height:inherit"),
        ] {
            let document = Document::parse(&format!(
                r#"<!doctype html><section style="{parent}"><svg id="icon" style="{root}" {attrs} viewBox="0 0 75 50"><path style="{shape}" d="M0 0H75V50H0Z"/></svg></section>"#
            ));
            let output = document.render_reference(DocumentRenderOptions::default());
            assert!(
                super::natural_svg_block_ratio(
                    document.dom(),
                    target_id(document.dom(), "#icon"),
                    &output.styles,
                )
                .is_none(),
                "{parent} / {root} / {attrs} / {shape}"
            );
        }
    }

    #[test]
    fn scoped_ratio_block_with_unrelated_deferred_icon_and_warning() {
        let document = Document::parse(
            r#"<!doctype html><style>
            body{margin:0}section{width:180px}svg{display:block;color:#1646ad}
            #tiny{width:24px;height:24px}
            </style><section><svg id="ratio" viewBox="0 0 75 50"><path d="M0 0H75V50H0Z"/></svg></section>
            <svg id="tiny" viewBox="0 0 960 960"><path d="M0 0H960V960H0Z" fill="currentColor"/></svg>
            <svg width="24" height="24" viewBox="0 0 24 24"><use href="missing.svg#id"/></svg>"#,
        );
        let icon = target_id(document.dom(), "#ratio");
        for scale in [1.0, 2.0] {
            let output = document.render_reference(DocumentRenderOptions {
                device_scale: scale,
                ..DocumentRenderOptions::default()
            });
            let legacy = crate::image::inline_svg::used_size::with_legacy_for_test(|| {
                document.render_reference(DocumentRenderOptions {
                    device_scale: scale,
                    ..DocumentRenderOptions::default()
                })
            });
            assert_eq!(output.diagnostics.inline_svg, legacy.diagnostics.inline_svg);
            assert_eq!(output.layout.fragments, legacy.layout.fragments);
            assert_eq!(
                output.raster.surface.pixels(),
                legacy.raster.surface.pixels()
            );
            assert_eq!(output.stage_timings.inline_svg_used_size_icons, 1);
            let geometry = output
                .layout
                .fragments
                .reachable_fragments()
                .find_map(|fragment| match &fragment.kind {
                    FragmentKind::Box(geometry) if fragment.source == Some(icon) => {
                        Some(geometry.content_rect)
                    }
                    _ => None,
                })
                .expect("outer ratio-only SVG content box");
            assert!((geometry.size.width - 180.0).abs() < 0.001);
            assert!((geometry.size.height - 120.0).abs() < 0.001);
        }
    }

    #[test]
    #[allow(clippy::float_cmp, reason = "exact integer neutral fixture geometry")]
    fn svg_integral_absolute_intrinsic_size_is_css_pixels_at_both_dprs() {
        for (width, height) in [("36", "24"), ("36px", "24px"), ("36PX", "24Px")] {
            for (css, expected) in [
                ("width:auto;height:auto", (36.0, 24.0)),
                ("width:20px;height:16px", (20.0, 16.0)),
                ("width:auto;height:18px", (27.0, 18.0)),
                ("width:50%;height:auto", (48.0, 32.0)),
            ] {
                let document = Document::parse(&format!(
                    r#"<!doctype html><style>body{{margin:0;background:white}}svg{{display:block;{css};color:#1646ad}}</style><svg id="icon" width="{width}" height="{height}" viewBox="0 0 96 64"><path d="M0 0H96V64H0Z" fill="currentColor"/></svg>"#
                ));
                let icon = target_id(document.dom(), "#icon");
                for scale in [1_u32, 2] {
                    let mut options = DocumentRenderOptions {
                        device_scale: if scale == 1 { 1.0 } else { 2.0 },
                        ..DocumentRenderOptions::default()
                    };
                    options.layout.viewport = crate::layout::PhysicalSize {
                        width: 96.0,
                        height: 64.0,
                    };
                    let output = document.render_reference(options);
                    let geometry = output
                        .layout
                        .fragments
                        .reachable_fragments()
                        .find_map(|fragment| match &fragment.kind {
                            FragmentKind::Box(geometry) if fragment.source == Some(icon) => {
                                Some(geometry.content_rect)
                            }
                            _ => None,
                        })
                        .expect("the outer SVG has a content box");
                    assert_eq!(
                        (geometry.size.width, geometry.size.height),
                        expected,
                        "{width} {height} {css} DPR {scale}"
                    );
                    assert_eq!(geometry.origin, PhysicalPoint::default());
                    assert_eq!(output.diagnostics.inline_svg, []);
                    assert_eq!(
                        output.raster.surface.pixel(8 * scale, 8 * scale),
                        Some(Color::rgb(22, 70, 173))
                    );
                    assert_eq!(
                        output.raster.surface.pixel(50 * scale, 8 * scale),
                        Some(Color::WHITE)
                    );
                }
            }
        }
    }

    /// An `svg` appended after the document was parsed is discovered and
    /// painted on the next render. A JS `innerHTML` import creates exactly
    /// this shape (Bing's Rewards medallion is inserted that way), so a raster
    /// that only exists for parser-created icons is not enough.
    #[test]
    fn an_svg_appended_after_parsing_is_discovered_and_painted() {
        use crate::dom::Namespace;

        let mut document =
            Document::parse("<!doctype html><style>body { margin: 0 }</style><div id=host></div>");
        let host = target_id(document.dom(), "#host");
        let svg = document.dom_mut().create_element_ns(Namespace::Svg, "svg");
        document
            .dom_mut()
            .set_attribute(svg, "width", "20")
            .expect("width attribute");
        document
            .dom_mut()
            .set_attribute(svg, "height", "20")
            .expect("height attribute");
        document
            .dom_mut()
            .set_attribute(svg, "viewBox", "0 0 20 20")
            .expect("viewBox attribute");
        let rect = document.dom_mut().create_element_ns(Namespace::Svg, "rect");
        document
            .dom_mut()
            .set_attribute(rect, "width", "20")
            .expect("rect width");
        document
            .dom_mut()
            .set_attribute(rect, "height", "20")
            .expect("rect height");
        document
            .dom_mut()
            .set_attribute(rect, "fill", "#00ff00")
            .expect("rect fill");
        document
            .dom_mut()
            .append_child(svg, rect)
            .expect("rect appends");
        document
            .dom_mut()
            .append_child(host, svg)
            .expect("svg appends");

        let output = document.render_reference(DocumentRenderOptions::default());
        let painted = output.display.list.items().iter().any(|item| {
            item.source == Some(svg) && matches!(item.command, DisplayCommand::Image(_))
        });
        assert!(painted, "the appended svg was not painted as an image");
        assert_eq!(centre_pixel(&output, svg), Some(Color::rgb(0, 255, 0)));
        assert_eq!(output.diagnostics.inline_svg, []);
    }

    /// CSS `filter: brightness()` applies to the element's offscreen layer.
    #[test]
    fn css_filter_brightness_darkens_the_element() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red; filter: brightness(0.5) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            output.raster.surface.pixel(10, 10),
            Some(Color::rgb(128, 0, 0))
        );
        assert_eq!(output.raster.surface.pixel(30, 10), Some(Color::WHITE));
    }

    /// CSS `filter: blur()` spreads pixels beyond the element box.
    #[test]
    fn css_filter_blur_spreads_the_element_edge() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 10px; height: 10px; background: red; filter: blur(2px) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let centre = output.raster.surface.pixel(5, 5).expect("centre");
        let outside = output.raster.surface.pixel(12, 5).expect("blurred edge");
        assert_eq!(centre.red, 255);
        assert!(outside.red > 200 && outside.green > 0, "{outside:?}");
    }

    /// CSS Animations: the sampler asked for 0s, 0.5s and 1s paints the
    /// interpolated opacity instead of the static computed value.
    #[test]
    fn css_animation_samples_opacity_at_the_requested_time() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      animation: fade 1s linear forwards }
               @keyframes fade { from { opacity: 0 } to { opacity: 1 } }
               </style><div id="box"></div>"#,
        );
        let at = |time: f32| {
            document.render_reference(DocumentRenderOptions {
                animation_time: time,
                ..DocumentRenderOptions::default()
            })
        };
        assert_eq!(at(0.0).raster.surface.pixel(10, 10), Some(Color::WHITE));
        let half = at(0.5)
            .raster
            .surface
            .pixel(10, 10)
            .expect("mid-animation pixel");
        assert!(
            half.red == 255 && (120..=135).contains(&half.green),
            "{half:?}"
        );
        assert_eq!(
            at(1.0).raster.surface.pixel(10, 10),
            Some(Color::rgb(255, 0, 0))
        );
    }

    #[test]
    fn css_animation_display_none_ancestor_cancels_and_reveal_restarts() {
        let mut document = Document::parse(
            r"<!doctype html><style>
            html,body{margin:0;background:white}
            #parent.hide{display:none}
            #box{width:20px;height:20px;background:red;animation:fade 1s linear forwards}
            #box.pause{animation-play-state:paused}
            @keyframes fade{from{opacity:0}to{opacity:1}}
            </style><div id=parent class=hide><div id=box></div></div>",
        );
        let parent = target_id(document.dom(), "#parent");
        let node = target_id(document.dom(), "#box");
        let mut timeline = TransitionState::default();
        let hidden = render_with_transitions(&document, &mut timeline, 0.5);
        assert_eq!(hidden.raster.surface.pixel(10, 10), Some(Color::WHITE));
        assert_eq!(timeline.animations.active_at(0.5), Some(false));
        assert_eq!(hidden.styles[&node].get("opacity").unwrap().css_text(), "0");

        document
            .dom_mut()
            .set_attribute(parent, "class", "")
            .unwrap();
        let shown = render_with_transitions(&document, &mut timeline, 4.0);
        assert_eq!(shown.raster.surface.pixel(10, 10), Some(Color::WHITE));
        assert_eq!(timeline.animations.active_at(4.0), Some(true));
        let mid = render_with_transitions(&document, &mut timeline, 4.5);
        assert_eq!(mid.styles[&node].get("opacity").unwrap().css_text(), "0.5");

        document
            .dom_mut()
            .set_attribute(node, "class", "pause")
            .unwrap();
        let paused = render_with_transitions(&document, &mut timeline, 4.75);
        assert_eq!(
            paused.styles[&node].get("opacity").unwrap().css_text(),
            "0.75"
        );
        assert_eq!(timeline.animations.active_at(20.0), Some(false));
        let held = render_with_transitions(&document, &mut timeline, 20.0);
        assert_eq!(held.raster.surface.pixels(), paused.raster.surface.pixels());

        document.dom_mut().set_attribute(node, "class", "").unwrap();
        let resumed = render_with_transitions(&document, &mut timeline, 20.0);
        assert_eq!(
            resumed.raster.surface.pixels(),
            paused.raster.surface.pixels()
        );
        assert_eq!(timeline.animations.active_at(20.1), Some(true));
        assert_eq!(timeline.animations.active_at(20.25), Some(false));
        let filled = render_with_transitions(&document, &mut timeline, 20.25);
        assert_eq!(
            filled.raster.surface.pixel(10, 10),
            Some(Color::rgb(255, 0, 0))
        );

        document
            .dom_mut()
            .set_attribute(parent, "class", "hide")
            .unwrap();
        let _ = render_with_transitions(&document, &mut timeline, 21.0);
        document
            .dom_mut()
            .set_attribute(parent, "class", "")
            .unwrap();
        let restarted = render_with_transitions(&document, &mut timeline, 30.0);
        assert_eq!(restarted.raster.surface.pixel(10, 10), Some(Color::WHITE));
        assert_eq!(timeline.animations.active_at(30.0), Some(true));
    }

    #[test]
    fn css_animation_clock_matches_rendered_keyframes_not_visibility_opacity_or_names() {
        let document = Document::parse(
            r"<!doctype html><style>
            #hidden{display:none}#hidden *{animation:fade 1s linear infinite}
            #own{display:none;animation:fade 1s linear infinite}
            #negative{animation-delay:-.5s !important}
            #unknown{animation:missing 1s infinite}
            #contents{display:contents;animation:fade 1s linear infinite}
            #invisible{visibility:hidden;animation:fade 1s linear infinite}
            #transparent{opacity:0;animation:move 1s linear infinite}
            @keyframes fade{from{opacity:0}to{opacity:1}}
            @keyframes move{from{width:10px}to{width:30px}}
            </style><div id=hidden><span id=loader>hidden</span><span id=negative></span></div><div id=own></div>
            <div id=unknown></div><div id=contents><span>visible</span></div>
            <div id=invisible></div><div id=transparent></div>",
        );
        let mut timeline = TransitionState::default();
        let output = render_with_transitions(&document, &mut timeline, 0.5);
        let style = |selector: &str| &output.styles[&target_id(document.dom(), selector)];
        assert_eq!(style("#loader").get("opacity").unwrap().css_text(), "0");
        assert_eq!(style("#negative").get("opacity").unwrap().css_text(), "0.5");
        assert_eq!(style("#own").get("opacity").unwrap().css_text(), "1");
        assert_eq!(style("#unknown").get("opacity").unwrap().css_text(), "1");
        assert_eq!(style("#contents").get("opacity").unwrap().css_text(), "0.5");
        assert_eq!(
            style("#invisible").get("opacity").unwrap().css_text(),
            "0.5"
        );
        assert_eq!(
            style("#transparent").get("width").unwrap().css_text(),
            "20px"
        );
        assert_eq!(timeline.animations.active_at(20.0), Some(true));

        let never_visible = Document::parse(
            r"<!doctype html><style>
            #hidden{display:none}#hidden *{animation:fade 1s infinite}
            #unknown{animation:missing 1s infinite}
            @keyframes fade{from{opacity:0}to{opacity:1}}
            </style><div id=hidden><span></span></div><div id=unknown></div>",
        );
        let mut timeline = TransitionState::default();
        let _ = render_with_transitions(&never_visible, &mut timeline, 0.5);
        assert_eq!(timeline.animations.active_at(20.0), Some(false));
    }

    #[test]
    fn css_animation_generated_pseudo_boxes_advance_and_hidden_host_cancels() {
        use crate::css::pseudo::{PseudoElement, style_source};
        let mut document = Document::parse(
            r"<!doctype html><style>
            #host.hide{display:none}
            #host::before{content:'';display:block;width:20px;height:20px;background:red;animation:fade 1s linear infinite}
            #empty::after{content:none;animation:fade 1s linear infinite}
            @keyframes fade{from{opacity:0}to{opacity:1}}
            </style><div id=host></div><div id=empty></div>",
        );
        let host = target_id(document.dom(), "#host");
        let pseudo = style_source(host, PseudoElement::Before);
        let mut timeline = TransitionState::default();
        let mid = render_with_transitions(&document, &mut timeline, 0.5);
        assert_eq!(
            mid.styles[&pseudo].get("opacity").unwrap().css_text(),
            "0.5"
        );
        let empty = style_source(target_id(document.dom(), "#empty"), PseudoElement::After);
        assert!(
            !mid.styles.contains_key(&empty),
            "content:none generates no pseudo box"
        );
        assert_eq!(timeline.animations.active_at(20.0), Some(true));
        document
            .dom_mut()
            .set_attribute(host, "class", "hide")
            .unwrap();
        let hidden = render_with_transitions(&document, &mut timeline, 2.0);
        assert_eq!(
            hidden.styles[&pseudo].get("opacity").unwrap().css_text(),
            "1"
        );
        assert_eq!(timeline.animations.active_at(20.0), Some(false));
        document.dom_mut().set_attribute(host, "class", "").unwrap();
        let show = render_with_transitions(&document, &mut timeline, 3.0);
        assert_eq!(show.styles[&pseudo].get("opacity").unwrap().css_text(), "0");
        assert_eq!(timeline.animations.active_at(20.0), Some(true));
    }

    #[test]
    fn css_shadow_animation_matches_static_intermediate_pixels() {
        let animated = Document::parse(
            r"<!doctype html><style>
            html,body{margin:0;background:white}
            #box{position:absolute;left:24px;top:24px;width:50px;height:30px;
                background:#ddd;border-radius:8px;animation:shadow 1s linear forwards}
            @keyframes shadow{from{box-shadow:none}to{box-shadow:0 8px 12px 4px red}}
            </style><div id=box></div>",
        );
        for (time, shadow) in [
            (0.0, "none"),
            (0.25, "0 2px 3px 1px rgba(255,0,0,.25)"),
            (0.5, "0 4px 6px 2px rgba(255,0,0,.5)"),
            (0.75, "0 6px 9px 3px rgba(255,0,0,.75)"),
            (1.0, "0 8px 12px 4px red"),
        ] {
            let reference = Document::parse(&format!(
                r"<!doctype html><style>
                html,body{{margin:0;background:white}}
                #box{{position:absolute;left:24px;top:24px;width:50px;height:30px;
                    background:#ddd;border-radius:8px;box-shadow:{shadow}}}
                </style><div id=box></div>"
            ));
            let actual = animated.render_reference(DocumentRenderOptions {
                animation_time: time,
                ..DocumentRenderOptions::default()
            });
            let expected = reference.render_reference(DocumentRenderOptions::default());
            assert_eq!(
                actual.raster.surface.pixels(),
                expected.raster.surface.pixels(),
                "shadow animation at {time}s must paint the exact static intermediate"
            );
        }
    }

    /// CSS Conditional 5 §5.4: a `@keyframes` rule written inside a container
    /// query is a global, name-defining at-rule and is not constrained by the
    /// condition, so it animates even when no container matches it.
    #[test]
    fn keyframes_inside_a_container_query_are_not_gated_by_it() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      animation: fade 1s linear forwards }
               @container (width > 100000px) {
                 @keyframes fade { from { opacity: 0 } to { opacity: 1 } }
               }
               </style><div id="box"></div>"#,
        );
        let half = document
            .render_reference(DocumentRenderOptions {
                animation_time: 0.5,
                ..DocumentRenderOptions::default()
            })
            .raster
            .surface
            .pixel(10, 10)
            .expect("mid-animation pixel");
        assert!(
            half.red == 255 && (120..=135).contains(&half.green),
            "the hoisted keyframes animate regardless of the container query: {half:?}"
        );
    }

    /// CSS Containment 3 §5.1: container-relative units resolve against the
    /// nearest ancestor that accepts queries on their axis. `cqmin` and
    /// `cqmax` may therefore combine two different containers, and an element
    /// with no eligible ancestor falls back to the small viewport size.
    #[test]
    fn container_units_resolve_after_the_container_feedback_pass() {
        let document = Document::parse(
            r"<!doctype html><style>
               html, body { margin: 0 }
               #outer { container-type: size; width: 400px; height: 300px }
               #inner { container-type: inline-size; width: 200px; height: 100px }
               #child { width: 10cqmin; height: 10cqmax }
               #orphan { width: 10cqw; height: 10cqh }
               </style>
               <div id=outer><div id=inner><div id=child></div></div></div>
               <div id=orphan></div>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        let size = |selector| {
            let node = target_id(document.dom(), selector);
            render
                .layout
                .fragments
                .iter()
                .find_map(
                    |fragment| match (&fragment.kind, fragment.source == Some(node)) {
                        (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size),
                        _ => None,
                    },
                )
                .expect("a box fragment for the queried element")
        };

        // The inline axis comes from `#inner` (200px) and the block axis from
        // `#outer` (300px), so the two units disagree by design.
        assert_eq!(
            size("#child"),
            PhysicalSize {
                width: 20.0,
                height: 30.0
            }
        );
        let viewport = render.layout.fragments.viewport;
        assert_eq!(
            size("#orphan"),
            PhysicalSize {
                width: viewport.width / 10.0,
                height: viewport.height / 10.0
            },
            "no eligible ancestor falls back to the small viewport size"
        );
    }

    #[test]
    fn viewport_container_units_do_not_need_a_measurement_without_size_containers() {
        let document = Document::parse(
            r"<!doctype html><style>
              .absent { container-type: size }
              #child { width: 50cqw; height: 20px }
              @container (width > 10px) { #child { width: 1px } }
              </style><div id=child></div>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(render.stage_timings.container_feedback_passes, 0);
        let node = target_id(document.dom(), "#child");
        let width = render.layout.fragments.iter().find_map(|fragment| {
            match (&fragment.kind, fragment.source == Some(node)) {
                (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size.width),
                _ => None,
            }
        });
        assert_eq!(width, Some(render.layout.fragments.viewport.width / 2.0));
    }

    /// A page whose container boxes do not depend on container-query styles
    /// settles after one measured pass: the second layout sees the same
    /// geometry and the loop stops without a third cascade.
    #[test]
    fn container_feedback_converges_after_one_recompute() {
        let document = Document::parse(
            r"<!doctype html><style>
               html, body { margin: 0 }
               #outer { container-type: size; width: 400px; height: 300px }
               #child { width: 50cqw; height: 20px }
               @container (width > 100px) { #child { background-color: red } }
               </style><div id=outer><div id=child></div></div>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            render.stage_timings.container_feedback_passes, 2,
            "the first measured context needs one recompute; the next layout is stable"
        );
        let child = target_id(document.dom(), "#child");
        let width = render
            .layout
            .fragments
            .iter()
            .find_map(
                |fragment| match (&fragment.kind, fragment.source == Some(child)) {
                    (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size.width),
                    _ => None,
                },
            )
            .expect("child box");
        assert!((width - 200.0).abs() < f32::EPSILON);
        assert_eq!(
            render.styles[&child]
                .get("background-color")
                .map(crate::css::computed::ComputedValue::css_text),
            Some("red"),
        );
    }

    /// Nested containers: the leaf reads the nearest inline-size container,
    /// and a query on the outer container still reaches the inner box. Both
    /// are resolved by the feedback loop even when only the outer subtree is
    /// re-cascaded.
    #[test]
    fn nested_container_feedback_resolves_the_leaf_against_the_inner_container() {
        let document = Document::parse(
            r"<!doctype html><style>
               html, body { margin: 0 }
               #outer { container-type: size; width: 400px; height: 300px }
               #inner { container-type: inline-size; width: 200px; height: 100px }
               #leaf { width: 50cqw; height: 10px }
               @container (width > 150px) { #leaf { background-color: red } }
               </style><div id=outer><div id=inner><div id=leaf></div></div></div>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        let leaf = target_id(document.dom(), "#leaf");
        let width = render
            .layout
            .fragments
            .iter()
            .find_map(
                |fragment| match (&fragment.kind, fragment.source == Some(leaf)) {
                    (FragmentKind::Box(geometry), true) => Some(geometry.content_rect.size.width),
                    _ => None,
                },
            )
            .expect("leaf box");
        assert!(
            (width - 100.0).abs() < f32::EPSILON,
            "50cqw of the 200px inner container, got {width}"
        );
        assert_eq!(
            render.styles[&leaf]
                .get("background-color")
                .map(crate::css::computed::ComputedValue::css_text),
            Some("red"),
        );
        assert!(
            render.stage_timings.container_feedback_passes <= 3,
            "feedback must stay bounded"
        );
    }

    /// Paint re-resolves `transform` and `transform-origin` lengths from the
    /// computed style, so it must receive the same measured containers layout
    /// used. `10cqw` is 40px of the 400px container; `10cqh` has no
    /// block-axis-eligible ancestor and falls back to the viewport.
    #[test]
    fn container_units_resolve_in_painted_transforms() {
        let document = Document::parse(
            r"<!doctype html><style>
               html, body { margin: 0 }
               #outer { container-type: inline-size; width: 400px; height: 100px }
               #moved { width: 10px; height: 10px; transform: translate(10cqw, 10cqh) }
               </style><div id=outer><div id=moved></div></div>",
        );
        let render = document.render_reference(DocumentRenderOptions::default());
        let moved = target_id(document.dom(), "#moved");
        let transform = render
            .display
            .list
            .items()
            .iter()
            .find_map(|item| match (&item.command, item.source == Some(moved)) {
                (DisplayCommand::PushStackingContext(context), true)
                    if context.reason == crate::paint::CompositingReason::Transform =>
                {
                    Some(context.transform)
                }
                _ => None,
            })
            .expect("the transformed box opens a stacking context");
        assert!((transform.translate_x - 40.0).abs() < f32::EPSILON);
        assert!(
            (transform.translate_y - render.layout.fragments.viewport.height / 10.0).abs()
                < f32::EPSILON
        );
    }

    #[test]
    fn container_unit_detection_reads_dimensions_not_identifiers() {
        assert!(super::text_mentions_container_unit("width: 50cqw"));
        assert!(super::text_mentions_container_unit("calc(50cqw + 1px)"));
        assert!(super::text_mentions_container_unit("-10CQMAX"));
        assert!(!super::text_mentions_container_unit("--cqw-theme: red"));
        assert!(!super::text_mentions_container_unit("cqw"));
        assert!(!super::text_mentions_container_unit("url(cqw.png)"));
    }

    /// Animated layout and transform values reach the typed computed style, so
    /// layout sees the interpolated width and paint sees the interpolated
    /// translate.
    #[test]
    fn css_animation_interpolates_width_and_transform() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { height: 20px; background: red;
                      animation: grow 1s linear forwards }
               @keyframes grow {
                 from { width: 0px; transform: translateX(0px) }
                 to { width: 20px; transform: translateX(10px) }
               }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions {
            animation_time: 0.5,
            ..DocumentRenderOptions::default()
        });
        let node = target_id(document.dom(), "#box");
        let style = output.styles.get(&node).expect("box style");
        assert_eq!(
            style
                .get("transform")
                .map(render_css::computed::ComputedValue::css_text),
            Some("translate(5px, 0px)")
        );
        let fragment = output
            .layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(node))
            .expect("box fragment");
        assert!(
            (fragment.rect.size.width - 10.0).abs() < 0.01,
            "{:?}",
            fragment.rect
        );
    }

    fn render_with_transitions(
        document: &Document,
        transitions: &mut TransitionState,
        time: f32,
    ) -> DocumentRenderOutput {
        let base_url = Url::parse("https://example.test/").expect("test URL");
        document.render_with_interaction_and_transitions(
            DocumentRenderOptions {
                animation_time: time,
                ..DocumentRenderOptions::default()
            },
            DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
            &base_url,
            &ExternalStyleSheets::default(),
            &ImageResources::default(),
            &InteractionState::default(),
            transitions,
        )
    }

    fn fragment_width(output: &DocumentRenderOutput, node: NodeId) -> f32 {
        output
            .layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(node))
            .map(|fragment| fragment.rect.size.width)
            .expect("element has a box")
    }

    #[test]
    fn svg_physical_hint_provenance_survives_real_layout_and_container_feedback() {
        let document = Document::parse(
            r#"<style>html,body{margin:0}svg{display:block}
               #flex{display:flex}#grid{display:grid}
               #container{container-type:size;width:120px;height:80px}
               @container (width > 80px){#queried{width:42px}}
               #animated{animation:change 1s linear}
               @keyframes change{from{width:30px}to{width:50px}}</style>
               <svg id="normal" viewBox="0 0 30 20"><rect width="30" height="20"/></svg>
               <div id="flex"><svg id="flexsvg" viewBox="0 0 30 20"/></div>
               <div id="grid"><svg id="gridsvg" viewBox="0 0 30 20"/></div>
               <svg id="outer" viewBox="0 0 30 20"><svg id="inner" viewBox="0 0 12 8"/></svg>
               <div id="container"><svg id="queried" viewBox="0 0 30 20"/></div>
               <svg id="animated" viewBox="0 0 30 20"/>"#,
        );
        for device_scale in [1.0, 2.0] {
            let output = document.render_reference(DocumentRenderOptions {
                device_scale,
                animation_time: 0.5,
                ..DocumentRenderOptions::default()
            });
            assert!(output.stage_timings.container_feedback_passes > 0);
            for (id, width, height) in [
                ("#normal", "30px", "20px"),
                ("#flexsvg", "30px", "20px"),
                ("#gridsvg", "30px", "20px"),
                ("#outer", "30px", "20px"),
                ("#inner", "12px", "8px"),
            ] {
                let style = &output.styles[&target_id(document.dom(), id)];
                assert_eq!(style.get("width").unwrap().css_text(), width);
                assert_eq!(style.get("height").unwrap().css_text(), height);
                assert!(style.dimension_has_presentational_hint("width"), "{id}");
                assert!(style.dimension_has_presentational_hint("height"), "{id}");
            }
            let queried = &output.styles[&target_id(document.dom(), "#queried")];
            assert_eq!(queried.get("width").unwrap().css_text(), "42px");
            assert!(!queried.dimension_has_presentational_hint("width"));
            assert!(queried.dimension_has_presentational_hint("height"));
            let animated = &output.styles[&target_id(document.dom(), "#animated")];
            assert_eq!(animated.get("width").unwrap().css_text(), "40px");
            assert!(!animated.dimension_has_presentational_hint("width"));
            assert!(animated.dimension_has_presentational_hint("height"));
            assert!(
                (fragment_width(&output, target_id(document.dom(), "#normal")) - 30.0).abs() < 0.01
            );
        }
    }

    #[test]
    fn svg_width_transition_sample_does_not_claim_the_target_hint() {
        let mut document = Document::parse(
            r#"<style>svg{display:block;transition:width 1s linear}
               svg.wide{width:40px}</style>
               <svg id="box" class="wide" viewBox="0 0 20 20"/>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();
        let start = render_with_transitions(&document, &mut transitions, 0.0);
        assert!(!start.styles[&node].dimension_has_presentational_hint("width"));
        document
            .dom_mut()
            .set_attribute(node, "class", "")
            .expect("class attribute");
        let _ = render_with_transitions(&document, &mut transitions, 0.0);
        let mid = render_with_transitions(&document, &mut transitions, 0.5);
        assert!((fragment_width(&mid, node) - 30.0).abs() < 0.01);
        assert!(!mid.styles[&node].dimension_has_presentational_hint("width"));
        assert!(mid.styles[&node].dimension_has_presentational_hint("height"));
        let end = render_with_transitions(&document, &mut transitions, 1.0);
        assert!((fragment_width(&end, node) - 20.0).abs() < 0.01);
        assert!(!end.styles[&node].dimension_has_presentational_hint("width"));
        let settled = render_with_transitions(&document, &mut transitions, 1.5);
        assert!((fragment_width(&settled, node) - 20.0).abs() < 0.01);
        assert!(settled.styles[&node].dimension_has_presentational_hint("width"));
    }

    /// CSS Transitions interpolate a changed length, reach layout mid-flight,
    /// and emit one transitionend after the duration.
    #[test]
    fn css_transition_samples_width_and_reports_transitionend() {
        let mut document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { width: 20px; height: 20px; background: red;
                      transition: width 1s linear; }
               #box.wide { width: 40px; }
               </style><div id="box"></div>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();
        assert!(
            (fragment_width(
                &render_with_transitions(&document, &mut transitions, 0.0),
                node
            ) - 20.0)
                .abs()
                < 0.01
        );

        document
            .dom_mut()
            .set_attribute(node, "class", "wide")
            .expect("class attribute");
        assert!(
            (fragment_width(
                &render_with_transitions(&document, &mut transitions, 0.0),
                node
            ) - 20.0)
                .abs()
                < 0.01
        );
        assert!(
            (fragment_width(
                &render_with_transitions(&document, &mut transitions, 0.5),
                node
            ) - 30.0)
                .abs()
                < 0.01
        );

        let end = render_with_transitions(&document, &mut transitions, 1.0);
        assert!((fragment_width(&end, node) - 40.0).abs() < 0.01);
        assert_eq!(end.transition_events.len(), 1);
        assert_eq!(end.transition_events[0].node, node);
        assert_eq!(end.transition_events[0].property, "width");
        assert!((end.transition_events[0].elapsed_time - 1.0).abs() < 1.0e-6);
        assert!(!transitions.has_active());
    }

    /// CSS Transitions 2 §3.3: a newly rendered element has no before-change
    /// style, so `@starting-style` supplies the origin of its entry transition.
    #[test]
    fn css_starting_style_animates_opacity_on_first_render() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { width: 20px; height: 20px; background: red;
                      opacity: 1; transition: opacity 1s linear;
                      @starting-style { opacity: 0 } }
               </style><div id="box"></div>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();

        let start = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            start.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("0"),
            "the first frame paints the starting value"
        );
        assert_eq!(
            start
                .transition_events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            [
                render_css::transition::TransitionEventKind::Run,
                render_css::transition::TransitionEventKind::Start,
            ]
        );
        assert!(transitions.has_active());

        let middle = render_with_transitions(&document, &mut transitions, 0.5);
        assert_eq!(
            middle.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("0.5")
        );

        let end = render_with_transitions(&document, &mut transitions, 1.0);
        assert_eq!(
            end.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("1")
        );
        assert_eq!(end.transition_events.len(), 1);
        assert_eq!(
            end.transition_events[0].kind,
            render_css::transition::TransitionEventKind::End
        );
        assert_eq!(end.transition_events[0].property, "opacity");
        assert!((end.transition_events[0].elapsed_time - 1.0).abs() < 1.0e-6);
        assert!(!transitions.has_active());
    }

    #[test]
    fn starting_duration_does_not_animate_zero_after_change_duration() {
        let document = Document::parse(
            r"<!doctype html><style>
            #a {opacity:1;transition:opacity 0s}
            #b {opacity:1;transition:opacity 1s linear}
            @starting-style {
                #a,#b {opacity:0;transition-duration:2s}
            }
            </style><div id=a></div><div id=b></div>",
        );
        let mut transitions = TransitionState::default();
        let output = render_with_transitions(&document, &mut transitions, 0.0);
        let a = target_id(document.dom(), "#a");
        let b = target_id(document.dom(), "#b");
        assert_eq!(output.styles[&a].get("opacity").unwrap().css_text(), "1");
        assert_eq!(output.styles[&b].get("opacity").unwrap().css_text(), "0");
        assert_eq!(output.transition_events.len(), 2);
        assert!(output.transition_events.iter().all(|event| event.node == b));
        let end = render_with_transitions(&document, &mut transitions, 1.0);
        assert_eq!(end.styles[&b].get("opacity").unwrap().css_text(), "1");
        assert!(!transitions.has_active());
    }

    /// A starting value is only an origin for a covered property. When the
    /// transition list does not name `opacity`, the entry leaves it at its
    /// after-change value and starts nothing.
    #[test]
    fn css_starting_style_needs_a_matching_transition_property() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { width: 20px; height: 20px; background: red;
                      opacity: 1; transition: color 1s linear;
                      @starting-style { opacity: 0 } }
               </style><div id="box"></div>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();

        let output = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            output.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("1")
        );
        assert_eq!(output.transition_events, []);
        assert!(!transitions.has_active());
    }

    /// A `@starting-style` nested in one rule matches only that rule's
    /// selector: the sibling with no starting rule keeps its opacity.
    #[test]
    fn css_nested_starting_style_matches_only_its_enclosing_selector() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #a { width: 20px; height: 20px; background: red;
                    opacity: 1; transition: opacity 1s linear;
                    @starting-style { opacity: 0 } }
               #b { width: 20px; height: 20px; background: blue;
                    opacity: 1; transition: opacity 1s linear; }
               </style><div id="a"></div><div id="b"></div>"#,
        );
        let a = target_id(document.dom(), "#a");
        let b = target_id(document.dom(), "#b");
        let mut transitions = TransitionState::default();

        let output = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            output.styles[&a]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("0")
        );
        assert_eq!(
            output.styles[&b]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("1"),
            "the other selector has no starting rule"
        );
        assert_eq!(transitions.active_count(), 1);
        assert!(
            output.transition_events.iter().all(|event| event.node == a),
            "only #a enters with a transition"
        );
    }

    /// `display: none` elements are not rendered, so they have no entry
    /// transition. Removing the hidden class makes the element rendered for
    /// the first time and starts the transition from the starting value.
    #[test]
    fn css_starting_style_waits_for_display_none_to_become_rendered() {
        let mut document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { width: 20px; height: 20px; background: red;
                      opacity: 1; transition: opacity 1s linear;
                      @starting-style { opacity: 0 } }
               #box.hidden { display: none }
               </style><div id="box" class="hidden"></div>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();

        let hidden = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(hidden.transition_events, []);
        assert!(!transitions.has_active());
        assert_eq!(
            hidden.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("1")
        );

        document
            .dom_mut()
            .set_attribute(node, "class", "")
            .expect("class attribute");
        let shown = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            shown.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("0"),
            "becoming rendered starts the entry transition"
        );
        assert!(transitions.has_active());

        let middle = render_with_transitions(&document, &mut transitions, 0.5);
        assert_eq!(
            middle.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("0.5")
        );
    }

    /// A node inserted after the first style change event has no before-change
    /// style either, so it enters through its starting style just like an
    /// element present at first render.
    #[test]
    fn css_starting_style_applies_to_an_inserted_node() {
        let mut document = Document::parse(
            r"<!doctype html><style>
               html, body { margin: 0 }
               .box { width: 20px; height: 20px; background: red;
                      opacity: 1; transition: opacity 1s linear;
                      @starting-style { opacity: 0 } }
               </style><body></body>",
        );
        let mut transitions = TransitionState::default();
        let initial = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(initial.transition_events, []);

        let node = {
            let dom = document.dom_mut();
            let node = dom.create_element("div");
            dom.set_attribute(node, "class", "box").expect("class");
            let body = target_id(dom, "body");
            dom.append_child(body, node).expect("append");
            node
        };
        let output = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            output.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("0")
        );
        assert_eq!(transitions.active_count(), 1);
    }

    /// A document with no `@starting-style` has no entry transitions: the
    /// static computed values are exactly the after-change values and the
    /// sampler has nothing to start.
    #[test]
    fn css_without_starting_style_keeps_static_first_render() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { width: 20px; height: 20px; background: red;
                      opacity: 1; transition: opacity 1s linear; }
               </style><div id="box"></div>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();

        let output = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            output.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("1")
        );
        assert_eq!(output.transition_events, []);
        assert!(!transitions.has_active());
    }

    /// A comma-separated animation list samples every entry and lets the later
    /// animation win when both name the same property.
    #[test]
    fn css_animation_list_samples_every_entry() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { height: 20px; background: red;
                      animation: grow 1s linear both, fade 1s linear both; }
               @keyframes grow { from { width: 0px } to { width: 40px } }
               @keyframes fade { from { opacity: 0 } to { opacity: 1 } }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions {
            animation_time: 0.5,
            ..DocumentRenderOptions::default()
        });
        let node = target_id(document.dom(), "#box");
        let fragment = output
            .layout
            .fragments
            .iter()
            .find(|fragment| fragment.source == Some(node))
            .expect("box fragment");
        assert!(
            (fragment.rect.size.width - 20.0).abs() < 0.01,
            "{:?}",
            fragment.rect
        );
        assert_eq!(
            output.styles[&node]
                .get("opacity")
                .map(render_css::computed::ComputedValue::css_text),
            Some("0.5")
        );
    }

    /// `transform: none` is the identity, so a transition to a concrete
    /// transform interpolates instead of flipping at the halfway point.
    #[test]
    fn css_transition_interpolates_transform_from_none() {
        let mut document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { width: 20px; height: 20px; background: red;
                      transform: none; transition: transform 1s linear; }
               #box.moved { transform: translateY(10px); }
               </style><div id="box"></div>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();
        render_with_transitions(&document, &mut transitions, 0.0);
        document
            .dom_mut()
            .set_attribute(node, "class", "moved")
            .expect("class attribute");
        render_with_transitions(&document, &mut transitions, 0.0);
        let mid = render_with_transitions(&document, &mut transitions, 0.5);
        assert_eq!(
            mid.styles[&node]
                .get("transform")
                .map(render_css::computed::ComputedValue::css_text),
            Some("translate(0px, 5px)")
        );
    }

    /// `transition-behavior: allow-discrete` keeps a disappearing display box
    /// painted until the end, then applies `display: none`.
    #[test]
    fn css_transition_allow_discrete_steps_display() {
        let mut document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0 }
               #box { width: 20px; height: 20px; background: red;
                      display: block;
                      transition: display 1s linear allow-discrete; }
               #box.hidden { display: none; }
               </style><div id="box"></div>"#,
        );
        let node = target_id(document.dom(), "#box");
        let mut transitions = TransitionState::default();
        let initial = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            initial.styles[&node]
                .get("display")
                .map(render_css::computed::ComputedValue::css_text),
            Some("block")
        );
        document
            .dom_mut()
            .set_attribute(node, "class", "hidden")
            .expect("class attribute");
        let start = render_with_transitions(&document, &mut transitions, 0.0);
        assert_eq!(
            start.styles[&node]
                .get("display")
                .map(render_css::computed::ComputedValue::css_text),
            Some("block")
        );
        let middle = render_with_transitions(&document, &mut transitions, 0.5);
        assert_eq!(
            middle.styles[&node]
                .get("display")
                .map(render_css::computed::ComputedValue::css_text),
            Some("block")
        );
        let end = render_with_transitions(&document, &mut transitions, 1.0);
        assert_eq!(
            end.styles[&node]
                .get("display")
                .map(render_css::computed::ComputedValue::css_text),
            Some("none")
        );
        assert_eq!(end.transition_events.len(), 1);
        assert_eq!(
            end.transition_events[0].kind,
            render_css::transition::TransitionEventKind::End
        );
    }

    fn checkbox_test_pixels(
        surface: &crate::paint::Surface,
        x: u32,
        y: u32,
        side: u32,
    ) -> Vec<Color> {
        let mut pixels = Vec::new();
        for row in y..y + side {
            for column in x..x + side {
                pixels.push(surface.pixel(column, row).expect("checkbox pixel"));
            }
        }
        pixels
    }

    #[test]
    fn checkbox_paint_tracks_live_states_and_preserves_author_boxes_at_two_scales() {
        for (device_scale, scale) in [(1.0, 1_u32), (2.0, 2)] {
            let mut document = Document::parse(
                r"<!doctype html><style>
                html,body { margin:0;background:white }
                input { display:block;position:absolute;top:10px;width:28px;height:28px;margin:0 }
                #native { left:10px }
                #group { accent-color:#d43c21 }
                #accent { left:50px }
                #none { left:90px;appearance:none;border:0;background:#112233 }
                #custom { left:130px;appearance:none;border:0;background:#112233 }
                #custom:checked { background:lime }
                #disabled { left:170px }
                #legend { left:210px }
                #denied { left:250px }
                fieldset { border:0;margin:0;padding:0 }
                #unrelated { position:absolute;left:290px;top:10px;width:28px;height:28px;background:#123456 }
                </style><input id=native type=checkbox>
                <div id=group><input id=accent type=checkbox checked></div>
                <input id=none type=checkbox><input id=custom type=checkbox>
                <input id=disabled type=checkbox checked disabled>
                <fieldset disabled><legend><input id=legend type=checkbox checked></legend>
                <input id=denied type=checkbox checked></fieldset><div id=unrelated></div>",
            );
            let native = target_id(document.dom(), "#native");
            let none = target_id(document.dom(), "#none");
            let custom = target_id(document.dom(), "#custom");
            let accent = target_id(document.dom(), "#accent");
            let options = DocumentRenderOptions {
                device_scale,
                ..DocumentRenderOptions::default()
            };
            let initial = document.render_reference(options);
            assert_eq!(
                initial.styles[&native]
                    .typed("appearance")
                    .unwrap()
                    .to_css(),
                "auto"
            );
            assert_eq!(
                initial.styles[&none].typed("appearance").unwrap().to_css(),
                "none"
            );
            assert_eq!(
                initial.styles[&accent]
                    .typed("accent-color")
                    .unwrap()
                    .to_css(),
                "rgb(212, 60, 33)"
            );
            let crop = |output: &DocumentRenderOutput, x| {
                checkbox_test_pixels(&output.raster.surface, x * scale, 10 * scale, 28 * scale)
            };
            let initial_native = crop(&initial, 10);
            let initial_none = crop(&initial, 90);
            let initial_custom = crop(&initial, 130);
            let unrelated = crop(&initial, 290);
            assert!(crop(&initial, 50).contains(&Color::rgb(212, 60, 33)));
            assert_eq!(crop(&initial, 170), crop(&initial, 250));
            assert_ne!(crop(&initial, 170), crop(&initial, 210));
            assert_eq!(
                initial.raster.surface.pixel(100 * scale, 20 * scale),
                Some(Color::rgb(17, 34, 51))
            );

            document.dom_mut().set_checkbox_checked(native, true);
            document.dom_mut().set_checkbox_checked(none, true);
            document.dom_mut().set_checkbox_checked(custom, true);
            let checked = document.render_reference(options);
            let native_checked = crop(&checked, 10);
            assert_ne!(native_checked, initial_native);
            assert!(native_checked.contains(&Color::rgb(0, 104, 215)));
            assert!(native_checked.contains(&Color::WHITE));
            assert_eq!(crop(&checked, 90), initial_none);
            assert_ne!(crop(&checked, 130), initial_custom);
            assert_eq!(
                checked.raster.surface.pixel(140 * scale, 20 * scale),
                Some(Color::rgb(0, 255, 0))
            );
            assert_eq!(crop(&checked, 290), unrelated);

            document.dom_mut().set_input_indeterminate(native, true);
            document.dom_mut().set_input_indeterminate(custom, true);
            let indeterminate = document.render_reference(options);
            assert_ne!(crop(&indeterminate, 10), native_checked);
            assert_ne!(crop(&indeterminate, 10), initial_native);
            assert_eq!(crop(&indeterminate, 130), initial_custom);
            document.dom_mut().set_input_indeterminate(native, false);
            let restored_check = document.render_reference(options);
            assert_eq!(crop(&restored_check, 10), native_checked);
            document.dom_mut().set_checkbox_checked(native, false);
            let restored = document.render_reference(options);
            assert_eq!(crop(&restored, 10), initial_native);
            assert_eq!(crop(&restored, 90), initial_none);
            assert_eq!(crop(&restored, 290), unrelated);
        }
    }

    #[test]
    fn checkbox_widget_respects_transform_clip_opacity_and_dark_scheme() {
        let document = Document::parse(
            r"<!doctype html><style>
            html,body{margin:0;background:white}
            #box{position:absolute;left:10px;top:10px;margin:0;width:28px;height:28px;
                 transform:translateX(40px);clip-path:inset(0 50% 0 0);opacity:0.5}
            #dark{position:absolute;left:100px;top:10px;margin:0;width:28px;height:28px;
                  color-scheme:dark}
            </style><input id=box type=checkbox checked><input id=dark type=checkbox checked>",
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(output.raster.surface.pixel(20, 20), Some(Color::WHITE));
        let tinted = output.raster.surface.pixel(55, 17).unwrap();
        assert_ne!(tinted, Color::WHITE);
        assert_ne!(tinted, Color::rgb(0, 104, 215));
        assert_eq!(output.raster.surface.pixel(72, 20), Some(Color::WHITE));
        assert!(
            checkbox_test_pixels(&output.raster.surface, 100, 10, 28)
                .contains(&Color::rgb(99, 161, 255))
        );
    }

    /// CSS `filter: grayscale(1)` replaces colour by its luminance.
    #[test]
    fn css_filter_grayscale_removes_colour() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red; filter: grayscale(1) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let pixel = output.raster.surface.pixel(10, 10).expect("filtered pixel");
        assert!(
            (i16::from(pixel.red) - i16::from(pixel.green)).abs() <= 1,
            "{pixel:?}"
        );
        assert!(
            (i16::from(pixel.green) - i16::from(pixel.blue)).abs() <= 1,
            "{pixel:?}"
        );
        assert!(pixel.red < 70, "{pixel:?}");
    }

    /// CSS `filter: saturate(0)` also removes colour, through the saturation
    /// matrix rather than the grayscale blend.
    #[test]
    fn css_filter_saturate_zero_removes_colour() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: rgb(0, 200, 0);
                      filter: saturate(0) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let pixel = output.raster.surface.pixel(10, 10).expect("filtered pixel");
        assert!(
            (i16::from(pixel.red) - i16::from(pixel.green)).abs() <= 1,
            "{pixel:?}"
        );
        assert!(
            (i16::from(pixel.green) - i16::from(pixel.blue)).abs() <= 1,
            "{pixel:?}"
        );
    }

    /// CSS `drop-shadow()` paints the alpha silhouette offset behind the
    /// element and keeps the original on top.
    #[test]
    fn css_filter_drop_shadow_paints_behind_the_element() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      filter: drop-shadow(10px 0 0 black) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            output.raster.surface.pixel(5, 10),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(output.raster.surface.pixel(25, 10), Some(Color::BLACK));
    }

    /// CSS `mask-image: radial-gradient()` fades the element towards its
    /// edges: the centre keeps the background, the far corner does not.
    #[test]
    fn css_mask_image_radial_gradient_fades_the_element() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      mask-image: radial-gradient(circle at center, black, transparent) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let centre = output.raster.surface.pixel(10, 10).expect("centre pixel");
        assert!(centre.red == 255 && centre.green < 30, "{centre:?}");
        let corner = output.raster.surface.pixel(19, 19).expect("corner pixel");
        assert!(corner.green > 200 && corner.red == 255, "{corner:?}");
    }

    /// CSS `conic-gradient()` rotates its stops clockwise from the `from`
    /// angle: the top-right quadrant is red and the bottom-right is blue.
    #[test]
    fn css_conic_gradient_background_paints_clockwise_angles() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px;
                      background: conic-gradient(from 0deg at 50% 50%,
                                                red 0deg 90deg, blue 90deg 360deg) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let top_right = output.raster.surface.pixel(15, 5).expect("top-right pixel");
        let bottom_right = output
            .raster
            .surface
            .pixel(15, 15)
            .expect("bottom-right pixel");
        assert_eq!(top_right, Color::rgb(255, 0, 0));
        assert_eq!(bottom_right, Color::rgb(0, 0, 255));
    }

    /// `repeating-linear-gradient()` restarts its stop list at the last stop's
    /// position instead of clamping to the box's far edge.
    #[test]
    fn css_repeating_linear_gradient_background_repeats_stops() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px;
                      background: repeating-linear-gradient(90deg,
                        red 0% 10%, blue 10% 20%) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            output.raster.surface.pixel(1, 10),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(
            output.raster.surface.pixel(3, 10),
            Some(Color::rgb(0, 0, 255))
        );
        assert_eq!(
            output.raster.surface.pixel(5, 10),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(
            output.raster.surface.pixel(7, 10),
            Some(Color::rgb(0, 0, 255))
        );
    }

    /// CSS `mask-image: url(...)` uses a fetched raster's alpha channel.
    #[test]
    fn css_mask_image_url_uses_the_loaded_image_alpha() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      mask-image: url(mask.png); mask-size: 100% 100% }
               </style><div id="box"></div>"#,
        );
        let initial = document.render_reference(DocumentRenderOptions::default());
        let url = Url::parse("https://example.test/").unwrap();
        let discovery = crate::image::discover_images_with_styles(
            document.dom(),
            &initial.styles,
            &url,
            ImageLimits::default(),
        );
        let key = discovery
            .resources
            .iter()
            .find(|resource| resource.key.source == crate::image::ImageSource::CssMask)
            .map(|resource| resource.key.clone())
            .expect("mask image is discovered");
        let mask =
            DecodedImage::from_pixels(2, 1, vec![Color::rgba(0, 0, 0, 255), Color::TRANSPARENT])
                .expect("mask image");
        let mut images = ImageResources::default();
        images
            .insert(key, mask, ImageLimits::default())
            .expect("mask image stores");
        let output = document.render_with_images(
            DocumentRenderOptions::default(),
            DocumentBackends {
                text_measurer: &crate::layout::SimpleTextMeasurer,
                text_shaper: &crate::paint::ReferenceTextShaper,
                glyph_masks: &crate::paint::NoGlyphMasks,
                font_face_installer: None,
            },
            &images,
        );
        assert_eq!(
            output.raster.surface.pixel(5, 10),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(output.raster.surface.pixel(15, 10), Some(Color::WHITE));
    }

    /// `mask-size`, `mask-position` and `mask-repeat: no-repeat` place one
    /// tile; everything outside the tile is fully masked.
    #[test]
    fn css_mask_size_position_and_no_repeat_place_one_tile() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 40px; height: 20px; background: red;
                      mask-image: linear-gradient(black, black);
                      mask-size: 10px 10px; mask-position: 10px 0;
                      mask-repeat: no-repeat }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(output.raster.surface.pixel(5, 5), Some(Color::WHITE));
        assert_eq!(output.raster.surface.pixel(9, 5), Some(Color::WHITE));
        assert_eq!(
            output.raster.surface.pixel(10, 5),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(
            output.raster.surface.pixel(15, 5),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(output.raster.surface.pixel(15, 15), Some(Color::WHITE));
        assert_eq!(output.raster.surface.pixel(25, 5), Some(Color::WHITE));
    }

    /// The default/repeat case tiles the mask over the whole border box.
    #[test]
    fn css_mask_size_and_repeat_tile_the_mask() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 40px; height: 20px; background: red;
                      mask-image: linear-gradient(black, black);
                      mask-size: 10px 10px; mask-repeat: repeat }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        for (x, y) in [(5, 5), (15, 5), (35, 5), (15, 15), (35, 15)] {
            assert_eq!(
                output.raster.surface.pixel(x, y),
                Some(Color::rgb(255, 0, 0)),
                "({x},{y})"
            );
        }
    }

    /// CSS `mask-image: linear-gradient()` multiplies the layer's alpha.
    #[test]
    fn css_mask_image_linear_gradient_limits_the_element() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      mask-image: linear-gradient(90deg, transparent, black) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let left = output.raster.surface.pixel(2, 10).expect("masked left");
        let right = output.raster.surface.pixel(18, 10).expect("masked right");
        assert!(left.green > 200 && left.red == 255, "{left:?}");
        assert!(right.red == 255 && right.green < 50, "{right:?}");
    }

    /// CSS `clip-path: url(#id)` resolves an inline SVG clipPath. This one is
    /// in `objectBoundingBox` units, so its left half covers the left half of
    /// the HTML box.
    #[test]
    fn css_clip_path_url_resolves_an_inline_svg_clip_path() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      clip-path: url(#half) }
               </style>
               <svg width="0" height="0"><defs>
                 <clipPath id="half" clipPathUnits="objectBoundingBox">
                   <rect width="0.5" height="1"/>
                 </clipPath>
               </defs></svg>
               <div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            output.raster.surface.pixel(5, 29),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(output.raster.surface.pixel(15, 29), Some(Color::WHITE));
    }

    /// CSS `clip-path: circle()` must clip the element's background and
    /// children, not merely reach the display list. The corners of the 20x20
    /// red box are outside the 5px circle; the centre is inside.
    #[test]
    fn css_clip_path_circle_clips_the_painted_box() {
        let document = Document::parse(
            r#"<!doctype html><style>
               html, body { margin: 0; background: white }
               #box { width: 20px; height: 20px; background: red;
                      clip-path: circle(5px at 10px 10px) }
               </style><div id="box"></div>"#,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(
            output.raster.surface.pixel(10, 10),
            Some(Color::rgb(255, 0, 0))
        );
        assert_eq!(output.raster.surface.pixel(0, 0), Some(Color::WHITE));
        assert_eq!(output.raster.surface.pixel(19, 19), Some(Color::WHITE));
    }

    /// `currentColor` inside an inline `svg` takes the element's computed
    /// `color`, and changing that colour under unchanged markup re-rasterises
    /// the icon on the next render.
    #[test]
    fn current_color_in_an_inline_svg_follows_the_computed_color() {
        let mut document = Document::parse(
            r#"<!doctype html><style>body { margin:0 } div { color: rgb(0, 128, 0) }</style>
               <div><svg id=icon width=16 height=16 viewBox="0 0 16 16">
               <rect width=16 height=16 fill="currentColor"/></svg></div>"#,
        );
        let icon = target_id(document.dom(), "#icon");
        let green = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(centre_pixel(&green, icon), Some(Color::rgb(0, 128, 0)));

        let div = target_id(document.dom(), "div");
        document
            .dom_mut()
            .set_attribute(div, "style", "color: rgb(0, 0, 255)")
            .expect("the style attribute is set");
        let blue = document.render_reference(DocumentRenderOptions::default());
        assert_eq!(centre_pixel(&blue, icon), Some(Color::rgb(0, 0, 255)));
    }

    /// An author `width: auto` overrides the presentation hint that carries an
    /// `svg`'s `width` attribute. The `svg` is a replaced element, so it then
    /// takes its intrinsic width, as a browser does, rather than collapsing to
    /// zero. A page logo written this way was invisible before.
    #[test]
    fn an_inline_svg_with_an_auto_width_takes_its_intrinsic_width() {
        let document = Document::parse(
            r##"<!doctype html><style>body { margin:0 } svg { width:auto }</style>
               <svg id=logo width=40 height=10 viewBox="0 0 40 10">
               <rect width=40 height=10 fill="#0000ff"/></svg>"##,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let logo = target_id(document.dom(), "#logo");
        let laid_out = output
            .layout
            .fragments
            .iter()
            .find_map(|fragment| match &fragment.kind {
                FragmentKind::Box(geometry) if fragment.source == Some(logo) => {
                    Some(geometry.content_rect)
                }
                _ => None,
            })
            .expect("the inline svg lays out a box");
        assert_eq!(
            (laid_out.size.width, laid_out.size.height),
            (40.0, 10.0),
            "an auto-width svg did not take its intrinsic size"
        );
        assert_eq!(centre_pixel(&output, logo), Some(Color::rgb(0, 0, 255)));
    }

    /// With no `width`, `height` or `viewBox`, an inline `svg` has no size of
    /// its own, so it takes the 300x150 default its raster is made at.
    #[test]
    fn an_inline_svg_with_no_size_takes_the_default_replaced_size() {
        let document = Document::parse(
            r##"<!doctype html><style>body { margin:0 }</style>
               <svg id=bare><rect width=10 height=10 fill="#ff0000"/></svg>"##,
        );
        let output = document.render_reference(DocumentRenderOptions::default());
        let bare = target_id(document.dom(), "#bare");
        let laid_out = output
            .layout
            .fragments
            .iter()
            .find_map(|fragment| match &fragment.kind {
                FragmentKind::Box(geometry) if fragment.source == Some(bare) => {
                    Some(geometry.content_rect)
                }
                _ => None,
            })
            .expect("the inline svg lays out a box");
        assert_eq!((laid_out.size.width, laid_out.size.height), (300.0, 150.0));
    }
}
