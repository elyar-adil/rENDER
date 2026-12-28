//! End-to-end checks of the 2D context: each test runs a script against a real
//! DOM and reads pixels back through `getImageData`, the way a conformance
//! test does.

#![allow(
    // Geometry and pixel code converts between float coordinates and pixel
    // indices. Every conversion is preceded by a clamp or a floor, and the
    // bounds are the canvas or path extent, so truncation is the intent.
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    // Exact comparisons are intended: a degenerate segment is exactly zero
    // length, and an edge is exactly horizontal.
    clippy::float_cmp,
    // The specification's own names (x1, cp2y, ...) are kept.
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::collapsible_if,
    clippy::single_match_else
)]

use base64::Engine as _;
use image_codec::GenericImageView as _;
use render_js::{JsRuntime, JsValue};

use super::CanvasHandle;

/// Runs `script` on a page with one 10 by 10 `<canvas id="c">` and returns the
/// string it evaluates to.
pub(super) fn run(script: &str) -> String {
    let output = render_html::parse_document(
        "<!doctype html><body><canvas id=c width=10 height=10></canvas>",
    );
    let mut dom = output.dom;
    let mut runtime = JsRuntime::new(&dom);
    runtime.install_canvas_host(Box::new(CanvasHandle::default()));
    let outcome = runtime
        .execute(&mut dom, script)
        .unwrap_or_else(|error| panic!("the script failed: {error:?}"));
    match outcome.value {
        JsValue::String(text) => text.to_lossy(),
        other => panic!("the script did not return a string: {other:?}"),
    }
}

const SETUP: &str = "var c = document.getElementById('c'); var ctx = c.getContext('2d');";

/// The RGBA of pixel `(x, y)` as the script reads it.
fn pixel(x: u32, y: u32) -> String {
    format!(
        "(function(){{var d = ctx.getImageData({x}, {y}, 1, 1).data; return [d[0], d[1], d[2], d[3]].join(',');}})()"
    )
}

#[test]
fn an_unsupported_context_kind_is_null_and_the_2d_context_is_one_object() {
    assert_eq!(
        run("var c = document.getElementById('c'); String(c.getContext('webgl'))"),
        "null"
    );
    assert_eq!(
        run(
            "var c = document.getElementById('c'); String(c.getContext('2d') === c.getContext('2d'))"
        ),
        "true"
    );
}

#[test]
fn a_fresh_canvas_is_transparent_black() {
    assert_eq!(run(&format!("{SETUP} {}", pixel(3, 3))), "0,0,0,0");
}

#[test]
fn fill_rect_with_the_default_fill_style_paints_opaque_black_inside_only() {
    let script = format!(
        "{SETUP} ctx.fillRect(2, 2, 4, 4); [{}, {}, {}].join('|')",
        pixel(2, 2),
        pixel(5, 5),
        pixel(6, 6)
    );
    assert_eq!(run(&script), "0,0,0,255|0,0,0,255|0,0,0,0");
}

#[test]
fn fill_style_colours_and_serialization_round_trip() {
    let script = format!(
        "{SETUP} ctx.fillStyle = 'rgba(0, 255, 0, 0.5)'; var s = ctx.fillStyle; \
         ctx.fillRect(0, 0, 10, 10); s + ' ' + {}",
        pixel(4, 4)
    );
    assert_eq!(run(&script), "rgba(0, 255, 0, 0.5) 0,255,0,128");
    assert_eq!(
        run(&format!(
            "{SETUP} ctx.fillStyle = 'not a colour'; ctx.fillStyle"
        )),
        "#000000"
    );
}

#[test]
fn global_alpha_scales_the_source_alpha() {
    let script = format!(
        "{SETUP} ctx.globalAlpha = 0.5; ctx.fillStyle = 'rgb(0, 0, 255)'; ctx.fillRect(0, 0, 10, 10); {}",
        pixel(1, 1)
    );
    assert_eq!(run(&script), "0,0,255,128");
}

#[test]
fn clear_rect_removes_what_was_painted() {
    let script = format!(
        "{SETUP} ctx.fillRect(0, 0, 10, 10); ctx.clearRect(2, 2, 3, 3); [{}, {}].join('|')",
        pixel(3, 3),
        pixel(0, 0)
    );
    assert_eq!(run(&script), "0,0,0,0|0,0,0,255");
}

#[test]
fn save_and_restore_bring_back_the_transform_and_the_style() {
    let script = format!(
        "{SETUP} ctx.save(); ctx.translate(5, 0); ctx.fillStyle = 'red'; ctx.fillRect(0, 0, 2, 2); \
         ctx.restore(); ctx.fillStyle = 'blue'; ctx.fillRect(0, 0, 1, 1); \
         [{}, {}, {}].join('|')",
        pixel(6, 0),
        pixel(0, 0),
        pixel(1, 0)
    );
    assert_eq!(run(&script), "255,0,0,255|0,0,255,255|0,0,0,0");
}

#[test]
fn a_filled_circle_covers_its_centre_and_not_its_corner() {
    let script = format!(
        "{SETUP} ctx.beginPath(); ctx.arc(5, 5, 4, 0, Math.PI * 2); ctx.fill(); [{}, {}].join('|')",
        pixel(5, 5),
        pixel(0, 0)
    );
    assert_eq!(run(&script), "0,0,0,255|0,0,0,0");
}

#[test]
fn stroke_rect_paints_a_border_and_leaves_the_middle_open() {
    let script = format!(
        "{SETUP} ctx.lineWidth = 2; ctx.strokeRect(2, 2, 6, 6); [{}, {}].join('|')",
        pixel(2, 4),
        pixel(5, 5)
    );
    assert_eq!(run(&script), "0,0,0,255|0,0,0,0");
}

#[test]
fn put_image_data_writes_straight_alpha_pixels_back_unchanged() {
    let script = format!(
        "{SETUP} var img = ctx.createImageData(2, 1); img.data[0] = 10; img.data[1] = 20; \
         img.data[2] = 30; img.data[3] = 255; ctx.putImageData(img, 4, 4); \
         var back = ctx.getImageData(4, 4, 1, 1).data; [back[0], back[1], back[2], back[3]].join(',')"
    );
    assert_eq!(run(&script), "10,20,30,255");
}

#[test]
fn a_negative_arc_radius_throws_index_size_error() {
    let script = format!(
        "{SETUP} var name = 'none'; try {{ ctx.arc(0, 0, -1, 0, 1); }} catch (e) {{ name = e.name; }} name"
    );
    assert_eq!(run(&script), "IndexSizeError");
}

#[test]
fn a_negative_dash_is_ignored_and_a_valid_one_is_read_back() {
    let script = format!(
        "{SETUP} ctx.setLineDash([1, 2]); ctx.setLineDash([-1, 2]); ctx.getLineDash().join(',')"
    );
    assert_eq!(run(&script), "1,2");
}

#[test]
fn round_rect_one_radius_rounds_every_corner() {
    // WPT 2d.path.roundrect.1.radius.double, at its own size: the corner
    // pixels the radius cuts away stay red, the middle is green.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);          ctx.beginPath(); ctx.roundRect(0, 0, 100, 50, [20]);          ctx.fillStyle = '#0f0'; ctx.fill();          [{}, {}, {}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(98, 1),
        pixel(98, 48),
        pixel(1, 48),
        pixel(50, 25)
    );
    assert_eq!(
        run(&script),
        "255,0,0,255|255,0,0,255|255,0,0,255|255,0,0,255|0,255,0,255"
    );
}

