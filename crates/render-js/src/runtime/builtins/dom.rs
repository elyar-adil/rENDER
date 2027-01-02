#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::needless_ifs,
    clippy::too_many_lines,
    clippy::wrong_self_convention
)]

use crate::JsError;
use crate::JsObject;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::dom_collections::unsigned_long;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::builtins::style::computed_pseudo_from_text;
use crate::runtime::convert::required_argument;
use crate::runtime::types::ElementRect;
use crate::utf16::JsString;
use crate::value::CollectionFilter;
use crate::value::ComputedPseudo;
use crate::value::DomNodeKind;
use crate::value::HTML_ELEMENT_INTERFACES;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use render_css::selector::MatchContext;
use render_css::selector::matches_selector_list;
use render_css::selector::parse_selector_list;
use render_css::selector::select_all;
use render_css::selector::select_first;
use render_dom::Dom;
use render_dom::NodeId;
use render_dom::NodeKind;
use std::rc::Rc;

fn query_context(dom: &Dom, root: NodeId) -> MatchContext {
    // Documents use their document element. A fragment has no element scope.
    let scope = if matches!(
        dom.node(root).map(render_dom::Node::kind),
        Some(NodeKind::Document)
    ) {
        dom.children(root)
            .unwrap_or_default()
            .iter()
            .copied()
            .find(|id| is_element_node(dom, *id))
    } else {
        Some(root)
    };
    MatchContext {
        scope,
        ..MatchContext::default()
    }
}

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_dom_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let result: Result<JsValue, JsError> = match function {
            NativeFunction::GetElementById => {
                // A document's own tree: a nested browsing context's document
                // searches its own elements, not the page's.
                let root = self.require_document(receiver)?;
                let id = required_argument(arguments, 0, "getElementById")?
                    .to_js_string()
                    .to_lossy();
                // The empty string names no element, even one with `id=""`.
                let found = if id.is_empty() {
                    None
                } else {
                    self.find_element_by_id_within(dom, root, &id)?
                };
                match found {
                    Some(node) => self.wrap_node(dom, node),
                    None => Ok(JsValue::Null),
                }
            }
            NativeFunction::DocumentElementFromPoint => {
                let root = self.require_document(receiver)?;
                let x = self
                    .to_number_value(dom, required_argument(arguments, 0, "elementFromPoint")?)?;
                let y = self
                    .to_number_value(dom, required_argument(arguments, 1, "elementFromPoint")?)?;
                if !x.is_finite() || !y.is_finite() {
                    return Ok(JsValue::Null);
                }
                // `install_element_geometry` stores document-space rects, while
                // elementFromPoint takes viewport coordinates.
                #[allow(clippy::cast_possible_truncation)]
                let document_x = (x + f64::from(self.viewport.x)) as f32;
                #[allow(clippy::cast_possible_truncation)]
                let document_y = (y + f64::from(self.viewport.y)) as f32;
                self.ensure_element_geometry(dom);
                let _ = self.projected_element_metrics(root);
                let mut best: Option<(f32, u64, NodeId)> = None;
                for (raw, rect) in &self.element_geometry {
                    let Some(area) = self.geometry_hit_area(*raw, *rect, document_x, document_y)
                    else {
                        continue;
                    };
                    let node = NodeId::from_u64(*raw);
                    if dom.root_node(node, false) != root {
                        continue;
                    }
                    let replace = best.is_none_or(|(best_area, best_raw, best_node)| {
                        // A painted descendant is above its containing box even
                        // if its un-clipped border area happens to be larger.
                        if self.projected_geometry.as_ref().is_some_and(|cache| {
                            cache
                                .metrics
                                .get(raw)
                                .is_some_and(|metrics| metrics.hit_clip.is_some())
                                || cache
                                    .metrics
                                    .get(&best_raw)
                                    .is_some_and(|metrics| metrics.hit_clip.is_some())
                        }) {
                            if dom.is_shadow_including_inclusive_ancestor(best_node, node) {
                                return true;
                            }
                            if dom.is_shadow_including_inclusive_ancestor(node, best_node) {
                                return false;
                            }
                        }
                        area < best_area || (area == best_area && *raw > best_raw)
                    });
                    if replace {
                        best = Some((area, *raw, node));
                    }
                }
                match best {
                    Some((_, _, node)) => self.wrap_node(dom, node),
                    None => Ok(JsValue::Null),
                }
            }
            NativeFunction::DocumentElementsFromPoint => {
                let root = self.require_document(receiver)?;
                let x = self
                    .to_number_value(dom, required_argument(arguments, 0, "elementsFromPoint")?)?;
                let y = self
                    .to_number_value(dom, required_argument(arguments, 1, "elementsFromPoint")?)?;
                if !x.is_finite() || !y.is_finite() {
                    return Ok(JsValue::Object(self.create_array_from_values(&[])?));
                }
                #[allow(clippy::cast_possible_truncation)]
                let document_x = (x + f64::from(self.viewport.x)) as f32;
                #[allow(clippy::cast_possible_truncation)]
                let document_y = (y + f64::from(self.viewport.y)) as f32;
                self.ensure_element_geometry(dom);
                let _ = self.projected_element_metrics(root);
                let mut hits: Vec<(f32, u64, NodeId)> = Vec::new();
                for (raw, rect) in &self.element_geometry {
                    let Some(area) = self.geometry_hit_area(*raw, *rect, document_x, document_y)
                    else {
                        continue;
                    };
                    let node = NodeId::from_u64(*raw);
                    if dom.root_node(node, false) != root {
                        continue;
                    }
                    hits.push((area, *raw, node));
                }
                // DOM Painting Order: the topmost hit is the smallest painted
                // box, with document order breaking ties. Geometry carries no
                // stacking metadata, so smallest-area-first is the same
                // approximation `elementFromPoint` uses; the last element is
                // the document element.
                hits.sort_by(|left, right| {
                    left.0
                        .total_cmp(&right.0)
                        .then_with(|| right.1.cmp(&left.1))
                });
                let mut values = Vec::with_capacity(hits.len());
                for (_, _, node) in hits {
                    values.push(self.wrap_node(dom, node)?);
                }
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            NativeFunction::NonElementGetElementById => {
                let root = self.require_node(receiver)?;
                let id = required_argument(arguments, 0, "getElementById")?
                    .to_js_string()
                    .to_lossy();
                let found = if id.is_empty() {
                    None
                } else {
                    self.find_element_by_id_within(dom, root, &id)?
                };
                match found {
                    Some(node) => self.wrap_node(dom, node),
                    None => Ok(JsValue::Null),
                }
            }
            NativeFunction::QuerySelector => {
                let root = self.query_root(receiver)?;
                let selectors = self.parse_selectors(dom, arguments, "querySelector")?;
                match select_first(dom, root, &selectors, &query_context(dom, root)) {
                    Some(node) => self.wrap_node(dom, node),
                    None => Ok(JsValue::Null),
                }
            }
            NativeFunction::QuerySelectorAll => {
                let root = self.query_root(receiver)?;
                let selectors = self.parse_selectors(dom, arguments, "querySelectorAll")?;
                // A static NodeList: the matches at this moment, never updated.
                let nodes = self.query_snapshot(dom, root, selectors);
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(self.realm.static_node_list_wrapper(nodes)))
            }
            NativeFunction::GetElementsByTagName => {
                let root = self.query_root(receiver)?;
                let name = required_argument(arguments, 0, "getElementsByTagName")?
                    .to_js_string()
                    .to_lossy();
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(self.realm.live_collection_wrapper(
                    root,
                    CollectionFilter::TagName(name),
                    "HTMLCollection",
                )))
            }
            NativeFunction::GetElementsByClassName => {
                let root = self.query_root(receiver)?;
                let names = required_argument(arguments, 0, "getElementsByClassName")?
                    .to_js_string()
                    .to_lossy();
                let tokens = names.split_ascii_whitespace().map(str::to_owned).collect();
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(self.realm.live_collection_wrapper(
                    root,
                    CollectionFilter::ClassNames(tokens),
                    "HTMLCollection",
                )))
            }
            NativeFunction::CollectionItem => self.collection_item(dom, receiver, arguments),
            NativeFunction::AllCollectionItem => self.all_collection_item(dom, receiver, arguments),
            NativeFunction::AllCollectionNamedItem => {
                self.all_collection_named_item(dom, receiver, arguments)
            }
            NativeFunction::AllCollectionLength => self.all_collection_length(dom, receiver),
            NativeFunction::DocumentAll => self.document_all_native(receiver),
            NativeFunction::CollectionLength => self.collection_length_native(dom, receiver),
            NativeFunction::CollectionNamedItem => {
                self.collection_named_item(dom, receiver, arguments)
            }
            NativeFunction::FormElements => self.form_elements_native(dom, receiver),
            NativeFunction::FormLength => self.form_length_native(dom, receiver),
            NativeFunction::FormSubmit | NativeFunction::FormRequestSubmit => self
                .form_submit_native(
                    dom,
                    receiver,
                    arguments,
                    function == NativeFunction::FormRequestSubmit,
                ),
            NativeFunction::FieldsetElements => self.fieldset_elements_native(dom, receiver),
            NativeFunction::ControlForm => self.control_form_native(dom, receiver),
            NativeFunction::DocumentForms => self.document_forms_native(dom, receiver),
            NativeFunction::RadioNodeListValue => self.radio_node_list_value_native(dom, receiver),
            NativeFunction::InputCheckedGet
            | NativeFunction::InputCheckedSet
            | NativeFunction::InputDefaultCheckedGet
            | NativeFunction::InputDefaultCheckedSet
            | NativeFunction::InputIndeterminateGet
            | NativeFunction::InputIndeterminateSet => {
                let node = self.require_node(receiver)?;
                if !dom.is_html_input(node) {
                    return Err(JsError::type_error(
                        "incompatible HTMLInputElement receiver",
                    ));
                }
                let value = arguments.first().is_some_and(JsValue::is_truthy);
                match function {
                    NativeFunction::InputCheckedGet => {
                        Ok(JsValue::Boolean(dom.input_checked(node)))
                    }
                    NativeFunction::InputDefaultCheckedGet => {
                        Ok(JsValue::Boolean(dom.attribute(node, "checked")?.is_some()))
                    }
                    NativeFunction::InputIndeterminateGet => {
                        Ok(JsValue::Boolean(dom.input_indeterminate(node)))
                    }
                    NativeFunction::InputCheckedSet if dom.is_checkbox(node) => {
                        dom.set_checkbox_checked(node, value);
                        Ok(JsValue::Undefined)
                    }
                    NativeFunction::InputCheckedSet => {
                        // Retain the existing attribute-based behavior of other input
                        // states, especially radio groups, outside checkbox scope.
                        if value {
                            dom.set_attribute(
                                node,
                                "checked",
                                arguments[0].to_js_string().to_lossy(),
                            )?;
                        } else {
                            dom.remove_attribute(node, "checked")?;
                        }
                        Ok(JsValue::Undefined)
                    }
                    NativeFunction::InputDefaultCheckedSet => {
                        if value {
                            dom.set_attribute(node, "checked", String::new())?;
                        } else {
                            dom.remove_attribute(node, "checked")?;
                        }
                        Ok(JsValue::Undefined)
                    }
                    NativeFunction::InputIndeterminateSet => {
                        dom.set_input_indeterminate(node, value);
                        Ok(JsValue::Undefined)
                    }
                    _ => unreachable!(),
                }
            }
            NativeFunction::RadioNodeListSetValue => {
                self.radio_node_list_set_value_native(dom, receiver, arguments)
            }
            NativeFunction::CharacterDataSubstringData
            | NativeFunction::CharacterDataAppendData
            | NativeFunction::CharacterDataInsertData
            | NativeFunction::CharacterDataDeleteData
            | NativeFunction::CharacterDataReplaceData => {
                self.character_data_native(dom, function, receiver, arguments)
            }
            NativeFunction::ImplementationHasFeature => Ok(JsValue::Boolean(true)),
            NativeFunction::ParseFromString => self.parse_from_string(dom, receiver, arguments),
            NativeFunction::ImplementationCreateDocument => {
                self.implementation_document(receiver)?;
                self.create_document_method(dom, arguments)
            }
            NativeFunction::ImplementationCreateHtmlDocument => {
                self.implementation_document(receiver)?;
                self.create_html_document(dom, arguments)
            }
            NativeFunction::DocumentImplementation => self.document_implementation(dom, receiver),
            NativeFunction::DocumentWrite => self.document_write(dom, receiver, arguments, false),
            NativeFunction::DocumentWriteln => self.document_writeln(dom, receiver, arguments),
            NativeFunction::DocumentOpen => self.document_open(dom, receiver, arguments),
            NativeFunction::DocumentClose => self.document_close(dom, receiver),
            NativeFunction::DocumentCurrentScript => {
                let document = self.require_document(receiver)?;
                if self.created_document(document).is_some() {
                    Ok(JsValue::Null)
                } else {
                    self.document_current_script(dom)
                }
            }
            NativeFunction::DialogShow
            | NativeFunction::DialogShowModal
            | NativeFunction::DialogClose
            | NativeFunction::DialogRequestClose
            | NativeFunction::DialogReturnValueGet
            | NativeFunction::DialogReturnValueSet => {
                let node = self.require_node(receiver)?;
                self.dialog_native(dom, function, node, arguments)
            }
            NativeFunction::AdoptNode => self.adopt_node_method(dom, receiver, arguments),
            NativeFunction::NodeNormalize => self.node_normalize(dom, receiver),
            NativeFunction::TextSplitText => self.text_split_text(dom, receiver, arguments),
            NativeFunction::CreateElementNs => {
                let document = self.require_document(receiver)?;
                let namespace = nullable_string_argument(arguments, 0);
                let qualified = required_argument(arguments, 1, "createElementNS")?
                    .to_js_string()
                    .to_lossy();
                let (namespace, prefix, local) =
                    self.validate_and_extract(namespace.as_deref(), &qualified)?;
                if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
                    return Err(JsError::resource("DOM node creation limit exceeded"));
                }
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                let node = dom.create_element_qualified(
                    render_dom::Namespace::from_uri(namespace.as_deref()),
                    prefix,
                    local,
                );
                dom.set_node_document(node, document);
                self.wrap_node(dom, node)
            }
            NativeFunction::SetAttributeNs => {
                let node = self.require_element(dom, receiver)?;
                let namespace = nullable_string_argument(arguments, 0);
                let qualified = required_argument(arguments, 1, "setAttributeNS")?
                    .to_js_string()
                    .to_lossy();
                let value = required_argument(arguments, 2, "setAttributeNS")?
                    .to_js_string()
                    .to_lossy();
                let (namespace, prefix, local) =
                    self.validate_and_extract(namespace.as_deref(), &qualified)?;
                dom.set_attribute_ns(
                    node,
                    namespace.as_deref(),
                    prefix.as_deref(),
                    local.clone(),
                    value,
                )?;
                if namespace.is_none() && local == "onload" {
                    self.body_load_attribute_changed(dom, node, &local)?;
                }
                self.canvas_dimension_attribute_set(dom, node, &local);
                Ok(JsValue::Undefined)
            }
            NativeFunction::GetAttributeNs => {
                let node = self.require_element(dom, receiver)?;
                let namespace = null_namespace_as_none(nullable_string_argument(arguments, 0));
                let local = required_argument(arguments, 1, "getAttributeNS")?
                    .to_js_string()
                    .to_lossy();
                Ok(dom
                    .attribute_ns(node, namespace.as_deref(), &local)?
                    .map_or(JsValue::Null, |value| {
                        JsValue::String((value.to_owned()).into())
                    }))
            }
            NativeFunction::HasAttributeNs => {
                let node = self.require_element(dom, receiver)?;
                let namespace = null_namespace_as_none(nullable_string_argument(arguments, 0));
                let local = required_argument(arguments, 1, "hasAttributeNS")?
                    .to_js_string()
                    .to_lossy();
                Ok(JsValue::Boolean(
                    dom.attribute_ns(node, namespace.as_deref(), &local)?
                        .is_some(),
                ))
            }
            NativeFunction::RemoveAttributeNs => {
                let node = self.require_element(dom, receiver)?;
                let namespace = null_namespace_as_none(nullable_string_argument(arguments, 0));
                let local = required_argument(arguments, 1, "removeAttributeNS")?
                    .to_js_string()
                    .to_lossy();
                let had_load = namespace.is_none()
                    && local == "onload"
                    && dom.attribute_ns(node, None, "onload")?.is_some();
                dom.remove_attribute_ns(node, namespace.as_deref(), &local)?;
                if had_load {
                    self.body_load_attribute_changed(dom, node, &local)?;
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::GetElementsByTagNameNs => {
                let root = self.query_root(receiver)?;
                // DOM §4.2.6.2: `*` is the namespace wildcard, and an empty or
                // null namespace is the null namespace, matched by "".
                let namespace = match nullable_string_argument(arguments, 0) {
                    Some(uri) if uri == "*" => None,
                    Some(uri) if !uri.is_empty() => Some(uri),
                    _ => Some(String::new()),
                };
                let local = required_argument(arguments, 1, "getElementsByTagNameNS")?
                    .to_js_string()
                    .to_lossy();
                let local = (local != "*").then_some(local);
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(self.realm.live_collection_wrapper(
                    root,
                    CollectionFilter::TagNameNs(Box::new((namespace, local))),
                    "HTMLCollection",
                )))
            }
            NativeFunction::CreateCdataSection => {
                self.require_document(receiver)?;
                // DOM §4.5: CDATA sections exist only in XML documents.
                Err(self.dom_exception(
                    DomExceptionName::NotSupported,
                    "CDATA sections are not supported in HTML documents",
                ))
            }
            NativeFunction::CreateProcessingInstruction => {
                let document = self.require_document(receiver)?;
                let target = required_argument(arguments, 0, "createProcessingInstruction")?
                    .to_js_string()
                    .to_lossy();
                let data = required_argument(arguments, 1, "createProcessingInstruction")?
                    .to_js_string()
                    .to_lossy();
                if !valid_xml_name(&target) || data.contains("?>") {
                    return Err(self.dom_exception(
                        DomExceptionName::InvalidCharacter,
                        format!("{target:?} is not a valid processing instruction target"),
                    ));
                }
                self.ensure_heap_capacity(1)?;
                let node = dom.create_processing_instruction(target, data);
                dom.set_node_document(node, document);
                self.wrap_node(dom, node)
            }
            NativeFunction::ImportNode => {
                let document = self.require_document(receiver)?;
                let node = self.value_as_node(required_argument(arguments, 0, "importNode")?)?;
                // DOM §4.5 `importNode`: a Document or a shadow root cannot be imported.
                // This is checked before the copy, so a refused node allocates nothing.
                if matches!(
                    dom.node(node).map(render_dom::Node::kind),
                    Some(NodeKind::Document | NodeKind::ShadowRoot(_))
                ) {
                    return Err(self.dom_exception(
                        DomExceptionName::NotSupported,
                        "a Document or shadow root node cannot be imported",
                    ));
                }
                let deep = arguments.get(1).is_some_and(JsValue::is_truthy);
                // DOM §4.5 `importNode`: a clone that is adopted into this document.
                let copy = self.clone_node_recursive(dom, node, deep)?;
                dom.adopt_node(document, copy)?;
                self.wrap_node(dom, copy)
            }
            NativeFunction::IsSameNode => {
                let node = self.require_node(receiver)?;
                let same = match arguments.first() {
                    Some(JsValue::Object(other)) => self.require_node(*other).ok() == Some(node),
                    _ => false,
                };
                Ok(JsValue::Boolean(same))
            }
            NativeFunction::ImplementationCreateDocumentType => {
                let document = self.implementation_document(receiver)?;
                let name = required_argument(arguments, 0, "createDocumentType")?
                    .to_js_string()
                    .to_lossy();
                let public_id = required_argument(arguments, 1, "createDocumentType")?
                    .to_js_string()
                    .to_lossy();
                let system_id = required_argument(arguments, 2, "createDocumentType")?
                    .to_js_string()
                    .to_lossy();
                // DOM §4.5: a name that is not a valid doctype name is an
                // `InvalidCharacterError`.
                if !valid_doctype_name(&name) {
                    return Err(self.dom_exception(
                        DomExceptionName::InvalidCharacter,
                        format!("{name:?} is not a valid doctype name"),
                    ));
                }
                self.ensure_heap_capacity(1)?;
                let node = dom.create_document_type(name, public_id, system_id);
                dom.set_node_document(node, document);
                self.wrap_node(dom, node)
            }
            NativeFunction::CloneNode => {
                let node = self.require_node(receiver)?;
                let deep = arguments.first().is_some_and(JsValue::is_truthy);
                self.clone_node_value(dom, node, deep)
            }
            NativeFunction::CreateTextNode => {
                let document = self.require_document(receiver)?;
                let data = required_argument(arguments, 0, "createTextNode")?
                    .to_js_string()
                    .to_lossy();
                let node = dom.create_text(data);
                dom.set_node_document(node, document);
                self.wrap_node(dom, node)
            }
            NativeFunction::CreateComment => {
                let document = self.require_document(receiver)?;
                let data = required_argument(arguments, 0, "createComment")?
                    .to_js_string()
                    .to_lossy();
                let node = dom.create_comment(data);
                dom.set_node_document(node, document);
                self.wrap_node(dom, node)
            }
            NativeFunction::CreateDocumentFragment => {
                let document = self.require_document(receiver)?;
                let node = dom.create_document_fragment();
                dom.set_node_document(node, document);
                self.wrap_node(dom, node)
            }
            NativeFunction::CreateEvent => {
                self.require_document(receiver)?;
                // DOM §4.5 `createEvent("Event")` makes an uninitialized event:
                // its type is the empty string until `initEvent` sets it.
                let event = self.create_event_object("", false, false, false, false)?;
                if let Some(ObjectHost::Event { initialized, .. }) = self.realm.host_mut(event) {
                    *initialized = false;
                }
                Ok(JsValue::Object(event))
            }
            NativeFunction::GetComputedStyle => {
                let argument = required_argument(arguments, 0, "getComputedStyle")?;
                let element = self.value_as_node(argument)?;
                let pseudo = arguments
                    .get(1)
                    .filter(|value| !matches!(value, JsValue::Undefined | JsValue::Null))
                    .map_or(ComputedPseudo::Element, |value| {
                        computed_pseudo_from_text(&value.to_js_string().to_lossy())
                    });
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(
                    self.realm
                        .computed_style_declaration_wrapper(element, pseudo),
                ))
            }
            NativeFunction::CompareDocumentPosition => {
                let node = self.require_node(receiver)?;
                let other = self.value_as_node(required_argument(
                    arguments,
                    0,
                    "compareDocumentPosition",
                )?)?;
                if node == other {
                    return Ok(JsValue::Number(0.0));
                }
                if dom_contains(dom, node, other) {
                    // `other` is inside `node` and comes after it.
                    return Ok(JsValue::Number(
                        DOCUMENT_POSITION_CONTAINED_BY + DOCUMENT_POSITION_FOLLOWING,
                    ));
                }
                if dom_contains(dom, other, node) {
                    return Ok(JsValue::Number(
                        DOCUMENT_POSITION_CONTAINS + DOCUMENT_POSITION_PRECEDING,
                    ));
                }
                Ok(JsValue::Number(DOCUMENT_POSITION_DISCONNECTED))
            }
            NativeFunction::CreateElement => {
                let document = self.require_document(receiver)?;
                let name = required_argument(arguments, 0, "createElement")?.to_js_string();
                let local_name = name.to_lossy();
                // DOM §4.5 `createElement`: an HTML document takes an HTML name and
                // lowercases it; any other document takes an XML Name and keeps its
                // case. The namespace is HTML for an HTML or XHTML document, and null
                // for every other.
                let html = dom.is_html_document(document);
                let valid = if html {
                    valid_html_local_name(&local_name)
                } else {
                    valid_xml_name(&local_name)
                };
                if !valid {
                    return Err(self.dom_exception(
                        DomExceptionName::InvalidCharacter,
                        format!("{name:?} is not a supported local name"),
                    ));
                }
                if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
                    return Err(JsError::resource("DOM node creation limit exceeded"));
                }
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                let node = if html {
                    dom.create_element(local_name)
                } else {
                    let namespace = if dom.content_type(document) == "application/xhtml+xml" {
                        render_dom::Namespace::Html
                    } else {
                        render_dom::Namespace::from_uri(None)
                    };
                    dom.create_element_qualified(namespace, None, local_name)
                };
                dom.set_node_document(node, document);
                self.wrap_node(dom, node)
            }
            NativeFunction::GetAttribute => {
                let node = self.require_element(dom, receiver)?;
                let name = required_argument(arguments, 0, "getAttribute")?.to_js_string();
                Ok(dom
                    .attribute(node, &(name).to_lossy())?
                    .map_or(JsValue::Null, |value| {
                        JsValue::String((value.to_owned()).into())
                    }))
            }
            NativeFunction::GetAttributeNames => {
                let node = self.require_element(dom, receiver)?;
                let Some(NodeKind::Element(element)) = dom.node(node).map(render_dom::Node::kind)
                else {
                    unreachable!("require_element validates the receiver");
                };
                // DOM: qualified names, in attribute-list insertion order.
                // A namespaced attribute preserves its prefix and exact case.
                let names = element
                    .attributes
                    .iter()
                    .map(|attr| JsValue::String(attr.qualified_name().into()))
                    .collect::<Vec<_>>();
                Ok(JsValue::Object(self.create_array_from_values(&names)?))
            }
            NativeFunction::GetAttributeNode => {
                let node = self.require_element(dom, receiver)?;
                let name = required_argument(arguments, 0, "getAttributeNode")?.to_js_string();
                let Some(attribute) = dom.attribute_record(node, &name.to_lossy())? else {
                    return Ok(JsValue::Null);
                };
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(self.realm.attr_wrapper(node, attribute)))
            }
            NativeFunction::GetAttributeNodeNs => {
                let node = self.require_element(dom, receiver)?;
                let namespace = null_namespace_as_none(nullable_string_argument(arguments, 0));
                let local = required_argument(arguments, 1, "getAttributeNodeNS")?
                    .to_js_string()
                    .to_lossy();
                let Some(attribute) =
                    dom.attribute_ns_record(node, namespace.as_deref(), &local)?
                else {
                    return Ok(JsValue::Null);
                };
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(self.realm.attr_wrapper(node, attribute)))
            }
            NativeFunction::HasAttribute => {
                let node = self.require_element(dom, receiver)?;
                let name = required_argument(arguments, 0, "hasAttribute")?.to_js_string();
                Ok(JsValue::Boolean(
                    dom.attribute(node, &(name).to_lossy())?.is_some(),
                ))
            }
            NativeFunction::RemoveAttribute => {
                let node = self.require_element(dom, receiver)?;
                let name = required_argument(arguments, 0, "removeAttribute")?.to_js_string();
                let name = name.to_lossy();
                let had_load_attribute = name.eq_ignore_ascii_case("onload")
                    && dom.attribute_ns(node, None, "onload")?.is_some();
                dom.remove_attribute(node, &name)?;
                if had_load_attribute && dom.attribute_ns(node, None, "onload")?.is_none() {
                    self.body_load_attribute_changed(dom, node, &name)?;
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::AppendChild => {
                let parent = self.require_node(receiver)?;
                let child = self.value_as_node(required_argument(arguments, 0, "appendChild")?)?;
                dom.append_child(parent, child)?;
                self.wrap_node(dom, child)
            }
            NativeFunction::RemoveChild => {
                let parent = self.require_node(receiver)?;
                let child = self.value_as_node(required_argument(arguments, 0, "removeChild")?)?;
                dom.remove_child(parent, child)?;
                self.wrap_node(dom, child)
            }
            NativeFunction::InsertBefore => {
                let parent = self.require_node(receiver)?;
                let child = self.value_as_node(required_argument(arguments, 0, "insertBefore")?)?;
                let reference = match arguments.get(1) {
                    None | Some(JsValue::Null | JsValue::Undefined) => None,
                    Some(value) => Some(self.value_as_node(value)?),
                };
                dom.insert_before(parent, child, reference)?;
                self.wrap_node(dom, child)
            }
            NativeFunction::RemoveNode => {
                let node = self.require_node(receiver)?;
                if let Some(parent) = dom.parent(node) {
                    dom.remove_child(parent, node)?;
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::Contains => {
                let root = self.require_node(receiver)?;
                let candidate = self.value_as_node(required_argument(arguments, 0, "contains")?)?;
                Ok(JsValue::Boolean(dom_contains(dom, root, candidate)))
            }
            NativeFunction::AttachShadow => {
                let host = self.require_node(receiver)?;
                let init = required_argument(arguments, 0, "attachShadow")?.clone();
                let (mode, delegates_focus, slot_assignment) = self.shadow_root_init(dom, &init)?;
                let root = dom.attach_shadow(host, mode, delegates_focus, slot_assignment)?;
                self.wrap_node(dom, root)
            }
            NativeFunction::GetRootNode => {
                let node = self.require_node(receiver)?;
                let composed =
                    self.option_flag(dom, arguments.first(), "composed", "getRootNode")?;
                let root = dom.root_node(node, composed);
                self.wrap_node(dom, root)
            }
            NativeFunction::SlotAssign => {
                let slot = self.require_node(receiver)?;
                let mut nodes = Vec::with_capacity(arguments.len());
                for value in arguments {
                    let node = self.value_as_node(value)?;
                    // A slottable is an element or a text node (DOM §4.2.2.2).
                    if !is_element_node(dom, node) && !is_text_node(dom, node) {
                        return Err(JsError::type_error(
                            "assign arguments must be elements or text nodes",
                        ));
                    }
                    nodes.push(node);
                }
                dom.assign_slot_nodes(slot, &nodes)?;
                Ok(JsValue::Undefined)
            }
            NativeFunction::SlotAssignedNodes | NativeFunction::SlotAssignedElements => {
                let slot = self.require_node(receiver)?;
                let method = if function == NativeFunction::SlotAssignedElements {
                    "assignedElements"
                } else {
                    "assignedNodes"
                };
                let flatten = self.option_flag(dom, arguments.first(), "flatten", method)?;
                let elements_only = function == NativeFunction::SlotAssignedElements;
                let values = dom
                    .assigned_nodes(slot, flatten)
                    .into_iter()
                    .filter(|node| !elements_only || is_element_node(dom, *node))
                    .map(|node| self.wrap_node(dom, node))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            NativeFunction::Matches | NativeFunction::Closest => {
                let node = self.require_element(dom, receiver)?;
                let closest = function == NativeFunction::Closest;
                let method = if closest { "closest" } else { "matches" };
                let selectors = self.parse_selectors(dom, arguments, method)?;
                let context = query_context(dom, node);
                if !closest {
                    return Ok(JsValue::Boolean(matches_selector_list(
                        dom, node, &selectors, &context,
                    )));
                }
                // All ancestors match against the original receiver's scope.
                let mut current = Some(node);
                while let Some(candidate) = current {
                    if matches_selector_list(dom, candidate, &selectors, &context) {
                        return self.wrap_node(dom, candidate);
                    }
                    current = dom.parent(candidate).filter(|id| is_element_node(dom, *id));
                }
                Ok(JsValue::Null)
            }
            NativeFunction::Focus => {
                let node = self.require_node(receiver)?;
                self.focus_element(dom, node)?;
                Ok(JsValue::Undefined)
            }
            NativeFunction::Blur => {
                let node = self.require_node(receiver)?;
                self.blur_element(dom, node)?;
                Ok(JsValue::Undefined)
            }
            NativeFunction::Click => {
                let node = self.require_node(receiver)?;
                self.synthetic_click(dom, node)?;
                Ok(JsValue::Undefined)
            }
            NativeFunction::ClassListAdd => self.class_list_add(dom, receiver, arguments),
            NativeFunction::ClassListRemove => self.class_list_remove(dom, receiver, arguments),
            NativeFunction::ClassListToggle => self.class_list_toggle(dom, receiver, arguments),
            NativeFunction::ClassListContains => self.class_list_contains(dom, receiver, arguments),
            NativeFunction::ClassListItem => self.class_list_item(dom, receiver, arguments),
            NativeFunction::ClassListReplace => self.class_list_replace(dom, receiver, arguments),
            NativeFunction::ClassListToString => self.class_list_to_string(dom, receiver),
            NativeFunction::NamedMapItem
            | NativeFunction::NamedMapGetNamedItem
            | NativeFunction::NamedMapGetNamedItemNs => {
                let Some(ObjectHost::NamedNodeMap(map_node)) = self.realm.host(receiver) else {
                    return Err(JsError::type_error("incompatible attributes receiver"));
                };
                let attribute = if function == NativeFunction::NamedMapItem {
                    let index_result = required_argument(arguments, 0, "item")?
                        .to_js_string()
                        .to_lossy()
                        .parse::<usize>();
                    dom.node(map_node).and_then(|node| match node.kind() {
                        NodeKind::Element(element) => {
                            element.attributes.get(index_result.unwrap_or(usize::MAX))
                        }
                        _ => None,
                    })
                } else if function == NativeFunction::NamedMapGetNamedItemNs {
                    let namespace = null_namespace_as_none(nullable_string_argument(arguments, 0));
                    let local = required_argument(arguments, 1, "getNamedItemNS")?
                        .to_js_string()
                        .to_lossy();
                    dom.attribute_ns_record(map_node, namespace.as_deref(), &local)?
                } else {
                    let key = required_argument(arguments, 0, "getNamedItem")?
                        .to_js_string()
                        .to_lossy();
                    dom.attribute_record(map_node, &key)?
                };
                match attribute {
                    Some(attribute) => {
                        self.ensure_heap_capacity(1)?;
                        Ok(JsValue::Object(
                            self.realm.attr_wrapper(map_node, attribute),
                        ))
                    }
                    None => Ok(JsValue::Null),
                }
            }
            NativeFunction::AttrGetName | NativeFunction::AttrGetValue => {
                let (owner, namespace, local_name, prefix) = match self.realm.host(receiver) {
                    Some(ObjectHost::Attr {
                        owner,
                        namespace,
                        local_name,
                        prefix,
                    }) => (owner, namespace, local_name, prefix),
                    _ => return Err(JsError::type_error("incompatible Attr receiver")),
                };
                let current = dom.attribute_ns_record(owner, namespace.as_deref(), &local_name)?;
                if function == NativeFunction::AttrGetName {
                    Ok(JsValue::String(
                        qualified_attr_name(current, &local_name, prefix.as_deref()).into(),
                    ))
                } else {
                    Ok(JsValue::String(
                        current
                            .map_or_else(String::new, |attribute| attribute.value.clone())
                            .into(),
                    ))
                }
            }
            other => self.dispatch_video_native(dom, other, receiver, arguments),
        };
        // A receiver mismatch on its own is not actionable; naming the entry
        // point turns the error into a usable diagnostic for real pages.
        result.map_err(|error| {
            let message = error.message();
            if message.starts_with("incompatible ")
                && message.ends_with(" method receiver")
                && !message.contains("entry point")
            {
                JsError::type_error(format!("{message} (entry point {function:?})"))
            } else {
                error
            }
        })
    }
}

pub(in crate::runtime) fn dom_contains(dom: &Dom, root: NodeId, candidate: NodeId) -> bool {
    let mut current = Some(candidate);
    while let Some(node) = current {
        if node == root {
            return true;
        }
        current = dom.parent(node);
    }
    false
}

/// Attached wrappers identify the record by namespace/local-name. Existing
/// attribute prefixes are retained by `setAttributeNS` value updates. A
/// missing record retains its original name for now, without modeling full
/// detached `Attr` object identity and lifetime.
pub(in crate::runtime) fn qualified_attr_name(
    current: Option<&render_dom::Attribute>,
    local_name: &str,
    original_prefix: Option<&str>,
) -> String {
    current.map_or_else(
        || {
            original_prefix.map_or_else(
                || local_name.to_owned(),
                |prefix| format!("{prefix}:{local_name}"),
            )
        },
        render_dom::Attribute::qualified_name,
    )
}

pub(in crate::runtime) fn find_body_node(dom: &Dom, root: NodeId) -> Option<NodeId> {
    for child in dom.children(root).unwrap_or_default() {
        if matches!(
            dom.node(*child).map(render_dom::Node::kind),
            Some(NodeKind::Element(element))
                if element.namespace == render_dom::Namespace::Html
                    && element.local_name == "body"
        ) {
            return Some(*child);
        }
        if let Some(found) = find_body_node(dom, *child) {
            return Some(found);
        }
    }
    None
}

pub(in crate::runtime) fn is_valid_property_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
        && name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '-')
}

