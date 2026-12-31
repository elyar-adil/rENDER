//! A streaming entry point for manifest-sharded, non-generated testharness HTML.
//! Each row is flushed before starting another test so interrupted runs never
//! turn missing results into passes. WPT's own harness supplies the verdict.
use std::io::{self, Write};
use std::path::{Component,Path,PathBuf};
use wpt_runner::wptdom::execute_manifest_path;

fn main()->Result<(),Box<dyn std::error::Error>> {
    let mut args=std::env::args_os().skip(1);
    let root=PathBuf::from(args.next().ok_or("usage: wpt-manifest-case WPT_ROOT PATH_LIST")?).canonicalize()?;
    let list=PathBuf::from(args.next().ok_or("missing path list")?);
    if args.next().is_some(){return Err("unexpected argument".into());}
    let revision=std::fs::read_to_string(root.join(".render-revision"))?;
    if revision.trim()!=wpt_runner::WPT_REVISION {return Err("wrong WPT pin".into());}
    let actual=std::process::Command::new("git").arg("-C").arg(&root).args(["rev-parse","HEAD"]).output()?;
    if !actual.status.success() || std::str::from_utf8(&actual.stdout)?.trim()!=wpt_runner::WPT_REVISION {
        return Err("wrong WPT checkout".into());
    }
    let content=std::fs::read_to_string(list)?;
    let mut out=io::stdout().lock();
    let mut seen=std::collections::BTreeSet::new();
    for name in content.lines().filter(|p|!p.is_empty()) {
        let path=Path::new(name);
        if path.components().any(|c|!matches!(c,Component::Normal(_))) || name.contains(['?','#','\\']) ||
           !matches!(path.extension().and_then(|e|e.to_str()),Some("html"|"htm")) || !seen.insert(name) {
            return Err(format!("unsafe or duplicate manifest source path {name:?}").into());
        }
        if let Ok(actual)=root.join(path).canonicalize() && !actual.starts_with(&root) {
            return Err("manifest path escapes checkout".into());
        }
        let result=execute_manifest_path(name,&root);
        let mut json=String::new();
        result.to_json().write(&mut json);
        writeln!(out,"{json}")?;
        out.flush()?;
    }
    Ok(())
}