#[test]
fn round_rect_four_radii_round_only_the_named_corners() {
    // WPT 2d.path.roundrect.4.radii.3.double: [0, 0, 20, 0] rounds only the
    // bottom-right corner.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);          ctx.beginPath(); ctx.roundRect(0, 0, 100, 50, [0, 0, 20, 0]);          ctx.fillStyle = '#0f0'; ctx.fill();          [{}, {}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(98, 1),
        pixel(98, 48),
        pixel(1, 48)
    );
    assert_eq!(
        run(&script),
        "0,255,0,255|0,255,0,255|255,0,0,255|0,255,0,255"
    );
}

#[test]
fn round_rect_radii_scales_when_edges_cannot_hold_them() {
    // WPT 2d.path.roundrect.radius.intersecting.2: adjacent radii wider than
    // the edge scale down by the one factor, so the shape stays a rectangle.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);          ctx.beginPath(); ctx.roundRect(0, 0, 100, 50, [40, 40]);          ctx.fillStyle = '#0f0'; ctx.fill();          [{}, {}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(98, 1),
        pixel(98, 48),
        pixel(1, 48)
    );
    // 40 + 40 = 80 > 50 (the height), so every radius scales by 25/40: the
    // corners still cut, just shallower.
    assert_eq!(
        run(&script),
        "255,0,0,255|255,0,0,255|255,0,0,255|255,0,0,255"
    );
}

#[test]
fn round_rect_negative_sizes_flip_their_corners() {
    // WPT 2d.path.roundrect.negative: a negative width or height draws the
    // same shape as the positive one with the corners swapped.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);          ctx.beginPath();          ctx.roundRect(0, 0, 50, 25, [10, 0, 0, 0]);          ctx.roundRect(100, 0, -50, 25, [10, 0, 0, 0]);          ctx.fillStyle = '#0f0'; ctx.fill();          [{}, {}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(48, 1),
        pixel(51, 1),
        pixel(98, 1)
    );
    // Both subpaths cut their geometric top-left corner: rect 1 names it
    // directly, and rect 2's named top-left radius mirrors onto its
    // geometric top-right corner because its width is negative.
    assert_eq!(
        run(&script),
        "255,0,0,255|0,255,0,255|0,255,0,255|255,0,0,255"
    );
}

#[test]
fn round_rect_with_zero_height_strokes_a_line() {
    // WPT 2d.path.roundrect.zero.1: a zero-height rect still adds its straight
    // edges, and stroking one paints them.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);          ctx.strokeStyle = '#0f0'; ctx.lineWidth = 100; ctx.beginPath();          ctx.roundRect(0, 50, 100, 0, [0]); ctx.stroke();          [{}, {}, {}].join('|')",
        pixel(2, 25),
        pixel(98, 25),
        pixel(2, 2)
    );
    // A 100-pixel line on a 50-pixel canvas covers every pixel.
    assert_eq!(run(&script), "0,255,0,255|0,255,0,255|0,255,0,255");
}

#[test]
fn round_rect_rejects_bad_radius_shapes() {
    // WPT 2d.path.roundrect.radius.toomany, .none and .negative, and the
    // union's TypeError on a BigInt: a sequence that does not hold one to
    // four items and a negative radius are RangeErrors.
    let script = format!(
        "{SETUP} var names = [];          for (var call of [function () {{ ctx.roundRect(0, 0, 100, 50, [0, 0, 0, 0, 0]); }},                            function () {{ ctx.roundRect(0, 0, 100, 50, []); }},                            function () {{ ctx.roundRect(0, 0, 100, 50, [-1]); }},                            function () {{ ctx.roundRect(0, 0, 100, 50, 0n); }}]) {{              try {{ call(); }} catch (e) {{ names.push(e.name); }}          }}          names.join(',')"
    );
    assert_eq!(run(&script), "RangeError,RangeError,RangeError,TypeError");
}

#[test]
fn round_rect_accepts_the_dictionary_shapes_bad_input_produces() {
    // WPT 2d.path.roundrect.badinput: objects without x or y are all-zero
    // DOMPointInit dictionaries, and an absent radii argument is zero, so
    // every call here is a plain rectangle and none throws.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.roundRect(0, 0, 100, 50, {{ foo: 'bar' }});          ctx.roundRect(0, 0, 100, 50, undefined);          ctx.roundRect(0, 0, 100, 50, [[]]);          ctx.roundRect(0, 0, 100, 50, [undefined]);          ctx.roundRect(0, 0, 100, 50);          ctx.isPointInPath(50, 25) + ',' + ctx.isPointInPath(-1, -1)"
    );
    assert_eq!(run(&script), "true,false");
}

#[test]
fn a_linear_gradient_interpolates_between_its_stops() {
    // WPT 2d.gradient.linear.transform.3 shape: a left-to-right gradient from
    // red to green over exactly the canvas width. The samples read each
    // pixel's centre, so t is 0.025, 0.505 and 0.975 - the blend the
    // interpolation actually produces there.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         var g = ctx.createLinearGradient(0, 0, 100, 0); \
         g.addColorStop(0, '#f00'); g.addColorStop(1, '#0f0'); \
         ctx.fillStyle = g; ctx.fillRect(0, 0, 100, 50); \
         [{}, {}, {}].join('|')",
        pixel(2, 25),
        pixel(50, 25),
        pixel(98, 25)
    );
    assert_eq!(run(&script), "249,6,0,255|126,129,0,255|4,251,0,255");
}

#[test]
fn a_gradient_stays_live_after_fillstyle_assignment() {
    // WPT 2d.gradient.object.update: addColorStop after the assignment still
    // changes what the next fill paints. The samples are pixel centres, so
    // t = 0.025 lands at 95% red on the red-to-green half, and t = 0.505
    // just past the green middle.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         var g = ctx.createLinearGradient(0, 0, 100, 0); \
         g.addColorStop(0, '#f00'); g.addColorStop(1, '#f00'); \
         ctx.fillStyle = g; ctx.fillRect(0, 0, 100, 50); \
         g.addColorStop(0.5, '#0f0'); \
         ctx.fillRect(0, 0, 100, 50); \
         [{}, {}].join('|')",
        pixel(2, 25),
        pixel(50, 25)
    );
    assert_eq!(run(&script), "242,13,0,255|3,252,0,255");
}

#[test]
fn fillstyle_reads_back_the_same_gradient_object() {
    // WPT 2d.gradient.object.current/return: the getter returns the object
    // that was assigned, and createLinearGradient returns a new one each time.
    let script = format!(
        "{SETUP} var g = ctx.createLinearGradient(0, 0, 1, 0); \
         ctx.fillStyle = g; \
         [String(ctx.fillStyle === g), \
          String(ctx.createLinearGradient(0, 0, 1, 0) !== g), \
          Object.prototype.toString.call(ctx.fillStyle)].join('|')"
    );
    assert_eq!(run(&script), "true|true|[object CanvasGradient]");
}

