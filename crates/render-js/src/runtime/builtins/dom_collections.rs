//! `NodeList` and `HTMLCollection` (DOM §4.2.10).
//!
//! A live collection holds no members of its own. Its members are the nodes
//! its [`CollectionFilter`] selects under its root, read from the tree when
//! they are asked for. The members are memoised together with the DOM revision
//! they were computed at, so an indexed loop over `collection[i]` walks the
//! tree once per mutation rather than once per index. A static `NodeList`
//! (`querySelectorAll`) holds its members from creation and never recomputes.

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::convert::required_argument;
use crate::value::CollectionFilter;
use crate::value::ObjectHost;
use crate::value::is_canonical_index;
use render_dom::Dom;
use render_dom::Namespace;
use render_dom::NodeId;
use render_dom::NodeKind;

/// The nodes `filter` selects under `root`, in tree order (DOM §4.2.10.1).
pub(crate) fn collection_members(
    dom: &Dom,
    root: NodeId,
    filter: &CollectionFilter,
) -> Vec<NodeId> {
    match filter {
        CollectionFilter::ChildNodes => dom.children(root).unwrap_or_default().to_vec(),
        CollectionFilter::ChildElements => dom
            .children(root)
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|child| is_element(dom, *child))
            .collect(),
        CollectionFilter::NamedItem(key) => dom.named_elements(root, key),
        CollectionFilter::FormControls => dom.form_control_members(root),
        CollectionFilter::FormControlName(key) => dom.form_control_named(root, key),
        _ => descendants(dom, root)
            .into_iter()
            .filter(|node| is_element(dom, *node) && element_matches(dom, *node, filter))
            .collect(),
    }
}

/// Every descendant of `root` in tree order, `root` excluded.
fn descendants(dom: &Dom, root: NodeId) -> Vec<NodeId> {
    let mut result = Vec::new();
    let mut pending: Vec<NodeId> = dom
        .children(root)
        .unwrap_or_default()
        .iter()
        .rev()
        .copied()
        .collect();
    while let Some(node) = pending.pop() {
        result.push(node);
        if let Some(children) = dom.children(node) {
            pending.extend(children.iter().rev().copied());
        }
    }
    result
}

fn is_element(dom: &Dom, node: NodeId) -> bool {
    matches!(
        dom.node(node).map(render_dom::Node::kind),
        Some(NodeKind::Element(_))
    )
}

/// Whether element `node` satisfies an element-selecting `filter`. The node is
/// already known to be an element.
fn element_matches(dom: &Dom, node: NodeId, filter: &CollectionFilter) -> bool {
    let Some(NodeKind::Element(element)) = dom.node(node).map(render_dom::Node::kind) else {
        return false;
    };
    match filter {
        CollectionFilter::AllElements => true,
        CollectionFilter::AllNamed(key) => all_name_matches(dom, node, key),
        CollectionFilter::TagName(name) => {
            if name == "*" {
                return true;
            }
            // An HTML element in an HTML document matches its lowercase name
            // ASCII-case-insensitively (DOM §4.2.6.2); every other element
            // matches the name exactly.
            let qualified = element.qualified_name();
            if element.namespace == Namespace::Html {
                qualified == name.to_ascii_lowercase()
            } else {
                qualified == *name
            }
        }
        CollectionFilter::TagNameNs(names) => {
            let (namespace, local) = names.as_ref();
            let namespace_matches = namespace
                .as_deref()
                .is_none_or(|wanted| element.namespace.uri().unwrap_or("") == wanted);
            let local_matches = local
                .as_deref()
                .is_none_or(|wanted| element.local_name == wanted);
            namespace_matches && local_matches
        }
        CollectionFilter::ClassNames(wanted) => {
            if wanted.is_empty() {
                return false;
            }
            let classes = dom
                .attribute(node, "class")
                .ok()
                .flatten()
                .unwrap_or_default();
            wanted
                .iter()
                .all(|token| classes.split_ascii_whitespace().any(|class| class == token))
        }
        CollectionFilter::NamedItem(key) => dom.names_element(node, key),
        CollectionFilter::Forms => dom.is_form_element(node),
        // CSSOM §6.1: a style sheet's owner is a `style` element or a `link`
        // element whose `rel` includes `stylesheet`. HTML's `rel` is a
        // space-separated, ASCII-case-insensitive token set.
        CollectionFilter::StyleSheets => match element.local_name.as_str() {
            "style" => true,
            "link" => dom
                .attribute(node, "rel")
                .ok()
                .flatten()
                .is_some_and(|rel| {
                    rel.split_ascii_whitespace()
                        .any(|token| token.eq_ignore_ascii_case("stylesheet"))
                }),
            _ => false,
        },
        CollectionFilter::ChildNodes
        | CollectionFilter::ChildElements
        | CollectionFilter::FormControls
        | CollectionFilter::FormControlName(_) => false,
    }
}