/// Resolve CSS property name aliases that CSSOM exposes under both spellings.
/// CSS Text 3 §5.3 makes `word-wrap` a legacy name alias for `overflow-wrap`;
/// it is not a separate longhand and serializes under the canonical name.
pub(in crate::runtime) fn canonical_property_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("word-wrap") {
        "overflow-wrap".to_owned()
    } else if name.eq_ignore_ascii_case("grid-gap") {
        "gap".to_owned()
    } else if name.eq_ignore_ascii_case("grid-row-gap") {
        "row-gap".to_owned()
    } else if name.eq_ignore_ascii_case("grid-column-gap") {
        "column-gap".to_owned()
    } else {
        name.to_owned()
    }
}

/// Map a camelCase style member (`backgroundColor`) to its CSS property name.
pub(in crate::runtime) fn css_prop_from_member(property: &str) -> String {
    // CSSOM's legacy `cssFloat` member is the one camelCase name that does not
    // map by inserting hyphens: it is `float`.
    if property == "cssFloat" {
        return "float".to_owned();
    }
    let mut mapped = String::with_capacity(property.len() + 4);
    // CSSOM §6.6.1 exposes the historical lower-case webkit spelling
    // alongside the ordinary Webkit camel-case spelling. In either case
    // the CSS declaration name has a leading vendor hyphen.
    if property
        .strip_prefix("webkit")
        .is_some_and(|tail| tail.starts_with(|c: char| c.is_ascii_uppercase()))
    {
        mapped.push('-');
    }
    for character in property.chars() {
        if character.is_ascii_uppercase() {
            mapped.push('-');
            mapped.push(character.to_ascii_lowercase());
        } else {
            mapped.push(character);
        }
    }
    canonical_property_name(&mapped)
}