#[test]
fn add_color_stop_rejects_bad_offsets_and_colours() {
    // WPT 2d.gradient.object.invalidoffset/invalidcolor: an offset outside
    // 0..=1 is an IndexSizeError, an unparseable colour a SyntaxError.
    let script = format!(
        "{SETUP} var names = []; var g = ctx.createLinearGradient(0, 0, 1, 0); \
         for (var call of [function () {{ g.addColorStop(-0.1, '#f00'); }}, \
                           function () {{ g.addColorStop(1.5, '#f00'); }}, \
                           function () {{ g.addColorStop(0.5, 'not-a-colour'); }}, \
                           function () {{ g.addColorStop(0.5, '#f00'); }}]) {{ \
             try {{ call(); }} catch (e) {{ names.push(e.name); }} \
         }} \
         names.join(',')"
    );
    // The fourth call succeeds and names nothing.
    assert_eq!(run(&script), "IndexSizeError,IndexSizeError,SyntaxError");
}

#[test]
fn a_gradient_usable_across_canvases_and_empty_paints_nothing() {
    // WPT 2d.gradient.object.crosscanvas: a gradient made on one canvas paints
    // on another. A gradient with no stops paints nothing (transparent black).
    let script = format!(
        "{SETUP} var g = ctx.createLinearGradient(0, 0, 10, 0); \
         var c2 = document.createElement('canvas'); c2.width = 10; c2.height = 10; \
         var ctx2 = c2.getContext('2d'); \
         ctx2.fillStyle = g; ctx2.fillRect(0, 0, 10, 10); \
         var empty = ctx.createLinearGradient(0, 0, 10, 0); \
         ctx.fillStyle = empty; ctx.fillRect(0, 0, 10, 10); \
         var d2 = ctx2.getImageData(5, 5, 1, 1).data; \
         var d1 = ctx.getImageData(5, 5, 1, 1).data; \
         [d2[0] + ',' + d2[1], d1[3]].join('|')"
    );
    // The other canvas got the black-to-transparent gradient's mid colour;
    // this canvas kept its bitmap untouched by the stopless gradient.
    assert_eq!(run(&script), "0,0|0");
}

#[test]
fn round_rect_two_radii_apply_to_opposite_corner_pairs() {
    // WPT 2d.path.roundrect.2.radii.1.double: [20, 0] rounds the top-left and
    // bottom-right corners, leaves the other two square.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);          ctx.beginPath(); ctx.roundRect(0, 0, 100, 50, [20, 0]);          ctx.fillStyle = '#0f0'; ctx.fill();          [{}, {}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(98, 1),
        pixel(98, 48),
        pixel(1, 48)
    );
    assert_eq!(
        run(&script),
        "255,0,0,255|0,255,0,255|255,0,0,255|0,255,0,255"
    );
}

#[test]
fn round_rect_three_radii_repeat_the_second() {
    // WPT 2d.path.roundrect.3.radii.1.double: [20, 0, 0] names tl, tr, br and
    // repeats the second for bl, so only the top-left corner is round.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50;          ctx.fillStyle = '#f00'; ctx.fillRect(0, 0, 100, 50);          ctx.beginPath(); ctx.roundRect(0, 0, 100, 50, [20, 0, 0]);          ctx.fillStyle = '#0f0'; ctx.fill();          [{}, {}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(98, 1),
        pixel(98, 48),
        pixel(1, 48)
    );
    assert_eq!(
        run(&script),
        "255,0,0,255|0,255,0,255|0,255,0,255|0,255,0,255"
    );
}

#[test]
fn assigning_the_same_canvas_size_clears_the_bitmap_and_transform() {
    // HTML §4.12.5.1: assigning `width`/`height` resets the bitmap and the
    // context state even when the number is unchanged. CSS-in-JS QR code
    // painters rely on it: every effect run starts `scale()` from identity,
    // and a no-op assignment would compound the transform on each run.
    let script = format!(
        "{SETUP} ctx.fillStyle = '#ff0000'; ctx.fillRect(0, 0, 10, 10);\
         ctx.scale(2, 2); c.width = 10;\
         ctx.fillStyle = '#0000ff'; ctx.fillRect(0, 0, 2, 2);\
         [{}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(3, 3),
        pixel(9, 9)
    );
    // The blue rect is 2 by 2 CSS pixels (not 4 by 4), the old red bitmap is
    // gone, and the identity transform applies again.
    assert_eq!(run(&script), "0,0,255,255|0,0,0,0|0,0,0,0");
}

#[test]
fn set_attribute_clears_the_canvas_like_the_idl_setter() {
    let script = format!(
        "{SETUP} ctx.fillStyle = '#ff0000'; ctx.fillRect(0, 0, 10, 10);\
         c.setAttribute('width', '10');\
         [{}, {}].join('|')",
        pixel(1, 1),
        pixel(9, 9)
    );
    assert_eq!(run(&script), "0,0,0,0|0,0,0,0");
}

#[test]
fn canvas_state_attributes_round_trip_and_reset() {
    // WPT 2d.reset.state.*: every state attribute reads back what was set,
    // and ctx.reset() restores the default it reported before.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         var defaults = [ctx.font, ctx.direction, ctx.textAlign, ctx.shadowColor, \
                         ctx.globalCompositeOperation, ctx.letterSpacing, \
                         ctx.shadowOffsetX, ctx.imageSmoothingEnabled].join('|'); \
         ctx.font = '16px sans-serif'; ctx.direction = 'rtl'; ctx.textAlign = 'end'; \
         ctx.shadowColor = '#ff0000'; ctx.globalCompositeOperation = 'destination-over'; \
         ctx.letterSpacing = '12px'; ctx.shadowOffsetX = 10.0; \
         ctx.imageSmoothingEnabled = false; \
         var set = [ctx.font, ctx.direction, ctx.textAlign, ctx.shadowColor, \
                    ctx.globalCompositeOperation, ctx.letterSpacing, \
                    ctx.shadowOffsetX, ctx.imageSmoothingEnabled].join('|'); \
         ctx.reset(); \
         var after = [ctx.font, ctx.direction, ctx.textAlign, ctx.shadowColor, \
                      ctx.globalCompositeOperation, ctx.letterSpacing, \
                      ctx.shadowOffsetX, ctx.imageSmoothingEnabled].join('|'); \
         [set, after === defaults].join('@@')"
    );
    let result = run(&script);
    let (set, resets) = result.split_once("@@").expect("two halves");
    assert_eq!(
        set,
        "16px sans-serif|rtl|end|#ff0000|destination-over|12px|10|false"
    );
    assert_eq!(resets, "true");
}

#[test]
fn canvas_state_survives_save_and_restores_through_restore() {
    // The new state rides the same save/restore stack as the rest.
    let script = format!(
        "{SETUP} ctx.save(); ctx.font = '16px sans-serif'; ctx.textAlign = 'center'; \
         ctx.shadowOffsetX = 4; ctx.restore(); \
         [ctx.font, ctx.textAlign, ctx.shadowOffsetX].join('|')"
    );
    assert_eq!(run(&script), "10px sans-serif|start|0");
}

