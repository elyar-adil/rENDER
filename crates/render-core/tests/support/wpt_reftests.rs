//! Official WPT static reftest entry point.
//!
//! The checkout and the case manifest are external inputs. The batch runner
//! discovers official `link rel="match"` pairs and this test renders every
//! pair through render-core's deterministic Document pipeline.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use super::Url;
use render_core::document::{
    AuthorStyleSource, Document, DocumentBackends, DocumentLimits, DocumentRenderOptions,
    ExternalStyleSheetKey, ExternalStyleSheets,
};
use render_core::dom::{Dom, Node, NodeKind};
use render_core::layout::{LayoutOptions, PhysicalSize};
use render_core::paint::Color;

const WPT_REVISION: &str = "c7fdee80f3f17b4e9813964916afdfd57ace863f";
const VIEWPORT: PhysicalSize = PhysicalSize {
    width: 800.0,
    height: 600.0,
};

#[derive(Debug)]
enum RenderError {
    Unsupported(String),
    Infrastructure(String),
}

#[derive(Debug)]
struct RenderedPage {
    width: u32,
    height: u32,
    pixels: Vec<Color>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Pass,
    Fail,
    Unsupported,
    Skip,
    Crash,
}

impl Outcome {
    const fn label(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Unsupported => "unsupported",
            Self::Skip => "skip",
            Self::Crash => "crash",
        }
    }

    fn parse_baseline(value: &str) -> Option<Self> {
        match value {
            "pass" => Some(Self::Pass),
            "fail" => Some(Self::Fail),
            "unsupported" => Some(Self::Unsupported),
            "skip" => Some(Self::Skip),
            _ => None,
        }
    }

    fn preserves(self, actual: Self) -> bool {
        match self {
            Self::Pass => actual == Self::Pass,
            Self::Fail => matches!(actual, Self::Pass | Self::Fail),
            Self::Unsupported => matches!(actual, Self::Pass | Self::Fail | Self::Unsupported),
            Self::Skip => actual != Self::Crash,
            Self::Crash => false,
        }
    }
}

#[derive(Debug)]
struct WptCase {
    test: String,
    reference: String,
}

#[derive(Debug, Default)]
struct Summary {
    cases: usize,
    pass: usize,
    fail: usize,
    unsupported: usize,
    skip: usize,
    infrastructure: usize,
    crash: usize,
}

impl Summary {
    fn record(&mut self, outcome: Option<Outcome>) {
        self.cases += 1;
        match outcome {
            Some(Outcome::Pass) => self.pass += 1,
            Some(Outcome::Fail) => self.fail += 1,
            Some(Outcome::Unsupported) => self.unsupported += 1,
            Some(Outcome::Skip) => self.skip += 1,
            Some(Outcome::Crash) => self.crash += 1,
            None => self.infrastructure += 1,
        }
    }
}

pub fn run_official_wpt_reftests(backends: DocumentBackends<'_>, profile: &str) {
    let root = required_path("RENDER_WPT_ROOT")
        .canonicalize()
        .expect("canonical WPT checkout");
    verify_checkout(&root);
    let cases = load_cases();
    assert!(!cases.is_empty(), "official WPT manifest contains no cases");
    let baseline = env::var_os("RENDER_WPT_BASELINE").map(PathBuf::from);
    let require_pass = env::var_os("RENDER_WPT_REQUIRE_PASS").is_some_and(|value| value == "1");
    assert!(
        !require_pass || baseline.is_none(),
        "strict pair gate and baseline gate are exclusive"
    );

    let mut summary = Summary::default();
    let mut outcomes = BTreeMap::new();
    for case in cases {
        let test_label = case.test.clone();
        let reference_label = case.reference.clone();
        // A panic in one official page is an engine crash, not a skip. Keep
        // measuring the rest of the manifest, then fail the gate regardless
        // of its baseline. Each document and render pipeline is fresh.
        let result = catch_unwind(AssertUnwindSafe(|| run_case(&root, &case, backends)));
        let outcome = match result {
            Ok(Ok((outcome, detail))) => {
                report(outcome, &test_label, &reference_label, &detail);
                Some(outcome)
            }
            Ok(Err(detail)) => {
                report_infrastructure(&test_label, &reference_label, &detail);
                None
            }
            Err(payload) => {
                let detail = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("non-string panic");
                report(Outcome::Crash, &test_label, &reference_label, detail);
                Some(Outcome::Crash)
            }
        };
        summary.record(outcome);
        if let Some(outcome) = outcome {
            assert!(
                outcomes
                    .insert((test_label, reference_label), outcome)
                    .is_none(),
                "duplicate WPT result pair"
            );
        }
    }

    println!(
        "WPT_SUMMARY\tcases={}\tpass={}\tfail={}\tunsupported={}\tskip={}\tinfrastructure={}\tcrash={}\tprofile={profile}",
        summary.cases,
        summary.pass,
        summary.fail,
        summary.unsupported,
        summary.skip,
        summary.infrastructure,
        summary.crash
    );
    assert_eq!(
        summary.infrastructure, 0,
        "official WPT runner infrastructure errors occurred"
    );
    assert_eq!(summary.crash, 0, "official WPT renderer crashed");
    if let Some(path) = baseline {
        let expected = read_baseline(&path, profile);
        enforce_baseline(&expected, &outcomes);
    } else {
        assert_eq!(summary.fail, 0, "official WPT reftest mismatches occurred");
        if require_pass {
            assert_eq!(
                summary.pass, summary.cases,
                "strict WPT regression pair did not render and pass"
            );
        }
    }
}