/// `WebIDL` §3.2.4.7 `unsigned long`: the value modulo 2^32, with NaN and the
/// infinities as zero.
pub(crate) fn unsigned_long(number: f64) -> u32 {
    if !number.is_finite() {
        return 0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the value is reduced modulo 2^32 before the cast"
    )]
    let wrapped = number.trunc().rem_euclid(4_294_967_296.0) as u32;
    wrapped
}

/// The elements an `HTMLCollection.namedItem` can match by `name` attribute:
/// the HTML elements that carry a `name` the collection exposes by name
/// (HTML §4.2.5 and the named-access rules of DOM §4.2.10.2).
const NAMED_ITEM_ELEMENTS: &[&str] = &[
    "a", "applet", "area", "embed", "form", "frame", "frameset", "iframe", "img", "object",
];

/// The HTML §2.6.4.1 all-named elements differ from ordinary `HTMLCollection`.
fn all_named_element(dom: &Dom, node: NodeId) -> bool {
    matches!(dom.node(node).map(render_dom::Node::kind), Some(NodeKind::Element(element))
        if element.namespace == Namespace::Html && matches!(element.local_name.as_str(),
            "a" | "button" | "embed" | "form" | "frame" | "frameset" |
            "iframe" | "img" | "input" | "map" | "meta" | "object" | "select" | "textarea"))
}

fn all_name_matches(dom: &Dom, node: NodeId, key: &str) -> bool {
    !key.is_empty()
        && (dom.attribute(node, "id").ok().flatten() == Some(key)
            || (all_named_element(dom, node)
                && dom.attribute(node, "name").ok().flatten() == Some(key)))
}