#[test]
fn canvas_enumerated_attributes_ignore_unknown_keywords() {
    // HTML §4.12.5.1.12: an unrecognized keyword leaves the attribute alone.
    let script = format!(
        "{SETUP} ctx.textAlign = 'center'; ctx.textAlign = 'sideways'; \
         ctx.globalCompositeOperation = 'destination-over'; \
         ctx.globalCompositeOperation = 'nonsense'; \
         ctx.direction = 'bogus'; ctx.direction = 'rtl'; \
         [ctx.textAlign, ctx.globalCompositeOperation, ctx.direction].join('|')"
    );
    assert_eq!(run(&script), "center|destination-over|rtl");
}

#[test]
fn canvas_shadow_color_ignores_unparseable_values() {
    let script = format!(
        "{SETUP} ctx.shadowColor = '#ff0000'; ctx.shadowColor = 'not-a-colour'; \
         ctx.shadowColor"
    );
    assert_eq!(run(&script), "#ff0000");
}

#[test]
fn source_in_composites_the_whole_bitmap_and_clears_what_it_does_not_cover() {
    // WPT 2d.composite.uncovered.fill.source-in: the fill's shape is the
    // source; every destination pixel outside it goes transparent black.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = 'rgba(0, 255, 0, 0.5)'; ctx.fillRect(0, 0, 100, 50); \
         ctx.globalCompositeOperation = 'source-in'; \
         ctx.fillStyle = 'rgba(0, 0, 255, 0.75)'; \
         ctx.fillRect(0, 50, 100, 50); \
         [{}, {}, {}].join('|')",
        pixel(50, 25),
        pixel(50, 10),
        pixel(50, 49)
    );
    // The fill lies entirely below y=50, so every pixel above is cleared;
    // inside the fill the half-green destination survives weighted by the
    // source-in coefficients: dst keeps its alpha only where src covers.
    assert_eq!(run(&script), "0,0,0,0|0,0,0,0|0,0,0,0");
}

#[test]
fn copy_replaces_every_pixel_the_fill_does_not_cover_too() {
    // WPT 2d.composite.uncovered.fill.copy: 'copy' clears everything outside
    // the fill's shape and paints the fill where it is.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = '#0f0'; ctx.fillRect(0, 0, 100, 50); \
         ctx.globalCompositeOperation = 'copy'; \
         ctx.fillStyle = '#f00'; ctx.fillRect(20, 20, 10, 10); \
         [{}, {}, {}].join('|')",
        pixel(25, 25),
        pixel(5, 5),
        pixel(50, 25)
    );
    assert_eq!(run(&script), "255,0,0,255|0,0,0,0|0,0,0,0");
}

#[test]
fn destination_over_paints_under_the_existing_bitmap() {
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = 'rgba(255, 0, 0, 1)'; ctx.fillRect(0, 0, 100, 50); \
         ctx.globalCompositeOperation = 'destination-over'; \
         ctx.fillStyle = 'rgba(0, 255, 0, 1)'; ctx.fillRect(0, 0, 100, 50); \
         [{}, {}, {}].join('|')",
        pixel(10, 10),
        pixel(50, 25),
        pixel(90, 40)
    );
    // The destination already covers everything, so nothing changes.
    assert_eq!(run(&script), "255,0,0,255|255,0,0,255|255,0,0,255");
}

#[test]
fn lighter_adds_source_and_destination() {
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = 'rgba(128, 0, 0, 1)'; ctx.fillRect(0, 0, 100, 50); \
         ctx.globalCompositeOperation = 'lighter'; \
         ctx.fillStyle = 'rgba(128, 0, 0, 1)'; ctx.fillRect(0, 0, 100, 50); \
         {}",
        pixel(50, 25)
    );
    assert_eq!(run(&script), "255,0,0,255");
}

#[test]
fn composite_operation_accepts_clear() {
    // WPT 2d.composite.operation.clear: 'clear' is a valid keyword.
    assert_eq!(
        run(&format!(
            "{SETUP} ctx.globalCompositeOperation = 'clear'; ctx.globalCompositeOperation"
        )),
        "clear"
    );
}

#[test]
fn clear_blanks_the_canvas_it_composites_onto() {
    // WPT 2d.composite.solid.clear: 'clear' has zero source and destination
    // coefficients, so it blanks every pixel the operation reaches - not just
    // the pixels the source shape covers.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = 'rgba(0, 255, 255, 1)'; ctx.fillRect(0, 0, 100, 50); \
         ctx.globalCompositeOperation = 'clear'; \
         ctx.fillStyle = 'rgba(255, 255, 0, 1)'; ctx.fillRect(10, 10, 20, 20); \
         [{}, {}, {}].join('|')",
        pixel(15, 15),
        pixel(5, 5),
        pixel(50, 25)
    );
    assert_eq!(run(&script), "0,0,0,0|0,0,0,0|0,0,0,0");
}

#[test]
fn clear_leaves_pixels_outside_the_clip_region_alone() {
    // WPT 2d.composite.clip.clear: the clip bounds the compositing operation,
    // so clearing inside it cannot reach the pixels outside.
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = 'rgba(0, 255, 0, 1)'; ctx.fillRect(0, 0, 100, 50); \
         ctx.globalCompositeOperation = 'clear'; \
         ctx.beginPath(); ctx.rect(10, 10, 20, 20); ctx.clip(); \
         ctx.fillStyle = 'rgba(255, 0, 0, 1)'; ctx.fillRect(0, 0, 50, 50); \
         [{}, {}].join('|')",
        pixel(15, 15),
        pixel(50, 25)
    );
    assert_eq!(run(&script), "0,0,0,0|0,255,0,255");
}

#[test]
fn composite_operation_keywords_are_case_sensitive() {
    // WPT 2d.composite.operation.casesensitive: the value is a Web IDL enum,
    // so a differently-cased keyword leaves the attribute unchanged.
    let script = format!(
        "{SETUP} ctx.globalCompositeOperation = 'xor'; \
         ctx.globalCompositeOperation = 'Source-over'; \
         ctx.textAlign = 'center'; ctx.textAlign = 'Center'; \
         [ctx.globalCompositeOperation, ctx.textAlign].join('|')"
    );
    assert_eq!(run(&script), "xor|center");
}

#[test]
fn blend_modes_apply_their_colour_function_before_source_over() {
    // CSS Compositing and Blending §5.2-5.4: the blend function runs first,
    // then the result is composited with source-over. The destination is
    // opaque green and the source opaque red throughout.
    let cases = [
        ("multiply", "0,0,0,255"),
        ("screen", "255,255,0,255"),
        ("overlay", "0,255,0,255"),
        ("darken", "0,0,0,255"),
        ("lighten", "255,255,0,255"),
        ("color-dodge", "0,255,0,255"),
        ("color-burn", "0,255,0,255"),
        ("hard-light", "255,0,0,255"),
        ("soft-light", "0,255,0,255"),
        ("difference", "255,255,0,255"),
        ("exclusion", "255,255,0,255"),
        ("hue", "255,106,106,255"),
        ("saturation", "0,255,0,255"),
        ("color", "255,106,106,255"),
        ("luminosity", "0,130,0,255"),
    ];
    for (mode, expected) in cases {
        let script = format!(
            "{SETUP} c.width = 10; c.height = 10; \
             ctx.fillStyle = 'rgb(0, 255, 0)'; ctx.fillRect(0, 0, 10, 10); \
             ctx.globalCompositeOperation = '{mode}'; \
             ctx.fillStyle = 'rgb(255, 0, 0)'; ctx.fillRect(0, 0, 10, 10); \
             var d = ctx.getImageData(5, 5, 1, 1).data; \
             [d[0], d[1], d[2], d[3]].join(',')"
        );
        let actual = run(&script);
        let channels: Vec<i32> = actual
            .split(',')
            .map(|channel| channel.parse().expect("a channel"))
            .collect();
        let expected: Vec<i32> = expected
            .split(',')
            .map(|channel| channel.parse().expect("a channel"))
            .collect();
        for (channel, target) in channels.iter().zip(&expected) {
            assert!(
                (channel - target).abs() <= 1,
                "{mode}: channel {channel} is more than 1 away from {target} (whole pixel {actual})"
            );
        }
    }
}

