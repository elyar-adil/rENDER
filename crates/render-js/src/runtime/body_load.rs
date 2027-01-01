//! The HTML body's `onload` content handler reflects the Window's load event
//! handler. A page is parsed ahead of script execution in this engine, so the
//! parser-blocking script owner is our activation boundary: a head script
//! precedes the body and a script inside the body follows its start tag.
//!
//! This handles the Window/body load content and IDL handler, whose scope is
//! the Window's global environment (HTML 8.1.8.1). Other inline content
//! handlers, lazy compilation and their element/form scopes are separate gaps.

use render_dom::{Dom, Namespace, NodeId, NodeKind};

use crate::parser::{Expr, Statement};
use crate::runtime::types::{Listener, ListenerKind, MAX_BUFFERED_CONSOLE_MESSAGES};
use crate::{CompiledScript, JsError, JsErrorKind, JsRuntime, JsValue, RealmId};

/// Only the actual body child of an HTML document element, not nested markup,
/// a detached alternative body, or an HTML element inside SVG.
pub(super) fn document_body(dom: &Dom, document: NodeId) -> Option<NodeId> {
    dom.children(document)?
        .iter()
        .filter(|node| is_html_element(dom, **node, "html"))
        .flat_map(|node| dom.children(*node).unwrap_or_default())
        .copied()
        .find(|node| is_html_element(dom, *node, "body"))
}

fn is_html_element(dom: &Dom, node: NodeId, name: &str) -> bool {
    matches!(
        dom.node(node).map(render_dom::Node::kind),
        Some(NodeKind::Element(element))
            if element.namespace == Namespace::Html && element.local_name == name
    )
}