type PairResults = BTreeMap<(String, String), Outcome>;

fn read_baseline(path: &Path, profile: &str) -> PairResults {
    let source = fs::read_to_string(path).expect("read selected WPT baseline");
    let mut lines = source.lines();
    assert_eq!(
        lines.next(),
        Some(format!("# revision {WPT_REVISION}").as_str()),
        "WPT baseline pin"
    );
    assert_eq!(
        lines.next(),
        Some(format!("# profile {profile}").as_str()),
        "WPT baseline profile"
    );
    let mut expected = BTreeMap::new();
    for line in lines.filter(|line| !line.is_empty() && !line.starts_with('#')) {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), 3, "invalid selected WPT baseline record");
        let outcome =
            Outcome::parse_baseline(fields[0]).expect("baseline cannot accept crash/infra");
        assert!(!fields[1].is_empty() && !fields[2].is_empty());
        assert!(
            expected
                .insert((fields[1].to_owned(), fields[2].to_owned()), outcome)
                .is_none(),
            "duplicate selected WPT baseline pair"
        );
    }
    assert!(!expected.is_empty(), "empty WPT baseline");
    assert!(
        expected.values().any(|outcome| *outcome == Outcome::Pass),
        "vacuous WPT baseline"
    );
    expected
}

fn baseline_regressions(expected: &PairResults, actual: &PairResults) -> Vec<String> {
    let mut errors = Vec::new();
    for (pair, previous) in expected {
        match actual.get(pair) {
            Some(current) if previous.preserves(*current) => {}
            Some(current) => errors.push(format!(
                "{} -> {}: {} vs {}",
                previous.label(),
                current.label(),
                pair.0,
                pair.1
            )),
            None => errors.push(format!("missing pair: {} vs {}", pair.0, pair.1)),
        }
    }
    for pair in actual.keys().filter(|pair| !expected.contains_key(*pair)) {
        errors.push(format!("unexpected pair: {} vs {}", pair.0, pair.1));
    }
    errors
}

fn enforce_baseline(expected: &PairResults, actual: &PairResults) {
    let errors = baseline_regressions(expected, actual);
    assert!(
        errors.is_empty(),
        "selected WPT regression gate failed:\n{}",
        errors.join("\n")
    );
    println!(
        "WPT_BASELINE\tpairs={}\tstatus=no-regression (selected coverage only)",
        expected.len()
    );
}

fn required_value(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| {
        panic!("{name} is required; set RENDER_WPT_ROOT, RENDER_WPT_TEST, and RENDER_WPT_REFERENCE")
    })
}

fn required_path(name: &str) -> PathBuf {
    PathBuf::from(required_value(name))
}

fn load_cases() -> Vec<WptCase> {
    let test = env::var("RENDER_WPT_TEST").ok();
    let reference = env::var("RENDER_WPT_REFERENCE").ok();
    match (test, reference, env::var_os("RENDER_WPT_MANIFEST")) {
        (Some(test), Some(reference), None) => vec![WptCase { test, reference }],
        (None, None, Some(path)) => read_manifest(&PathBuf::from(path)),
        (Some(_), None, _) | (None, Some(_), _) => {
            panic!("RENDER_WPT_TEST and RENDER_WPT_REFERENCE must be supplied together")
        }
        (Some(_), Some(_), Some(_)) => {
            panic!("use either the single WPT case variables or RENDER_WPT_MANIFEST, not both")
        }
        (None, None, None) => {
            panic!("RENDER_WPT_MANIFEST is required for a batch run; set RENDER_WPT_MANIFEST")
        }
    }
}