#[test]
fn xor_blends_both_halves_with_their_own_weights() {
    // WPT 2d.composite.transparent.xor: the pixel holds both the
    // destination's green (weighted by the source's absence) and the
    // source's blue (weighted by the destination's absence).
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = 'rgba(0, 255, 0, 0.5)'; ctx.fillRect(0, 0, 100, 50); \
         ctx.globalCompositeOperation = 'xor'; \
         ctx.fillStyle = 'rgba(0, 0, 255, 0.75)'; ctx.fillRect(0, 0, 100, 50); \
         var d = ctx.getImageData(50, 25, 1, 1).data; \
         [d[0], d[1], d[2], d[3]].join(',')"
    );
    // The WPT test asserts these channels within a tolerance of 5: the
    // bitmap's 8-bit alpha quantises the exact half-alpha destination.
    let actual: Vec<i32> = run(&script)
        .split(',')
        .map(|channel| channel.parse().expect("a channel"))
        .collect();
    let expected = [0, 64, 191, 128];
    for (channel, target) in actual.iter().zip(expected) {
        assert!(
            (channel - target).abs() <= 5,
            "channel {channel} is more than 5 away from {target}"
        );
    }
}

/// The payload of a `data:` URL, decoded with the format its prefix names.
fn decode_data_url(url: &str) -> image_codec::DynamicImage {
    let (prefix, payload) = url.split_once(',').expect("a data URL has a comma");
    assert!(prefix.ends_with(";base64"), "{url} is not base64 encoded");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .expect("the payload is base64");
    let format = image_codec::guess_format(&bytes).expect("the payload has a known format");
    image_codec::load_from_memory_with_format(&bytes, format).expect("the payload decodes")
}

#[test]
fn to_data_url_defaults_to_a_png_of_the_bitmap() {
    let script = format!(
        "{SETUP} c.width = 4; c.height = 2; \
         ctx.fillStyle = 'rgba(10, 20, 30, 0.5)'; ctx.fillRect(0, 0, 2, 2); \
         c.toDataURL()"
    );
    let url = run(&script);
    assert!(url.starts_with("data:image/png;base64,"), "{url}");
    let image = decode_data_url(&url);
    assert_eq!(image.dimensions(), (4, 2));
    let pixels = image.to_rgba8();
    assert_eq!(pixels.get_pixel(0, 0).0, [10, 20, 30, 128]);
    assert_eq!(pixels.get_pixel(3, 0).0, [0, 0, 0, 0]);
}

#[test]
fn to_data_url_of_a_zero_size_canvas_is_empty() {
    for (dimension, value) in [("width", 0), ("height", 0)] {
        let script =
            format!("var c = document.getElementById('c'); c.{dimension} = {value}; c.toDataURL()");
        assert_eq!(run(&script), "data:,", "{dimension} = {value}");
    }
}

#[test]
fn to_data_url_encodes_the_requested_type_ascii_case_insensitively() {
    assert_eq!(
        run("var c = document.getElementById('c'); \
             c.toDataURL('ImAgE/JpEg').slice(0, 23)"),
        "data:image/jpeg;base64,"
    );
    assert_eq!(
        run("var c = document.getElementById('c'); \
             c.toDataURL('image/jpeg').slice(0, 23)"),
        "data:image/jpeg;base64,"
    );
}

#[test]
fn to_data_url_falls_back_to_png_for_unencodable_types() {
    // HTML §4.12.5.3: an unrecognised or unsupported type is PNG. `image/jpg`
    // and the Turkish dotted I are not ASCII case-insensitive matches for
    // `image/png` or `image/jpeg`; WebP has no encoder backend here.
    for mime_type in [
        "'bogus'",
        "'image/jpg'",
        "'image/example'",
        "'\\u0130mage/png'",
        "'image/webp'",
        "null",
    ] {
        let script =
            format!("var c = document.getElementById('c'); c.toDataURL({mime_type}).slice(0, 21)");
        assert_eq!(run(&script), "data:image/png;base64", "type {mime_type}");
    }
}

#[test]
fn to_data_url_jpeg_composites_transparent_pixels_onto_black() {
    // WPT toDataURL.jpeg.alpha: rgba(128, 255, 128, 0.5) is stored
    // premultiplied, so a format without alpha must encode (64, 128, 64).
    let script = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = 'rgba(128, 255, 128, 0.5)'; ctx.fillRect(0, 0, 100, 50); \
         c.toDataURL('image/jpeg')"
    );
    let url = run(&script);
    assert!(url.starts_with("data:image/jpeg;base64,"), "{url}");
    let pixels = decode_data_url(&url).to_rgb8();
    let pixel = pixels.get_pixel(50, 25).0;
    for (actual, expected) in pixel.into_iter().zip([64, 128, 64]) {
        assert!(
            i32::from(actual).abs_diff(expected) <= 8,
            "JPEG pixel {pixel:?} is not within 8 of [64, 128, 64]"
        );
    }
}

#[test]
fn to_data_url_jpeg_quality_changes_the_encoding() {
    let base = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = '#00f'; ctx.fillRect(0, 0, 100, 50); \
         ctx.fillStyle = '#0ff'; ctx.fillRect(0, 3, 100, 1); \
         c.toDataURL('image/jpeg', "
    );
    let high = run(&format!("{base}0.99)"));
    let low = run(&format!("{base}0.01)"));
    assert!(
        high.len() > low.len(),
        "quality 0.99 ({}) is not larger than quality 0.01 ({})",
        high.len(),
        low.len()
    );
    let best = run(&format!("{base}1)"));
    let nearly_best = run(&format!("{base}0.9)"));
    assert!(best.len() >= nearly_best.len());
    let worst = run(&format!("{base}0)"));
    let nearly_worst = run(&format!("{base}0.1)"));
    assert!(worst.len() <= nearly_worst.len());
}

#[test]
fn to_data_url_ignores_non_number_and_out_of_range_quality() {
    // WPT toDataURL.jpeg.quality.notnumber and .outsiderange: anything that
    // is not a number in 0..=1 leaves the default encoding untouched.
    let base = format!(
        "{SETUP} c.width = 100; c.height = 50; \
         ctx.fillStyle = '#00f'; ctx.fillRect(0, 0, 100, 50); \
         c.toDataURL('image/jpeg'"
    );
    let default = run(&format!("{base})"));
    for argument in [
        "'bogus'",
        "{}",
        "null",
        "undefined",
        "true",
        "'0.01'",
        "10",
        "-10",
        "1.01",
        "-0.01",
    ] {
        assert_eq!(
            run(&format!("{base}, {argument})")),
            default,
            "quality {argument} changed the default encoding"
        );
    }
}

