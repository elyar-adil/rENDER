//! Browser-level loading policy for classic scripts.
//!
//! Discovery and JavaScript execution remain in `render-core`; this adapter
//! turns revision-bound script metadata into ordered network requests, validates
//! responses, decodes classic-script bytes as UTF-8, and compiles every source
//! before an embedding queues any of them for execution.

use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::BuildHasher;

use render_core::document::Document;
use render_core::dom::{DomRevision, NodeId};
use render_core::import_map::ImportMap;
use render_core::js::{CompiledScript, JsError, RuntimeLimits};
use render_core::module_graph::{ModuleEntry, ModuleGraph, module_key};
use render_core::page::PreparedPageScript;
use render_core::script::{
    ScriptDiagnostic, ScriptDiscoveryLimits, ScriptScheduling, ScriptSource, discover_scripts,
};
use render_net::{FetchRequest, FetchResponse, FetchResult, Url};

pub const SCRIPT_ACCEPT: &str = "*/*";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptFetch {
    pub module: bool,
    pub owner: NodeId,
    pub source_order: usize,
    pub request: FetchRequest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PlannedSource {
    Inline(String),
    External { result_index: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlannedScript {
    owner: NodeId,
    source_order: usize,
    scheduling: ScriptScheduling,
    source: PlannedSource,
    module: bool,
    rms: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptFetchPlan {
    pub revision: DomRevision,
    /// Document base URL; inline module keys and specifiers resolve against it.
    base_url: Url,
    pub resources: Vec<ScriptFetch>,
    pub discovery_diagnostics: Vec<ScriptDiagnostic>,
    import_map: ImportMap,
    scripts: Vec<PlannedScript>,
}

impl ScriptFetchPlan {
    /// The document's import map, installed on the module graph this plan
    /// builds.
    #[must_use]
    pub const fn import_map(&self) -> &render_core::import_map::ImportMap {
        &self.import_map
    }

    #[must_use]
    pub fn resource_kind(&self, index: usize) -> crate::pipeline::ResourceKind {
        let module = self
            .resources
            .get(index)
            .is_some_and(|resource| resource.module);
        crate::pipeline::ResourceKind::Script { module }
    }

    #[must_use]
    pub fn requests(&self) -> Vec<FetchRequest> {
        self.resources
            .iter()
            .map(|resource| resource.request.clone())
            .collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.scripts.is_empty()
    }

    /// Source bytes already owned by this immutable plan. The native
    /// coordinator uses them when deciding whether compilation can fit in a
    /// small UI turn, even when no network responses are involved.
    #[must_use]
    pub fn inline_source_bytes(&self) -> usize {
        self.scripts.iter().fold(0_usize, |bytes, script| {
            bytes.saturating_add(match &script.source {
                PlannedSource::Inline(source) => source.len(),
                PlannedSource::External { .. } => 0,
            })
        })
    }

    pub fn owners(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.scripts.iter().map(|script| script.owner)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptResourceSeverity {
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptResourceDiagnosticCode {
    StalePlan,
    MissingBatchResult,
    ExtraBatchResult,
    Transport,
    UnexpectedResponseUrl,
    HttpStatus,
    MissingContentType,
    UnsupportedContentType,
    DecodeReplacement,
    Compile,
    Module,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScriptResourceDiagnostic {
    pub owner: Option<NodeId>,
    pub source_order: Option<usize>,
    pub requested_url: Option<Url>,
    pub severity: ScriptResourceSeverity,
    pub code: ScriptResourceDiagnosticCode,
    pub message: String,
    pub compile_error: Option<JsError>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedClassicScript {
    pub owner: NodeId,
    pub source_order: usize,
    pub scheduling: ScriptScheduling,
    pub final_url: Option<Url>,
    pub byte_len: usize,
    pub compiled: CompiledScript,
    /// Key of this script in the batch's module graph; `Some` for
    /// `type="module"` scripts.
    pub module_key: Option<String>,
    /// The linked graph to evaluate, filled in by
    /// [`ScriptBatchPreparation::finish_modules`].
    pub module: Option<ModuleEntry>,
}

impl From<PreparedClassicScript> for PreparedPageScript {
    fn from(script: PreparedClassicScript) -> Self {
        Self {
            owner: script.owner,
            source_order: script.source_order,
            scheduling: script.scheduling,
            compiled: script.compiled,
            module: script.module,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScriptBatchPreparation {
    pub revision: DomRevision,
    pub scripts: Vec<PreparedClassicScript>,
    pub discovery_diagnostics: Vec<ScriptDiagnostic>,
    pub diagnostics: Vec<ScriptResourceDiagnostic>,
    graph: ModuleGraph,
}

impl ScriptBatchPreparation {
    /// Requests for module dependencies the graph has learned about but not
    /// yet asked for. Empty once the graph is closed.
    pub fn pending_module_requests(&mut self) -> Vec<FetchRequest> {
        self.graph
            .take_pending()
            .into_iter()
            .map(|url| FetchRequest::get(url).with_accept(SCRIPT_ACCEPT))
            .collect()
    }

    /// Feed the results of [`Self::pending_module_requests`] back, in order.
    pub fn absorb_module_results(
        &mut self,
        requests: &[FetchRequest],
        results: Vec<FetchResult>,
        limits: &RuntimeLimits,
    ) {
        for (request, result) in requests.iter().zip(results) {
            let outcome = match result {
                Ok(response) if !response.status.is_success() => {
                    Err(format!("HTTP status {}", response.status.as_u16()))
                }
                Ok(response) => Ok((
                    response.final_url,
                    response.body,
                    response.content_type.map(|content| content.media_type),
                )),
                Err(error) => Err(error.to_string()),
            };
            self.graph.complete_bytes(&request.url, outcome, limits);
        }
    }

    /// Close the graph: surface its problems as diagnostics and attach each
    /// module script's linked entry. Call once no requests are pending.
    pub fn finish_modules(&mut self) {
        for message in self.graph.take_diagnostics() {
            self.diagnostics.push(general_diagnostic(
                ScriptResourceDiagnosticCode::Module,
                message,
            ));
        }
        for script in &mut self.scripts {
            if let Some(key) = &script.module_key {
                script.module = self.graph.entry(key);
            }
        }
    }
}

#[must_use]
pub fn plan_classic_scripts(
    document: &Document,
    base_url: &Url,
    limits: ScriptDiscoveryLimits,
) -> ScriptFetchPlan {
    plan_unstarted_classic_scripts(document, base_url, limits, &HashSet::new(), false)
}

/// Plans scripts that have not already started in this page lifecycle.
///
/// Follow-up scans represent DOM-inserted scripts. External classic scripts
/// inserted after parsing default to async even when they omit the attribute.
#[must_use]
pub fn plan_unstarted_classic_scripts<S: BuildHasher>(
    document: &Document,
    base_url: &Url,
    limits: ScriptDiscoveryLimits,
    started: &HashSet<NodeId, S>,
    follow_up_scan: bool,
) -> ScriptFetchPlan {
    let discovery = discover_scripts(document, base_url, limits);
    let mut resources = Vec::new();
    let scripts = discovery
        .scripts
        .into_iter()
        .filter(|script| !started.contains(&script.owner))
        .map(|script| {
            let scheduling =
                if follow_up_scan && matches!(&script.source, ScriptSource::External { .. }) {
                    ScriptScheduling::Async
                } else {
                    script.scheduling
                };
            let source = match script.source {
                ScriptSource::Inline { source } => PlannedSource::Inline(source),
                ScriptSource::External { resolved_url, .. } => {
                    let result_index = resources.len();
                    resources.push(ScriptFetch {
                        module: script.module,
                        owner: script.owner,
                        source_order: script.source_order,
                        request: FetchRequest::get(resolved_url).with_accept(SCRIPT_ACCEPT),
                    });
                    PlannedSource::External { result_index }
                }
            };
            PlannedScript {
                owner: script.owner,
                source_order: script.source_order,
                scheduling,
                source,
                module: script.module,
                rms: script.rms,
            }
        })
        .collect();
    ScriptFetchPlan {
        revision: discovery.revision,
        base_url: base_url.clone(),
        resources,
        discovery_diagnostics: discovery.diagnostics,
        import_map: discovery.import_map,
        scripts,
    }
}

/// Compile a `type="module"` script and register it in the batch's graph. An
/// external module is keyed by its final URL; an inline one by the document
/// URL plus a per-script fragment, and both resolve specifiers against the
/// URL they came from.
fn compile_module_source(
    script: &PlannedScript,
    plan_base: &Url,
    source: &str,
    final_url: Option<Url>,
    byte_len: usize,
    limits: &RuntimeLimits,
    preparation: &mut ScriptBatchPreparation,
) {
    match CompiledScript::compile_module(source, limits) {
        Ok(compiled) => {
            let (key, base) = match &final_url {
                Some(url) => (module_key(url), url.clone()),
                None => (
                    format!(
                        "{}#inline-module-{}",
                        module_key(plan_base),
                        script.source_order
                    ),
                    plan_base.clone(),
                ),
            };
            preparation.graph.add(&key, base, compiled.clone());
            preparation.scripts.push(PreparedClassicScript {
                owner: script.owner,
                source_order: script.source_order,
                scheduling: script.scheduling,
                final_url,
                byte_len,
                compiled,
                module_key: Some(key),
                module: None,
            });
        }
        Err(error) => preparation.diagnostics.push(ScriptResourceDiagnostic {
            owner: Some(script.owner),
            source_order: Some(script.source_order),
            requested_url: final_url,
            severity: ScriptResourceSeverity::Error,
            code: ScriptResourceDiagnosticCode::Compile,
            message: format!("module script compilation failed: {error}"),
            compile_error: Some(error),
        }),
    }
}

#[must_use]
pub fn prepare_script_batch(
    document: &Document,
    plan: &ScriptFetchPlan,
    results: Vec<FetchResult>,
    limits: &RuntimeLimits,
) -> ScriptBatchPreparation {
    prepare_script_sources(document.dom().revision(), plan, results, limits)
}

/// Compile a snapshot without retaining the live document on a worker.
/// The embedding owns navigation cancellation and validates the document at commit.
#[must_use]
pub fn prepare_script_sources(
    current_revision: DomRevision,
    plan: &ScriptFetchPlan,
    results: Vec<FetchResult>,
    limits: &RuntimeLimits,
) -> ScriptBatchPreparation {
    prepare_script_sources_with_resources(
        current_revision,
        plan,
        results,
        limits,
        &crate::pipeline::PreparedResources::default(),
    )
}

/// Validate each response and adopt already compiled sources in document order.
#[must_use]
pub fn prepare_script_sources_with_resources(
    current_revision: DomRevision,
    plan: &ScriptFetchPlan,
    results: Vec<FetchResult>,
    limits: &RuntimeLimits,
    prepared: &crate::pipeline::PreparedResources,
) -> ScriptBatchPreparation {
    let mut graph = ModuleGraph::new();
    graph.set_import_map(plan.import_map.clone());
    let mut preparation = ScriptBatchPreparation {
        revision: plan.revision,
        scripts: Vec::new(),
        discovery_diagnostics: plan.discovery_diagnostics.clone(),
        diagnostics: Vec::new(),
        graph,
    };
    if current_revision != plan.revision {
        // Resource completion and DOM mutation are concurrent from the
        // embedding's perspective.  A script plan remains valid when the
        // document changed while bytes were in flight; queue it against the
        // current revision and let the per-script owner checks decide what is
        // still present.  Rejecting the whole batch strands unrelated page
        // bootstrap scripts after a harmless image or style mutation.
        preparation.revision = current_revision;
    }

    let result_count = results.len();
    let mut responses = results.into_iter().map(Some).collect::<Vec<_>>();
    for script in &plan.scripts {
        match &script.source {
            PlannedSource::Inline(source) => {
                compile_source(
                    script,
                    &plan.base_url,
                    source,
                    None,
                    source.len(),
                    limits,
                    &mut preparation,
                );
            }
            PlannedSource::External { result_index } => {
                let resource = &plan.resources[*result_index];
                let Some(result) = responses.get_mut(*result_index).and_then(Option::take) else {
                    preparation.diagnostics.push(resource_diagnostic(
                        resource,
                        ScriptResourceSeverity::Error,
                        ScriptResourceDiagnosticCode::MissingBatchResult,
                        "ordered script batch did not return a result for this request",
                    ));
                    continue;
                };
                match result {
                    Ok(response) => {
                        apply_response(
                            script,
                            &plan.base_url,
                            resource,
                            response,
                            limits,
                            &mut preparation,
                            prepared,
                        );
                    }
                    Err(error) => preparation.diagnostics.push(resource_diagnostic(
                        resource,
                        ScriptResourceSeverity::Error,
                        ScriptResourceDiagnosticCode::Transport,
                        format!("script transfer failed: {error}"),
                    )),
                }
            }
        }
    }
    if result_count > plan.resources.len() {
        preparation.diagnostics.push(general_diagnostic(
            ScriptResourceDiagnosticCode::ExtraBatchResult,
            format!(
                "ordered script batch returned {} extra result(s)",
                result_count - plan.resources.len()
            ),
        ));
    }
    preparation
}

fn apply_response(
    script: &PlannedScript,
    plan_base: &Url,
    resource: &ScriptFetch,
    response: FetchResponse,
    limits: &RuntimeLimits,
    preparation: &mut ScriptBatchPreparation,
    prepared: &crate::pipeline::PreparedResources,
) {
    if response.requested_url != resource.request.url {
        preparation.diagnostics.push(resource_diagnostic(
            resource,
            ScriptResourceSeverity::Error,
            ScriptResourceDiagnosticCode::UnexpectedResponseUrl,
            format!(
                "batch response was for {}, expected {}",
                response.requested_url, resource.request.url
            ),
        ));
        return;
    }
    if !response.status.is_success() {
        preparation.diagnostics.push(resource_diagnostic(
            resource,
            ScriptResourceSeverity::Error,
            ScriptResourceDiagnosticCode::HttpStatus,
            format!(
                "script server returned HTTP status {}",
                response.status.as_u16()
            ),
        ));
        return;
    }
    // HTML "prepare the script element": a classic script's MIME type is
    // enforced only under strict MIME checking, which the transport opts into
    // with `X-Content-Type-Options: nosniff`. Without it Chrome/Edge execute a
    // script served as `application/json` or `text/plain` (Bing's Rewards
    // widget is served as `application/json` by its CDN).
    match response.content_type.as_ref() {
        Some(content_type) if !is_javascript_mime(&content_type.media_type) => {
            if nosniff(&response) {
                preparation.diagnostics.push(resource_diagnostic(
                    resource,
                    ScriptResourceSeverity::Error,
                    ScriptResourceDiagnosticCode::UnsupportedContentType,
                    format!(
                        "script response has unsupported content type '{}' under nosniff",
                        content_type.media_type
                    ),
                ));
                return;
            }
            preparation.diagnostics.push(resource_diagnostic(
                resource,
                ScriptResourceSeverity::Warning,
                ScriptResourceDiagnosticCode::UnsupportedContentType,
                format!(
                    "script response has non-JavaScript content type '{}'; executing because nosniff is absent",
                    content_type.media_type
                ),
            ));
        }
        None => preparation.diagnostics.push(resource_diagnostic(
            resource,
            ScriptResourceSeverity::Warning,
            ScriptResourceDiagnosticCode::MissingContentType,
            "script response omitted Content-Type; decoding its bytes as UTF-8",
        )),
        Some(_) => {}
    }

    if !script.rms
        && let Some(mut compiled) = prepared.take_script(&response, script.module, limits)
    {
        let key = if script.module {
            let key = module_key(&response.final_url);
            preparation
                .graph
                .add(&key, response.final_url.clone(), compiled.clone());
            Some(key)
        } else {
            compiled.set_source_name(response.final_url.as_str());
            None
        };
        preparation.scripts.push(PreparedClassicScript {
            owner: script.owner,
            source_order: script.source_order,
            scheduling: script.scheduling,
            final_url: Some(response.final_url),
            byte_len: response.body.len(),
            compiled,
            module_key: key,
            module: None,
        });
        return;
    }
    let source = String::from_utf8_lossy(&response.body);
    if matches!(source, Cow::Owned(_)) {
        preparation.diagnostics.push(resource_diagnostic(
            resource,
            ScriptResourceSeverity::Warning,
            ScriptResourceDiagnosticCode::DecodeReplacement,
            "invalid UTF-8 in classic script was replaced with U+FFFD",
        ));
    }
    compile_source(
        script,
        plan_base,
        &source,
        Some(response.final_url),
        response.body.len(),
        limits,
        preparation,
    );
}

/// Wrap one `type="text/rms"` block so Bing's RMS loader has loaded its
/// registered lazy bundles before the block runs.
///
/// The wrapper itself defines no page globals: it appends a fresh classic
/// script element whose text is the original source, which the engine's
/// dynamic-script scan then executes in global scope. If RMS is absent the
/// block still runs immediately, matching the old behavior.
fn rms_bootstrap_source(source: &str) -> String {
    let literal = js_string_literal(source);
    format!(
        "(function(){{var ran=false;function run(){{if(ran)return;ran=true;\
         var script=document.createElement('script');script.type='text/javascript';\
         script.text={literal};(document.head||document.documentElement).appendChild(script);}}\
         if(window.rms&&typeof window.rms.start==='function'&&\
         typeof window.rms.onload==='function'){{\
         window.rms.onload(run);try{{window.rms.start();}}catch(error){{run();}}\
         }}else{{run();}}}})();"
    )
}

fn js_string_literal(source: &str) -> String {
    let mut literal = String::with_capacity(source.len() + 2);
    literal.push('"');
    for character in source.chars() {
        match character {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            '\u{2028}' => literal.push_str("\\u2028"),
            '\u{2029}' => literal.push_str("\\u2029"),
            other => literal.push(other),
        }
    }
    literal.push('"');
    literal
}

fn compile_source(
    script: &PlannedScript,
    plan_base: &Url,
    source: &str,
    final_url: Option<Url>,
    byte_len: usize,
    limits: &RuntimeLimits,
    preparation: &mut ScriptBatchPreparation,
) {
    if script.module {
        compile_module_source(
            script,
            plan_base,
            source,
            final_url,
            byte_len,
            limits,
            preparation,
        );
        return;
    }
    if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
        eprintln!(
            "render-browser script source bytes={} validate={} url={}",
            source.len(),
            source.contains("Incompatible receiver"),
            final_url.as_ref().map_or("inline", |url| url.as_str())
        );
    }
    let source = if script.rms {
        std::borrow::Cow::Owned(rms_bootstrap_source(source))
    } else {
        std::borrow::Cow::Borrowed(source)
    };
    match CompiledScript::compile(&source, limits) {
        Ok(mut compiled) => {
            if let Some(url) = &final_url {
                compiled.set_source_name(url.as_str());
            }
            preparation.scripts.push(PreparedClassicScript {
                owner: script.owner,
                source_order: script.source_order,
                scheduling: script.scheduling,
                final_url,
                byte_len,
                compiled,
                module_key: None,
                module: None,
            });
        }
        Err(error) => preparation.diagnostics.push(ScriptResourceDiagnostic {
            owner: Some(script.owner),
            source_order: Some(script.source_order),
            requested_url: final_url,
            severity: ScriptResourceSeverity::Error,
            code: ScriptResourceDiagnosticCode::Compile,
            message: format!("classic script compilation failed: {error}"),
            compile_error: Some(error),
        }),
    }
}

pub(crate) fn nosniff(response: &FetchResponse) -> bool {
    response.headers.iter().any(|header| {
        header.name.eq_ignore_ascii_case("x-content-type-options")
            && String::from_utf8_lossy(&header.value)
                .trim()
                .eq_ignore_ascii_case("nosniff")
    })
}

pub(crate) fn is_javascript_mime(media_type: &str) -> bool {
    matches!(
        media_type,
        "text/javascript"
            | "application/javascript"
            | "text/ecmascript"
            | "application/ecmascript"
            | "application/x-javascript"
            // A number of production sites still serve generated bootstrap
            // code as text/plain. With no nosniff policy this is accepted by
            // mainstream browsers' compatibility path.
            | "text/plain"
    )
}

fn resource_diagnostic(
    resource: &ScriptFetch,
    severity: ScriptResourceSeverity,
    code: ScriptResourceDiagnosticCode,
    message: impl Into<String>,
) -> ScriptResourceDiagnostic {
    ScriptResourceDiagnostic {
        owner: Some(resource.owner),
        source_order: Some(resource.source_order),
        requested_url: Some(resource.request.url.clone()),
        severity,
        code,
        message: message.into(),
        compile_error: None,
    }
}

fn general_diagnostic(
    code: ScriptResourceDiagnosticCode,
    message: impl Into<String>,
) -> ScriptResourceDiagnostic {
    ScriptResourceDiagnostic {
        owner: None,
        source_order: None,
        requested_url: None,
        severity: ScriptResourceSeverity::Error,
        code,
        message: message.into(),
        compile_error: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    use render_core::document::Document;
    use render_core::js::{JsRuntime, RuntimeLimits};
    use render_core::script::{ScriptDiscoveryLimits, ScriptScheduling};
    use render_net::{BatchOptions, CancelToken, FetchConfig, HttpTransport, Url};

    use super::{
        SCRIPT_ACCEPT, ScriptResourceDiagnosticCode, ScriptResourceSeverity, plan_classic_scripts,
        plan_unstarted_classic_scripts, prepare_script_batch,
    };

    #[test]
    fn planning_preserves_mixed_inline_and_external_source_order() {
        let document = Document::parse(
            "<script>var order = 'I';</script>\
             <script src=one.js></script>\
             <script>order += 'J';</script>\
             <script src=/two.js></script>",
        );
        let base = Url::parse("https://example.test/path/index.html").expect("base URL");

        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());

        assert_eq!(
            plan.resources
                .iter()
                .map(|resource| resource.source_order)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(
            plan.requests()
                .iter()
                .map(|request| request.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://example.test/path/one.js",
                "https://example.test/two.js",
            ]
        );
        assert_eq!(
            plan.resources[0].request.accept.as_deref(),
            Some(SCRIPT_ACCEPT)
        );
    }

    #[test]
    fn planning_and_preparation_preserve_classic_script_scheduling() {
        let (base, server) = serve(3, |_| {
            response("200 OK", Some("text/javascript"), b"var loaded = true;")
        });
        let document = Document::parse(
            "<script src=blocking.js></script>\
             <script defer src=deferred.js></script>\
             <script async src=asynchronous.js></script>",
        );
        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );

        let preparation =
            prepare_script_batch(&document, &plan, results, &RuntimeLimits::default());
        server.join().expect("server thread");

        assert_eq!(
            preparation
                .scripts
                .iter()
                .map(|script| script.scheduling)
                .collect::<Vec<_>>(),
            [
                ScriptScheduling::ParserBlocking,
                ScriptScheduling::Defer,
                ScriptScheduling::Async,
            ]
        );
    }

    #[test]
    fn follow_up_planning_skips_started_scripts_and_defaults_external_scripts_to_async() {
        let document = Document::parse(
            "<script id=initial>var initial = true;</script>\
             <script id=chunk src=chunk.js></script>\
             <script id=inline>var follow_up = true;</script>",
        );
        let base = Url::parse("https://example.test/index.html").expect("base URL");
        let initial = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        let owners = initial.owners().collect::<Vec<_>>();
        let started = HashSet::from([owners[0]]);

        let follow_up = plan_unstarted_classic_scripts(
            &document,
            &base,
            ScriptDiscoveryLimits::default(),
            &started,
            true,
        );

        assert_eq!(follow_up.owners().collect::<Vec<_>>(), owners[1..]);
        assert_eq!(follow_up.scripts.len(), 2);
        assert_eq!(follow_up.scripts[0].scheduling, ScriptScheduling::Async);
        assert_eq!(
            follow_up.scripts[1].scheduling,
            ScriptScheduling::ParserBlocking
        );
    }

    #[test]
    fn ordered_network_batch_decodes_compiles_and_executes_one_realm() {
        let (base, server) = serve(2, |path| match path {
            "/one.js" => response(
                "200 OK",
                Some("text/javascript; charset=shift_jis"),
                b"order += 'E';",
            ),
            "/two.js" => response("200 OK", None, b"order += 'F';"),
            _ => response("404 Not Found", Some("text/javascript"), b""),
        });
        let mut document = Document::parse(
            "<script>var order = 'I';</script>\
             <script src=one.js></script>\
             <script>order += 'J';</script>\
             <script src=two.js></script>",
        );
        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );

        let preparation =
            prepare_script_batch(&document, &plan, results, &RuntimeLimits::default());
        server.join().expect("server thread");

        assert_eq!(
            preparation
                .scripts
                .iter()
                .map(|script| script.source_order)
                .collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        assert!(preparation.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ScriptResourceDiagnosticCode::MissingContentType
                && diagnostic.source_order == Some(3)
        }));
        let mut runtime = JsRuntime::new(document.dom());
        for script in preparation.scripts {
            runtime
                .execute_compiled(document.dom_mut(), &script.compiled)
                .expect("prepared scripts execute");
        }
        let outcome = runtime
            .execute(document.dom_mut(), "order;")
            .expect("shared Realm retains source order");
        assert_eq!(outcome.value.to_js_string(), "IEJF");
    }

    #[test]
    fn module_graph_is_fetched_in_rounds_then_linked_and_executed() {
        let (base, server) = serve(2, |path| match path {
            "/lib/a.js" => response(
                "200 OK",
                Some("text/javascript"),
                b"import { b } from './b.js'; export const a = 'a' + b;",
            ),
            "/lib/b.js" => response("200 OK", Some("text/javascript"), b"export const b = 'b';"),
            _ => response("404 Not Found", Some("text/javascript"), b""),
        });
        let mut document = Document::parse(
            "<script type=module>\
               import { a } from './lib/a.js'; globalThis.out = a + import.meta.url.length;\
             </script>",
        );
        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        assert!(
            plan.resources.is_empty(),
            "an inline module needs no first-round fetch"
        );
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let limits = RuntimeLimits::default();
        let mut preparation = prepare_script_batch(&document, &plan, Vec::new(), &limits);
        let mut rounds = 0;
        loop {
            let requests = preparation.pending_module_requests();
            if requests.is_empty() {
                break;
            }
            rounds += 1;
            let results = transport.fetch_batch(
                requests.clone(),
                &BatchOptions::default(),
                &CancelToken::default(),
            );
            preparation.absorb_module_results(&requests, results, &limits);
        }
        preparation.finish_modules();
        server.join().expect("server thread");

        assert_eq!(
            rounds, 2,
            "a.js is learned first, b.js only after a.js arrives"
        );
        assert!(
            preparation.diagnostics.is_empty(),
            "{:?}",
            preparation.diagnostics
        );
        let entry = preparation.scripts[0].module.clone().expect("linked entry");
        assert_eq!(entry.units.len(), 3);
        let mut runtime = JsRuntime::new(document.dom());
        for unit in &entry.units {
            runtime
                .declare_module(&unit.key, &unit.compiled, unit.resolutions.clone())
                .expect("declares");
        }
        runtime
            .evaluate_module(document.dom_mut(), &entry.key)
            .expect("module graph runs");
        let out = runtime
            .execute(document.dom_mut(), "out;")
            .expect("reads result")
            .value
            .to_js_string();
        assert!(out.to_lossy().starts_with("ab"), "{out}");
    }

    #[test]
    fn the_rms_wrapper_compiles_and_escapes_the_original_source() {
        let source = "var quote = \"x\"; var slash = '\\\\'; if (a < b) { quote += '\n'; }";
        let wrapped = super::rms_bootstrap_source(source);
        assert!(wrapped.contains("window.rms.onload"));
        assert!(wrapped.contains("document.createElement('script')"));
        render_core::js::CompiledScript::compile(&wrapped, &RuntimeLimits::default())
            .expect("the RMS wrapper is valid JavaScript");
    }

    #[test]
    fn import_map_resolves_bare_module_specifiers_in_the_browser_pipeline() {
        let (base, server) = serve(1, |path| match path {
            "/lib/a.js" => response(
                "200 OK",
                Some("text/javascript"),
                b"export const a = 'mapped';",
            ),
            _ => response("404 Not Found", Some("text/javascript"), b""),
        });
        let mut document = Document::parse(
            r#"<script type="importmap">
                 {"imports": {"lib": "./lib/a.js"}}
               </script>
               <script type="module">
                 import { a } from 'lib';
                 globalThis.out = a;
               </script>"#,
        );
        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        assert!(
            plan.resources.is_empty(),
            "an inline module needs no first-round fetch"
        );
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let limits = RuntimeLimits::default();
        let mut preparation = prepare_script_batch(&document, &plan, Vec::new(), &limits);
        let requests = preparation.pending_module_requests();
        assert_eq!(
            requests.len(),
            1,
            "the bare specifier resolves to one module"
        );
        assert_eq!(
            requests[0].url.as_str(),
            base.join("/lib/a.js").expect("resolved").as_str()
        );
        let results = transport.fetch_batch(
            requests.clone(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        preparation.absorb_module_results(&requests, results, &limits);
        preparation.finish_modules();
        server.join().expect("server thread");
        assert!(
            preparation.diagnostics.is_empty(),
            "{:?}",
            preparation.diagnostics
        );
        let entry = preparation.scripts[0].module.clone().expect("linked entry");
        let mut runtime = JsRuntime::new(document.dom());
        for unit in &entry.units {
            runtime
                .declare_module(&unit.key, &unit.compiled, unit.resolutions.clone())
                .expect("declares");
        }
        runtime
            .evaluate_module(document.dom_mut(), &entry.key)
            .expect("module graph runs");
        let out = runtime
            .execute(document.dom_mut(), "out;")
            .expect("reads result")
            .value
            .to_js_string();
        assert_eq!(out.to_lossy(), "mapped");
    }

    #[test]
    fn failed_module_dependency_is_diagnosed_and_does_not_hang_the_loop() {
        let (base, server) = serve(1, |_| {
            response("404 Not Found", Some("text/javascript"), b"")
        });
        let document = Document::parse("<script type=module>import './gone.js';</script>");
        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let limits = RuntimeLimits::default();
        let mut preparation = prepare_script_batch(&document, &plan, Vec::new(), &limits);
        let requests = preparation.pending_module_requests();
        let results = transport.fetch_batch(
            requests.clone(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        preparation.absorb_module_results(&requests, results, &limits);
        assert_eq!(preparation.pending_module_requests(), []);
        preparation.finish_modules();
        server.join().expect("server thread");
        assert!(
            preparation
                .diagnostics
                .iter()
                .any(
                    |diagnostic| diagnostic.code == ScriptResourceDiagnosticCode::Module
                        && diagnostic.message.contains("404")
                ),
            "{:?}",
            preparation.diagnostics
        );
    }

    #[test]
    fn stale_plan_is_rebased_before_compilation() {
        let mut document = Document::parse("<script src=old.js></script>");
        let base = Url::parse("https://example.test/index.html").expect("base URL");
        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        document
            .dom_mut()
            .set_attribute(plan.resources[0].owner, "src", "new.js")
            .expect("retarget script");

        let preparation =
            prepare_script_batch(&document, &plan, Vec::new(), &RuntimeLimits::default());

        assert_eq!(preparation.scripts, []);
        assert_eq!(preparation.revision, document.dom().revision());
        assert_eq!(preparation.diagnostics.len(), 1);
        assert_eq!(
            preparation.diagnostics[0].code,
            ScriptResourceDiagnosticCode::MissingBatchResult
        );
    }

    fn serve(
        request_count: usize,
        handler: impl Fn(&str) -> Vec<u8> + Send + 'static,
    ) -> (Url, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let handle = thread::spawn(move || {
            for _ in 0..request_count {
                let (mut stream, _) = listener.accept().expect("accept request");
                let path = request_path(&mut stream);
                stream.write_all(&handler(&path)).expect("write response");
            }
        });
        (
            Url::parse(&format!("http://{address}/index.html")).expect("server URL"),
            handle,
        )
    }

    fn request_path(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let mut bytes = [0_u8; 4_096];
        let count = stream.read(&mut bytes).expect("read request");
        let request = String::from_utf8_lossy(&bytes[..count]);
        request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_owned()
    }

    fn response(status: &str, content_type: Option<&str>, body: &[u8]) -> Vec<u8> {
        let content_type = content_type
            .map(|value| format!("Content-Type: {value}\r\n"))
            .unwrap_or_default();
        let mut response = format!(
            "HTTP/1.1 {status}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    fn response_with_headers(
        status: &str,
        content_type: &str,
        extra_headers: &str,
        body: &[u8],
    ) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    #[test]
    fn a_classic_script_runs_with_a_non_javascript_type_unless_nosniff_forbids_it() {
        let (base, server) = serve(2, |path| match path {
            "/json.js" => response_with_headers("200 OK", "application/json", "", b"order += 'J';"),
            "/json-nosniff.js" => response_with_headers(
                "200 OK",
                "application/json",
                "X-Content-Type-Options: nosniff\r\n",
                b"order += 'N';",
            ),
            _ => response("404 Not Found", Some("text/javascript"), b""),
        });
        let mut document = Document::parse(
            "<script>var order = '';</script>\
             <script src=json.js></script>\
             <script src=json-nosniff.js></script>",
        );
        let plan = plan_classic_scripts(&document, &base, ScriptDiscoveryLimits::default());
        let transport = HttpTransport::new(FetchConfig {
            timeout: Duration::from_secs(2),
            ..FetchConfig::default()
        });
        let results = transport.fetch_batch(
            plan.requests(),
            &BatchOptions::default(),
            &CancelToken::default(),
        );
        let preparation =
            prepare_script_batch(&document, &plan, results, &RuntimeLimits::default());
        server.join().expect("server thread");

        assert!(
            preparation.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == ScriptResourceDiagnosticCode::UnsupportedContentType
                    && diagnostic.severity == ScriptResourceSeverity::Error
                    && diagnostic.source_order == Some(2)
            }),
            "{:?}",
            preparation.diagnostics
        );
        let mut runtime = JsRuntime::new(document.dom());
        for script in preparation.scripts {
            runtime
                .execute_compiled(document.dom_mut(), &script.compiled)
                .expect("prepared scripts execute");
        }
        let outcome = runtime
            .execute(document.dom_mut(), "order;")
            .expect("reads order");
        assert_eq!(outcome.value.to_js_string(), "J");
    }
}
