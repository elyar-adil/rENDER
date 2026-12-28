//! Revision-bound discovery and preparation metadata for HTML script elements.
//!
//! This module performs no network I/O and executes no JavaScript. It turns a
//! parsed document into an ordered, bounded plan that browser coordinators can
//! fetch and execute without reparsing HTML or silently ignoring unsupported
//! script semantics.

use url::Url;

use crate::document::Document;
use crate::dom::{Dom, DomRevision, ElementData, NodeId, NodeKind};
use crate::import_map::ImportMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptDiscoveryLimits {
    pub max_visited_nodes: usize,
    pub max_script_elements: usize,
    pub max_inline_script_bytes: usize,
    pub max_external_url_bytes: usize,
}

impl Default for ScriptDiscoveryLimits {
    fn default() -> Self {
        Self {
            max_visited_nodes: 1_000_000,
            max_script_elements: 4_096,
            max_inline_script_bytes: 16 * 1_024 * 1_024,
            max_external_url_bytes: 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptScheduling {
    ParserBlocking,
    Defer,
    Async,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptSource {
    Inline { source: String },
    External { src: String, resolved_url: Url },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassicScript {
    pub owner: NodeId,
    pub source_order: usize,
    pub scheduling: ScriptScheduling,
    pub source: ScriptSource,
    /// `type="module"`: parsed as a module and linked through a module graph.
    pub module: bool,
    /// `type="text/rms"`: a Bing RMS deferred block. The browser wraps it so
    /// the RMS bundle loader runs before the block executes.
    pub rms: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptDiagnosticCode {
    NodeLimit,
    ScriptElementLimit,
    InlineBytesLimit,
    ExternalUrlBytesLimit,
    EmptyExternalSource,
    UnresolvedExternalSource,
    InvalidImportMap,
    UnsupportedType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptDiagnostic {
    pub owner: Option<NodeId>,
    pub source_order: Option<usize>,
    pub code: ScriptDiagnosticCode,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptDiscovery {
    pub revision: DomRevision,
    pub scripts: Vec<ClassicScript>,
    /// The first valid `<script type="importmap">` in document order.
    pub import_map: ImportMap,
    pub diagnostics: Vec<ScriptDiagnostic>,
}

/// Discover executable scripts in DOM tree order.
///
/// Inline, external, and module scripts are represented uniformly. Module
/// scripts use deferred scheduling and execute in the page realm; import-map
/// semantics remain an explicit diagnostic until resolution maps are added.
#[must_use]
pub fn discover_scripts(
    document: &Document,
    base_url: &Url,
    limits: ScriptDiscoveryLimits,
) -> ScriptDiscovery {
    discover_dom_scripts(document.dom(), base_url, limits)
}

/// Classify a parser-inserted external script using the normal discovery rules.
#[must_use]
pub fn streaming_script(
    dom: &Dom,
    owner: NodeId,
    element: &ElementData,
    base: &Url,
) -> Option<ClassicScript> {
    attribute(element, "src")?;
    let mut state = DiscoveryState::new(dom.revision());
    state.inspect_script(dom, owner, element, base, ScriptDiscoveryLimits::default());
    state.scripts.pop()
}

fn discover_dom_scripts(
    dom: &Dom,
    base_url: &Url,
    limits: ScriptDiscoveryLimits,
) -> ScriptDiscovery {
    let mut state = DiscoveryState::new(dom.revision());
    let mut stack = vec![dom.document()];
    let mut visited = 0_usize;

    while let Some(node_id) = stack.pop() {
        if visited >= limits.max_visited_nodes {
            state.diagnostics.push(ScriptDiagnostic {
                owner: None,
                source_order: None,
                code: ScriptDiagnosticCode::NodeLimit,
                message: format!(
                    "script discovery stopped after visiting {} DOM nodes",
                    limits.max_visited_nodes
                ),
            });
            break;
        }
        visited = visited.saturating_add(1);
        let Some(node) = dom.node(node_id) else {
            continue;
        };
        if let NodeKind::Element(element) = node.kind()
            && element.local_name == "script"
            && !dom.script_already_started(node_id)
        {
            state.inspect_script(dom, node_id, element, base_url, limits);
        }
        if !matches!(node.kind(), NodeKind::Element(element) if element.local_name == "template") {
            stack.extend(node.children().iter().rev().copied());
        }
    }
    state.finish()
}

struct DiscoveryState {
    revision: DomRevision,
    scripts: Vec<ClassicScript>,
    import_map: ImportMap,
    saw_import_map: bool,
    diagnostics: Vec<ScriptDiagnostic>,
    source_order: usize,
    inline_bytes: usize,
    external_url_bytes: usize,
    limit_reported: bool,
}

impl DiscoveryState {
    fn new(revision: DomRevision) -> Self {
        Self {
            revision,
            scripts: Vec::new(),
            import_map: ImportMap::default(),
            saw_import_map: false,
            diagnostics: Vec::new(),
            source_order: 0,
            inline_bytes: 0,
            external_url_bytes: 0,
            limit_reported: false,
        }
    }

    fn inspect_script(
        &mut self,
        dom: &Dom,
        owner: NodeId,
        element: &ElementData,
        base_url: &Url,
        limits: ScriptDiscoveryLimits,
    ) {
        let source_order = self.source_order;
        self.source_order = self.source_order.saturating_add(1);
        if !self.accept_element(owner, source_order, limits.max_script_elements) {
            return;
        }
        if attribute(element, "type")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("importmap"))
        {
            if self.saw_import_map {
                return;
            }
            self.saw_import_map = true;
            let source = descendant_text(dom, owner);
            match ImportMap::parse(&source, base_url) {
                Ok(import_map) => self.import_map = import_map,
                Err(message) => self.diagnose(
                    owner,
                    source_order,
                    ScriptDiagnosticCode::InvalidImportMap,
                    message,
                ),
            }
            return;
        }
        let Some(scheduling) = self.classify_script(owner, source_order, element) else {
            return;
        };
        let Some(source) = self.resolve_source(dom, owner, source_order, element, base_url, limits)
        else {
            return;
        };
        let script_type = attribute(element, "type").map_or("", str::trim);
        let module = script_type.eq_ignore_ascii_case("module");
        let rms = script_type.eq_ignore_ascii_case("text/rms");
        self.scripts.push(ClassicScript {
            owner,
            source_order,
            scheduling,
            source,
            module,
            rms,
        });
    }

    fn accept_element(&mut self, owner: NodeId, source_order: usize, limit: usize) -> bool {
        if source_order < limit {
            return true;
        }
        if !self.limit_reported {
            self.diagnose(
                owner,
                source_order,
                ScriptDiagnosticCode::ScriptElementLimit,
                format!("script element limit of {limit} was reached"),
            );
            self.limit_reported = true;
        }
        false
    }

    fn classify_script(
        &mut self,
        owner: NodeId,
        source_order: usize,
        element: &ElementData,
    ) -> Option<ScriptScheduling> {
        let script_type = attribute(element, "type").map_or("", str::trim);
        let unsupported = if !script_type.eq_ignore_ascii_case("module")
            && !is_classic_javascript_type(script_type)
        {
            Some((
                ScriptDiagnosticCode::UnsupportedType,
                format!(
                    "script type {script_type:?} is not a supported classic JavaScript MIME type"
                ),
            ))
        } else {
            None
        };
        if let Some((code, message)) = unsupported {
            self.diagnose(owner, source_order, code, message);
            None
        } else {
            // Module scripts are deferred by definition. The JavaScript
            // runtime accepts their import/export grammar as a single realm
            // script; static imports are handled by the parser's module
            // recovery path and dynamic import is provided by the realm.
            let is_module = script_type.eq_ignore_ascii_case("module");
            // Bing's `text/rms` blocks are ordinary JavaScript placed in the
            // deferred RMS container (`#aRmsDefer`); the custom MIME type is a
            // marker for Bing's loader, not a different language. Treat them
            // as deferred classic scripts so their widget bootstrap runs after
            // the rest of the document has parsed.
            let is_rms = script_type.eq_ignore_ascii_case("text/rms");
            Some(if is_module || is_rms {
                ScriptScheduling::Defer
            } else if has_attribute(element, "nomodule") {
                // A module-capable browser must not execute the legacy
                // fallback. `nomodule` is a presence attribute.
                return None;
            } else if has_attribute(element, "src") && has_attribute(element, "async") {
                ScriptScheduling::Async
            } else if has_attribute(element, "src") && has_attribute(element, "defer") {
                ScriptScheduling::Defer
            } else {
                ScriptScheduling::ParserBlocking
            })
        }
    }

    fn resolve_source(
        &mut self,
        dom: &Dom,
        owner: NodeId,
        source_order: usize,
        element: &ElementData,
        base_url: &Url,
        limits: ScriptDiscoveryLimits,
    ) -> Option<ScriptSource> {
        match attribute(element, "src") {
            Some(src) => self.resolve_external_source(owner, source_order, src, base_url, limits),
            None => self.resolve_inline_source(dom, owner, source_order, limits),
        }
    }

    fn resolve_external_source(
        &mut self,
        owner: NodeId,
        source_order: usize,
        src: &str,
        base_url: &Url,
        limits: ScriptDiscoveryLimits,
    ) -> Option<ScriptSource> {
        let src = src.trim();
        if src.is_empty() {
            self.diagnose(
                owner,
                source_order,
                ScriptDiagnosticCode::EmptyExternalSource,
                "external script has an empty src attribute",
            );
            return None;
        }
        if self
            .external_url_bytes
            .checked_add(src.len())
            .is_none_or(|total| total > limits.max_external_url_bytes)
        {
            self.diagnose(
                owner,
                source_order,
                ScriptDiagnosticCode::ExternalUrlBytesLimit,
                format!(
                    "external script URL bytes exceed the {} byte discovery limit",
                    limits.max_external_url_bytes
                ),
            );
            return None;
        }
        let resolved_url = base_url.join(src).map_err(|_| ()).ok().or_else(|| {
            self.diagnose(
                owner,
                source_order,
                ScriptDiagnosticCode::UnresolvedExternalSource,
                format!("external script URL {src:?} could not be resolved"),
            );
            None
        })?;
        self.external_url_bytes = self.external_url_bytes.saturating_add(src.len());
        Some(ScriptSource::External {
            src: src.to_owned(),
            resolved_url,
        })
    }

    fn resolve_inline_source(
        &mut self,
        dom: &Dom,
        owner: NodeId,
        source_order: usize,
        limits: ScriptDiscoveryLimits,
    ) -> Option<ScriptSource> {
        let source = descendant_text(dom, owner);
        if self
            .inline_bytes
            .checked_add(source.len())
            .is_none_or(|total| total > limits.max_inline_script_bytes)
        {
            self.diagnose(
                owner,
                source_order,
                ScriptDiagnosticCode::InlineBytesLimit,
                format!(
                    "inline script bytes exceed the {} byte discovery limit",
                    limits.max_inline_script_bytes
                ),
            );
            return None;
        }
        self.inline_bytes = self.inline_bytes.saturating_add(source.len());
        Some(ScriptSource::Inline { source })
    }

    fn diagnose(
        &mut self,
        owner: NodeId,
        source_order: usize,
        code: ScriptDiagnosticCode,
        message: impl Into<String>,
    ) {
        self.diagnostics.push(ScriptDiagnostic {
            owner: Some(owner),
            source_order: Some(source_order),
            code,
            message: message.into(),
        });
    }

    fn finish(self) -> ScriptDiscovery {
        ScriptDiscovery {
            revision: self.revision,
            scripts: self.scripts,
            import_map: self.import_map,
            diagnostics: self.diagnostics,
        }
    }
}

fn attribute<'a>(element: &'a ElementData, name: &str) -> Option<&'a str> {
    element
        .attributes
        .iter()
        .find(|attribute| attribute.namespace.is_none() && attribute.local_name == name)
        .map(|attribute| attribute.value.as_str())
}

fn has_attribute(element: &ElementData, name: &str) -> bool {
    attribute(element, name).is_some()
}

fn is_classic_javascript_type(value: &str) -> bool {
    value.is_empty()
        || [
            "application/ecmascript",
            "application/javascript",
            "application/x-ecmascript",
            "application/x-javascript",
            "text/ecmascript",
            "text/javascript",
            "text/javascript1.0",
            "text/javascript1.1",
            "text/javascript1.2",
            "text/javascript1.3",
            "text/javascript1.4",
            "text/javascript1.5",
            "text/jscript",
            "text/livescript",
            "text/rms",
            "text/x-ecmascript",
            "text/x-javascript",
        ]
        .iter()
        .any(|mime| value.eq_ignore_ascii_case(mime))
}

fn descendant_text(dom: &Dom, root: NodeId) -> String {
    let mut output = String::new();
    let mut stack = dom
        .node(root)
        .map(|node| node.children().iter().rev().copied().collect::<Vec<_>>())
        .unwrap_or_default();
    while let Some(node_id) = stack.pop() {
        let Some(node) = dom.node(node_id) else {
            continue;
        };
        if let NodeKind::Text(text) = node.kind() {
            output.push_str(text);
        }
        stack.extend(node.children().iter().rev().copied());
    }
    output
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{
        ScriptDiagnosticCode, ScriptDiscoveryLimits, ScriptScheduling, ScriptSource,
        discover_scripts,
    };
    use crate::document::Document;

    fn base_url() -> Url {
        Url::parse("https://example.test/path/page.html").expect("test URL")
    }

    #[test]
    fn dom_parser_scripts_stay_inert_across_adoption_cloning_and_import() {
        let mut document = Document::parse("<!doctype html><body><main></main>");
        let mut js = render_js::JsRuntime::with_url(document.dom(), &base_url());
        let output = js
            .execute(
                document.dom_mut(),
                r#"
            var d = new DOMParser().parseFromString(
                '<section><script>window.unwanted = 1;</script>' +
                '<script src="unwanted.js"></script>' +
                '<script type="module">window.unwanted = 2;</script></section>',
                'text/html');
            var section = d.body.firstChild;
            document.body.appendChild(document.importNode(section, true));
            document.body.appendChild(section.cloneNode(true));
            document.body.appendChild(document.adoptNode(section));
            document.querySelector('main').innerHTML = '<script>window.unwanted = 3;</script>';
            var active = document.createElement('script');
            active.textContent = 'window.wanted = true;';
            document.body.appendChild(active);
            [document.querySelectorAll('script').length, typeof window.unwanted].join()
        "#,
            )
            .expect("adopt parsed markup");
        assert_eq!(output.value.to_js_string().to_lossy(), "11,undefined");
        let discovery = discover_scripts(&document, &base_url(), ScriptDiscoveryLimits::default());
        assert_eq!(discovery.diagnostics, [] as [super::ScriptDiagnostic; 0]);
        assert_eq!(discovery.scripts.len(), 1);
        assert!(matches!(
            &discovery.scripts[0].source,
            ScriptSource::Inline { source } if source == "window.wanted = true;"
        ));
    }

    #[test]
    fn dom_parser_template_contents_become_active_when_instantiated() {
        let mut document = Document::parse("<!doctype html><body>");
        let mut js = render_js::JsRuntime::with_url(document.dom(), &base_url());
        js.execute(
            document.dom_mut(),
            r"
            var d = new DOMParser().parseFromString(
                '<template><script>window.wanted = true;</script></template>', 'text/html');
            var template = d.querySelector('template');
            document.body.appendChild(template.content.cloneNode(true));
        ",
        )
        .expect("instantiate template");
        let discovery = discover_scripts(&document, &base_url(), ScriptDiscoveryLimits::default());
        assert_eq!(discovery.scripts.len(), 1);
        assert!(matches!(
            &discovery.scripts[0].source,
            ScriptSource::Inline { source } if source == "window.wanted = true;"
        ));
    }

    #[test]
    fn discovers_inline_and_external_classic_scripts_in_dom_order() {
        let document = Document::parse(
            "<!doctype html><script>var first = 1;</script>\
             <template><script>var hidden = 1;</script></template>\
             <script src='../app.js'></script><script type='text/javascript'>var third = 3;</script>",
        );
        let discovery = discover_scripts(&document, &base_url(), ScriptDiscoveryLimits::default());

        assert_eq!(discovery.revision, document.dom().revision());
        assert_eq!(discovery.scripts.len(), 3);
        assert_eq!(discovery.scripts[0].source_order, 0);
        assert_eq!(discovery.scripts[1].source_order, 1);
        assert_eq!(discovery.scripts[2].source_order, 2);
        assert!(
            discovery
                .scripts
                .iter()
                .all(|script| script.scheduling == ScriptScheduling::ParserBlocking)
        );
        assert!(matches!(
            &discovery.scripts[0].source,
            ScriptSource::Inline { source } if source == "var first = 1;"
        ));
        assert!(matches!(
            &discovery.scripts[1].source,
            ScriptSource::External { resolved_url, .. }
                if resolved_url.as_str() == "https://example.test/app.js"
        ));
        assert_eq!(discovery.diagnostics, []);
    }

    #[test]
    fn discovers_async_and_defer_while_rejecting_unsupported_types() {
        let document = Document::parse(
            "<script type=module src=m.js></script>\
             <script async src=a.js></script>\
             <script defer src=d.js></script>\
             <script nomodule src=legacy.js></script>\
             <script async>var inline_async = true;</script>\
             <script defer>var inline_defer = true;</script>\
             <script type=application/json>{}</script>",
        );
        let discovery = discover_scripts(&document, &base_url(), ScriptDiscoveryLimits::default());
        let codes = discovery
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();

        assert_eq!(
            discovery
                .scripts
                .iter()
                .map(|script| script.scheduling)
                .collect::<Vec<_>>(),
            [
                ScriptScheduling::Defer,
                ScriptScheduling::Async,
                ScriptScheduling::Defer,
                ScriptScheduling::ParserBlocking,
                ScriptScheduling::ParserBlocking,
            ]
        );
        assert_eq!(codes, [ScriptDiagnosticCode::UnsupportedType,]);
    }

    #[test]
    fn bing_text_rms_blocks_are_deferred_classic_javascript() {
        let document = Document::parse(
            "<script type=text/rms>var widget = 1;</script>             <script type=text/rms src=widget.js></script>",
        );
        let discovery = discover_scripts(&document, &base_url(), ScriptDiscoveryLimits::default());
        assert!(
            discovery.diagnostics.is_empty(),
            "{:?}",
            discovery.diagnostics
        );
        assert_eq!(discovery.scripts.len(), 2);
        assert!(
            discovery
                .scripts
                .iter()
                .all(|script| script.scheduling == ScriptScheduling::Defer)
        );
        assert!(discovery.scripts.iter().all(|script| script.rms));
        assert!(matches!(
            &discovery.scripts[0].source,
            ScriptSource::Inline { source } if source == "var widget = 1;"
        ));
    }

    #[test]
    fn an_import_map_is_parsed_and_not_executed_as_a_script() {
        let document = Document::parse(
            r#"<script type="importmap">
                 {"imports": {"widgets": "/bundles/widget.js"}}
               </script>
               <script type="module">import "widgets";</script>"#,
        );
        let discovery = discover_scripts(&document, &base_url(), ScriptDiscoveryLimits::default());
        assert!(
            discovery.diagnostics.is_empty(),
            "{:?}",
            discovery.diagnostics
        );
        assert_eq!(discovery.scripts.len(), 1);
        assert!(discovery.scripts[0].module);
        assert_eq!(
            discovery
                .import_map
                .resolve(&base_url(), "widgets")
                .expect("mapped")
                .as_str(),
            "https://example.test/bundles/widget.js"
        );
    }

    #[test]
    fn an_invalid_import_map_is_reported_without_hiding_module_scripts() {
        let document = Document::parse(
            r#"<script type="importmap">{ not json }</script>
               <script type="module">export const ok = 1;</script>"#,
        );
        let discovery = discover_scripts(&document, &base_url(), ScriptDiscoveryLimits::default());
        assert_eq!(discovery.scripts.len(), 1);
        assert_eq!(
            discovery
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
            [ScriptDiagnosticCode::InvalidImportMap]
        );
    }

    #[test]
    fn byte_and_element_limits_stop_retention_without_panicking() {
        let document = Document::parse("<script>12345</script><script>6</script>");
        let discovery = discover_scripts(
            &document,
            &base_url(),
            ScriptDiscoveryLimits {
                max_script_elements: 1,
                max_inline_script_bytes: 4,
                ..ScriptDiscoveryLimits::default()
            },
        );
        let codes = discovery
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();

        assert_eq!(discovery.scripts, []);
        assert_eq!(
            codes,
            [
                ScriptDiagnosticCode::InlineBytesLimit,
                ScriptDiagnosticCode::ScriptElementLimit,
            ]
        );
    }
}