#[test]
fn to_data_url_works_before_a_context_and_ignores_extra_arguments() {
    // WPT toDataURL.nocontext: the bitmap is the element's, whether or not a
    // context object has been requested; an invisible fill changes nothing.
    let script = "var c = document.getElementById('c'); var before = c.toDataURL(); \
         var ctx = c.getContext('2d'); ctx.rect(0, 0, 10, 10); \
         ctx.fillStyle = 'rgba(0, 0, 0, 0)'; ctx.fill(); \
         String(before === c.toDataURL())";
    assert_eq!(run(script), "true");

    // WPT toDataURL.arguments.1-3: extra arguments are ignored.
    assert_eq!(
        run("var c = document.getElementById('c'); \
             c.toDataURL('image/png', 'another argument', 'and another') === \
             c.toDataURL('image/png') ? 'same' : 'different'"),
        "same"
    );
    assert_eq!(
        run("var c = document.getElementById('c'); \
             c.toDataURL('image/png', null, null, null).slice(0, 21)"),
        "data:image/png;base64"
    );
}

#[test]
fn to_data_url_requires_a_canvas_element_receiver() {
    assert_eq!(
        run("var name = 'none'; \
             try { HTMLCanvasElement.prototype.toDataURL.call({}); } \
             catch (e) { name = e.name; } name"),
        "TypeError"
    );
    assert_eq!(
        run("var ctx = document.getElementById('c').getContext('2d'); \
             typeof ctx.toDataURL"),
        "undefined"
    );
}

/// Four one-pixel quadrants in a 2 by 2 canvas: red, green, blue, white.
const QUADRANTS: &str = "\
    var src = document.createElement('canvas'); src.width = 2; src.height = 2;\
    var s = src.getContext('2d');\
    s.fillStyle = '#ff0000'; s.fillRect(0, 0, 1, 1);\
    s.fillStyle = '#00ff00'; s.fillRect(1, 0, 1, 1);\
    s.fillStyle = '#0000ff'; s.fillRect(0, 1, 1, 1);\
    s.fillStyle = '#ffffff'; s.fillRect(1, 1, 1, 1);\
";

#[test]
fn draw_image_applies_all_three_overloads() {
    // 3-arg paints at natural size, 5-arg scales the whole source, 9-arg
    // selects one source pixel and scales it. Smoothing is off so the
    // expected values are exact.
    let script = format!(
        "{SETUP}{QUADRANTS} ctx.imageSmoothingEnabled = false;\
         ctx.drawImage(src, 1, 1);\
         ctx.drawImage(src, 0, 5, 4, 4);\
         ctx.drawImage(src, 1, 0, 1, 1, 6, 0, 2, 2);\
         [{}, {}, {}, {}, {}, {}, {}, {}, {}].join('|')",
        pixel(1, 1),
        pixel(2, 1),
        pixel(1, 2),
        pixel(2, 2),
        pixel(0, 5),
        pixel(3, 5),
        pixel(0, 8),
        pixel(3, 8),
        pixel(7, 1),
    );
    assert_eq!(
        run(&script),
        "255,0,0,255|0,255,0,255|0,0,255,255|255,255,255,255|\
         255,0,0,255|0,255,0,255|0,0,255,255|255,255,255,255|\
         0,255,0,255"
    );
}

#[test]
fn draw_image_clips_an_outside_source_rectangle_proportionally() {
    // The source rectangle starts one pixel outside the image on each axis;
    // only its bottom-right quadrant is inside, so the destination keeps only
    // the same bottom-right quadrant (HTML §4.12.5.1.15).
    let script = format!(
        "{SETUP}{QUADRANTS} ctx.imageSmoothingEnabled = false;\
         ctx.drawImage(src, -1, -1, 2, 2, 0, 0, 4, 4);\
         [{}, {}, {}, {}].join('|')",
        pixel(0, 0),
        pixel(3, 0),
        pixel(0, 3),
        pixel(3, 3),
    );
    assert_eq!(run(&script), "0,0,0,0|0,0,0,0|0,0,0,0|255,0,0,255");
}

#[test]
fn draw_image_mirrors_a_negative_destination_and_reads_its_snapshot() {
    // A negative dw mirrors the destination while the source keeps its
    // direction. Drawing the canvas onto itself must read the bitmap as it
    // was before the call, so the second destination column still reads the
    // original green pixel rather than the red just painted at (1, 0).
    let script = format!(
        "{SETUP}{QUADRANTS} ctx.imageSmoothingEnabled = false;\
         ctx.drawImage(src, 0, 0, 2, 1, 4, 0, -2, 1);\
         ctx.fillStyle = '#ff0000'; ctx.fillRect(0, 4, 1, 1);\
         ctx.fillStyle = '#00ff00'; ctx.fillRect(1, 4, 1, 1);\
         ctx.drawImage(c, 0, 4, 2, 1, 1, 4, 2, 1);\
         [{}, {}, {}, {}].join('|')",
        pixel(3, 0),
        pixel(2, 0),
        pixel(1, 4),
        pixel(2, 4),
    );
    assert_eq!(
        run(&script),
        "255,0,0,255|0,255,0,255|255,0,0,255|0,255,0,255"
    );
}

#[test]
fn draw_image_honours_alpha_compositing_and_transforms() {
    let script = format!(
        "{SETUP}{QUADRANTS} ctx.imageSmoothingEnabled = false;\
         ctx.globalAlpha = 0.5;\
         ctx.drawImage(src, 0, 0, 2, 2, 0, 0, 2, 2);\
         ctx.globalAlpha = 1;\
         ctx.translate(4, 4); ctx.scale(2, 2);\
         ctx.drawImage(src, 0, 0, 1, 1, 0, 0, 1, 1);\
         [{}, {}, {}].join('|')",
        pixel(0, 0),
        pixel(5, 4),
        pixel(5, 5),
    );
    // Half-alpha red over transparent black keeps straight red at alpha 128.
    // The translated and scaled draw covers (4, 4) through (5, 5) with red.
    assert_eq!(run(&script), "255,0,0,128|255,0,0,255|255,0,0,255");
}

#[test]
fn draw_image_with_a_zero_sized_canvas_throws_invalid_state() {
    assert_eq!(
        run(&format!(
            "{SETUP} var z = document.createElement('canvas'); z.width = 0; z.height = 2;\
             var zc = z.getContext('2d'); var name = 'none';\
             try {{ ctx.drawImage(z, 0, 0); }} catch (e) {{ name = e.name; }}\
             name"
        )),
        "InvalidStateError"
    );
}

#[test]
fn draw_image_ignores_non_finite_and_zero_extents() {
    // Every call either returns early or paints nothing, so the opaque
    // background is untouched.
    let script = format!(
        "{SETUP}{QUADRANTS} ctx.fillStyle = '#123456'; ctx.fillRect(0, 0, 10, 10);\
         ctx.drawImage(src, NaN, 0);\
         ctx.drawImage(src, 0, 0, 0, 0);\
         ctx.drawImage(src, 0, 0, 2, 2, 0, 0, 0, 1);\
         ctx.drawImage(src, Infinity, 0, 2, 2);\
         ctx.getImageData(0, 0, 10, 10).data.join(',')"
    );
    let expected = vec!["18,52,86,255"; 100].join(",");
    assert_eq!(run(&script), expected);
}