fn read_manifest(path: &Path) -> Vec<WptCase> {
    let source = fs::read_to_string(path).unwrap_or_else(|error| {
        panic!(
            "cannot read official WPT manifest '{}': {error}",
            path.display()
        )
    });
    let mut cases = Vec::new();
    let mut seen = BTreeSet::new();
    for (line_number, line) in source.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let test = fields.next().unwrap_or_default();
        let reference = fields.next().unwrap_or_default();
        assert!(
            !test.is_empty() && !reference.is_empty() && fields.next().is_none(),
            "invalid WPT manifest line {} in '{}': expected TEST<TAB>REFERENCE",
            line_number + 1,
            path.display()
        );
        assert!(
            seen.insert((test, reference)),
            "duplicate WPT manifest pair"
        );
        cases.push(WptCase {
            test: test.to_owned(),
            reference: reference.to_owned(),
        });
    }
    cases
}

fn verify_checkout(root: &Path) {
    let marker = fs::read_to_string(root.join(".render-revision")).unwrap_or_else(|error| {
        panic!(
            "WPT checkout is missing at '{}': run `pwsh -File tools/fetch-wpt.ps1`; marker read failed: {error}",
            root.display()
        )
    });
    assert_eq!(
        marker.trim(),
        WPT_REVISION,
        "WPT marker revision is not pinned to the runner"
    );
    let output = Command::new("git")
        .args([
            "-C",
            root.to_string_lossy().as_ref(),
            "rev-parse",
            "--verify",
            "HEAD",
        ])
        .output()
        .unwrap_or_else(|error| panic!("cannot verify WPT Git checkout: {error}"));
    assert!(
        output.status.success(),
        "WPT root is not a Git checkout; run `pwsh -File tools/fetch-wpt.ps1`"
    );
    let actual = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        actual.trim(),
        WPT_REVISION,
        "WPT checkout revision is not pinned"
    );
}

fn rooted_file(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative_path = Path::new(relative);
    if relative_path.is_absolute() {
        return Err(format!("WPT path is absolute: {relative}"));
    }
    if relative_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!("WPT path escapes the checkout: {relative}"));
    }
    let root = fs::canonicalize(root)
        .map_err(|error| format!("cannot canonicalize WPT root '{}': {error}", root.display()))?;
    let path = fs::canonicalize(root.join(relative_path))
        .map_err(|error| format!("cannot resolve WPT file '{relative}': {error}"))?;
    if !path.starts_with(&root) {
        return Err(format!("WPT path escapes the checkout: {relative}"));
    }
    if !path.is_file() {
        return Err(format!("WPT file does not exist: {}", path.display()));
    }
    Ok(path)
}

fn read_source(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| {
        format!(
            "WPT file is not UTF-8 or cannot be read ({}): {error}",
            path.display()
        )
    })
}

fn run_case(
    root: &Path,
    case: &WptCase,
    backends: DocumentBackends<'_>,
) -> Result<(Outcome, String), String> {
    let test_path = rooted_file(root, &case.test)?;
    let reference_path = rooted_file(root, &case.reference)?;
    let test_source = read_source(&test_path)?;
    let reference_source = read_source(&reference_path)?;
    let test_document = Document::parse(&test_source);
    let reference_document = Document::parse(&reference_source);

    if !match_link_targets(test_document.dom(), root, &test_path, &reference_path) {
        return Ok((
            Outcome::Fail,
            "test does not declare the supplied reference with link rel=match".to_owned(),
        ));
    }

    if has_skip_flag(test_document.dom()) || has_skip_flag(reference_document.dom()) {
        return Ok((
            Outcome::Skip,
            "WPT flags require an interactive, print, or paged environment".to_owned(),
        ));
    }
    if has_unsupported_markup(&test_source) || has_unsupported_markup(&reference_source) {
        return Ok((
            Outcome::Unsupported,
            "static render path does not implement scripts, frames, SVG, images, or external resources"
                .to_owned(),
        ));
    }

    let actual = match render_file(root, &test_path, backends) {
        Ok(page) => page,
        Err(RenderError::Unsupported(detail)) => return Ok((Outcome::Unsupported, detail)),
        Err(RenderError::Infrastructure(detail)) => return Err(detail),
    };
    let expected = match render_file(root, &reference_path, backends) {
        Ok(page) => page,
        Err(RenderError::Unsupported(detail)) => return Ok((Outcome::Unsupported, detail)),
        Err(RenderError::Infrastructure(detail)) => return Err(detail),
    };
    if actual.width != expected.width || actual.height != expected.height {
        return Ok((
            Outcome::Fail,
            format!(
                "surface dimensions differ: actual={}x{}, reference={}x{}",
                actual.width, actual.height, expected.width, expected.height
            ),
        ));
    }

    let mut differing = 0_usize;
    let mut first_difference = None;
    for (index, (actual_pixel, expected_pixel)) in
        actual.pixels.iter().zip(expected.pixels.iter()).enumerate()
    {
        if actual_pixel != expected_pixel {
            differing += 1;
            if first_difference.is_none() {
                let width = usize::try_from(actual.width).expect("viewport width fits usize");
                first_difference =
                    Some((index % width, index / width, *actual_pixel, *expected_pixel));
            }
        }
    }
    if differing != 0 {
        return Ok((
            Outcome::Fail,
            format!("{differing} pixels differ; first difference: {first_difference:?}"),
        ));
    }
    Ok((Outcome::Pass, "exact pixel match".to_owned()))
}