/// Map a `dataset` member (`sentryConfig`) to its `data-*` attribute name
/// (`data-sentry-config`) using the `DOMStringMap` camel-case-to-attribute
/// rule. Empty property names have no attribute representation.
pub(in crate::runtime) fn dataset_attribute_from_member(property: &str) -> Option<String> {
    if property.is_empty() {
        return None;
    }
    let mut mapped = String::with_capacity(property.len() + 6);
    mapped.push_str("data-");
    for character in property.chars() {
        if character.is_ascii_uppercase() {
            mapped.push('-');
            mapped.push(character.to_ascii_lowercase());
        } else {
            mapped.push(character);
        }
    }
    Some(mapped)
}

/// The event handler names a `body` element forwards to its Window (HTML, the
/// window-reflecting body element event handler set), without the `on` prefix.
const WINDOW_REFLECTING_BODY_HANDLERS: &[&str] = &[
    "afterprint",
    "beforeprint",
    "beforeunload",
    "blur",
    "error",
    "focus",
    "hashchange",
    "languagechange",
    "load",
    "message",
    "messageerror",
    "offline",
    "online",
    "pagehide",
    "pageshow",
    "popstate",
    "rejectionhandled",
    "resize",
    "storage",
    "unhandledrejection",
    "unload",
];

