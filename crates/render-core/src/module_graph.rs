//! Module graph assembly for `<script type="module">` (HTML §8.1.5.3).
//!
//! Like the rest of script handling this performs no network I/O: the
//! embedding asks the graph which URLs it still needs ([`ModuleGraph::take_pending`]),
//! fetches them however it likes, and hands the bytes back through
//! [`ModuleGraph::complete`]. Repeat until nothing is pending, then
//! [`ModuleGraph::entry`] yields the units the page declares and evaluates.
//!
//! Only URL-like specifiers (absolute, `/`, `./`, `../`) resolve. A bare
//! specifier needs an import map, which is not implemented, so it is reported
//! as a diagnostic and left unresolved.

use std::collections::{BTreeMap, BTreeSet};

use url::Url;

use crate::import_map::{ImportMap, ImportMapMiss};
use crate::js::{CompiledScript, JsError, ModuleType, RuntimeLimits};

/// Upper bound on distinct modules one graph will accept.
pub const MAX_GRAPH_MODULES: usize = 2_048;

#[derive(Clone, Debug, PartialEq)]
struct GraphModule {
    compiled: CompiledScript,
    base: Url,
    /// Specifier as written -> key of the module it resolves to.
    resolutions: BTreeMap<String, String>,
}

/// One module ready to be declared in the page's JavaScript realm.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleUnit {
    pub key: String,
    pub compiled: CompiledScript,
    pub resolutions: BTreeMap<String, String>,
}

/// An entry module plus every module reachable from it that the graph holds.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleEntry {
    pub key: String,
    pub units: Vec<ModuleUnit>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModuleGraph {
    modules: BTreeMap<String, GraphModule>,
    requested: BTreeSet<String>,
    /// Distinct requested source types for each current URL fetch. Multiple
    /// interpretations can share the response bytes without sharing bindings.
    pending_types: BTreeMap<String, BTreeSet<ModuleType>>,
    import_map: ImportMap,
    diagnostics: Vec<String>,
    import_attribute_error: Option<JsError>,
}

/// The key a fetched module is stored under: its URL without a fragment.
#[must_use]
pub fn module_key(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    url.to_string()
}

/// The HTML module map distinguishes the requested module type from its URL.
#[must_use]
pub fn typed_module_key(url: &Url, kind: ModuleType) -> String {
    kind.key(&module_key(url))
}

impl ModuleGraph {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Install the document's import map before any dependency is resolved.
    pub fn set_import_map(&mut self, import_map: ImportMap) {
        self.import_map = import_map;
    }

    /// The map currently used for bare specifiers.
    #[must_use]
    pub const fn import_map(&self) -> &ImportMap {
        &self.import_map
    }

    /// Register an already-compiled module. `base` is what its specifiers
    /// resolve against; `key` identifies it in the realm.
    pub fn add(&mut self, key: &str, base: Url, compiled: CompiledScript) {
        let mut fetched = base.clone();
        fetched.set_fragment(None);
        self.requested.insert(module_key(&fetched));
        self.modules.insert(
            key.to_owned(),
            GraphModule {
                compiled,
                base,
                resolutions: BTreeMap::new(),
            },
        );
    }

    /// Register the already scheduled root fetch of a dynamic import.
    pub fn request_root(&mut self, url: &Url, kind: ModuleType) {
        self.requested.insert(typed_module_key(url, kind));
        self.pending_types
            .entry(module_key(url))
            .or_default()
            .insert(kind);
    }

