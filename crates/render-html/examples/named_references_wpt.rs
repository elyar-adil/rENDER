//! Check the complete pinned WPT named-reference data through the actual
//! HTML fragment parser (the same entry used by element.innerHTML).
//! Input: html/syntax/parsing/named-character-references-data.js.
//! This is data-driven parser verification, not a JavaScript testharness run.

use std::collections::BTreeMap;
use std::env;
use std::fs;

use entities::ENTITIES;
use render_dom::NodeKind;
use render_html::{FragmentContext, parse_html_fragment_with_scripting};

fn main() {
    let path = env::args()
        .nth(1)
        .expect("supply pinned WPT named-character-references-data.js");
    let source = fs::read_to_string(path).expect("read official WPT data");
    let mut expected = BTreeMap::new();
    for line in source.lines().map(str::trim) {
        if line == "window.data = {" || line == "};" || line.is_empty() {
            continue;
        }
        let (name, rest) = line
            .strip_prefix("'&")
            .and_then(|line| line.split_once("': { 'codepoints': ["))
            .expect("unexpected official WPT data row");
        let (scalars, _) = rest
            .split_once("], 'characters': ")
            .expect("missing codepoints");
        let value: String = scalars
            .split(',')
            .map(|scalar| {
                let hex = scalar
                    .trim()
                    .strip_prefix("0x")
                    .expect("hexadecimal codepoint");
                char::from_u32(u32::from_str_radix(hex, 16).expect("valid hex"))
                    .expect("valid Unicode scalar")
            })
            .collect();
        assert!(
            expected.insert(format!("&{name}"), value).is_none(),
            "duplicate WPT entity"
        );
    }
    let table: BTreeMap<_, _> = ENTITIES
        .iter()
        .map(|entry| (entry.entity, entry.characters))
        .collect();
    assert_eq!(expected.len(), 2231, "complete pinned WPT table required");
    assert_eq!(
        expected.len(),
        table.len(),
        "table must not add or omit entity names"
    );

    let context = FragmentContext::html("p");
    let mut legacy = 0;
    let mut multiple = 0;
    for (name, value) in &expected {
        assert_eq!(
            table.get(name.as_str()).copied(),
            Some(value.as_str()),
            "table: {name}"
        );
        legacy += usize::from(!name.ends_with(';'));
        multiple += usize::from(value.chars().count() > 1);
        let parsed = parse_html_fragment_with_scripting(name, &context, true);
        let actual: String = parsed
            .dom
            .children(parsed.fragment)
            .expect("fragment children")
            .iter()
            .map(
                |node| match parsed.dom.node(*node).expect("fragment node").kind() {
                    NodeKind::Text(text) => text.as_str(),
                    other => panic!("entity {name} emitted non-text fragment {other:?}"),
                },
            )
            .collect();
        assert_eq!(&actual, value, "fragment textContent: {name}");
    }
    println!(
        "WPT named references: {}/{} table entries and fragment textContent passed; {legacy} legacy no-semicolon, {multiple} multi-codepoint",
        expected.len(),
        table.len()
    );
}