/// Whether `property` on `node` is one of a `body` element's handlers that
/// forward to the Window. Reading or writing `body.onload` then reads or writes
/// the Window's own `onload`, whether or not the body is connected.
pub(in crate::runtime) fn window_reflecting_body_handler(
    dom: &Dom,
    node: NodeId,
    property: &str,
) -> bool {
    let Some(event_type) = property.strip_prefix("on") else {
        return false;
    };
    if !WINDOW_REFLECTING_BODY_HANDLERS.contains(&event_type) {
        return false;
    }
    matches!(
        dom.node(node).map(render_dom::Node::kind),
        Some(render_dom::NodeKind::Element(element))
            if element.namespace == render_dom::Namespace::Html && element.local_name == "body"
    )
}

/// The content attribute behind an element property that is not reflected by
/// the interface tables in `reflect.rs` (HTML "Reflecting content attributes in IDL attributes"). What remains here is the
/// `Element`-level `id`, the SVG and `MathML` names that have no interface table
/// yet, and the form-control and focus names, whose reflection belongs to those
/// areas. Anything an interface table reflects is looked up there first.
pub(in crate::runtime) fn node_attribute_property(property: &str) -> Option<&str> {
    match property {
        "id" => Some("id"),
        "className" => Some("class"),
        "value" => Some("value"),
        "name" => Some("name"),
        "href" => Some("href"),
        "src" => Some("src"),
        "width" => Some("width"),
        "height" => Some("height"),
        "alt" => Some("alt"),
        "role" => Some("role"),
        "type" => Some("type"),
        "placeholder" => Some("placeholder"),
        "action" => Some("action"),
        "method" => Some("method"),
        "target" => Some("target"),
        "tabIndex" => Some("tabindex"),
        "disabled" => Some("disabled"),
        "selected" => Some("selected"),
        "readOnly" => Some("readonly"),
        "required" => Some("required"),
        "multiple" => Some("multiple"),
        "autofocus" | "autoFocus" => Some("autofocus"),
        _ => None,
    }
}

pub(in crate::runtime) fn node_boolean_property(property: &str) -> bool {
    matches!(
        property,
        "disabled" | "selected" | "readOnly" | "required" | "multiple" | "autofocus" | "autoFocus"
    )
}

/// The `type` IDL attribute of an HTML element whose value is not a plain
/// reflection of its content attribute.
///
/// * `button` (HTML §4.10.6.3): an ASCII-case-insensitive keyword, else
///   `submit`, which is also the value for a missing or invalid attribute.
/// * `input` (HTML §4.10.5.1.1): an ASCII-case-insensitive keyword, else `text`.
/// * `textarea`, `output` and `fieldset` (HTML §4.10.11, §4.10.13, §4.10.15):
///   fixed values that ignore the attribute, since they have no `type` content
///   attribute of their own.
///
/// `None` for every other element, whose `type` reflects its attribute.
pub(in crate::runtime) fn html_element_type(
    local_name: &str,
    attribute: Option<&str>,
) -> Option<String> {
    const INPUT_TYPES: &[&str] = &[
        "hidden",
        "text",
        "search",
        "tel",
        "url",
        "email",
        "password",
        "date",
        "month",
        "week",
        "time",
        "datetime-local",
        "number",
        "range",
        "color",
        "checkbox",
        "radio",
        "file",
        "submit",
        "image",
        "reset",
        "button",
    ];
    let keyword = |allowed: &[&str], default: &str| {
        attribute
            .map(str::to_ascii_lowercase)
            .filter(|value| allowed.contains(&value.as_str()))
            .unwrap_or_else(|| default.to_owned())
    };
    match local_name {
        "button" => Some(keyword(&["submit", "reset", "button"], "submit")),
        "input" => Some(keyword(INPUT_TYPES, "text")),
        "textarea" => Some("textarea".to_owned()),
        "output" => Some("output".to_owned()),
        "fieldset" => Some("fieldset".to_owned()),
        _ => None,
    }
}

