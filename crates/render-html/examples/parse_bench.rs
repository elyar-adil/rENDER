//! Measure steady-state UTF-8 document parsing and DOM destruction.
//! Run from the repo root with
//! `cargo run --release -p render-html --example parse_bench -- example/portal.html example/hn.html`.
//! Compare the output fingerprints with the same toolchain before comparing times.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::hint::black_box;
use std::time::Instant;

use render_html::{parse_document, serialize_html_fragment};

fn measure(name: &str, html: &str) {
    // Warm the entity table, then fingerprint outside the timed region.
    let mut fingerprint = DefaultHasher::new();
    let parsed = parse_document(html);
    serialize_html_fragment(&parsed.dom, parsed.dom.document()).hash(&mut fingerprint);
    parsed.quirks_mode.as_str().hash(&mut fingerprint);
    for error in &parsed.errors {
        error.code.as_str().hash(&mut fingerprint);
        error.offset.hash(&mut fingerprint);
    }
    drop(parsed);

    let batch = (1_000_000 / html.len().max(1)).clamp(1, 256);
    let mut samples = [0; 31];
    for ns in &mut samples {
        let start = Instant::now();
        for _ in 0..batch {
            black_box(parse_document(black_box(html)));
        }
        *ns = start.elapsed().as_nanos() / batch as u128;
    }
    samples.sort_unstable();
    println!(
        "{name} bytes={} fingerprint={:016x} batch={batch} p50_ns={} p95_ns={}",
        html.len(),
        fingerprint.finish(),
        samples[15],
        samples[29]
    );
}

fn main() -> std::io::Result<()> {
    for file in std::env::args().skip(1) {
        measure(&file, &std::fs::read_to_string(&file)?);
    }
    let text = "Some words, 你好 世界 and a few more words. ".repeat(128);
    measure(
        "article",
        &format!(
            "<!doctype html><body>{}",
            format!("<p>{text}</p>\r\n").repeat(32)
        ),
    );
    let card = r#"<div class="item" data-n=123><a href="/link?a=1&amp;b=2">A small card</a></div>"#;
    measure(
        "cards",
        &format!("<!doctype html><body>{}", card.repeat(1500)),
    );
    let script = "if (x < y) log('hello world');\n".repeat(4000);
    let style = ".class { margin: 0; line-height: 1.5 }\n".repeat(3000);
    measure(
        "inline",
        &format!("<!doctype html><style>{style}</style><script>{script}</script>"),
    );
    Ok(())
}