impl JsRuntime {
    /// HTML §3.1.5: the stable, live, callable document.all collection.
    pub(crate) fn document_all_native(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        let Some(ObjectHost::Document(document)) = self.realm.host_ref(receiver) else {
            return Err(JsError::type_error("Illegal invocation"));
        };
        let document = *document;
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(self.realm.document_all_wrapper(document)))
    }

    fn require_all_collection(&self, receiver: ObjectId) -> Result<(), JsError> {
        if receiver.is_html_dda() && self.realm.host_ref(receiver).is_some() {
            Ok(())
        } else {
            Err(JsError::type_error(
                "incompatible HTMLAllCollection receiver",
            ))
        }
    }

    pub(crate) fn all_collection_length(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        self.require_all_collection(receiver)?;
        self.collection_length_native(dom, receiver)
    }

    /// `HTMLAllCollection`.item and [[Call]] share the indexed-or-named
    /// algorithm. The receiver of a call is deliberately ignored; the
    /// intrinsic collection itself is passed as receiver here.
    pub(crate) fn all_collection_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        self.require_all_collection(receiver)?;
        let Some(value) = arguments.first() else {
            return Ok(JsValue::Null);
        };
        if matches!(value, JsValue::Undefined) {
            return Ok(JsValue::Null);
        }
        let key = self.to_string_value(dom, value)?.to_lossy();
        if let Some(index) = crate::value::canonical_index(&key).filter(|index| *index != u32::MAX)
        {
            return Ok(self
                .indexed_list_member(dom, receiver, index as usize)?
                .unwrap_or(JsValue::Null));
        }
        Ok(self
            .collection_named_lookup(dom, receiver, NamedRule::HtmlAllCollection, &key)?
            .unwrap_or(JsValue::Null))
    }

    pub(crate) fn all_collection_named_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        self.require_all_collection(receiver)?;
        let key = self
            .to_string_value(dom, required_argument(arguments, 0, "namedItem")?)?
            .to_lossy();
        Ok(self
            .collection_named_lookup(dom, receiver, NamedRule::HtmlAllCollection, &key)?
            .unwrap_or(JsValue::Null))
    }

    /// Recompute the members of a live collection if the DOM has changed since
    /// they were last computed. Returns `false` when `object` is not a live
    /// collection.
    fn refresh_live_collection(&mut self, dom: &Dom, object: ObjectId) -> bool {
        let revision = dom.mutation_revision();
        let (root, filter) = match self.realm.host_ref(object) {
            Some(ObjectHost::LiveCollection { root, filter, memo }) => {
                if matches!(memo, Some((seen, _)) if *seen == revision) {
                    return true;
                }
                (*root, filter.clone())
            }
            _ => return false,
        };
        let members = collection_members(dom, root, &filter);
        if let Some(ObjectHost::LiveCollection { memo, .. }) = self.realm.host_mut(object) {
            *memo = Some((revision, members));
        }
        true
    }

    /// The current members of a `NodeList` or `HTMLCollection`, borrowed from
    /// the object. `None` when `object` is neither kind.
    pub(crate) fn collection_members_of(
        &mut self,
        dom: &Dom,
        object: ObjectId,
    ) -> Option<&[NodeId]> {
        if !self.refresh_live_collection(dom, object) {
            return match self.realm.host_ref(object) {
                Some(ObjectHost::StaticNodeList(members)) => Some(members.as_slice()),
                _ => None,
            };
        }
        match self.realm.host_ref(object) {
            Some(ObjectHost::LiveCollection {
                memo: Some((_, members)),
                ..
            }) => Some(members.as_slice()),
            _ => None,
        }
    }

    /// The number of members of a `NodeList`, `HTMLCollection` or `DOMTokenList`,
    /// or `None` when `object` is none of them (the `length` getter, `WebIDL`
    /// §3.10.4).
    pub(crate) fn list_length(&mut self, dom: &Dom, object: ObjectId) -> Option<usize> {
        if let Some(ObjectHost::ClassList(node)) = self.realm.host_ref(object) {
            let node = *node;
            return Self::class_list_tokens(dom, node)
                .ok()
                .map(|tokens| tokens.len());
        }
        self.collection_members_of(dom, object)
            .map(<[render_dom::NodeId]>::len)
    }

    /// The indexed property `index` of a `NodeList`, `HTMLCollection` or
    /// `DOMTokenList`, or `None` past the end or on any other object (`WebIDL`
    /// §3.10.4 and §3.7.6).
    pub(crate) fn indexed_list_member(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        index: usize,
    ) -> Result<Option<JsValue>, JsError> {
        if let Some(ObjectHost::ClassList(node)) = self.realm.host_ref(object) {
            let node = *node;
            let token = Self::class_list_tokens(dom, node)?.into_iter().nth(index);
            return Ok(token.map(|token| JsValue::String((token).into())));
        }
        let member = self
            .collection_members_of(dom, object)
            .and_then(|members| members.get(index).copied());
        match member {
            Some(node) => Ok(Some(self.wrap_collection_member(dom, object, node)?)),
            None => Ok(None),
        }
    }

    /// The `length` getter that `NodeList`, `HTMLCollection` and `DOMTokenList`
    /// share. A receiver of another kind is an incompatible-receiver `TypeError`.
    pub(crate) fn collection_length_native(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        match self.list_length(dom, receiver) {
            Some(length) => {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "list sizes stay far below any precision boundary"
                )]
                let length = length as f64;
                Ok(JsValue::Number(length))
            }
            None => Err(JsError::type_error("incompatible list receiver")),
        }
    }

    /// The indexed and `length` members of a `NodeList` or `HTMLCollection`
    /// (`WebIDL` §3.10.4): `None` for any other property, which then resolves on
    /// the prototype chain as usual.
    pub(crate) fn collection_property(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        property: &str,
    ) -> Result<Option<JsValue>, JsError> {
        let index = if property == "length" {
            None
        } else if is_canonical_index(property) {
            property.parse::<usize>().ok()
        } else {
            return Ok(None);
        };
        let member = {
            let Some(members) = self.collection_members_of(dom, object) else {
                return Ok(None);
            };
            match index {
                None => {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "collection sizes stay far below any precision boundary"
                    )]
                    let length = members.len() as f64;
                    return Ok(Some(JsValue::Number(length)));
                }
                Some(index) => members.get(index).copied(),
            }
        };
        match member {
            Some(node) => Ok(Some(self.wrap_collection_member(dom, object, node)?)),
            // An out-of-range index is not a property at all, so it reads as
            // `undefined` without consulting the prototype chain.
            None => Ok(Some(JsValue::Undefined)),
        }
    }

    /// The value a collection yields for one of its members. Every collection
    /// yields the member node itself except `document.styleSheets`, whose
    /// members are `CSSStyleSheet` objects owned by those nodes (CSSOM §6.1).
    fn wrap_collection_member(
        &mut self,
        dom: &mut Dom,
        collection: ObjectId,
        node: NodeId,
    ) -> Result<JsValue, JsError> {
        let style_sheets = matches!(
            self.realm.host_ref(collection),
            Some(ObjectHost::LiveCollection {
                filter: CollectionFilter::StyleSheets,
                ..
            })
        );
        if style_sheets {
            self.ensure_heap_capacity(1)?;
            return Ok(JsValue::Object(self.realm.style_sheet_wrapper(node)));
        }
        self.wrap_node(dom, node)
    }

    /// `NodeList.prototype.item` and `HTMLCollection.prototype.item`: the member
    /// at an index, or `null` past the end (`WebIDL` §3.10.4).
    pub(crate) fn collection_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let number = self.to_number_value(dom, required_argument(arguments, 0, "item")?)?;
        let index = unsigned_long(number) as usize;
        let member = self
            .collection_members_of(dom, receiver)
            .and_then(|members| members.get(index).copied());
        match member {
            Some(node) => self.wrap_collection_member(dom, receiver, node),
            None => Ok(JsValue::Null),
        }
    }

    /// `HTMLCollection.prototype.namedItem` and `HTMLFormControlsCollection`'s named
    /// item: the named item of the receiver's rule, or `null` when there is none.
    /// The empty string names nothing (HTML §4.2.5, §4.10.3).
    pub(crate) fn collection_named_item(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let key = required_argument(arguments, 0, "namedItem")?
            .to_js_string()
            .to_lossy();
        let Some(rule) = self.collection_named_rule(dom, receiver) else {
            return Err(JsError::type_error(
                "incompatible HTMLCollection method receiver",
            ));
        };
        Ok(self
            .collection_named_lookup(dom, receiver, rule, &key)?
            .unwrap_or(JsValue::Null))
    }

    /// The named-property rule of the live collection `object`: which names it
    /// supports, and what a name yields. `None` for a `NodeList`, a
    /// `RadioNodeList`, and any object that is not a live collection, since those
    /// have no named properties.
    pub(crate) fn collection_named_rule(&self, dom: &Dom, object: ObjectId) -> Option<NamedRule> {
        let Some(ObjectHost::LiveCollection { root, filter, .. }) = self.realm.host_ref(object)
        else {
            return None;
        };
        match filter {
            CollectionFilter::ChildNodes
            | CollectionFilter::FormControlName(_)
            | CollectionFilter::StyleSheets => None,
            CollectionFilter::AllElements => Some(NamedRule::HtmlAllCollection),
            CollectionFilter::FormControls if dom.is_form_element(*root) => {
                Some(NamedRule::FormControls)
            }
            _ => Some(NamedRule::HtmlCollection),
        }
    }

    /// The value of the named property `key` of the live collection `object` under
    /// `rule`, or `None` when no member is named `key`. An `HTMLCollection` yields
    /// its first named member (HTML §4.2.10.2). A form's `elements` yields the one
    /// element named `key`, or a live `RadioNodeList` when several are (HTML
    /// §4.10.3).
    pub(crate) fn collection_named_lookup(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        rule: NamedRule,
        key: &str,
    ) -> Result<Option<JsValue>, JsError> {
        if key.is_empty() {
            return Ok(None);
        }
        let root = match self.realm.host_ref(object) {
            Some(ObjectHost::LiveCollection { root, .. }) => *root,
            _ => return Ok(None),
        };
        let Some(members) = self
            .collection_members_of(dom, object)
            .map(<[NodeId]>::to_vec)
        else {
            return Ok(None);
        };
        match rule {
            NamedRule::HtmlCollection => match html_collection_named(dom, &members, key) {
                Some(node) => self.wrap_node(dom, node).map(Some),
                None => Ok(None),
            },
            NamedRule::HtmlAllCollection => {
                let named: Vec<NodeId> = members
                    .into_iter()
                    .filter(|node| all_name_matches(dom, *node, key))
                    .collect();
                match named.as_slice() {
                    [] => Ok(None),
                    [single] => self.wrap_node(dom, *single).map(Some),
                    _ => {
                        self.ensure_heap_capacity(1)?;
                        Ok(Some(JsValue::Object(self.realm.live_collection_wrapper(
                            root,
                            CollectionFilter::AllNamed(key.to_owned()),
                            "HTMLCollection",
                        ))))
                    }
                }
            }
            NamedRule::FormControls => {
                let named: Vec<NodeId> = members
                    .into_iter()
                    .filter(|node| dom.names_form_control(*node, key))
                    .collect();
                match named.as_slice() {
                    [] => Ok(None),
                    [single] => self.wrap_node(dom, *single).map(Some),
                    _ => {
                        self.ensure_heap_capacity(1)?;
                        Ok(Some(JsValue::Object(self.realm.live_collection_wrapper(
                            root,
                            CollectionFilter::FormControlName(key.to_owned()),
                            "RadioNodeList",
                        ))))
                    }
                }
            }
        }
    }

    /// The names the live collection `object` supports under `rule`, in the order
    /// the named properties of the object are enumerated (`WebIDL` §3.9.4): the
    /// names of an `HTMLCollection` are its members' ids, then the names of its
    /// named elements, and a form's controls are their ids and names.
    pub(crate) fn collection_named_names(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        rule: NamedRule,
    ) -> Vec<String> {
        let root = match self.realm.host_ref(object) {
            Some(ObjectHost::LiveCollection { root, .. }) => *root,
            _ => return Vec::new(),
        };
        match rule {
            NamedRule::FormControls => dom.form_control_names(root),
            NamedRule::HtmlAllCollection => {
                let members = self
                    .collection_members_of(dom, object)
                    .map(<[NodeId]>::to_vec)
                    .unwrap_or_default();
                let mut names = Vec::new();
                for member in members {
                    for attribute in ["id", "name"] {
                        if attribute == "name" && !all_named_element(dom, member) {
                            continue;
                        }
                        if let Some(name) = dom
                            .attribute(member, attribute)
                            .ok()
                            .flatten()
                            .filter(|name| !name.is_empty())
                            && !names.iter().any(|current: &String| current == name)
                        {
                            names.push(name.to_owned());
                        }
                    }
                }
                names
            }
            NamedRule::HtmlCollection => {
                let members = self
                    .collection_members_of(dom, object)
                    .map(<[NodeId]>::to_vec)
                    .unwrap_or_default();
                html_collection_names(dom, &members)
            }
        }
    }
}