/// `DocumentPosition` bitmask values for `compareDocumentPosition`.
pub(in crate::runtime) const DOCUMENT_POSITION_DISCONNECTED: f64 = 1.0;

pub(in crate::runtime) const DOCUMENT_POSITION_PRECEDING: f64 = 2.0;

pub(in crate::runtime) const DOCUMENT_POSITION_FOLLOWING: f64 = 4.0;

pub(in crate::runtime) const DOCUMENT_POSITION_CONTAINS: f64 = 8.0;

pub(in crate::runtime) const DOCUMENT_POSITION_CONTAINED_BY: f64 = 16.0;

/// Source shape of cloned nodes in `clone_node_recursive`.
pub(in crate::runtime) enum CloneSource {
    Element {
        local_name: String,
        attributes: Vec<(String, String)>,
    },
    Text(String),
    Comment(String),
    Fragment,
    /// A copy of a document has its content type and the interface it was made as.
    Document {
        content_type: String,
        interface: &'static str,
    },
    DocumentType {
        name: String,
        public_id: String,
        system_id: String,
    },
}

/// A nullable `DOMString` argument (`WebIDL` §3.2.12): `null` and `undefined`
/// are `None`, anything else is its string value.
pub(super) fn nullable_string_argument(arguments: &[JsValue], index: usize) -> Option<String> {
    match arguments.get(index) {
        None | Some(JsValue::Null | JsValue::Undefined) => None,
        Some(value) => Some(value.to_js_string().to_lossy()),
    }
}

/// DOM §4.9.2: an empty namespace argument means the null namespace.
fn null_namespace_as_none(namespace: Option<String>) -> Option<String> {
    namespace.filter(|uri| !uri.is_empty())
}

/// The XML namespace (Namespaces in XML 1.0 §3) and the XMLNS namespace.
const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

/// Whether `name` is a valid XML `Name` (XML 1.0 §2.3), as the DOM requires of
/// a doctype name and of element names (DOM §4.5, §4.9). Non-ASCII characters
/// are accepted as name characters, so this is an ASCII-accurate check.
pub(in crate::runtime) fn valid_xml_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters.next().is_some_and(|character| {
        character.is_alphabetic() || matches!(character, '_' | ':') || !character.is_ascii()
    }) && characters.all(|character| {
        character.is_alphanumeric()
            || matches!(character, '_' | ':' | '-' | '.' | '\u{b7}')
            || !character.is_ascii()
    })
}

/// Whether `name` is a valid doctype name (DOM §4.5 `createDocumentType`): it
/// contains no ASCII whitespace, no `>` and no NULL. Any other string, the empty
/// string included, is a valid doctype name, which is looser than an XML `Name`.
pub(in crate::runtime) fn valid_doctype_name(name: &str) -> bool {
    !name
        .chars()
        .any(|character| matches!(character, '\t' | '\n' | '\u{c}' | '\r' | ' ' | '>' | '\0'))
}

pub(in crate::runtime) fn valid_html_local_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic() || matches!(character, '_' | ':'))
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | ':' | '-' | '.')
        })
}