fn render_file(
    root: &Path,
    path: &Path,
    backends: DocumentBackends<'_>,
) -> Result<RenderedPage, RenderError> {
    let source = read_source(path).map_err(RenderError::Infrastructure)?;
    let document = Document::parse(&source);
    let base_url = Url::from_file_path(path).map_err(|()| {
        RenderError::Infrastructure(format!("cannot create file URL for {}", path.display()))
    })?;
    let discovery = document.discover_author_style_slots(&base_url, DocumentLimits::default());
    let mut external = ExternalStyleSheets::default();
    for slot in discovery.slots {
        let AuthorStyleSource::External { href, resolved_url } = slot.source else {
            continue;
        };
        let Some(url) = resolved_url else {
            return Err(RenderError::Unsupported(
                "stylesheet URL cannot be resolved".to_owned(),
            ));
        };
        // WPT root-relative links are server-root paths, not absolute
        // machine file paths. Resolve them within the verified checkout and
        // reject every foreign path before attempting any read.
        let stylesheet_path = local_resource(root, path, &href)?;
        let stylesheet = fs::read_to_string(&stylesheet_path).map_err(|error| {
            RenderError::Infrastructure(format!(
                "cannot read stylesheet {}: {error}",
                stylesheet_path.display()
            ))
        })?;
        let lower = stylesheet.to_ascii_lowercase();
        if lower.contains("url(") || lower.contains("@import") {
            return Err(RenderError::Unsupported(
                "stylesheet image and @import resources are outside the deterministic local runner"
                    .to_owned(),
            ));
        }
        external.insert_css(ExternalStyleSheetKey::new(slot.owner, url), &stylesheet);
    }

    let options = DocumentRenderOptions {
        layout: LayoutOptions {
            viewport: VIEWPORT,
            ..LayoutOptions::default()
        },
        ..DocumentRenderOptions::default()
    };
    let output =
        document.render_with_external_style_sheets(options, backends, &base_url, &external);
    if !document.html_errors().is_empty()
        || !output.diagnostics.document.is_empty()
        || !output.diagnostics.style_sheets.is_empty()
        || !output.diagnostics.computed_styles.is_empty()
        || !output.diagnostics.formatting.is_empty()
        || !output.diagnostics.layout.is_empty()
        || !output.diagnostics.display_list.is_empty()
        || !output.diagnostics.raster.is_empty()
    {
        return Err(RenderError::Unsupported(format!(
            "render-core reported conformance diagnostics: {:?}",
            output.diagnostics
        )));
    }
    Ok(RenderedPage {
        width: output.raster.surface.width(),
        height: output.raster.surface.height(),
        pixels: output.raster.surface.pixels().to_vec(),
    })
}

fn has_unsupported_markup(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    [
        "<script",
        "<iframe",
        "<canvas",
        "<video",
        "<audio",
        "<object",
        "<embed",
        "<svg",
        "<img",
        "url(",
        "@font-face",
    ]
    .into_iter()
    .any(|marker| lower.contains(marker))
}