    /// Resolve the specifiers of every module and return the URLs that have
    /// not been requested yet. Each URL is returned once.
    pub fn take_pending(&mut self) -> Vec<Url> {
        let mut pending = Vec::new();
        let keys: Vec<String> = self.modules.keys().cloned().collect();
        for key in keys {
            let requests = self.modules[&key].compiled.module_requests().to_vec();
            let base = self.modules[&key].base.clone();
            for request in requests {
                let request_key = request.key();
                if self.modules[&key].resolutions.contains_key(&request_key) {
                    continue;
                }
                let kind = match ModuleType::from_static_attributes(&request.attributes) {
                    Ok(kind) => kind,
                    Err(error) => {
                        self.diagnostics.push(format!(
                            "module specifier {:?} in {key}: {error}",
                            request.specifier
                        ));
                        self.import_attribute_error.get_or_insert(error);
                        continue;
                    }
                };
                let target = match self.import_map.resolve(&base, &request.specifier) {
                    Ok(target) => target,
                    Err(ImportMapMiss::Blocked) => {
                        self.diagnostics.push(format!(
                            "module specifier {request:?} in {key} is blocked by the import map"
                        ));
                        continue;
                    }
                    Err(ImportMapMiss::Unmapped) => {
                        self.diagnostics.push(format!(
                            "module specifier {request:?} in {key} is not a URL and has no import-map entry"
                        ));
                        continue;
                    }
                };
                let target_key = typed_module_key(&target, kind);
                if let Some(module) = self.modules.get_mut(&key) {
                    module.resolutions.insert(request_key, target_key.clone());
                }
                if self.requested.len() >= MAX_GRAPH_MODULES {
                    self.diagnostics.push(format!(
                        "module graph exceeds {MAX_GRAPH_MODULES} modules; {target_key} was not requested"
                    ));
                } else if self.requested.insert(target_key) {
                    let types = self.pending_types.entry(module_key(&target)).or_default();
                    let first = types.is_empty();
                    types.insert(kind);
                    if first {
                        pending.push(target);
                    }
                }
            }
        }
        pending
    }

    /// Record the outcome of fetching `requested`: the final URL and decoded
    /// source, or a failure description.
    pub fn complete(
        &mut self,
        requested: &Url,
        outcome: Result<(Url, String), String>,
        limits: &RuntimeLimits,
    ) {
        self.complete_bytes(
            requested,
            outcome.map(|(url, source)| (url, source.into_bytes(), None)),
            limits,
        );
    }