impl JsRuntime {
    pub(in crate::runtime) fn image_constructor(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
            return Err(JsError::resource("DOM node creation limit exceeded"));
        }
        self.ensure_heap_capacity(1)?;
        self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
        let image = dom.create_element("img");
        // An image made by script belongs to the document of the realm it is made in.
        if let Some(document) = self.realm_document_node() {
            dom.set_node_document(image, document);
        }
        for (index, name) in [(0, "width"), (1, "height")] {
            if let Some(value) = arguments.get(index)
                && !matches!(value, JsValue::Undefined)
            {
                let number = self.to_number_value(dom, value)?.max(0.0).floor();
                dom.set_attribute(image, name, number.to_string())?;
            }
        }
        self.wrap_node(dom, image)
    }

    // A bounding rect can span blank space between line/page fragments.
    // Existing area-based hit ordering is approximate, but must at least
    // require a real painted fragment rather than a point in that union gap.
    fn geometry_hit_area(&self, raw: u64, border: ElementRect, x: f32, y: f32) -> Option<f32> {
        let projected = self
            .projected_geometry
            .as_ref()
            .and_then(|cache| cache.metrics.get(&raw));
        let (border, x, y) = projected.map_or((border, x, y), |metrics| {
            (metrics.border, x - self.viewport.x, y - self.viewport.y)
        });
        if projected
            .and_then(|metrics| metrics.hit_clip)
            .is_some_and(|clip| {
                x < clip.x || y < clip.y || x >= clip.x + clip.width || y >= clip.y + clip.height
            })
        {
            return None;
        }
        let area = |rect: &ElementRect| {
            (x >= rect.x && y >= rect.y && x < rect.x + rect.width && y < rect.y + rect.height)
                .then_some(rect.width * rect.height)
        };
        if let Some(rects) = projected
            .or_else(|| self.element_metrics.get(&raw))
            .and_then(|metrics| metrics.fragmented_borders.as_ref())
        {
            rects.iter().filter_map(area).min_by(f32::total_cmp)
        } else {
            area(&border)
        }
    }

    pub(in crate::runtime) fn element_rect_value(&mut self, node: NodeId) -> JsValue {
        if let Some(rect) = self
            .projected_element_metrics(node)
            .map(|metrics| metrics.border)
        {
            return self.rect_value(rect);
        }
        let Some(mut rect) = self.element_geometry.get(&node.as_u64()).copied() else {
            return self.rect_value(ElementRect::default());
        };
        rect.x -= self.viewport.x;
        rect.y -= self.viewport.y;
        self.rect_value(rect)
    }

    pub(in crate::runtime) fn rect_value(&mut self, rect: ElementRect) -> JsValue {
        // A real `DOMRectReadOnly` when the prelude has one: the values are
        // the same, but the object answers `instanceof DOMRectReadOnly` and
        // carries the interface's toStringTag, as the platform's does.
        if let Some(JsValue::Object(constructor)) = self.realm.global("DOMRectReadOnly")
            && let Some(JsValue::Object(prototype)) =
                self.realm.get_property(constructor, "prototype")
        {
            // A heap that cannot take one more object falls back to the
            // plain object below, which reads the same for every property.
            if self.ensure_heap_capacity(1).is_ok() {
                let object = self
                    .realm
                    .allocate(JsObject::with_host(Some(prototype), ObjectHost::Ordinary));
                for (name, value) in [
                    ("x", rect.x),
                    ("y", rect.y),
                    ("width", rect.width),
                    ("height", rect.height),
                ] {
                    self.realm.set_property(
                        object,
                        name.to_owned(),
                        JsValue::Number(f64::from(value)),
                    );
                }
                return JsValue::Object(object);
            }
        }
        let object = self.realm.create_ordinary_object();
        for (name, value) in [
            ("x", rect.x),
            ("y", rect.y),
            ("width", rect.width),
            ("height", rect.height),
            ("top", rect.y),
            ("right", rect.x + rect.width),
            ("bottom", rect.y + rect.height),
            ("left", rect.x),
        ] {
            self.realm
                .set_property(object, name.to_owned(), JsValue::Number(f64::from(value)));
        }
        JsValue::Object(object)
    }

    /// HTML fragment parsing uses the receiving element's namespace, local
    /// name, and attributes, not an implicit HTML document. This preserves
    /// leading whitespace, table insertion modes, RCDATA and raw-text contexts,
    /// and foreign content integration points. A `ShadowRoot` uses its host;
    /// a non-element parent (such as an `outerHTML` `DocumentFragment` parent)
    /// falls back to the standard synthetic body. The runtime currently exposes
    /// standards mode for all documents, matching the default context mode.
    fn markup_fragment_context(dom: &Dom, node: NodeId) -> render_html::FragmentContext {
        let context = match dom.node(node).map(render_dom::Node::kind) {
            Some(NodeKind::ShadowRoot(root)) => root.host,
            _ => node,
        };
        let Some(NodeKind::Element(element)) = dom.node(context).map(render_dom::Node::kind) else {
            return render_html::FragmentContext::html("body");
        };
        render_html::FragmentContext {
            namespace: element.namespace.clone(),
            local_name: element.local_name.clone(),
            attributes: element
                .attributes
                .iter()
                .filter(|attr| attr.namespace.is_none())
                .map(|attr| render_html::AttributeToken {
                    name: attr.local_name.clone(),
                    value: attr.value.clone(),
                })
                .collect(),
            quirks_mode: render_html::QuirksMode::NoQuirks,
        }
    }

    /// Parse an `innerHTML` fragment and replace `target`'s children with it.
    ///
    /// The source is parsed in the actual element fragment context, then
    /// imported node by node into a detached scratch
    /// parent so limits apply. Only once every node copied cleanly are the
    /// target's original children replaced; a failed import leaves the DOM
    /// untouched.
    ///
    /// # Errors
    ///
    /// Returns resource-limit errors when importing exceeds the configured
    /// DOM-node budget, and DOM errors when splicing fails.
    pub(in crate::runtime) fn set_inner_html(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
        source: &str,
    ) -> Result<(), JsError> {
        let context = Self::markup_fragment_context(dom, target);
        let scratch = render_html::parse_html_fragment_with_scripting(source, &context, true);
        let target = dom.template_contents(target).unwrap_or(target);

        let staging = dom.create_element("fragment");
        for child in scratch
            .dom
            .children(scratch.fragment)
            .unwrap_or_default()
            .to_vec()
        {
            self.import_dom_subtree(dom, &scratch.dom, child, staging, true)?;
        }

        let old_children = dom.children(target).unwrap_or_default().to_vec();
        for child in old_children {
            dom.remove_child(target, child)?;
        }
        while let Some(child) = dom.children(staging).and_then(<[NodeId]>::first).copied() {
            dom.insert_before(target, child, None)?;
        }
        Ok(())
    }

    /// Parse an `outerHTML` fragment and replace `target` itself with it.
    ///
    /// Detached elements are unchanged; replacing a Document child is
    /// rejected before any mutation happens.
    pub(in crate::runtime) fn set_outer_html(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
        source: &str,
    ) -> Result<(), JsError> {
        if target == dom.document() {
            return Err(self.dom_exception(
                DomExceptionName::NoModificationAllowed,
                "outerHTML cannot replace the document node",
            ));
        }
        // HTML fragment-replacement rules: a detached element is a no-op,
        // a Document parent cannot be replaced, and a DocumentFragment
        // (including a shadow root) uses a synthetic HTML body context.
        let Some(parent) = dom.parent(target) else {
            return Ok(());
        };
        if matches!(
            dom.node(parent).map(render_dom::Node::kind),
            Some(NodeKind::Document)
        ) {
            return Err(self.dom_exception(
                DomExceptionName::NoModificationAllowed,
                "outerHTML cannot replace a child of Document",
            ));
        }
        let context = if matches!(
            dom.node(parent).map(render_dom::Node::kind),
            Some(NodeKind::DocumentFragment | NodeKind::ShadowRoot(_))
        ) {
            render_html::FragmentContext::html("body")
        } else {
            Self::markup_fragment_context(dom, parent)
        };
        let scratch = render_html::parse_html_fragment_with_scripting(source, &context, true);

        let staging = dom.create_element("fragment");
        for child in scratch
            .dom
            .children(scratch.fragment)
            .unwrap_or_default()
            .to_vec()
        {
            self.import_dom_subtree(dom, &scratch.dom, child, staging, true)?;
        }

        let next_sibling = dom.next_sibling(target);
        dom.remove_child(parent, target)?;
        while let Some(child) = dom.children(staging).and_then(<[NodeId]>::first).copied() {
            dom.insert_before(parent, child, next_sibling)?;
        }
        Ok(())
    }

    /// `node.cloneNode(deep)`: structural copy inside the same arena.
    pub(in crate::runtime) fn clone_node_value(
        &mut self,
        dom: &mut Dom,
        node: NodeId,
        deep: bool,
    ) -> Result<JsValue, JsError> {
        let copy = self.clone_node_recursive(dom, node, deep)?;
        self.wrap_node(dom, copy)
    }

    pub(in crate::runtime) fn clone_node_recursive(
        &mut self,
        dom: &mut Dom,
        node: NodeId,
        deep: bool,
    ) -> Result<NodeId, JsError> {
        if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
            return Err(JsError::resource("DOM node creation limit exceeded"));
        }
        let source = match dom.node(node).map(render_dom::Node::kind) {
            Some(NodeKind::Element(element)) => CloneSource::Element {
                local_name: element.local_name.clone(),
                attributes: element
                    .attributes
                    .iter()
                    .map(|attribute| (attribute.local_name.clone(), attribute.value.clone()))
                    .collect(),
            },
            Some(NodeKind::Text(data)) => CloneSource::Text(data.clone()),
            Some(NodeKind::Comment(data)) => CloneSource::Comment(data.clone()),
            Some(NodeKind::DocumentFragment) => CloneSource::Fragment,
            Some(NodeKind::Document) => CloneSource::Document {
                content_type: dom.content_type(node).to_owned(),
                interface: self
                    .created_document(node)
                    .map_or("HTMLDocument", |created| created.interface),
            },
            Some(NodeKind::DocumentType(doctype)) => CloneSource::DocumentType {
                name: doctype.name.clone(),
                public_id: doctype.public_id.clone(),
                system_id: doctype.system_id.clone(),
            },
            // Every other node kind this engine models is cloneable here, and a
            // shadow root is refused (DOM §4.5 `cloneNode`).
            _ => {
                return Err(self.dom_exception(
                    DomExceptionName::NotSupported,
                    "this node type cannot be cloned here",
                ));
            }
        };
        let is_document = matches!(source, CloneSource::Document { .. });
        let copy = match source {
            CloneSource::Element {
                local_name,
                attributes,
            } => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                let copy = dom.create_element(local_name);
                for (name, value) in attributes {
                    dom.set_attribute(copy, name, value)?;
                }
                dom.copy_input_checked_state_for_clone(node, copy);
                if dom.script_already_started(node) {
                    dom.mark_script_started(copy);
                }
                copy
            }
            CloneSource::Text(data) => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                dom.create_text(data)
            }
            CloneSource::Comment(data) => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                dom.create_comment(data)
            }
            CloneSource::Fragment => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                dom.create_document_fragment()
            }
            CloneSource::Document {
                content_type,
                interface,
            } => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                self.make_document(dom, &content_type, interface)
            }
            CloneSource::DocumentType {
                name,
                public_id,
                system_id,
            } => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                dom.create_document_type(name, public_id, system_id)
            }
        };
        // A copy is in the node document of the node it copies. A document copy
        // is its own node document, which `make_document` set.
        if let (false, Some(owner)) = (is_document, dom.node_document(node)) {
            dom.set_node_document(copy, owner);
        }
        let children = if deep {
            dom.children(node).unwrap_or_default().to_vec()
        } else {
            Vec::new()
        };
        for child in children {
            let child_copy = self.clone_node_recursive(dom, child, true)?;
            dom.append_child(copy, child_copy)?;
        }
        Ok(copy)
    }

    pub(in crate::runtime) fn import_dom_subtree(
        &mut self,
        target: &mut Dom,
        source: &Dom,
        node: NodeId,
        parent: NodeId,
        deep: bool,
    ) -> Result<(), JsError> {
        if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
            return Err(JsError::resource("DOM node creation limit exceeded"));
        }
        let imported = match source.node(node).map(render_dom::Node::kind) {
            Some(NodeKind::Element(element)) => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                // DOM §4.2.3: import must preserve the source node's namespace
                // and qualified name. Re-creating every element as HTML turned
                // an `innerHTML`-inserted `<svg>` into an unknown HTML element:
                // inline-SVG discovery skipped it, its `viewBox` was folded to
                // `viewbox`, and it laid out at 0x0. Bing's Rewards medallion
                // is inserted that way, so its icon never painted.
                let copy = if element.namespace == render_dom::Namespace::Html {
                    target.create_element(element.local_name.clone())
                } else {
                    target.create_element_qualified(
                        element.namespace.clone(),
                        element.prefix.clone(),
                        element.local_name.clone(),
                    )
                };
                // Scripts produced by innerHTML and outerHTML are inert even
                // if the application later adopts or clones them.
                if element.local_name == "script" {
                    target.mark_script_started(copy);
                }
                for attribute in &element.attributes {
                    if let Some(namespace) = &attribute.namespace {
                        target.set_attribute_ns(
                            copy,
                            Some(namespace.as_str()),
                            attribute.prefix.as_deref(),
                            attribute.local_name.clone(),
                            attribute.value.clone(),
                        )?;
                    } else {
                        target.set_attribute(
                            copy,
                            attribute.local_name.clone(),
                            attribute.value.clone(),
                        )?;
                    }
                }
                copy
            }
            Some(NodeKind::Text(data)) => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                target.create_text(data.clone())
            }
            Some(NodeKind::Comment(data)) => {
                self.ensure_heap_capacity(1)?;
                self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
                target.create_comment(data.clone())
            }
            // DocumentType / ProcessingInstruction nodes have no meaning
            // inside an element fragment.
            _ => return Ok(()),
        };
        target.append_child(parent, imported)?;
        if deep {
            // Template contents are separate inert fragments, not ordinary
            // element children. Copy them into the corresponding new fragment.
            let source_parent = source.template_contents(node).unwrap_or(node);
            let target_parent = target.template_contents(imported).unwrap_or(imported);
            for child in source.children(source_parent).unwrap_or_default().to_vec() {
                self.import_dom_subtree(target, source, child, target_parent, true)?;
            }
        }
        Ok(())
    }

    fn query_snapshot(
        &mut self,
        dom: &Dom,
        root: NodeId,
        selectors: Rc<render_css::selector::SelectorList>,
    ) -> Vec<NodeId> {
        const MAX_ENTRIES: usize = 8;
        const MAX_MATCHES: usize = 128;
        let revision = dom.revision();
        if let Some(hit) = self.query_snapshots.iter().rev().find(|entry| {
            entry.revision == revision
                && entry.root == root
                && Rc::ptr_eq(&entry.selectors, &selectors)
        }) {
            return hit.nodes.clone();
        }
        let nodes = select_all(dom, root, &selectors, &query_context(dom, root));
        // Only short selectors interned by parse_selectors have another owner.
        // Never retain a live JS object or share the NodeList wrapper across calls.
        if nodes.len() <= MAX_MATCHES
            && Rc::strong_count(&selectors) > 1
            && selectors.depends_only_on_tree()
        {
            if self.query_snapshots.len() == MAX_ENTRIES {
                self.query_snapshots.pop_front();
            }
            self.query_snapshots
                .push_back(crate::runtime::QuerySnapshot {
                    revision,
                    root,
                    selectors,
                    nodes: nodes.clone(),
                });
        }
        nodes
    }

    /// Convert the argument on every call, including cache hits. Web IDL
    /// string conversion can run page code and change the DOM or throw.
    fn parse_selectors(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
        function: &str,
    ) -> Result<Rc<render_css::selector::SelectorList>, JsError> {
        const MAX_ENTRIES: usize = 64;
        const MAX_UNITS: usize = 256;
        let key = self.to_string_value(dom, required_argument(arguments, 0, function)?)?;
        let cacheable = key.len() <= MAX_UNITS;
        if cacheable && let Some(list) = self.selector_cache.get(&key) {
            return Ok(Rc::clone(list));
        }
        let selector = key.to_lossy();
        let list = Rc::new(parse_selector_list(&selector).map_err(|error| {
            self.dom_exception(
                DomExceptionName::Syntax,
                format!("{function}: {selector:?} is not a valid selector: {error}"),
            )
        })?);
        if cacheable {
            if self.selector_cache.len() >= MAX_ENTRIES {
                self.selector_cache.clear();
                self.query_snapshots.clear();
            }
            self.selector_cache.insert(key, Rc::clone(&list));
        }
        Ok(list)
    }

    pub(in crate::runtime) fn query_root(&self, object: ObjectId) -> Result<NodeId, JsError> {
        match self.realm.host(object) {
            Some(ObjectHost::Document(document) | ObjectHost::Node(document)) => Ok(document),
            _ => Err(JsError::type_error(
                "querySelector method called on a non-Document/non-Element object",
            )),
        }
    }

    pub(in crate::runtime) fn find_element_by_tag(
        &mut self,
        dom: &Dom,
        root: NodeId,
        tag: &str,
    ) -> Result<Option<NodeId>, JsError> {
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            self.consume_step()?;
            if let Some(NodeKind::Element(data)) = dom.node(node).map(render_dom::Node::kind)
                && data.local_name.eq_ignore_ascii_case(tag)
            {
                return Ok(Some(node));
            }
            pending.extend(dom.children(node).unwrap_or_default().iter().rev());
        }
        Ok(None)
    }

    /// DOM §4.9.1 "validate and extract": the namespace (`""` is null), prefix
    /// and local name for a qualified name in a namespace. A malformed name is
    /// an `InvalidCharacterError`, and a prefix and namespace that disagree are
    /// a `NamespaceError`.
    pub(in crate::runtime) fn validate_and_extract(
        &mut self,
        namespace: Option<&str>,
        qualified_name: &str,
    ) -> Result<(Option<String>, Option<String>, String), JsError> {
        let namespace = namespace.filter(|uri| !uri.is_empty());
        let (prefix, local) = match qualified_name.split_once(':') {
            Some((prefix, local)) => (Some(prefix), local),
            None => (None, qualified_name),
        };
        let well_formed = valid_xml_name(local)
            && !local.contains(':')
            && prefix.is_none_or(|prefix| valid_xml_name(prefix) && !prefix.contains(':'));
        if !well_formed {
            return Err(self.dom_exception(
                DomExceptionName::InvalidCharacter,
                format!("{qualified_name:?} is not a valid qualified name"),
            ));
        }
        let xmlns_name = prefix == Some("xmlns") || qualified_name == "xmlns";
        let namespace_error = (prefix.is_some() && namespace.is_none())
            || (prefix == Some("xml") && namespace != Some(XML_NAMESPACE))
            || (xmlns_name != (namespace == Some(XMLNS_NAMESPACE)));
        if namespace_error {
            return Err(self.dom_exception(
                DomExceptionName::Namespace,
                format!("{qualified_name:?} does not match its namespace"),
            ));
        }
        Ok((
            namespace.map(str::to_owned),
            prefix.map(str::to_owned),
            local.to_owned(),
        ))
    }
    /// `document.title` (HTML "The title element"): the text of the first `title` element in
    /// tree order, with ASCII whitespace stripped and collapsed; "" when there is
    /// no title element.
    pub(in crate::runtime) fn document_title(
        &mut self,
        dom: &Dom,
        document: NodeId,
    ) -> Result<String, JsError> {
        Ok(match self.find_element_by_tag(dom, document, "title")? {
            Some(title) => self
                .text_content(dom, title)?
                .split_ascii_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            None => String::new(),
        })
    }

    /// Assign `document.title`: the first `title` element's text is replaced. With
    /// no title element, a new one is appended to `head`, and a document without a
    /// head is left unchanged.
    pub(in crate::runtime) fn set_document_title(
        &mut self,
        dom: &mut Dom,
        document: NodeId,
        text: String,
    ) -> Result<(), JsError> {
        let title = if let Some(title) = self.find_element_by_tag(dom, document, "title")? {
            title
        } else {
            let Some(head) = self.find_element_by_tag(dom, document, "head")? else {
                return Ok(());
            };
            let title = dom.create_element("title");
            dom.append_child(head, title)?;
            title
        };
        self.set_text_content(dom, title, text)
    }

    /// The token set of an element's `class` attribute: the ordered set of its
    /// ASCII-whitespace-separated tokens, first occurrence wins (DOM §4.7).
    pub(in crate::runtime) fn class_list_tokens(
        dom: &Dom,
        node: NodeId,
    ) -> Result<Vec<String>, JsError> {
        let value = Self::class_list_value(dom, node)?;
        let mut tokens: Vec<String> = Vec::new();
        for token in value.split_ascii_whitespace() {
            if !tokens.iter().any(|existing| existing == token) {
                tokens.push(token.to_owned());
            }
        }
        Ok(tokens)
    }

    /// The literal `class` attribute value, or the empty string when absent.
    pub(in crate::runtime) fn class_list_value(dom: &Dom, node: NodeId) -> Result<String, JsError> {
        Ok(dom.attribute(node, "class")?.unwrap_or_default().to_owned())
    }

    /// `dataset.member` read: the value of the mapped `data-*` attribute.
    ///
    /// `None` means the member is not visible (no matching attribute, or the
    /// property name has no `data-*` representation) and the ordinary
    /// prototype-chain lookup should answer instead.
    pub(in crate::runtime) fn dataset_member_attribute_value(
        dom: &Dom,
        node: NodeId,
        property: &str,
    ) -> Result<Option<String>, JsError> {
        let Some(name) = dataset_attribute_from_member(property) else {
            return Ok(None);
        };
        Ok(dom.attribute(node, &name)?.map(str::to_owned))
    }

    /// `dataset.member = value` write-through: stores a stringified copy in
    /// the mapped `data-*` attribute so `getAttribute` observes the write.
    pub(in crate::runtime) fn set_dataset_member(
        &mut self,
        dom: &mut Dom,
        node: NodeId,
        property: &str,
        value: &JsValue,
    ) -> Result<(), JsError> {
        let Some(name) = dataset_attribute_from_member(property) else {
            return Err(self.dom_exception(
                DomExceptionName::Syntax,
                format!("{property:?} is not a valid dataset property name"),
            ));
        };
        Ok(dom.set_attribute(node, &name, value.to_js_string().to_lossy())?)
    }

    /// `delete dataset.member`: removes the mapped `data-*` attribute and
    /// reports whether it existed.
    pub(in crate::runtime) fn delete_dataset_member(
        dom: &mut Dom,
        node: NodeId,
        property: &str,
    ) -> Result<bool, JsError> {
        let Some(name) = dataset_attribute_from_member(property) else {
            return Ok(false);
        };
        if dom.attribute(node, &name)?.is_some() {
            dom.remove_attribute(node, &name)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(in crate::runtime) fn require_class_list(
        &self,
        object: ObjectId,
    ) -> Result<NodeId, JsError> {
        match self.realm.host(object) {
            Some(ObjectHost::ClassList(node)) => Ok(node),
            _ => Err(JsError::type_error("incompatible DOMTokenList receiver")),
        }
    }

    /// The `DOMTokenList` argument check: DOM Standard §"validate and extract"
    /// throws an `InvalidCharacterError` `DOMException` "if token is the empty
    /// string or contains ASCII whitespace".
    pub(in crate::runtime) fn class_list_token(
        &mut self,
        arguments: &[JsValue],
        index: usize,
        function: &str,
    ) -> Result<String, JsError> {
        let token = required_argument(arguments, index, function)?
            .to_js_string()
            .to_lossy();
        if token.is_empty()
            || token
                .chars()
                .any(|character| character.is_ascii_whitespace())
        {
            return Err(self.dom_exception(
                DomExceptionName::InvalidCharacter,
                format!("{function} token must be non-empty and contain no ASCII whitespace"),
            ));
        }
        Ok(token)
    }

    /// DOM §4.7 "update steps": write the serialized token set back to the
    /// `class` attribute. The steps run after every change the specification
    /// makes, so the attribute is normalised even when a call changes nothing.
    fn class_list_update(dom: &mut Dom, node: NodeId, tokens: &[String]) -> Result<(), JsError> {
        if tokens.is_empty() && dom.attribute(node, "class")?.is_none() {
            return Ok(());
        }
        dom.set_attribute(node, "class", tokens.join(" "))?;
        Ok(())
    }

    pub(in crate::runtime) fn class_list_add(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_class_list(receiver)?;
        let mut tokens = Self::class_list_tokens(dom, node)?;
        // Every token is validated before the attribute is written, so a
        // rejected token leaves the attribute untouched.
        for index in 0..arguments.len() {
            let token = self.class_list_token(arguments, index, "classList.add")?;
            if !tokens.contains(&token) {
                tokens.push(token);
            }
        }
        Self::class_list_update(dom, node, &tokens)?;
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn class_list_remove(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_class_list(receiver)?;
        let mut tokens = Self::class_list_tokens(dom, node)?;
        for index in 0..arguments.len() {
            let token = self.class_list_token(arguments, index, "classList.remove")?;
            tokens.retain(|candidate| candidate != &token);
        }
        Self::class_list_update(dom, node, &tokens)?;
        Ok(JsValue::Undefined)
    }

    /// DOM §4.7 `toggle(token, force)`. An omitted or `undefined` `force` is
    /// "not given", and the update steps run only when the set changed.
    pub(in crate::runtime) fn class_list_toggle(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_class_list(receiver)?;
        let token = self.class_list_token(arguments, 0, "classList.toggle")?;
        let mut tokens = Self::class_list_tokens(dom, node)?;
        let present = tokens.contains(&token);
        let keep = match arguments.get(1) {
            None | Some(JsValue::Undefined) => !present,
            Some(force) => force.is_truthy(),
        };
        if keep != present {
            if keep {
                tokens.push(token);
            } else {
                tokens.retain(|candidate| candidate != &token);
            }
            Self::class_list_update(dom, node, &tokens)?;
        }
        Ok(JsValue::Boolean(keep))
    }

    /// DOM §4.7 `replace(token, newToken)`: swap `token` for `newToken` at its
    /// position, keeping the set free of duplicates, and report whether
    /// `token` was present.
    pub(in crate::runtime) fn class_list_replace(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_class_list(receiver)?;
        let token = self.class_list_token(arguments, 0, "classList.replace")?;
        let new_token = self.class_list_token(arguments, 1, "classList.replace")?;
        let tokens = Self::class_list_tokens(dom, node)?;
        let Some(position) = tokens.iter().position(|candidate| candidate == &token) else {
            return Ok(JsValue::Boolean(false));
        };
        let mut replaced: Vec<String> = Vec::with_capacity(tokens.len());
        for (index, candidate) in tokens.into_iter().enumerate() {
            if index == position {
                if !replaced.contains(&new_token) {
                    replaced.push(new_token.clone());
                }
            } else if candidate != token && candidate != new_token {
                replaced.push(candidate);
            }
        }
        Self::class_list_update(dom, node, &replaced)?;
        Ok(JsValue::Boolean(true))
    }

    pub(in crate::runtime) fn class_list_contains(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_class_list(receiver)?;
        let token = self.class_list_token(arguments, 0, "classList.contains")?;
        Ok(JsValue::Boolean(
            Self::class_list_tokens(dom, node)?
                .iter()
                .any(|candidate| candidate == &token),
        ))
    }

    pub(in crate::runtime) fn class_list_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let node = self.require_class_list(receiver)?;
        let index = unsigned_long(
            self.to_number_value(dom, required_argument(arguments, 0, "classList.item")?)?,
        ) as usize;
        Ok(Self::class_list_tokens(dom, node)?
            .get(index)
            .cloned()
            .map_or(JsValue::Null, |token| {
                JsValue::String(JsString::from(token))
            }))
    }

    /// The `DOMTokenList` stringifier is its `value`: the attribute's literal
    /// value, not the serialized token set (DOM §4.7).
    pub(in crate::runtime) fn class_list_to_string(
        &self,
        dom: &Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let node = self.require_class_list(receiver)?;
        Ok(JsValue::String((Self::class_list_value(dom, node)?).into()))
    }

    /// The first element, in tree order, among the descendants of `root` whose
    /// `id` is `id` (DOM §4.2.6.2 `getElementById`). `root` itself is excluded.
    pub(in crate::runtime) fn find_element_by_id_within(
        &mut self,
        dom: &Dom,
        root: NodeId,
        id: &str,
    ) -> Result<Option<NodeId>, JsError> {
        let mut pending: Vec<NodeId> = dom
            .children(root)
            .unwrap_or_default()
            .iter()
            .rev()
            .copied()
            .collect();
        while let Some(node) = pending.pop() {
            self.consume_step()?;
            if matches!(
                dom.node(node).map(render_dom::Node::kind),
                Some(NodeKind::Element(_))
            ) && dom.attribute(node, "id")? == Some(id)
            {
                return Ok(Some(node));
            }
            if let Some(children) = dom.children(node) {
                pending.extend(children.iter().rev().copied());
            }
        }
        Ok(None)
    }

    pub(in crate::runtime) fn text_content(
        &mut self,
        dom: &Dom,
        node: NodeId,
    ) -> Result<String, JsError> {
        let Some(root) = dom.node(node) else {
            return Err(JsError::dom("DOM wrapper refers to an unknown node"));
        };
        if let NodeKind::Text(data)
        | NodeKind::Comment(data)
        | NodeKind::ProcessingInstruction { data, .. } = root.kind()
        {
            return Ok(data.clone());
        }
        let mut result = String::new();
        let mut pending = root.children().iter().rev().copied().collect::<Vec<_>>();
        while let Some(candidate) = pending.pop() {
            self.consume_step()?;
            let Some(current) = dom.node(candidate) else {
                continue;
            };
            if let NodeKind::Text(data) = current.kind() {
                result.push_str(data);
            }
            pending.extend(current.children().iter().rev());
        }
        Ok(result)
    }

    pub(in crate::runtime) fn set_text_content(
        &mut self,
        dom: &mut Dom,
        node: NodeId,
        value: String,
    ) -> Result<(), JsError> {
        let kind = dom
            .node(node)
            .map(render_dom::Node::kind)
            .ok_or_else(|| JsError::dom("DOM wrapper refers to an unknown node"))?;
        if matches!(
            kind,
            NodeKind::Text(_) | NodeKind::Comment(_) | NodeKind::ProcessingInstruction { .. }
        ) {
            dom.set_character_data(node, value)?;
            return Ok(());
        }
        if !matches!(
            kind,
            NodeKind::Element(_) | NodeKind::DocumentFragment | NodeKind::ShadowRoot(_)
        ) {
            return Ok(());
        }
        let children = dom.children(node).unwrap_or_default().to_vec();
        for child in children {
            self.consume_step()?;
            dom.remove_child(node, child)?;
        }
        if !value.is_empty() {
            if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
                return Err(JsError::resource("DOM node creation limit exceeded"));
            }
            self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
            let text = dom.create_text(value);
            dom.append_child(node, text)?;
        }
        Ok(())
    }

    /// One boolean member of an options dictionary (`WebIDL` §3.10.23): `undefined`
    /// and `null` leave the dictionary empty, so the member is `false`; any other
    /// non-object is a conversion failure.
    pub(in crate::runtime) fn option_flag(
        &mut self,
        dom: &mut Dom,
        options: Option<&JsValue>,
        member: &str,
        method: &str,
    ) -> Result<bool, JsError> {
        match options {
            None | Some(JsValue::Null | JsValue::Undefined) => Ok(false),
            Some(JsValue::Object(object)) => {
                let object = *object;
                Ok(self.get_member(dom, object, member)?.is_truthy())
            }
            Some(_) => Err(JsError::type_error(format!(
                "{method} options must be an object"
            ))),
        }
    }

    /// The `ShadowRootInit` dictionary of `attachShadow` (DOM §4.2.2): the
    /// required `mode`, and the `delegatesFocus` and `slotAssignment` members.
    /// `clonable`, `serializable` and `customElementRegistry` are not
    /// implemented, so they are not read.
    pub(in crate::runtime) fn shadow_root_init(
        &mut self,
        dom: &mut Dom,
        init: &JsValue,
    ) -> Result<
        (
            render_dom::ShadowRootMode,
            bool,
            render_dom::SlotAssignmentMode,
        ),
        JsError,
    > {
        let object = match init {
            JsValue::Object(object) => *object,
            JsValue::Undefined | JsValue::Null => {
                return Err(JsError::type_error(
                    "attachShadow requires a ShadowRootInit with a mode",
                ));
            }
            _ => {
                return Err(JsError::type_error(
                    "attachShadow init must be a ShadowRootInit object",
                ));
            }
        };
        let mode_value = self.get_member(dom, object, "mode")?;
        let mode = match mode_value.to_js_string().to_lossy().as_str() {
            "open" => render_dom::ShadowRootMode::Open,
            "closed" => render_dom::ShadowRootMode::Closed,
            _ => {
                return Err(JsError::type_error(
                    "ShadowRootMode must be \"open\" or \"closed\"",
                ));
            }
        };
        let delegates_focus = self.get_member(dom, object, "delegatesFocus")?.is_truthy();
        let slot_value = self.get_member(dom, object, "slotAssignment")?;
        let slot_assignment = match slot_value {
            JsValue::Undefined => render_dom::SlotAssignmentMode::Named,
            value => match value.to_js_string().to_lossy().as_str() {
                "manual" => render_dom::SlotAssignmentMode::Manual,
                "named" => render_dom::SlotAssignmentMode::Named,
                _ => {
                    return Err(JsError::type_error(
                        "SlotAssignmentMode must be \"manual\" or \"named\"",
                    ));
                }
            },
        };
        Ok((mode, delegates_focus, slot_assignment))
    }

    pub(in crate::runtime) fn require_document(&self, object: ObjectId) -> Result<NodeId, JsError> {
        match self.realm.host(object) {
            Some(ObjectHost::Document(document)) => Ok(document),
            _ => Err(JsError::type_error("incompatible Document method receiver")),
        }
    }

    pub(in crate::runtime) fn require_node(&self, object: ObjectId) -> Result<NodeId, JsError> {
        match self.realm.host(object) {
            // Document is a Node in the DOM spec; wrappers host it under its
            // own variant, and real pages pass `document` to Node-taking
            // APIs such as `MutationObserver.prototype.observe`.
            Some(ObjectHost::Node(node) | ObjectHost::Document(node)) => Ok(node),
            _ => Err(JsError::type_error("incompatible Node method receiver")),
        }
    }

    pub(in crate::runtime) fn require_element(
        &self,
        dom: &Dom,
        object: ObjectId,
    ) -> Result<NodeId, JsError> {
        let node = self.require_node(object)?;
        if is_element_node(dom, node) {
            Ok(node)
        } else {
            Err(JsError::type_error("incompatible Element method receiver"))
        }
    }

    /// Strict "Type(value) is Object" test for the operations that genuinely
    /// reject non-objects: `Proxy`/`new Proxy` targets, callable callback
    /// arguments, `in` right-hand sides, `instanceof` right-hand sides, DOM
    /// node receivers, and the entries of a `Map` constructor iterable.
    ///
    /// Operations whose spec text starts with `ToObject` must not use this;
    /// they call [`JsRuntime::to_object`], which boxes primitives.
    pub(in crate::runtime) fn require_object(value: &JsValue) -> Result<ObjectId, JsError> {
        match value {
            JsValue::Object(object) => Ok(*object),
            JsValue::Null | JsValue::Undefined => Err(JsError::type_error(
                "cannot access a property of null or undefined",
            )),
            _ => Err(JsError::type_error("value is not an object")),
        }
    }

    pub(in crate::runtime) fn value_as_node(&self, value: &JsValue) -> Result<NodeId, JsError> {
        let JsValue::Object(object) = value else {
            return Err(JsError::type_error("argument is not a Node"));
        };
        self.require_node(*object)
    }

    /// `new Text(data)`, `new Comment(data)`, `new DocumentFragment()`.
    pub(in crate::runtime) fn construct_dom_node(
        &mut self,
        dom: &mut Dom,
        kind: DomNodeKind,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if self.dom_nodes_created >= self.limits.max_dom_nodes_created {
            return Err(JsError::resource("DOM node creation limit exceeded"));
        }
        self.dom_nodes_created = self.dom_nodes_created.saturating_add(1);
        let data = match (kind, arguments.first()) {
            (DomNodeKind::Text | DomNodeKind::Comment, Some(value))
                if !matches!(value, JsValue::Undefined) =>
            {
                self.to_string_value(dom, value)?
            }
            _ => JsString::default(),
        };
        let node = match kind {
            DomNodeKind::Text => dom.create_text(data.to_lossy()),
            DomNodeKind::Comment => dom.create_comment(data.to_lossy()),
            DomNodeKind::Fragment => dom.create_document_fragment(),
            DomNodeKind::Document => return self.construct_document(dom),
        };
        // DOM §4.4: a node made by a constructor belongs to the document of the
        // global object it is made in, which is the running realm's document.
        if let Some(document) = self.realm_document_node() {
            dom.set_node_document(node, document);
        }
        self.wrap_node(dom, node)
    }

    pub(in crate::runtime) fn wrap_node(
        &mut self,
        dom: &Dom,
        node: NodeId,
    ) -> Result<JsValue, JsError> {
        // A wrapper belongs to the realm of the document that owns its node, so a
        // node of a nested document gets that document's prototypes and identity.
        let owner = self.realm_of_node(dom, node);
        if owner != self.realm.current_realm() {
            return self.with_realm(owner, |runtime| runtime.wrap_node(dom, node));
        }
        if matches!(
            dom.node(node).map(render_dom::Node::kind),
            Some(NodeKind::Document)
        ) {
            if self.realm_document_node() == Some(node) {
                return Ok(JsValue::Object(self.realm.document_object()));
            }
            // Another document, made by script or a copy of one, has its own wrapper.
            self.ensure_heap_capacity(1)?;
            let interface = self
                .created_document(node)
                .map_or("HTMLDocument", |created| created.interface);
            return Ok(JsValue::Object(
                self.realm.document_wrapper(node, interface),
            ));
        }
        self.ensure_heap_capacity(1)?;
        let interface = dom_interface_name(dom, node);
        Ok(JsValue::Object(self.realm.node_wrapper(node, interface)))
    }
}

