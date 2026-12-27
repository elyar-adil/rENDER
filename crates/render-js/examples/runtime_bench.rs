//! Synthetic throughput benchmark for the interpreter's call paths.
//!
//! Run with `cargo run --release -p render-js --example runtime_bench`.
//! Each case runs in a fresh script execution and reports the interpreter
//! steps the runtime consumed and the wall time, so the ratio is directly
//! comparable with the `RENDER_JS_STEPS` diagnostics on a real bundle.
//! Pass a saved script path to measure one real bundle through the same path:
//! `cargo run --release -p render-js --example runtime_bench -- bundle.js`.
#![allow(
    clippy::cast_precision_loss,
    reason = "the benchmark prints step counts as f64 rates"
)]

use std::time::Instant;

use render_html::parse_document;
use render_js::JsRuntime;

fn main() {
    std::thread::Builder::new()
        .stack_size(512 * 1024 * 1024)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap();
}

fn run() {
    if let Some(path) = std::env::args().nth(1) {
        run_bundle(&path);
        return;
    }
    for (name, source) in cases() {
        let mut parsed = parse_document("<!doctype html><p>bench</p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        // Warm the prelude and the realm once, so only the workload is timed.
        runtime
            .execute(&mut parsed.dom, "0;")
            .expect("warmup script");
        let started = Instant::now();
        let outcome = runtime.execute(&mut parsed.dom, source);
        let elapsed = started.elapsed();
        match outcome {
            Ok(outcome) => {
                let steps = runtime.steps_consumed();
                let seconds = elapsed.as_secs_f64();
                println!(
                    "{name:16} steps={steps:9} time={seconds:8.3}s rate={:8.0} steps/s result={:?}",
                    steps as f64 / seconds,
                    outcome.value
                );
            }
            Err(error) => println!("{name:16} ERROR {error}"),
        }
    }
}

/// Run one saved script file as a classic script. This is how the real-bundle
/// numbers were measured: the same `execute` path the browser shell uses,
/// with the interpreter's own step count as the work metric.
fn run_bundle(path: &str) {
    let source = std::fs::read_to_string(path).expect("bundle reads");
    let mut parsed = parse_document("<!doctype html><p>bench</p>");
    let mut runtime = JsRuntime::new(&parsed.dom);
    runtime
        .execute(&mut parsed.dom, "0;")
        .expect("warmup script");
    let started = Instant::now();
    let outcome = runtime.execute(&mut parsed.dom, &source);
    let elapsed = started.elapsed();
    let steps = runtime.steps_consumed();
    let seconds = elapsed.as_secs_f64();
    println!(
        "{path} steps={steps} time={seconds:.3}s rate={:.0} steps/s",
        steps as f64 / seconds
    );
    match outcome {
        Ok(outcome) => println!("result={:?}", outcome.value),
        Err(error) => println!("error={error}"),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the benchmark cases are one literal table"
)]
fn cases() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "string_bytes",
            "var bytes = Uint8Array.from('abc'.repeat(12000), c => c.charCodeAt(0)); bytes.length + bytes[35999]",
        ),
        (
            "small_calls",
            r"
            function add3(a, b, c) {
                var x = a + b;
                var y = x + c;
                if (y > 1000000) { y = y - 1000000; }
                return y;
            }
            var total = 0;
            for (var i = 0; i < 60000; i++) {
                total = add3(total, i, 3);
            }
            total;
            ",
        ),
        (
            "closure_calls",
            r"
            function make(seed) {
                var state = seed;
                return function step(amount, flag) {
                    state = state + amount;
                    if (flag) { state = state ^ 1; }
                    return state;
                };
            }
            var total = 0;
            for (var j = 0; j < 60000; j++) {
                var f = make(j);
                total = total + f(2, j & 1);
            }
            total;
            ",
        ),
        (
            "large_body",
            r"
            function dispatch(kind, value, extra, unused) {
                var a = value + extra;
                var b = a * 2 - kind;
                var c = b + a - extra;
                var d = c * 3 + kind;
                var e = d - b + value;
                var f = e + c - a;
                var g = f * 2 + d;
                var h = g - e + b;
                var i = h + f - c;
                var j = i * 2 + g;
                var k = j - h + d;
                var l = k + i - e;
                var m = l * 2 + j;
                var n = m - k + f;
                var o = n + m - g;
                var p = o * 2 + n;
                if (kind === 0) { a = a + 1; }
                else if (kind === 1) { b = b + 1; }
                else if (kind === 2) { c = c + 1; }
                else { d = d + 1; }
                return a + b + c + d + e + f + g + h + i + j + k + l + m + n + o + p;
            }
            var total = 0;
            for (var i2 = 0; i2 < 40000; i2++) {
                total = (total + dispatch(i2 & 3, i2, 7, 0)) & 0x7fffffff;
            }
            total;
            ",
        ),
        (
            "object_churn",
            r"
            function Point(x, y) { this.x = x; this.y = y; }
            Point.prototype.length = function () {
                return Math.sqrt(this.x * this.x + this.y * this.y);
            };
            var total = 0;
            for (var n = 0; n < 40000; n++) {
                var point = new Point(n, n + 1);
                total = total + point.length();
            }
            total;
            ",
        ),
        (
            "array_index_loop",
            r"
            var a = [];
            for (var i = 0; i < 256; i++) a[i] = i;
            var total = 0;
            for (var r = 0; r < 1500; r++) {
                for (var j = 0; j < 256; j++) {
                    var k = a[j];
                    a[j] = a[255 - j];
                    total = (total + k) & 1048575;
                }
            }
            total;
            ",
        ),
        (
            "string_methods_loop",
            r"
            var s = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/=';
            var total = 0;
            for (var r = 0; r < 600; r++) {
                for (var i = 0; i < s.length; i++) {
                    var c = s.charCodeAt(i);
                    var ch = s.charAt(i);
                    var idx = s.indexOf(ch);
                    total = (total + c + idx + ch.length) & 1048575;
                }
            }
            total;
            ",
        ),
        (
            "string_numeric_loop",
            r"
            var total = 0;
            for (var r = 0; r < 1500; r++) {
                for (var i = 0; i < 256; i++) {
                    var ch = String.fromCharCode(65 + (i & 31));
                    var hex = (i & 255).toString(16);
                    total = (total + ch.length + hex.length) & 1048575;
                }
            }
            total;
            ",
        ),
        (
            "function_vars_loop",
            r"
            function run() {
                var total = 0;
                for (var i = 0; i < 400000; i++) {
                    var a = i + 1;
                    var b = a * 2;
                    var c = b - 3;
                    var d = c + a;
                    total = (total + d) & 1048575;
                }
                return total;
            }
            run();
            ",
        ),
        (
            "function_calls_loop",
            r"
            function add(a, b) { return (a + b) | 0; }
            function run() {
                var total = 0;
                for (var i = 0; i < 250000; i++) {
                    total = add(total, i);
                }
                return total;
            }
            run();
            ",
        ),
        (
            "function_array_loop",
            r"
            function run() {
                var a = [];
                for (var i = 0; i < 256; i++) a[i] = i;
                var total = 0;
                for (var r = 0; r < 1500; r++) {
                    for (var j = 0; j < 256; j++) {
                        var k = a[j];
                        a[j] = a[255 - j];
                        total = (total + k) & 1048575;
                    }
                }
                return total;
            }
            run();
            ",
        ),
        (
            "indexed_cache",
            r"
            function update() {
                var seen = new Set(), byId = new Map(), total = 0;
                for (var i = 0; i < 1200; i++) {
                    var item = {id: i, count: i + 1};
                    byId.set(item.id, item);
                    seen.add(item);
                }
                for (var j = 0; j < 1200; j++) {
                    var row = byId.get(j);
                    if (seen.has(row)) total += row.count;
                }
                return total;
            }
            update();
            ",
        ),
        (
            "dependency_map",
            r"
            var targetMap = new WeakMap();
            function track(target, key, effect) {
                var depsMap = targetMap.get(target);
                if (!depsMap) targetMap.set(target, depsMap = new Map());
                var dep = depsMap.get(key);
                if (!dep) depsMap.set(key, dep = new Set());
                if (!dep.has(effect)) dep.add(effect);
            }
            var obj = {}, total = 0;
            for (var c = 0; c < 4; c++) {
                for (var i = 0; i < 800; i++) track(obj, 'name' + i, c);
                total += targetMap.get(obj).size;
            }
            total;
            ",
        ),
        (
            "local_vars_loop",
            r"
            var total = 0;
            for (var i = 0; i < 400000; i++) {
                var a = i + 1;
                var b = a * 2;
                var c = b - 3;
                var d = c + a;
                total = (total + d) & 1048575;
            }
            total;
            ",
        ),
    ]
}
