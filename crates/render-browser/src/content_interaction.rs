//! DOM-facing content interaction helpers used by the native shell.
//!
//! Keeping hit testing, control value access, and form association here makes
//! the window event loop responsible only for translating platform events.

use std::collections::BTreeMap;

use render_browser::chrome::Point;
use render_core::interaction::{
    ButtonBehavior, DefaultActionKind, FormEnctype, FormMethod, FormSubmissionPlan,
    activation_plan, plan_form_submission,
};
use render_core::js::ElementRect;
use render_core::layout::{PhysicalPoint, PhysicalRect};
use render_core::paint::{DisplayCommand, PaintCoordinateSpace};
use render_net::Url;

/// Built on the first pointer query after a geometry commit. Document-space
/// bands survive scrolling. Tall boxes go in one shared list, bounding storage
/// even if an author uses enormous dimensions.
#[derive(Default)]
pub(crate) struct HitBands {
    rows: BTreeMap<i32, Vec<(u64, ElementRect)>>,
    tall: Vec<(u64, ElementRect)>,
}

#[allow(clippy::cast_possible_truncation)]
fn band(y: f32) -> i32 {
    (y / 128.0).floor() as i32
}

impl HitBands {
    fn build(geometry: &BTreeMap<u64, ElementRect>) -> Self {
        let mut index = Self::default();
        for (&id, &rect) in geometry {
            if rect.width <= 0.0 || rect.height <= 0.0 {
                continue;
            }
            let first = band(rect.y);
            let last = band(rect.y + rect.height);
            if last.saturating_sub(first) >= 4 {
                index.tall.push((id, rect));
            } else {
                for row in first..=last {
                    index.rows.entry(row).or_default().push((id, rect));
                }
            }
        }
        index
    }
}