/// Whether `node` is an element, whatever its namespace.
pub(in crate::runtime) fn is_element_node(dom: &Dom, node: NodeId) -> bool {
    matches!(
        dom.node(node).map(render_dom::Node::kind),
        Some(NodeKind::Element(_))
    )
}

/// Whether `node` is a text node.
pub(in crate::runtime) fn is_text_node(dom: &Dom, node: NodeId) -> bool {
    matches!(
        dom.node(node).map(render_dom::Node::kind),
        Some(NodeKind::Text(_))
    )
}

/// The DOM interface a node's wrapper should inherit from.
pub(in crate::runtime) fn dom_interface_name(dom: &Dom, node: NodeId) -> &'static str {
    match dom.node(node).map(render_dom::Node::kind) {
        Some(NodeKind::Element(element)) => match element.namespace {
            render_dom::Namespace::Html => HTML_ELEMENT_INTERFACES
                .iter()
                .find(|(_, tags)| tags.contains(&element.local_name.as_str()))
                .map_or("HTMLElement", |(interface, _)| interface),
            render_dom::Namespace::Svg if element.local_name == "svg" => "SVGSVGElement",
            render_dom::Namespace::Svg => "SVGElement",
            _ => "Element",
        },
        Some(NodeKind::Text(_)) => "Text",
        Some(NodeKind::Comment(_)) => "Comment",
        Some(NodeKind::DocumentFragment) => "DocumentFragment",
        Some(NodeKind::ShadowRoot(_)) => "ShadowRoot",
        Some(NodeKind::DocumentType(_)) => "DocumentType",
        Some(NodeKind::ProcessingInstruction { .. }) => "ProcessingInstruction",
        _ => "Node",
    }
}