fn has_skip_flag(dom: &Dom) -> bool {
    let mut pending = vec![dom.document()];
    while let Some(node) = pending.pop() {
        if let Some(NodeKind::Element(element)) = dom.node(node).map(Node::kind)
            && element.local_name == "meta"
            && dom
                .attribute(node, "name")
                .ok()
                .flatten()
                .is_some_and(|name| name.eq_ignore_ascii_case("flags"))
            && dom
                .attribute(node, "content")
                .ok()
                .flatten()
                .is_some_and(|content| {
                    content.split_ascii_whitespace().any(|flag| {
                        matches!(
                            flag.to_ascii_lowercase().as_str(),
                            "interact" | "manual" | "print" | "paged"
                        )
                    })
                })
        {
            return true;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().copied());
    }
    false
}

fn local_resource(root: &Path, page: &Path, href: &str) -> Result<PathBuf, RenderError> {
    let (base, link) = if href.starts_with('/') && !href.starts_with("//") {
        (Url::from_directory_path(root), href.trim_start_matches('/'))
    } else {
        (Url::from_file_path(page), href)
    };
    let resolved = base
        .map_err(|()| RenderError::Infrastructure("cannot form local WPT base URL".to_owned()))?
        .join(link)
        .map_err(|error| RenderError::Unsupported(format!("invalid local WPT URL: {error}")))?;
    if resolved.scheme() != "file"
        || resolved.host_str().is_some_and(|host| !host.is_empty())
        || resolved.query().is_some()
        || resolved.fragment().is_some()
    {
        return Err(RenderError::Unsupported(
            "non-local or server-dependent WPT resource".to_owned(),
        ));
    }
    let path = resolved.to_file_path().map_err(|()| {
        RenderError::Unsupported("WPT resource is not a local file path".to_owned())
    })?;
    let root = root.canonicalize().map_err(|error| {
        RenderError::Infrastructure(format!("cannot canonicalize WPT root: {error}"))
    })?;
    // Compare like path representations before touching the candidate. On
    // Windows canonicalize yields a verbatim disk prefix (`\\?\C:\...`),
    // whereas Url::to_file_path emits an ordinary disk prefix (`C:\...`).
    // Round-trip the *canonical root* through the same file-URL conversion
    // used for the candidate, not through textual/case-insensitive matching.
    let lexical_root = Url::from_directory_path(&root)
        .and_then(|url| url.to_file_path())
        .map_err(|()| RenderError::Infrastructure("cannot normalize WPT root URL".to_owned()))?;
    // Reject lexically external paths (including decoded parent traversal)
    // before filesystem access, then check canonical paths separately to
    // prevent a symlink or junction leaving the pinned tree.
    if !path.strip_prefix(&lexical_root).is_ok_and(|relative| {
        relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    }) {
        return Err(RenderError::Unsupported(
            "WPT resource escapes pinned checkout".to_owned(),
        ));
    }
    let canonical = path.canonicalize().map_err(|error| {
        RenderError::Infrastructure(format!(
            "cannot resolve WPT resource {}: {error}",
            path.display()
        ))
    })?;
    if !canonical.starts_with(&root) || !canonical.is_file() {
        return Err(RenderError::Unsupported(
            "WPT resource is outside the pinned tree or not a file".to_owned(),
        ));
    }
    Ok(canonical)
}

fn match_link_targets(dom: &Dom, root: &Path, test_path: &Path, reference_path: &Path) -> bool {
    let Ok(expected) = reference_path.canonicalize() else {
        return false;
    };
    let mut pending = vec![dom.document()];
    while let Some(node) = pending.pop() {
        if let Some(NodeKind::Element(element)) = dom.node(node).map(Node::kind)
            && element.local_name == "link"
            && dom
                .attribute(node, "rel")
                .ok()
                .flatten()
                .is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("match"))
                })
            && let Some(href) = dom.attribute(node, "href").ok().flatten()
            && local_resource(root, test_path, href).is_ok_and(|path| path == expected)
        {
            return true;
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().copied());
    }
    false
}

fn report(outcome: Outcome, test: &str, reference: &str, detail: &str) {
    println!(
        "WPT_RESULT\t{}\t{}\t{}\t{}",
        outcome.label(),
        test,
        reference,
        clean_detail(detail)
    );
}

fn report_infrastructure(test: &str, reference: &str, detail: &str) {
    println!(
        "WPT_RESULT\tinfrastructure\t{}\t{}\t{}",
        test,
        reference,
        clean_detail(detail)
    );
}

