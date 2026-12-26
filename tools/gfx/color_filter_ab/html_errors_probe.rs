//! Validation-only parser probe. Copied into a disposable exact source
//! worktree after its real release binaries have been built. Never shipped.

use std::path::Path;

use render_core::document::Document;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixtures = Vec::new();
    for argument in std::env::args_os().skip(1) {
        let path = Path::new(&argument);
        let source = std::fs::read_to_string(path)?;
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or("missing fixture name")?;
        let document = Document::parse(&source);
        let errors = document
            .html_errors()
            .iter()
            .map(|error| {
                serde_json::json!({
                    "code": error.code.as_str(),
                    "offset": error.offset
                })
            })
            .collect::<Vec<_>>();
        fixtures.push(serde_json::json!({
            "fixture": name,
            "source_bytes": source.len(),
            "errors": errors
        }));
    }
    if fixtures.len() != 2 {
        return Err("exact two mask parser controls required".into());
    }
    println!("{}", serde_json::to_string(&fixtures)?);
    Ok(())
}