impl crate::page_state::PageState {
    pub(crate) fn boxes_at(
        &self,
        point: PhysicalPoint,
    ) -> impl Iterator<Item = (u64, ElementRect)> + '_ {
        let index = (self.geometry.len() >= 128).then(|| {
            self.hit_bands
                .get_or_init(|| HitBands::build(&self.geometry))
        });
        let small = index
            .is_none()
            .then_some(&self.geometry)
            .into_iter()
            .flatten()
            .map(|(&node, &rect)| (node, rect));
        let indexed = index.into_iter().flat_map(move |bands| {
            bands
                .rows
                .get(&band(point.y))
                .into_iter()
                .flatten()
                .chain(&bands.tall)
                .copied()
        });
        small.chain(indexed).filter(move |(node, rect)| {
            let inside_clip = self.nested_hit_clips.get(node).is_none_or(|clip| {
                point.x >= clip.x
                    && point.x < clip.x + clip.width
                    && point.y >= clip.y
                    && point.y < clip.y + clip.height
            });
            inside_clip
                && point.x >= rect.x
                && point.x < rect.x + rect.width
                && point.y >= rect.y
                && point.y < rect.y + rect.height
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ContentHitRegion {
    pub(crate) bounds: PhysicalRect,
    pub(crate) source: Option<render_core::dom::NodeId>,
    pub(crate) coordinate_space: PaintCoordinateSpace,
    pub(crate) hit_testable: bool,
}

#[allow(clippy::cast_precision_loss)]
pub(crate) fn hit_test_content_regions(
    regions: impl DoubleEndedIterator<Item = ContentHitRegion>,
    window_point: Point,
    chrome_height: u32,
    scroll_offset: PhysicalPoint,
) -> Option<render_core::dom::NodeId> {
    let viewport_point = PhysicalPoint {
        x: window_point.x,
        y: window_point.y - chrome_height as f32,
    };
    if viewport_point.x < 0.0
        || viewport_point.y < 0.0
        || !viewport_point.x.is_finite()
        || !viewport_point.y.is_finite()
    {
        return None;
    }
    regions.rev().find_map(|region| {
        if !region.hit_testable {
            return None;
        }
        let source = region.source?;
        let point = match region.coordinate_space {
            PaintCoordinateSpace::Document => PhysicalPoint {
                x: viewport_point.x + scroll_offset.x,
                y: viewport_point.y + scroll_offset.y,
            },
            PaintCoordinateSpace::Viewport => viewport_point,
        };
        (point.x >= region.bounds.origin.x
            && point.x < region.bounds.right()
            && point.y >= region.bounds.origin.y
            && point.y < region.bounds.bottom())
        .then_some(source)
    })
}

pub(crate) fn is_content_hit_command(command: &DisplayCommand) -> bool {
    !matches!(
        command,
        DisplayCommand::PushClip(_)
            | DisplayCommand::PopClip
            | DisplayCommand::PushTransform(_)
            | DisplayCommand::PopTransform
            | DisplayCommand::PushStackingContext(_)
            | DisplayCommand::PopStackingContext
            | DisplayCommand::PushSticky(_)
            | DisplayCommand::PopSticky
    )
}

/// Whether `node` is a `textarea`, the one text control where Enter is a line
/// break rather than a form submission.
pub(crate) fn is_multiline_text_control(
    dom: &render_core::dom::Dom,
    node: render_core::dom::NodeId,
) -> bool {
    matches!(
        dom.node(node).map(render_core::dom::Node::kind),
        Some(render_core::dom::NodeKind::Element(element)) if element.local_name.as_str() == "textarea"
    )
}

/// Where activating a navigable control leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContentNavigation {
    /// A link, or a GET form, as the URL to load.
    Get(Url),
    /// A POST form: its action URL and `application/x-www-form-urlencoded` body.
    Post { url: Url, body: String },
}

/// The navigation a link or submit control under `hit_node` performs, if any.
pub(crate) fn content_navigation(
    dom: &render_core::dom::Dom,
    hit_node: render_core::dom::NodeId,
    document_url: &Url,
    rendered: &dyn Fn(render_core::dom::NodeId) -> bool,
) -> Option<ContentNavigation> {
    let mut candidate = Some(hit_node);
    while let Some(node) = candidate {
        match activation_plan(dom, node).map(|plan| plan.default_action) {
            Some(DefaultActionKind::FollowHyperlink { href }) => {
                let target = document_url.join(&href).ok()?;
                // A `javascript:` link would run script in the page, which the
                // shell cannot do yet. The click does nothing rather than
                // replacing the page with an unsupported-scheme error.
                return (target.scheme() != "javascript").then_some(ContentNavigation::Get(target));
            }
            Some(DefaultActionKind::InvokeButton(ButtonBehavior::Submit))
                if dom.attribute(node, "disabled").ok().flatten().is_none() =>
            {
                if let Ok(submission) = plan_form_submission(dom, node, document_url) {
                    return navigation_from_plan(submission);
                }
                // The submitter has no associated form. Pages whose visible
                // search box is script-driven still ship one classic (usually
                // `display:none`) form as the no-script submission channel, so
                // fall back to it when it is unambiguous.
                let form = fallback_submit_form(dom, node, rendered)?;
                let submission = plan_form_submission(dom, form, document_url).ok()?;
                return navigation_from_plan(submission);
            }
            _ => {}
        }
        candidate = dom.parent(node);
    }
    None
}

/// The navigation a form submission performs. GET puts the fields in the URL.
/// POST carries them in the body, which is built only for the urlencoded
/// encoding. Multipart and text/plain bodies are not implemented, so such a
/// submission is refused rather than sent with a body the server would misread.
pub(crate) fn navigation_from_plan(plan: FormSubmissionPlan) -> Option<ContentNavigation> {
    match (plan.method, plan.enctype) {
        (FormMethod::Get, _) => Some(ContentNavigation::Get(plan.target)),
        (FormMethod::Post, FormEnctype::UrlEncoded) => Some(ContentNavigation::Post {
            body: plan.urlencoded_body(),
            url: plan.target,
        }),
        (FormMethod::Post, enctype) => {
            eprintln!(
                "render-browser form submission not sent: enctype {enctype:?} is not supported"
            );
            None
        }
    }
}

/// The URL a link or GET submission under `hit_node` loads. A POST submission
/// has no URL alone, so it yields `None` here; use [`content_navigation`].
#[cfg(test)]
pub(crate) fn get_content_navigation_target(
    dom: &render_core::dom::Dom,
    hit_node: render_core::dom::NodeId,
    document_url: &Url,
    rendered: &dyn Fn(render_core::dom::NodeId) -> bool,
) -> Option<Url> {
    match content_navigation(dom, hit_node, document_url, rendered)? {
        ContentNavigation::Get(url) => Some(url),
        ContentNavigation::Post { .. } => None,
    }
}

/// Resolves the form a submit intent applies to, falling back to the
/// document's unique unrendered form when the intent source has no
/// associated form of its own.
pub(crate) fn fallback_submit_form(
    dom: &render_core::dom::Dom,
    intent_node: render_core::dom::NodeId,
    rendered: &dyn Fn(render_core::dom::NodeId) -> bool,
) -> Option<render_core::dom::NodeId> {
    if associated_form_for_node(dom, intent_node).is_some() {
        return None;
    }
    let mut found = None;
    let mut pending = vec![dom.document()];
    while let Some(current) = pending.pop() {
        if is_form(dom, current) {
            if found.is_some() {
                // More than one form: which one to submit is ambiguous.
                return None;
            }
            found = Some(current);
        }
        pending.extend(
            dom.children(current)
                .unwrap_or_default()
                .iter()
                .rev()
                .copied(),
        );
    }
    let form = found?;
    // Only an unrendered form can be a hidden submission channel; a visible
    // form must be submitted through its own controls.
    (!rendered(form)).then_some(form)
}

/// The single single-line text control inside `form`, when there is exactly one.
fn form_single_query_control(
    dom: &render_core::dom::Dom,
    form: render_core::dom::NodeId,
) -> Option<render_core::dom::NodeId> {
    let mut found = None;
    let mut pending = dom
        .children(form)
        .unwrap_or_default()
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>();
    while let Some(node) = pending.pop() {
        if is_query_control(dom, node) && dom.attribute(node, "disabled").ok().flatten().is_none() {
            if found.is_some() {
                return None;
            }
            found = Some(node);
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev().copied());
    }
    found
}

fn is_query_control(dom: &render_core::dom::Dom, node: render_core::dom::NodeId) -> bool {
    let Some(render_core::dom::NodeKind::Element(element)) =
        dom.node(node).map(render_core::dom::Node::kind)
    else {
        return false;
    };
    match element.local_name.as_str() {
        "input" => {
            let input_type = dom
                .attribute(node, "type")
                .ok()
                .flatten()
                .filter(|value| !value.is_empty())
                .unwrap_or("text");
            render_core::interaction::is_text_entry_input_type(input_type)
        }
        "textarea" => true,
        _ => false,
    }
}

/// Copies `source` control's committed value into `form`'s single query
/// control so a fallback submission carries the text the user typed.
pub(crate) fn sync_submit_control_value(
    dom: &mut render_core::dom::Dom,
    source: render_core::dom::NodeId,
    form: render_core::dom::NodeId,
) -> bool {
    let Some(target) = form_single_query_control(dom, form) else {
        return false;
    };
    if target == source {
        return false;
    }
    let Some(value) = content_text_input_value(dom, source) else {
        return false;
    };
    set_content_text_value(dom, target, &value).is_ok()
}

/// The nearest ancestor of `node` whose subtree routes (by the same
/// dominant-control rule as a click) to a text control.
pub(crate) fn ancestor_wrapper_control(
    dom: &render_core::dom::Dom,
    geometry: &BTreeMap<u64, ElementRect>,
    node: render_core::dom::NodeId,
) -> Option<render_core::dom::NodeId> {
    let mut candidate = dom.parent(node);
    while let Some(ancestor) = candidate {
        if let Some(control) = content_wrapper_control(dom, geometry, ancestor) {
            return Some(control);
        }
        candidate = dom.parent(ancestor);
    }
    None
}

/// Syncs the text typed into a wrapper's text control into the fallback
/// submission form's query control before a form-less submit intent runs.
///
/// A click on a submit-behavior button (or an ancestor of one) with no
/// associated form submits through [`fallback_submit_form`]; the typed text
/// lives in the sibling text control, so mirror it across first.
pub(crate) fn sync_formless_submit_value(
    dom: &mut render_core::dom::Dom,
    geometry: &BTreeMap<u64, ElementRect>,
    hit_node: render_core::dom::NodeId,
    rendered: &dyn Fn(render_core::dom::NodeId) -> bool,
) {
    let mut candidate = Some(hit_node);
    while let Some(node) = candidate {
        let submits = activation_plan(dom, node).is_some_and(|plan| {
            matches!(
                plan.default_action,
                DefaultActionKind::InvokeButton(ButtonBehavior::Submit)
            )
        }) && dom.attribute(node, "disabled").ok().flatten().is_none();
        if submits
            && associated_form_for_node(dom, node).is_none()
            && let Some(form) = fallback_submit_form(dom, node, rendered)
            && let Some(source) = ancestor_wrapper_control(dom, geometry, node)
            && sync_submit_control_value(dom, source, form)
        {
            return;
        }
        candidate = dom.parent(node);
    }
}

pub(crate) fn submit_form_for_node(
    dom: &render_core::dom::Dom,
    node: render_core::dom::NodeId,
) -> Option<render_core::dom::NodeId> {
    let mut candidate = Some(node);
    while let Some(current) = candidate {
        if activation_plan(dom, current).is_some_and(|plan| {
            matches!(
                plan.default_action,
                DefaultActionKind::InvokeButton(ButtonBehavior::Submit)
            )
        }) {
            let mut parent = dom.parent(current);
            while let Some(ancestor) = parent {
                if is_form(dom, ancestor) {
                    return Some(ancestor);
                }
                parent = dom.parent(ancestor);
            }
            let form_id = dom.attribute(current, "form").ok().flatten()?;
            return find_form_by_id(dom, form_id);
        }
        candidate = dom.parent(current);
    }
    None
}

pub(crate) fn associated_form_for_node(
    dom: &render_core::dom::Dom,
    node: render_core::dom::NodeId,
) -> Option<render_core::dom::NodeId> {
    let mut candidate = dom.parent(node);
    while let Some(current) = candidate {
        if is_form(dom, current) {
            return Some(current);
        }
        candidate = dom.parent(current);
    }
    find_form_by_id(dom, dom.attribute(node, "form").ok().flatten()?)
}

fn is_form(dom: &render_core::dom::Dom, node: render_core::dom::NodeId) -> bool {
    matches!(dom.node(node).map(render_core::dom::Node::kind), Some(render_core::dom::NodeKind::Element(element)) if element.local_name == "form")
}

fn find_form_by_id(dom: &render_core::dom::Dom, id: &str) -> Option<render_core::dom::NodeId> {
    let mut pending = vec![dom.document()];
    while let Some(current) = pending.pop() {
        if is_form(dom, current) && dom.attribute(current, "id").ok().flatten() == Some(id) {
            return Some(current);
        }
        pending.extend(
            dom.children(current)
                .unwrap_or_default()
                .iter()
                .rev()
                .copied(),
        );
    }
    None
}

pub(crate) fn is_content_editable(
    dom: &render_core::dom::Dom,
    node: render_core::dom::NodeId,
) -> bool {
    dom.attribute(node, "contenteditable")
        .ok()
        .flatten()
        .is_some_and(|value| {
            value.is_empty()
                || value.eq_ignore_ascii_case("true")
                || value.eq_ignore_ascii_case("plaintext-only")
        })
}

pub(crate) fn is_text_control(dom: &render_core::dom::Dom, node: render_core::dom::NodeId) -> bool {
    let Some(render_core::dom::NodeKind::Element(element)) =
        dom.node(node).map(render_core::dom::Node::kind)
    else {
        return false;
    };
    match element.local_name.as_str() {
        "input" => render_core::interaction::is_text_entry_input_type(
            dom.attribute(node, "type")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or("text"),
        ),
        "textarea" => true,
        _ => is_content_editable(dom, node),
    }
}

pub(crate) fn content_text_input_value(
    dom: &render_core::dom::Dom,
    node: render_core::dom::NodeId,
) -> Option<String> {
    let render_core::dom::NodeKind::Element(element) = dom.node(node)?.kind() else {
        return None;
    };
    match element.local_name.as_str() {
        "input" => {
            let input_type = dom
                .attribute(node, "type")
                .ok()
                .flatten()
                .filter(|value| !value.is_empty())
                .unwrap_or("text");
            render_core::interaction::is_text_entry_input_type(input_type).then(|| {
                dom.attribute(node, "value")
                    .ok()
                    .flatten()
                    .unwrap_or("")
                    .to_owned()
            })
        }
        "textarea" => Some(descendant_text(dom, node)),
        _ if is_content_editable(dom, node) => Some(descendant_text(dom, node)),
        _ => None,
    }
}

pub(crate) fn content_wrapper_control(
    dom: &render_core::dom::Dom,
    geometry: &BTreeMap<u64, ElementRect>,
    node: render_core::dom::NodeId,
) -> Option<render_core::dom::NodeId> {
    let bounds = geometry.get(&node.as_u64())?;
    let wrapper_area = bounds.width * bounds.height;
    if wrapper_area <= 0.0 {
        return None;
    }
    let mut pending = dom.children(node).unwrap_or_default().to_vec();
    let mut best = None;
    while let Some(current) = pending.pop() {
        pending.extend(dom.children(current).unwrap_or_default().iter().copied());
        if content_text_input_value(dom, current).is_none() {
            continue;
        }
        let Some(rect) = geometry.get(&current.as_u64()) else {
            continue;
        };
        let area = rect.width * rect.height;
        if best.is_none_or(|(smallest, _)| area < smallest) {
            best = Some((area, current));
        }
    }
    let (area, control) = best?;
    (area >= wrapper_area * 0.25).then_some(control)
}

fn descendant_text(dom: &render_core::dom::Dom, root: render_core::dom::NodeId) -> String {
    let mut output = String::new();
    let mut pending = dom
        .children(root)
        .unwrap_or_default()
        .iter()
        .rev()
        .copied()
        .collect::<Vec<_>>();
    while let Some(node) = pending.pop() {
        if let Some(render_core::dom::NodeKind::Text(text)) =
            dom.node(node).map(render_core::dom::Node::kind)
        {
            output.push_str(text);
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev().copied());
    }
    output
}

pub(crate) fn set_content_text_value(
    dom: &mut render_core::dom::Dom,
    node: render_core::dom::NodeId,
    value: &str,
) -> Result<(), render_core::dom::DomError> {
    let kind = dom.node(node).map(render_core::dom::Node::kind);
    let Some(render_core::dom::NodeKind::Element(element)) = kind else {
        return Ok(());
    };
    if element.local_name == "input" {
        return dom.set_attribute(node, "value", value);
    }
    for child in dom.children(node).unwrap_or_default().to_vec() {
        dom.remove_child(node, child)?;
    }
    if !value.is_empty() {
        dom.append_text(node, value)?;
    }
    Ok(())
}

pub(crate) fn is_clickable_wrapper(
    dom: &render_core::dom::Dom,
    node: render_core::dom::NodeId,
) -> bool {
    let Some(render_core::dom::NodeKind::Element(element)) =
        dom.node(node).map(render_core::dom::Node::kind)
    else {
        return false;
    };
    if dom.attribute(node, "role").ok().flatten() == Some("button")
        || dom.attribute(node, "tabindex").ok().flatten().is_some()
    {
        return true;
    }
    dom.attribute(node, "class")
        .ok()
        .flatten()
        .is_some_and(|class| {
            class.split_ascii_whitespace().any(|token| {
                token.eq_ignore_ascii_case("btn")
                    || token.eq_ignore_ascii_case("button")
                    || token.ends_with("-btn")
                    || token.ends_with("-button")
            })
        })
        || matches!(element.local_name.as_str(), "summary" | "label")
}