    /// Interpret the received bytes as each requested source type. HTML JSON
    /// modules require a JSON MIME type; raw text/bytes are not run as script.
    pub fn complete_bytes(
        &mut self,
        requested: &Url,
        outcome: Result<(Url, Vec<u8>, Option<String>), String>,
        limits: &RuntimeLimits,
    ) {
        let url_key = module_key(requested);
        let kinds = self
            .pending_types
            .remove(&url_key)
            .unwrap_or_else(|| BTreeSet::from([ModuleType::JavaScript]));
        match outcome {
            Ok((final_url, bytes, mime)) => {
                for kind in kinds {
                    let key = kind.key(&url_key);
                    if kind == ModuleType::Json
                        && !mime.as_deref().is_some_and(|mime| {
                            matches!(mime, "application/json" | "text/json")
                                || mime.ends_with("+json")
                        })
                    {
                        self.diagnostics
                            .push(format!("JSON module {requested} requires a JSON MIME type"));
                        continue;
                    }
                    match CompiledScript::compile_module_bytes(&bytes, kind, limits) {
                        Ok(mut compiled) => {
                            compiled.set_source_name(final_url.as_str());
                            self.modules.insert(
                                key,
                                GraphModule {
                                    compiled,
                                    base: final_url.clone(),
                                    resolutions: BTreeMap::new(),
                                },
                            );
                        }
                        Err(error) => self.diagnostics.push(format!(
                            "module {requested} ({kind:?}) failed to compile: {error}"
                        )),
                    }
                }
            }
            Err(message) => self
                .diagnostics
                .push(format!("module {requested} failed to load: {message}")),
        }
    }

    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.modules.contains_key(key)
    }

    /// Drain the problems found so far.
    pub fn take_diagnostics(&mut self) -> Vec<String> {
        std::mem::take(&mut self.diagnostics)
    }

    /// The first typed import-attribute failure encountered during graph loading.
    #[must_use]
    pub fn take_import_attribute_error(&mut self) -> Option<JsError> {
        self.import_attribute_error.take()
    }

    /// The entry module and everything reachable from it.
    #[must_use]
    pub fn entry(&self, key: &str) -> Option<ModuleEntry> {
        self.modules.get(key)?;
        let mut units = Vec::new();
        let mut seen = BTreeSet::new();
        let mut stack = vec![key.to_owned()];
        while let Some(current) = stack.pop() {
            if !seen.insert(current.clone()) {
                continue;
            }
            let Some(module) = self.modules.get(&current) else {
                continue;
            };
            stack.extend(module.resolutions.values().cloned());
            units.push(ModuleUnit {
                key: current,
                compiled: module.compiled.clone(),
                resolutions: module.resolutions.clone(),
            });
        }
        Some(ModuleEntry {
            key: key.to_owned(),
            units,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(source: &str) -> CompiledScript {
        CompiledScript::compile_module(source, &RuntimeLimits::default()).expect("compiles")
    }

    fn url(text: &str) -> Url {
        Url::parse(text).expect("url")
    }

    #[test]
    fn static_attribute_errors_retain_their_typed_failure_without_a_fetch() {
        for (source, kind) in [
            (
                "import './data' with { extra: 'key' };",
                crate::js::JsErrorKind::Syntax,
            ),
            (
                "import './data' with { type: 'unknown' };",
                crate::js::JsErrorKind::Type,
            ),
        ] {
            let mut graph = ModuleGraph::new();
            graph.add("entry", url("https://example.test/entry"), compile(source));
            assert_eq!(graph.take_pending(), [] as [Url; 0]);
            assert_eq!(
                graph
                    .take_import_attribute_error()
                    .expect("typed failure")
                    .kind(),
                kind
            );
            assert_eq!(graph.take_diagnostics().len(), 1);
        }
    }

    #[test]
    fn pending_urls_follow_relative_specifiers_and_are_requested_once() {
        let mut graph = ModuleGraph::new();
        graph.add(
            "https://a.test/app/main.html#module-0",
            url("https://a.test/app/main.html"),
            compile(
                "import './x.js'; import '../y.js'; import './x.js'; import 'https://b.test/z.js';",
            ),
        );
        let pending = graph.take_pending();
        assert_eq!(
            pending.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://a.test/app/x.js",
                "https://a.test/y.js",
                "https://b.test/z.js"
            ]
        );
        assert!(graph.take_pending().is_empty(), "nothing is re-requested");
    }

    #[test]
    fn completed_modules_contribute_their_own_requests() {
        let mut graph = ModuleGraph::new();
        graph.add("main", url("https://a.test/"), compile("import './x.js';"));
        let pending = graph.take_pending();
        graph.complete(
            &pending[0],
            Ok((
                pending[0].clone(),
                "import './deep/y.js'; export const x = 1;".to_owned(),
            )),
            &RuntimeLimits::default(),
        );
        let next = graph.take_pending();
        assert_eq!(next[0].as_str(), "https://a.test/deep/y.js");
    }

    #[test]
    fn redirected_modules_resolve_relative_to_the_final_url() {
        let mut graph = ModuleGraph::new();
        graph.add("main", url("https://a.test/"), compile("import './x.js';"));
        let pending = graph.take_pending();
        graph.complete(
            &pending[0],
            Ok((
                url("https://cdn.test/v2/x.js"),
                "import './y.js';".to_owned(),
            )),
            &RuntimeLimits::default(),
        );
        assert_eq!(graph.take_pending()[0].as_str(), "https://cdn.test/v2/y.js");
    }

    #[test]
    fn bare_specifiers_are_diagnosed_not_fetched() {
        let mut graph = ModuleGraph::new();
        graph.add("main", url("https://a.test/"), compile("import 'react';"));
        assert_eq!(graph.take_pending(), []);
        let diagnostics = graph.take_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].contains("react"));
    }

    #[test]
    fn failures_and_compile_errors_are_diagnosed() {
        let mut graph = ModuleGraph::new();
        graph.add(
            "main",
            url("https://a.test/"),
            compile("import './a.js'; import './b.js';"),
        );
        let pending = graph.take_pending();
        graph.complete(
            &pending[0],
            Err("HTTP 404".to_owned()),
            &RuntimeLimits::default(),
        );
        graph.complete(
            &pending[1],
            Ok((pending[1].clone(), "export const = ;".to_owned())),
            &RuntimeLimits::default(),
        );
        let diagnostics = graph.take_diagnostics();
        assert_eq!(diagnostics.len(), 2);
        assert!(!graph.contains("https://a.test/a.js"));
    }

    #[test]
    fn entry_contains_only_reachable_modules_and_survives_cycles() {
        let mut graph = ModuleGraph::new();
        graph.add("main", url("https://a.test/"), compile("import './x.js';"));
        let pending = graph.take_pending();
        graph.complete(
            &pending[0],
            Ok((pending[0].clone(), "import './main-again.js';".to_owned())),
            &RuntimeLimits::default(),
        );
        let _ = graph.take_pending();
        graph.add("unrelated", url("https://a.test/"), compile(""));
        let entry = graph.entry("main").expect("entry");
        let mut keys: Vec<_> = entry.units.iter().map(|unit| unit.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["https://a.test/x.js", "main"]);
    }
    #[test]
    fn import_map_maps_exact_and_prefix_specifiers_to_fetch_urls() {
        use crate::import_map::ImportMap;

        let map = ImportMap::parse(
            r#"{"imports":{"widgets":"./bundles/widget.js","pkg/":"./vendor/pkg/"}}"#,
            &url("https://a.test/app/"),
        )
        .expect("import map parses");
        let mut graph = ModuleGraph::new();
        graph.set_import_map(map);
        graph.add(
            "https://a.test/app/main.js",
            url("https://a.test/app/main.js"),
            compile("import 'widgets'; import 'pkg/deep/x.js';"),
        );
        assert_eq!(
            graph
                .take_pending()
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            [
                "https://a.test/app/bundles/widget.js",
                "https://a.test/app/vendor/pkg/deep/x.js"
            ]
        );
        assert_eq!(graph.take_diagnostics().len(), 0);
    }
}