#[test]
fn draw_image_requires_a_canvas_source() {
    assert_eq!(
        run(&format!(
            "{SETUP} var name = 'none';\
             try {{ ctx.drawImage({{}}, 0, 0); }} catch (e) {{ name = e.name; }}\
             name"
        )),
        "TypeError"
    );
    assert_eq!(
        run(&format!(
            "{SETUP} var name = 'none';\
             try {{ ctx.drawImage(); }} catch (e) {{ name = e.name; }}\
             name"
        )),
        "TypeError"
    );
}

#[test]
fn draw_image_accepts_an_offscreen_canvas_source() {
    let script = format!(
        "{SETUP} var off = new OffscreenCanvas(2, 1); var o = off.getContext('2d');\
         o.fillStyle = '#00ff00'; o.fillRect(0, 0, 1, 1);\
         o.fillStyle = '#0000ff'; o.fillRect(1, 0, 1, 1);\
         ctx.imageSmoothingEnabled = false;\
         ctx.drawImage(off, 4, 4);\
         [{}, {}].join('|')",
        pixel(4, 4),
        pixel(5, 4),
    );
    assert_eq!(run(&script), "0,255,0,255|0,0,255,255");
}

/// A page with the standard 10 by 10 canvas plus `<img id=i>`, whose load
/// state and (optional) decoded pixels are installed before `script` runs.
fn run_with_image(
    state: render_dom::ImageLoadState,
    pixels: Option<crate::image::DecodedImage>,
    script: &str,
) -> String {
    let output = render_html::parse_document(
        "<!doctype html><body><canvas id=c width=10 height=10></canvas><img id=i>",
    );
    let mut dom = output.dom;
    let image = find_id(&dom, "i");
    dom.set_image_state(image, state);
    let handle = CanvasHandle::default();
    if let Some(pixels) = pixels {
        handle.engine().borrow_mut().install_image(image, &pixels);
    }
    let mut runtime = JsRuntime::new(&dom);
    runtime.install_canvas_host(Box::new(handle));
    let outcome = runtime
        .execute(&mut dom, script)
        .unwrap_or_else(|error| panic!("the script failed: {error:?}"));
    match outcome.value {
        render_js::JsValue::String(text) => text.to_lossy(),
        other => panic!("the script did not return a string: {other:?}"),
    }
}

fn find_id(dom: &render_dom::Dom, id: &str) -> render_dom::NodeId {
    let mut pending = vec![dom.document()];
    while let Some(node) = pending.pop() {
        if dom
            .attribute(node, "id")
            .is_ok_and(|value| value == Some(id))
        {
            return node;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev());
    }
    panic!("test element #{id} must exist");
}

/// A two by one image: red on the left, green on the right.
fn two_by_one_image() -> crate::image::DecodedImage {
    crate::image::DecodedImage::from_pixels(
        2,
        1,
        vec![
            crate::paint::Color::rgb(255, 0, 0),
            crate::paint::Color::rgb(0, 255, 0),
        ],
    )
    .expect("2 by 1 pixels")
}

#[test]
fn draw_image_accepts_a_loaded_image_element_at_its_natural_size() {
    let script = format!(
        "{SETUP} ctx.imageSmoothingEnabled = false;\
         ctx.drawImage(document.getElementById('i'), 4, 4);\
         [{}, {}].join('|')",
        pixel(4, 4),
        pixel(5, 4),
    );
    assert_eq!(
        run_with_image(
            render_dom::ImageLoadState::Loaded {
                width: 2,
                height: 1
            },
            Some(two_by_one_image()),
            &script,
        ),
        "255,0,0,255|0,255,0,255"
    );
}

#[test]
fn draw_image_refuses_a_pending_image_and_skips_broken_or_sourceless_ones() {
    let pending = format!(
        "{SETUP} var name = 'none';\
         try {{ ctx.drawImage(document.getElementById('i'), 0, 0); }} catch (e) {{ name = e.name; }}\
         name"
    );
    assert_eq!(
        run_with_image(render_dom::ImageLoadState::Pending, None, &pending),
        "InvalidStateError"
    );

    // A broken image and an element with no source are both "not usable": the
    // draw is skipped and the background stays untouched.
    let skipped = format!(
        "{SETUP} ctx.fillStyle = '#123456'; ctx.fillRect(0, 0, 10, 10);\
         ctx.drawImage(document.getElementById('i'), 0, 0);\
         ctx.getImageData(0, 0, 1, 1).data.join(',')"
    );
    for state in [
        render_dom::ImageLoadState::Broken,
        render_dom::ImageLoadState::Unavailable,
    ] {
        assert_eq!(run_with_image(state, None, &skipped), "18,52,86,255");
    }
}

#[test]
fn image_load_state_drives_complete_and_natural_size() {
    let script = "var i = document.getElementById('i');\
         [String(i.complete), String(i.naturalWidth), String(i.naturalHeight)].join(',')";
    assert_eq!(
        run_with_image(render_dom::ImageLoadState::Unavailable, None, script),
        "true,0,0"
    );
    assert_eq!(
        run_with_image(render_dom::ImageLoadState::Pending, None, script),
        "false,0,0"
    );
    assert_eq!(
        run_with_image(
            render_dom::ImageLoadState::Loaded {
                width: 2,
                height: 1
            },
            None,
            script,
        ),
        "true,2,1"
    );
    assert_eq!(
        run_with_image(render_dom::ImageLoadState::Broken, None, script),
        "true,0,0"
    );

    // Setting a new source makes the element pending immediately; removing it
    // returns the element to the sourceless state.
    let changed = format!(
        "{SETUP} var i = document.getElementById('i');\
         i.src = 'next.png';\
         var after_set = String(i.complete);\
         i.removeAttribute('src');\
         [after_set, String(i.complete), String(i.naturalWidth)].join(',')"
    );
    assert_eq!(
        run_with_image(render_dom::ImageLoadState::Broken, None, &changed),
        "false,true,0"
    );
}

#[test]
fn decoded_image_sampler_matches_eager_premultiplied_bitmap_exhaustively() {
    use super::{Bitmap, CanvasImagePixels, sample_premultiplied};
    use crate::image::DecodedImage;
    use crate::paint::Color;
    // Every possible (channel, alpha) pair occurs in each channel, with
    // independently permuted colors. The eager reference is the former
    // actual Canvas install path, including its exact rounding.
    let mut colors = Vec::with_capacity(65536);
    let mut rgba = Vec::with_capacity(65536 * 4);
    for alpha in 0..=255u8 {
        for red in 0..=255u8 {
            let green = red.wrapping_mul(3).wrapping_add(29);
            let blue = red.wrapping_mul(5).wrapping_add(83);
            colors.push(Color::rgba(red, green, blue, alpha));
            rgba.extend_from_slice(&[red, green, blue, alpha]);
        }
    }
    let image = DecodedImage::from_pixels(256, 256, colors).unwrap();
    let mut eager = Bitmap::new(256, 256);
    eager.write_straight(&rgba, 256, 256, 0, 0, (0, 0, 256, 256));
    for y in -1..=256 {
        for x in -1..=256 {
            assert_eq!(image.premultiplied_clamped(x, y), eager.pixel_clamped(x, y));
        }
    }
    // Bilinear and nearest with subpixel offsets, clipping and edge clamp.
    for y in (-2..=257).step_by(3) {
        for x in (-2..=257).step_by(3) {
            for (fx, fy) in [(0.0, 0.0), (0.25, 0.75), (0.5, 0.5), (0.999, 0.001)] {
                let sx = f64::from(x) + fx;
                let sy = f64::from(y) + fy;
                for smooth in [false, true] {
                    assert_eq!(
                        sample_premultiplied(&image, sx, sy, smooth),
                        sample_premultiplied(&eager, sx, sy, smooth)
                    );
                }
            }
        }
    }
}

