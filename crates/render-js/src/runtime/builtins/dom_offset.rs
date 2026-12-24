//! CSSOM View §7 offset geometry uses fresh, *untransformed* layout coordinates.
//! Unlike getBoundingClientRect, only the first associated fragment's border
//! box contributes its origin; the offset parent's padding edge is the origin
//! of its local coordinate system.

use crate::runtime::JsRuntime;
use crate::value::NativeFunction;
use crate::{ElementRect, JsError, JsValue, ObjectId};
use render_css::computed::ComputedStyle;
use render_css::positioning::{
    establishes_absolute_containing_block, establishes_fixed_containing_block, position,
};
use render_css::properties::Position;
use render_dom::{Dom, Namespace, NodeId, NodeKind, ShadowRootMode};

fn is_html_body(dom: &Dom, node: NodeId) -> bool {
    matches!(dom.node(node).map(render_dom::Node::kind), Some(NodeKind::Element(element)) if element.namespace == Namespace::Html && element.local_name == "body")
}

fn is_html_table_ancestor(dom: &Dom, node: NodeId) -> bool {
    matches!(dom.node(node).map(render_dom::Node::kind), Some(NodeKind::Element(element)) if element.namespace == Namespace::Html && matches!(element.local_name.as_str(), "td" | "th" | "table"))
}

/// Traverse flat-tree ancestry. Slotted nodes first see their assigned slot;
/// a direct child of a shadow root sees the host rather than a fragment node.
fn flat_parent(dom: &Dom, node: NodeId) -> Option<NodeId> {
    dom.assigned_slot(node).or_else(|| {
        dom.parent(node)
            .map(|parent| dom.shadow_host(parent).unwrap_or(parent))
    })
}

/// A closed shadow tree hidden from the receiver must not be exposed as its
/// offsetParent. Open trees are not hidden; walk through nested roots as well.
fn closed_shadow_hidden(dom: &Dom, ancestor: NodeId, receiver: NodeId) -> bool {
    let mut node = ancestor;
    loop {
        let root = dom.root_node(node, false);
        let Some(shadow) = dom.shadow_root_data(root) else {
            return false;
        };
        if shadow.mode == ShadowRootMode::Closed
            && !dom.is_shadow_including_inclusive_ancestor(root, receiver)
        {
            return true;
        }
        node = shadow.host;
    }
}

impl JsRuntime {
    fn offset_style(&self, dom: &Dom, node: NodeId) -> Option<&ComputedStyle> {
        // A legacy embedding without a fresh style snapshot must not infer
        // containing blocks from an earlier document revision. Real browser
        // geometry hosts refresh both maps atomically.
        if self.computed_styles_revision == dom.revision() {
            self.computed_styles.get(&node)
        } else {
            None
        }
    }

    fn first_offset_box(&self, node: NodeId) -> Option<ElementRect> {
        self.element_metrics
            .get(&node.as_u64())
            .map(|metrics| {
                metrics
                    .fragmented_borders
                    .as_ref()
                    .and_then(|fragments| fragments.first())
                    .copied()
                    .unwrap_or(metrics.border)
            })
            .or_else(|| self.element_geometry.get(&node.as_u64()).copied())
    }

    fn has_fixed_containing_ancestor(&mut self, dom: &Dom, node: NodeId) -> Result<bool, JsError> {
        let mut current = flat_parent(dom, node);
        while let Some(ancestor) = current {
            self.consume_step()?;
            if self.first_offset_box(ancestor).is_some()
                && establishes_fixed_containing_block(self.offset_style(dom, ancestor))
            {
                return Ok(true);
            }
            current = flat_parent(dom, ancestor);
        }
        Ok(false)
    }

    fn offset_parent_node(&mut self, dom: &Dom, node: NodeId) -> Result<Option<NodeId>, JsError> {
        // An HTML body element (including alternate body elements tested by
        // CSSOM), root element, or boxless element has no offset parent.
        let root = dom.parent(node).is_some_and(|parent| {
            matches!(
                dom.node(parent).map(render_dom::Node::kind),
                Some(NodeKind::Document)
            )
        });
        if root || is_html_body(dom, node) || self.first_offset_box(node).is_none() {
            return Ok(None);
        }
        let subject_position = position(self.offset_style(dom, node));
        let fixed = subject_position == Position::Fixed;
        let mut current = flat_parent(dom, node);
        while let Some(ancestor) = current {
            self.consume_step()?;
            if matches!(
                dom.node(ancestor).map(render_dom::Node::kind),
                Some(NodeKind::Element(_))
            ) && self.first_offset_box(ancestor).is_some()
            {
                let hidden = closed_shadow_hidden(dom, ancestor, node);
                if hidden {
                    if position(self.offset_style(dom, ancestor)) == Position::Fixed
                        && !self.has_fixed_containing_ancestor(dom, ancestor)?
                    {
                        return Ok(None);
                    }
                } else {
                    let style = self.offset_style(dom, ancestor);
                    let qualifies = if fixed {
                        establishes_fixed_containing_block(style)
                    } else {
                        establishes_absolute_containing_block(style)
                            || is_html_body(dom, ancestor)
                            || (subject_position == Position::Static
                                && is_html_table_ancestor(dom, ancestor))
                    };
                    if qualifies {
                        return Ok(Some(ancestor));
                    }
                }
            }
            current = flat_parent(dom, ancestor);
        }
        Ok(None)
    }

    pub(in crate::runtime) fn offset_property(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        getter: NativeFunction,
    ) -> Result<JsValue, JsError> {
        let node = self.require_element(dom, receiver)?;
        if !matches!(dom.node(node).map(render_dom::Node::kind), Some(NodeKind::Element(element)) if element.namespace == Namespace::Html)
        {
            return Err(JsError::type_error(
                "incompatible HTMLElement method receiver",
            ));
        }
        self.ensure_element_geometry(dom);
        let parent = self.offset_parent_node(dom, node)?;
        if getter == NativeFunction::OffsetParentGet {
            return match parent {
                Some(parent) => self.wrap_node(dom, parent),
                None => Ok(JsValue::Null),
            };
        }
        if is_html_body(dom, node) {
            return Ok(JsValue::Number(0.0));
        }
        let Some(rect) = self.first_offset_box(node) else {
            return Ok(JsValue::Number(0.0));
        };
        let vertical = getter == NativeFunction::OffsetTopGet;
        let origin = if vertical { rect.y } else { rect.x };
        let parent_origin = parent
            .and_then(|parent| {
                self.first_offset_box(parent).map(|rect| {
                    let metrics = self.element_metrics.get(&parent.as_u64());
                    if vertical {
                        rect.y + metrics.map_or(0.0, |metrics| metrics.client_top)
                    } else {
                        rect.x + metrics.map_or(0.0, |metrics| metrics.client_left)
                    }
                })
            })
            .unwrap_or(0.0);
        Ok(JsValue::Number(f64::from((origin - parent_origin).round())))
    }
}
