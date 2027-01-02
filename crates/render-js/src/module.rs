//! Static module metadata produced by the parser (ECMA-262 §16.2).
//!
//! The module body is lowered to ordinary statements; what cannot be lowered —
//! the import and export tables — lives here, and the runtime's module linker
//! consumes it to build live bindings.

use crate::JsError;

/// A static module request retains its own import-attribute set. The
/// same specifier with different attributes is a distinct request.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModuleRequest {
    pub specifier: String,
    pub attributes: Vec<(String, String)>,
}

impl ModuleRequest {
    #[must_use]
    pub fn new(specifier: String, mut attributes: Vec<(String, String)>) -> Self {
        // ModuleRequestsEqual compares attribute keys/values, not their
        // source order. Sorting once also makes the resolution key canonical.
        attributes.sort();
        Self {
            specifier,
            attributes,
        }
    }

    /// Opaque resolution-table key, distinct even if the same specifier has
    /// several types. Ordinary requests retain their familiar string keys.
    #[must_use]
    pub fn key(&self) -> String {
        if self.attributes.is_empty() {
            if self.specifier.starts_with('\0') {
                return format!("\0s{}", self.specifier);
            }
            return self.specifier.clone();
        }
        let mut key = format!("\0a{}:{}", self.specifier.len(), self.specifier);
        for (name, value) in &self.attributes {
            use std::fmt::Write as _;
            let _ = write!(key, "{}:{}{}:{}", name.len(), name, value.len(), value);
        }
        key
    }
}

/// The source interpretation requested by import attributes. A type is part
/// of the host's module map identity, not a JavaScript source transformation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModuleType {
    JavaScript,
    Json,
    Text,
    Bytes,
}

impl ModuleType {
    /// The supported attribute keys of the browser/file module host.
    #[must_use]
    pub fn supports_attributes(attributes: &[(String, String)]) -> bool {
        attributes.iter().all(|(name, _)| name == "type")
    }

    /// Reject unsupported static request keys before the host loads a module.
    /// ECMA-262 `InnerModuleLoading` uses `SyntaxError`, unlike `EvaluateImportCall`.
    ///
    /// # Errors
    /// Returns a `SyntaxError` for an unsupported key.
    pub fn validate_static_attributes(attributes: &[(String, String)]) -> Result<(), JsError> {
        if !Self::supports_attributes(attributes) {
            return Err(JsError::syntax("unsupported static import attribute", 0));
        }
        Ok(())
    }

    /// Interpret a static module request after its key validation. The value
    /// of a supported key is still interpreted by the host.
    ///
    /// # Errors
    /// Returns the static key or host type error.
    pub fn from_static_attributes(attributes: &[(String, String)]) -> Result<Self, JsError> {
        Self::validate_static_attributes(attributes)?;
        Self::from_attributes(attributes)
    }

    /// Resolve the supported host attribute keys and values.
    ///
    /// # Errors
    /// An unknown key, duplicate key, or unknown type is a `TypeError`.
    pub fn from_attributes(attributes: &[(String, String)]) -> Result<Self, JsError> {
        match attributes {
            [] => Ok(Self::JavaScript),
            [(name, value)] if name == "type" => match value.as_str() {
                "json" => Ok(Self::Json),
                "text" => Ok(Self::Text),
                "bytes" => Ok(Self::Bytes),
                _ => Err(JsError::type_error(format!(
                    "unsupported module type {value:?}"
                ))),
            },
            _ => Err(JsError::type_error("unsupported import attributes")),
        }
    }

    /// A host module-map key for a normalized URL and a source type.
    #[must_use]
    pub fn key(self, url: &str) -> String {
        match self {
            Self::JavaScript => url.to_owned(),
            Self::Json => format!("\0json\0{url}"),
            Self::Text => format!("\0text\0{url}"),
            Self::Bytes => format!("\0bytes\0{url}"),
        }
    }
}

/// What an import or re-export asks of the target module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ImportName {
    /// `import x from` / `export { default as y } from`.
    Named(String),
    /// `import * as ns from` / `export * as ns from`.
    Namespace,
}

/// The phase an import is made in: an ordinary import, a deferred one
/// (`import defer * as ns`), or a source-phase one (`import source x`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImportPhase {
    Evaluation,
    Defer,
    Source,
}

/// One local binding introduced by an `import` declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImportEntry {
    pub(crate) request: String,
    pub(crate) imported: ImportName,
    pub(crate) local: String,
    pub(crate) phase: ImportPhase,
}

/// `export { a as b } from "m"` and `export * as b from "m"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndirectExport {
    pub(crate) exported: String,
    pub(crate) request: String,
    pub(crate) imported: ImportName,
}

/// Import and export tables of one module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModuleInfo {
    /// Module specifiers in source order, without duplicates.
    pub(crate) requests: Vec<ModuleRequest>,
    /// Each distinct `(specifier, phase)` request in source order: the order in
    /// which module evaluation visits a module's dependencies.
    pub(crate) request_phases: Vec<(String, ImportPhase)>,
    pub(crate) imports: Vec<ImportEntry>,
    /// `(exported name, local binding name)`.
    pub(crate) local_exports: Vec<(String, String)>,
    pub(crate) indirect_exports: Vec<IndirectExport>,
    /// Specifiers of `export * from`.
    pub(crate) star_exports: Vec<String>,
}

impl ModuleInfo {
    /// Record a request for `specifier` made in `phase`. A module is requested
    /// once however many phases name it, but each phase is its own request.
    pub(crate) fn add_request(&mut self, request: &ModuleRequest, phase: ImportPhase) {
        if !self.requests.contains(request) {
            self.requests.push(request.clone());
        }
        let key = request.key();
        if !self
            .request_phases
            .iter()
            .any(|(existing, existing_phase)| existing == &key && *existing_phase == phase)
        {
            self.request_phases.push((key, phase));
        }
    }
}

/// Binding name that `export default <expression>` is stored under.
pub(crate) const DEFAULT_BINDING: &str = "*default*";
/// Binding name that `import.meta` is lowered to.
pub(crate) const IMPORT_META_BINDING: &str = "%import.meta";