#[cfg(test)]
mod typed_module_tests {
    use super::*;

    #[test]
    fn fetched_bytes_can_be_distinct_json_text_and_byte_modules() {
        let url = Url::parse("https://test.invalid/page").unwrap();
        let limits = RuntimeLimits::default();
        let script=CompiledScript::compile_module(
            "import j from './data' with {type:'json'}; import t from './data' with {type:'text'}; import b from './data' with {type:'bytes'};",
            &limits,
        ).unwrap();
        let mut graph = ModuleGraph::new();
        graph.add("main", url, script);
        let pending = graph.take_pending();
        assert_eq!(pending.len(), 1);
        let data_url = &pending[0];
        graph.complete_bytes(
            data_url,
            Ok((
                data_url.clone(),
                b"{\"hello\":5}".to_vec(),
                Some("application/json".to_owned()),
            )),
            &limits,
        );
        assert_eq!(graph.take_pending(), [] as [Url; 0]);
        let entry = graph.entry("main").unwrap();
        assert_eq!(entry.units.len(), 4);
        for kind in [ModuleType::Json, ModuleType::Text, ModuleType::Bytes] {
            assert!(graph.contains(&typed_module_key(data_url, kind)));
        }
        assert_eq!(graph.take_diagnostics(), [] as [String; 0]);
    }

    #[test]
    fn a_json_module_rejects_a_non_json_mime_type() {
        let url = Url::parse("https://test.invalid/data").unwrap();
        let mut graph = ModuleGraph::new();
        graph.request_root(&url, ModuleType::Json);
        graph.complete_bytes(
            &url,
            Ok((
                url.clone(),
                b"{\"x\":5}".to_vec(),
                Some("text/plain".into()),
            )),
            &RuntimeLimits::default(),
        );
        assert!(!graph.contains(&typed_module_key(&url, ModuleType::Json)));
        assert_eq!(graph.take_diagnostics().len(), 1);
    }
}