/// Resource load handlers supported by the parser event path. Iframe load
/// occurs in the embedding document and is subject to the same content
/// handler policy as ordinary parser scripts.
pub(super) fn resource_content_handler_target(dom: &Dom, node: NodeId, event_type: &str) -> bool {
    (matches!(event_type, "load" | "error") && is_html_element(dom, node, "script"))
        || (event_type == "load" && is_html_element(dom, node, "iframe"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BodyLoadContent {
    node: NodeId,
    source: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct ScriptHandlerContent {
    source: Option<String>,
    active_content: bool,
}

impl JsRuntime {
    pub(super) fn has_window_load_slot(&self, realm: RealmId) -> bool {
        self.window_event_handlers[realm.0]
            .get("load")
            .is_some_and(|list| {
                list.iter()
                    .any(|listener| listener.kind == ListenerKind::WindowLoadHandler)
            })
    }

    /// HTML's event handler activation appends one listener independently of
    /// ordinary addEventListener registrations, even when the callable is the
    /// same object. A replacement keeps the existing registration position.
    fn activate_window_load_slot(&mut self, realm: RealmId) -> Result<(), JsError> {
        if self.has_window_load_slot(realm) {
            return Ok(());
        }
        self.ensure_heap_capacity(1)?;
        // The unique object is the registration identity, not the callable.
        // Clear/re-add during dispatch cannot revive the old snapshot entry.
        let registration = self.realm.create_object(None);
        let id = self.allocate_listener_id();
        self.window_event_handlers[realm.0]
            .entry("load".to_owned())
            .or_default()
            .push(Listener {
                callback: registration,
                signal: None,
                id,
                capture: false,
                once: false,
                passive: false,
                kind: ListenerKind::WindowLoadHandler,
            });
        Ok(())
    }

    /// Synchronise an explicit IDL assignment with the registration list.
    /// The Window retains its existing property representation.
    pub(super) fn window_load_idl_changed(&mut self, realm: RealmId) -> Result<(), JsError> {
        if self.contexts[realm.0].document.is_none() {
            return Ok(());
        }
        let window = self.realm.global_of(realm);
        if matches!(self.realm.get_property(window, "onload"),
            Some(JsValue::Object(callback)) if Self::is_callable_object(callback, &self.realm))
        {
            self.activate_window_load_slot(realm)?;
        } else if let Some(list) = self.window_event_handlers[realm.0].get_mut("load") {
            list.retain(|listener| listener.kind != ListenerKind::WindowLoadHandler);
        }
        Ok(())
    }

    /// Compile a `FunctionBody` without executing it. A raw attribute is not a
    /// script; a closing brace must not escape the wrapper and run top-level
    /// code during installation.
    pub(super) fn compile_content_handler(
        &mut self,
        name: &str,
        body: &str,
    ) -> Result<JsValue, JsError> {
        let wrapper = format!("(function {name}(event) {{\n{body}\n}})");
        let script = CompiledScript::compile(&wrapper, &self.limits)?;
        let [
            Statement::Expression(Expr::Function {
                name,
                parameters,
                body,
                kind,
                strict,
                source,
                ..
            }),
        ] = script.statements.as_slice()
        else {
            return Err(JsError::syntax("invalid event handler function", 0));
        };
        if source.start != 1 || source.end != wrapper.len() - 1 {
            return Err(JsError::syntax(
                "invalid event handler function boundary",
                0,
            ));
        }
        // The handler belongs to its Window realm, not to a script function
        // that happens to call setAttribute.
        let suspended = self.suspend_scopes();
        let environment = std::mem::take(&mut self.environment);
        let prior_filename = self.script_filename.take();
        let result = self.create_function(name.as_deref(), parameters, body, *kind, *strict);
        self.script_filename = prior_filename;
        self.environment = environment;
        self.resume_scopes(suspended);
        if let Ok(ref value) = result {
            self.attach_function_source(value, source);
        }
        result
    }

    /// Synchronize a supported resource element's native event content handler.
    /// Its raw markup is lazily compiled in the owning realm. An unchanged
    /// attribute never overwrites a later IDL assignment (including null).
    /// Other HTML element/form-scoped handlers remain a separate gap.
    pub(super) fn sync_script_content_handler(
        &mut self,
        dom: &Dom,
        node: NodeId,
        event_type: &str,
    ) -> Result<(), JsError> {
        if !resource_content_handler_target(dom, node, event_type) {
            return Ok(());
        }
        let attr = if event_type == "load" {
            "onload"
        } else {
            "onerror"
        };
        let source = dom.attribute(node, attr).ok().flatten();
        // An ordinary script without markup needs no extra retained state,
        // policy scan or allocation. An IDL handler alone already works.
        if source.is_none()
            && !self
                .script_handler_contents
                .get(&node)
                .is_some_and(|contents| contents.contains_key(event_type))
        {
            return Ok(());
        }
        let permitted = self.script_content_handler_permitted(dom);
        let previous = self
            .script_handler_contents
            .get(&node)
            .and_then(|contents| contents.get(event_type));
        if previous.is_some_and(|previous| previous.source.as_deref() == source) {
            if !permitted && previous.is_some_and(|previous| previous.active_content) {
                if let Some(handlers) = self.event_handlers.get_mut(&node) {
                    handlers.remove(event_type);
                }
                if let Some(content) = self
                    .script_handler_contents
                    .get_mut(&node)
                    .and_then(|contents| contents.get_mut(event_type))
                {
                    content.active_content = false;
                }
            }
            return Ok(());
        }
        let source = source.map(str::to_owned);
        let realm = self.realm_of_node(dom, node);
        let handler = if let Some(source) = &source
            && permitted
        {
            match self.with_realm(realm, |runtime| {
                runtime.compile_content_handler(attr, source)
            }) {
                Ok(JsValue::Object(callback)) => Some(callback),
                Ok(_) => None,
                Err(error) if error.kind() == JsErrorKind::ResourceLimit => return Err(error),
                Err(error) => {
                    if self.console_messages.len() >= MAX_BUFFERED_CONSOLE_MESSAGES {
                        self.console_messages.remove(0);
                    }
                    self.console_messages
                        .push(crate::runtime::types::ConsoleMessage {
                            level: crate::runtime::types::ConsoleLevel::Error,
                            text: format!("Invalid script {attr}: {}", error.message()),
                        });
                    None
                }
            }
        } else {
            None
        };
        self.script_handler_contents
            .entry(node)
            .or_default()
            .insert(
                event_type.to_owned(),
                ScriptHandlerContent {
                    source,
                    active_content: handler.is_some(),
                },
            );
        if let Some(callback) = handler {
            self.event_handlers
                .entry(node)
                .or_default()
                .insert(event_type.to_owned(), callback);
        } else if let Some(handlers) = self.event_handlers.get_mut(&node) {
            handlers.remove(event_type);
        }
        Ok(())
    }

    pub(super) fn script_content_handler_idl_changed(&mut self, node: NodeId, event_type: &str) {
        if let Some(content) = self
            .script_handler_contents
            .get_mut(&node)
            .and_then(|contents| contents.get_mut(event_type))
        {
            content.active_content = false;
        }
    }

    fn apply_body_load_content(
        &mut self,
        realm: RealmId,
        source: Option<&str>,
    ) -> Result<(), JsError> {
        let window = self.realm.global_of(realm);
        let Some(source) = source else {
            self.realm.set_property_str(window, "onload", JsValue::Null);
            return self.window_load_idl_changed(realm);
        };
        self.activate_window_load_slot(realm)?;
        let handler = match self.with_realm(realm, |runtime| {
            runtime.compile_content_handler("onload", source)
        }) {
            Ok(handler) => handler,
            Err(error) if error.kind() == JsErrorKind::ResourceLimit => return Err(error),
            Err(error) => {
                // Invalid content becomes a null callback, but its order slot
                // persists so a later valid replacement runs in the same place.
                // The runtime does not yet model lazy content-handler compilation.
                if self.console_messages.len() >= MAX_BUFFERED_CONSOLE_MESSAGES {
                    self.console_messages.remove(0);
                }
                self.console_messages
                    .push(crate::runtime::types::ConsoleMessage {
                        level: crate::runtime::types::ConsoleLevel::Error,
                        text: format!("Invalid body onload: {}", error.message()),
                    });
                JsValue::Null
            }
        };
        self.realm.set_property_str(window, "onload", handler);
        Ok(())
    }

    /// Notice a parser-created body at the script position or before the
    /// native load event. Unchanged markup never overwrites a later IDL write.
    pub(super) fn sync_body_load_content(
        &mut self,
        dom: &Dom,
        realm: RealmId,
        parser_boundary: bool,
    ) -> Result<(), JsError> {
        let Some(document) = self.contexts[realm.0].document else {
            return Ok(());
        };
        let Some(node) = document_body(dom, document) else {
            return Ok(());
        };
        if parser_boundary
            && self.body_load_content[realm.0].is_none()
            && let Some(owner) = self.parser_script_owners.last().copied()
        {
            // External non-async defer scripts run after parsing, even if
            // the script element is in the head. A parser-blocking head script
            // still precedes the body's start tag.
            let deferred = is_html_element(dom, owner, "script")
                && dom
                    .attribute_ns(owner, None, "src")?
                    .is_some_and(|src| !src.trim().is_empty())
                && dom.attribute_ns(owner, None, "defer")?.is_some()
                && dom.attribute_ns(owner, None, "async")?.is_none();
            if !deferred {
                let mut ancestor = Some(owner);
                while let Some(parent) = ancestor {
                    if parent == node {
                        break;
                    }
                    ancestor = dom.parent(parent);
                }
                if ancestor.is_none() {
                    return Ok(());
                }
            }
        }
        let source = dom.attribute_ns(node, None, "onload")?;
        let previous = self.body_load_content[realm.0].as_ref();
        if previous.is_some_and(|old| old.node == node && old.source.as_deref() == source) {
            return Ok(());
        }
        // Removing the attribute on the same body clears its reflected handler.
        // Merely replacing a body with one that has no onload does not clear a
        // Window handler assigned by script.
        let apply = source.is_some()
            || previous.is_some_and(|old| old.node == node && old.source.is_some());
        if apply {
            self.apply_body_load_content(realm, source)?;
        }
        self.body_load_content[realm.0] = Some(BodyLoadContent {
            node,
            source: source.map(str::to_owned),
        });
        Ok(())
    }

    /// The content-attribute write applies even on an alternative body owned
    /// by this browsing context. A windowless document has no Window handler.
    pub(in crate::runtime) fn body_load_attribute_changed(
        &mut self,
        dom: &Dom,
        node: NodeId,
        attribute: &str,
    ) -> Result<(), JsError> {
        if !attribute.eq_ignore_ascii_case("onload") || !is_html_element(dom, node, "body") {
            return Ok(());
        }
        let Some(document) = dom.node_document(node) else {
            return Ok(());
        };
        let Some(realm) = self.realm_of_document(document) else {
            return Ok(());
        };
        let source = dom.attribute_ns(node, None, "onload")?.map(str::to_owned);
        self.apply_body_load_content(realm, source.as_deref())?;
        if document_body(dom, document) == Some(node) {
            self.body_load_content[realm.0] = Some(BodyLoadContent { node, source });
        }
        Ok(())
    }
}