/// The named-property rule of a live collection (see
/// [`JsRuntime::collection_named_rule`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamedRule {
    /// An `HTMLCollection`: the ids of its members, and the `name` of each member
    /// that is a named element, yielding the first member with that name.
    HtmlCollection,
    /// `HTMLAllCollection` returns either an element or a live subcollection.
    HtmlAllCollection,
    /// `HTMLFormControlsCollection`: the `id` and `name` of each listed element.
    FormControls,
}

/// The named item of an `HTMLCollection` named `key` (HTML §4.2.10.2): the first
/// member whose `id` is `key`, else the first named element whose `name` is `key`.
fn html_collection_named(dom: &Dom, members: &[NodeId], key: &str) -> Option<NodeId> {
    members
        .iter()
        .copied()
        .find(|node| dom.attribute(*node, "id").ok().flatten() == Some(key))
        .or_else(|| {
            members.iter().copied().find(|node| {
                is_named_item_element(dom, *node)
                    && dom.attribute(*node, "name").ok().flatten() == Some(key)
            })
        })
}

/// The names of an `HTMLCollection` (HTML §4.2.10.2): the non-empty `id` of each
/// member in order, then the `name` of each named element, each name once.
fn html_collection_names(dom: &Dom, members: &[NodeId]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let ids = members
        .iter()
        .filter_map(|node| dom.attribute(*node, "id").ok().flatten());
    let names_of_named = members
        .iter()
        .filter(|node| is_named_item_element(dom, **node))
        .filter_map(|node| dom.attribute(*node, "name").ok().flatten());
    for key in ids.chain(names_of_named).filter(|key| !key.is_empty()) {
        if !names.iter().any(|name| name.as_str() == key) {
            names.push(key.to_owned());
        }
    }
    names
}

/// Whether `node` is an HTML element that an `HTMLCollection` names by its `name`
/// attribute (HTML §4.2.10.2).
fn is_named_item_element(dom: &Dom, node: NodeId) -> bool {
    matches!(
        dom.node(node).map(render_dom::Node::kind),
        Some(NodeKind::Element(element))
            if element.namespace == Namespace::Html
                && NAMED_ITEM_ELEMENTS.contains(&element.local_name.as_str())
    )
}

#[cfg(test)]
mod tests {
    use super::unsigned_long;

    #[test]
    fn unsigned_long_wraps_modulo_two_to_the_32() {
        assert_eq!(unsigned_long(0.0), 0);
        assert_eq!(unsigned_long(2.9), 2);
        assert_eq!(unsigned_long(-1.0), u32::MAX);
        assert_eq!(unsigned_long(4_294_967_296.0), 0);
        assert_eq!(unsigned_long(f64::NAN), 0);
        assert_eq!(unsigned_long(f64::INFINITY), 0);
    }
}