fn clean_detail(detail: &str) -> String {
    detail.replace(['\t', '\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::{Outcome, baseline_regressions, local_resource};
    use super::{RenderError, Url};
    use std::collections::BTreeMap;

    fn pair(name: &str) -> (String, String) {
        (format!("{name}.html"), format!("{name}-ref.html"))
    }

    #[test]
    fn baseline_rejects_lost_passes_lost_execution_and_changed_coverage() {
        let expected = BTreeMap::from([
            (pair("passed"), Outcome::Pass),
            (pair("known-fail"), Outcome::Fail),
            (pair("unsupported"), Outcome::Unsupported),
        ]);
        let improved = BTreeMap::from([
            (pair("passed"), Outcome::Pass),
            (pair("known-fail"), Outcome::Pass),
            (pair("unsupported"), Outcome::Fail),
        ]);
        assert_eq!(
            baseline_regressions(&expected, &improved),
            Vec::<String>::new()
        );
        let mut regressed = improved;
        regressed.insert(pair("passed"), Outcome::Fail);
        regressed.insert(pair("known-fail"), Outcome::Unsupported);
        regressed.remove(&pair("unsupported"));
        regressed.insert(pair("unexpected"), Outcome::Pass);
        assert_eq!(baseline_regressions(&expected, &regressed).len(), 4);
        assert!(!Outcome::Pass.preserves(Outcome::Crash));
        assert!(Outcome::parse_baseline("crash").is_none());
        assert!(Outcome::parse_baseline("infrastructure").is_none());
    }

    #[test]
    fn local_wpt_root_paths_are_resolved_without_escaping_checkout() {
        let temp = std::env::temp_dir().join(format!(
            "render-wpt-resource-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let root = temp.join("root");
        let page = root.join("css/test.html");
        let reference = root.join("reference/ref.html");
        std::fs::create_dir_all(page.parent().unwrap()).unwrap();
        std::fs::create_dir_all(reference.parent().unwrap()).unwrap();
        std::fs::write(&page, "").unwrap();
        std::fs::write(&reference, "").unwrap();
        let root = root.canonicalize().unwrap();
        let page = page.canonicalize().unwrap();
        let reference = reference.canonicalize().unwrap();
        let ordinary_root = Url::from_directory_path(&root)
            .unwrap()
            .to_file_path()
            .unwrap();
        let ordinary_page = Url::from_file_path(&page).unwrap().to_file_path().unwrap();
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            // Exercise the exact distinction that caused the Windows CI
            // failure: both spellings identify the same local directory.
            assert!(
                matches!(root.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_)))
            );
            assert!(
                matches!(ordinary_root.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
            );
        }
        for (root, page) in [(&root, &page), (&ordinary_root, &ordinary_page)] {
            for href in ["/reference/ref.html", "../reference/ref.html"] {
                assert_eq!(local_resource(root, page, href).unwrap(), reference);
            }
        }
        // Use *existing* outside files so that a missing file cannot make a
        // broken escape guard appear to pass; the outcome must be Unsupported.
        let outside = temp.join("outside.html");
        std::fs::write(&outside, "").unwrap();
        let adjacent = temp.join("root-sibling").join("ref.html");
        std::fs::create_dir_all(adjacent.parent().unwrap()).unwrap();
        std::fs::write(&adjacent, "").unwrap();
        for href in [
            "../../outside.html",
            "/../outside.html",
            "/%2e%2e/outside.html",
            "../../root-sibling/ref.html",
            "/../root-sibling/ref.html",
            "https://example.invalid/out.html",
            "//example.invalid/out.html",
            "/reference/ref.html?x=1",
        ] {
            assert!(
                matches!(
                    local_resource(&root, &page, href),
                    Err(RenderError::Unsupported(_))
                ),
                "{href}"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("escape.html")).unwrap();
            assert!(matches!(
                local_resource(&root, &page, "/escape.html"),
                Err(RenderError::Unsupported(_))
            ));
        }
        #[cfg(windows)]
        {
            // Windows requires privilege or Developer Mode for a symlink.
            // Where it is available, exercise the canonical escape check too.
            match std::os::windows::fs::symlink_file(&outside, root.join("escape.html")) {
                Ok(()) => assert!(matches!(
                    local_resource(&root, &page, "/escape.html"),
                    Err(RenderError::Unsupported(_))
                )),
                Err(error) if error.raw_os_error() == Some(1314) => {
                    eprintln!("Windows symlink test unavailable: {error}");
                }
                Err(error) => panic!("cannot create WPT symlink fixture: {error}"),
            }
        }
        std::fs::remove_dir_all(&temp).unwrap();
    }
}