#[test]
fn actual_draw_image_shared_rgba_matches_canvas_snapshot_for_clip_and_composite() {
    use crate::image::DecodedImage;
    use crate::paint::Color;
    let rgba = [
        250, 20, 33, 0, 129, 249, 12, 23, 5, 100, 250, 127, 255, 5, 10, 250, 15, 255, 45, 128, 60,
        120, 180, 255, 12, 34, 56, 1, 240, 130, 45, 180, 89, 199, 239, 64,
    ];
    let colors = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| Color::rgba(p[0], p[1], p[2], p[3]))
        .collect();
    let image = DecodedImage::from_pixels(3, 3, colors).unwrap();
    let script = format!(
        r"
        {SETUP}
        var im=document.getElementById('i'), src=new OffscreenCanvas(3,3);
        var raw=new ImageData(3,3), values={rgba:?};
        for(var i=0;i<values.length;i++) raw.data[i]=values[i];
        src.getContext('2d').putImageData(raw,0,0);
        var dest=new OffscreenCanvas(10,10), reference=dest.getContext('2d');
        function draw(g,source,smooth,mode) {{
            g.fillStyle='rgba(60,90,220,0.7)';g.fillRect(0,0,10,10);
            g.save();g.beginPath();g.rect(1,1,8,7);g.clip();
            g.globalAlpha=0.61;g.imageSmoothingEnabled=smooth;g.globalCompositeOperation=mode;
            g.translate(0.5,0.25);g.drawImage(source,-0.5,0.25,4,3.5,0,0,9,8);
            g.restore();
        }}
        var all=true;
        for(var smooth of [false,true]) for(var mode of ['source-over','source-in','copy','destination-over','multiply']) {{
            ctx.clearRect(0,0,10,10); reference.clearRect(0,0,10,10);
            draw(ctx,im,smooth,mode);draw(reference,src,smooth,mode);
            var a=ctx.getImageData(0,0,10,10).data,b=reference.getImageData(0,0,10,10).data;
            for(var j=0;j<a.length;j++) if(a[j]!==b[j]) all=false;
        }}
        String(all)
    "
    );
    assert_eq!(
        run_with_image(
            render_dom::ImageLoadState::Loaded {
                width: 3,
                height: 3
            },
            Some(image),
            &script
        ),
        "true"
    );
}

#[test]
fn shared_image_install_replacement_and_removal_own_the_exact_resource() {
    use crate::image::DecodedImage;
    use crate::paint::Color;
    use std::sync::Arc;
    let output = render_html::parse_document(
        "<!doctype html><body><canvas id=c width=10 height=10></canvas><img id=i>",
    );
    let mut dom = output.dom;
    let node = find_id(&dom, "i");
    let handle = CanvasHandle::default();
    let engine = handle.engine();
    let red = Arc::new(DecodedImage::from_pixels(1, 1, vec![Color::rgba(255, 0, 0, 127)]).unwrap());
    let green =
        Arc::new(DecodedImage::from_pixels(1, 1, vec![Color::rgba(0, 255, 0, 64)]).unwrap());
    engine
        .borrow_mut()
        .install_shared_image(node, Arc::clone(&red));
    assert!(Arc::ptr_eq(
        &red,
        engine.borrow().images.get(&node).unwrap()
    ));
    assert_eq!(Arc::strong_count(&red), 2);
    dom.set_image_state(
        node,
        render_dom::ImageLoadState::Loaded {
            width: 1,
            height: 1,
        },
    );
    let mut runtime = JsRuntime::new(&dom);
    runtime.install_canvas_host(Box::new(handle));
    let evaluate = |runtime: &mut JsRuntime, dom: &mut render_dom::Dom, script: &str| {
        let out = runtime.execute(dom, script).unwrap();
        if let JsValue::String(text) = out.value {
            text.to_lossy()
        } else {
            panic!("unexpected draw result")
        }
    };
    let sample = |x: u32| {
        format!(
            "{SETUP} ctx.drawImage(document.getElementById('i'),{x},0); {}",
            pixel(x, 0)
        )
    };
    assert_eq!(evaluate(&mut runtime, &mut dom, &sample(0)), "255,0,0,127");
    // Simulate embedder source change: invalidate old image before new
    // decoding completes. Existing pixels remain a completed draw only.
    engine.borrow_mut().remove_image(node);
    assert_eq!(Arc::strong_count(&red), 1);
    dom.set_image_state(node, render_dom::ImageLoadState::Pending);
    assert_eq!(
        evaluate(
            &mut runtime,
            &mut dom,
            &format!(
                "{SETUP} var name='none';try{{ctx.drawImage(document.getElementById('i'),1,0)}}catch(e){{name=e.name}} name"
            )
        ),
        "InvalidStateError"
    );
    engine
        .borrow_mut()
        .install_shared_image(node, Arc::clone(&green));
    dom.set_image_state(
        node,
        render_dom::ImageLoadState::Loaded {
            width: 1,
            height: 1,
        },
    );
    assert_eq!(evaluate(&mut runtime, &mut dom, &sample(1)), "0,255,0,64");
    assert_eq!(
        evaluate(&mut runtime, &mut dom, &format!("{SETUP} {}", pixel(0, 0))),
        "255,0,0,127"
    );
    assert!(Arc::ptr_eq(
        &green,
        engine.borrow().images.get(&node).unwrap()
    ));
    engine.borrow_mut().clear_images();
    assert_eq!(Arc::strong_count(&green), 1);
}

#[test]
fn independent_page_lifetimes_release_shared_img_resources() {
    use crate::image::DecodedImage;
    use crate::page::Page;
    use crate::paint::Color;
    use std::sync::Arc;
    let image = Arc::new(DecodedImage::from_pixels(1, 1, vec![Color::rgb(23, 45, 67)]).unwrap());
    let mut first = Page::new("<img id=i>");
    let mut second = Page::new("<img id=i>");
    let first_node = find_id(first.document().dom(), "i");
    let second_node = find_id(second.document().dom(), "i");
    first.install_canvas_image_shared(first_node, Arc::clone(&image));
    second.install_canvas_image_shared(second_node, Arc::clone(&image));
    assert_eq!(Arc::strong_count(&image), 3);
    drop(first);
    assert_eq!(Arc::strong_count(&image), 2);
    second.remove_canvas_image(second_node);
    assert_eq!(Arc::strong_count(&image), 1);
    second.install_canvas_image_shared(second_node, Arc::clone(&image));
    assert_eq!(Arc::strong_count(&image), 2);
    drop(second);
    assert_eq!(Arc::strong_count(&image), 1);
}
