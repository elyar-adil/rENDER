//! Read-only targets for page context commands. Opening the menu must not
//! focus a control, change a selection, dispatch a click, or submit a form.

use super::{BrowserApp, ContentTextEditor};
use crate::content_interaction::{
    ContentHitRegion, hit_test_content_regions, is_content_hit_command,
};
use render_browser::chrome::Point;
use render_browser::editor::AddressCommand;
use render_core::dom::{Dom, Namespace, NodeId, NodeKind};
use render_core::interaction::hit_test::{InteractionLimits, InteractionScene};
use render_core::layout::PhysicalPoint;
use render_net::Url;

impl BrowserApp {
    /// Form controls own their selection separately from the document.
    /// Never substitute a stale document range for a focused, empty control.
    fn control_copy_available(&self) -> bool {
        self.content_editor.as_ref().is_some_and(|control| {
            control.tab == self.tabs.active_id()
                && control.editor.is_focused()
                && control.editor.selection().is_some()
                && self
                    .pages
                    .get(&control.tab)
                    .is_some_and(|page| control_allows_copy(page.page.document().dom(), control))
        })
    }

    pub(super) fn page_copy_available(&self) -> bool {
        if self.content_editor.is_some() {
            return self.control_copy_available();
        }
        self.pages.get(&self.tabs.active_id()).is_some_and(|page| {
            let dom = page.page.document().dom();
            dom.selection_is_collapsed(dom.document()) == Ok(false)
                && !page.page_selection_text().is_empty()
        })
    }

    pub(super) fn copy_context_selection(&mut self) -> bool {
        if self.content_editor.is_none() {
            return self.copy_page_selection();
        }
        self.control_copy_available()
            && self.content_editor.as_mut().is_some_and(|control| {
                control
                    .editor
                    .execute(AddressCommand::Copy, self.clipboard.as_mut())
            })
    }

    /// The point belongs to the original press, in physical window pixels.
    /// The cursor may have moved to the menu item by the time it is used.
    pub(super) fn context_link_url(&self, point: Point) -> Option<Url> {
        let layout = self.layout.as_ref()?;
        if !layout.content.contains(point)
            || self
                .active_scrollbar_geometry()
                .is_some_and(|bar| bar.track.contains(point))
        {
            return None;
        }
        let page = self.pages.get(&self.tabs.active_id())?;
        let dom = page.page.document().dom();
        let scale = page.zoom.scale(layout.scale).max(f32::EPSILON);
        let viewport = Point {
            x: point.x / scale,
            y: (point.y - layout.chrome_height as f32) / scale,
        };
        let scroll = PhysicalPoint {
            x: 0.0,
            y: page.scroll.offset_y(),
        };
        let painted = page.display_list.as_ref().and_then(|list| {
            hit_test_content_regions(
                list.items().iter().map(|item| ContentHitRegion {
                    bounds: item.bounds,
                    source: item.source,
                    coordinate_space: item.coordinate_space,
                    hit_testable: is_content_hit_command(&item.command),
                }),
                viewport,
                0,
                scroll,
            )
        });
        let href = if let Some(href) = painted.and_then(|node| link_href(dom, node)) {
            href
        } else {
            if painted.is_some_and(|node| {
                matches!(
                    dom.node(node).map(render_core::dom::Node::kind),
                    Some(NodeKind::Text(_))
                )
            }) {
                return None;
            }
            // Transparent or unpainted anchors may only have layout boxes.
            // An unrelated overlay must still win over a link beneath it.
            let scene = InteractionScene::new(
                dom,
                page.fragments.as_deref()?,
                self.fonts.as_ref(),
                scroll,
                InteractionLimits::default(),
            )
            .ok()?;
            let hit = scene
                .hit_test(PhysicalPoint {
                    x: viewport.x,
                    y: viewport.y,
                })
                .ok()??;
            if painted
                .is_some_and(|cover| !dom.is_shadow_including_inclusive_ancestor(cover, hit.node))
            {
                return None;
            }
            link_href(dom, hit.node)?
        };
        let document = page.navigation.committed().target.history_url();
        resolve_link(dom, &document, href)
    }
}

fn control_allows_copy(dom: &Dom, control: &ContentTextEditor) -> bool {
    dom.is_connected(control.node)
        && !dom
            .attribute(control.node, "type")
            .ok()
            .flatten()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("password"))
}

fn link_href(dom: &Dom, node: NodeId) -> Option<&str> {
    anchor(dom, node).map(|(_, href)| href)
}

fn resolve_link(dom: &Dom, document: &Url, href: &str) -> Option<Url> {
    let base = first_base_href(dom)
        .and_then(|href| document.join(href).ok())
        .filter(|base| !matches!(base.scheme(), "data" | "javascript"));
    let url = base.as_ref().unwrap_or(document).join(href).ok()?;
    (url.scheme() != "javascript").then_some(url)
}

pub(super) fn link_destination(dom: &Dom, node: NodeId, document: &Url) -> Option<(Url, bool)> {
    let (element, href) = anchor(dom, node)?;
    let target = dom
        .attribute(element, "target")
        .ok()
        .flatten()
        .or_else(|| first_base_attribute(dom, "target"));
    Some((
        resolve_link(dom, document, href)?,
        target.is_some_and(|t| t.eq_ignore_ascii_case("_blank")),
    ))
}

fn anchor(dom: &Dom, mut node: NodeId) -> Option<(NodeId, &str)> {
    if !dom.is_connected(node) {
        return None;
    }
    loop {
        if let NodeKind::Element(element) = dom.node(node)?.kind() {
            if element.local_name == "iframe" {
                return None;
            }
            if matches!(element.namespace, Namespace::Html | Namespace::Svg)
                && element.local_name == "a"
                && let Ok(Some(href)) = dom.attribute(node, "href")
            {
                return Some((node, href));
            }
        }
        node = dom.parent(node)?;
    }
}

fn first_base_href(dom: &Dom) -> Option<&str> {
    first_base_attribute(dom, "href")
}

fn first_base_attribute<'a>(dom: &'a Dom, name: &str) -> Option<&'a str> {
    let mut pending = vec![dom.document()];
    while let Some(node) = pending.pop() {
        if let NodeKind::Element(element) = dom.node(node)?.kind()
            && element.namespace == Namespace::Html
            && element.local_name == "base"
            && let Ok(Some(href)) = dom.attribute(node, name)
        {
            return Some(href);
        }
        pending.extend(dom.children(node).unwrap_or_default().iter().rev());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Dom, NodeId, NodeKind, Point};
    use crate::app::ContentTextEditor;
    use crate::app_tests::headless_app_with;
    use render_browser::chrome::ChromeLayout;
    use render_browser::editor::AddressEditor;
    use render_core::document::DocumentRenderOptions;
    use render_core::layout::{FragmentKind, LayoutOptions, PhysicalSize};

    fn element(dom: &Dom, name: &str) -> NodeId {
        dom.nodes()
            .find_map(|(id, node)| {
                matches!(node.kind(), NodeKind::Element(data) if data.local_name == name)
                    .then_some(id)
            })
            .unwrap()
    }

    #[test]
    fn live_document_and_native_control_selections_copy_without_leaking_passwords() {
        let (mut app, tab) = headless_app_with("<p>文<b>字</b>!</p><input value='input'>");
        assert!(!app.page_copy_available());
        assert!(!app.copy_context_selection());
        let dom = app
            .pages
            .get_mut(&tab)
            .unwrap()
            .page
            .document_mut()
            .dom_mut();
        let field = element(dom, "input");
        dom.selection_select_all_children(dom.document(), element(dom, "p"))
            .unwrap();
        assert!(app.page_copy_available());
        assert!(app.copy_context_selection());
        assert_eq!(app.clipboard.read_text().as_deref(), Some("文字!"));
        let mut editor = AddressEditor::new("input");
        editor.set_focused(true);
        app.content_editor = Some(ContentTextEditor {
            tab,
            node: field,
            editor,
        });
        assert!(!app.page_copy_available());
        assert!(!app.copy_context_selection());
        let editor = &mut app.content_editor.as_mut().unwrap().editor;
        editor.place_cursor(1, false);
        editor.place_cursor(4, true);
        assert!(app.page_copy_available());
        assert!(app.copy_context_selection());
        assert_eq!(app.clipboard.read_text().as_deref(), Some("npu"));
        app.pages
            .get_mut(&tab)
            .unwrap()
            .page
            .document_mut()
            .dom_mut()
            .set_attribute(field, "type", "PaSsWoRd")
            .unwrap();
        assert!(!app.page_copy_available());
        assert!(!app.copy_context_selection());
        assert_eq!(app.clipboard.read_text().as_deref(), Some("npu"));
    }

    #[test]
    fn context_links_use_press_coordinates_scale_scroll_and_the_first_base() {
        let (mut app, tab) = headless_app_with(
            "<!doctype html><base href='https://example.test/docs/dir/'><base href='/wrong/'>\
             <div style='height:150px'></div>\
             <a href='../page?a=1&amp;b=2#top'><span>link</span></a>\
             <p>plain</p><a href='javascript:void(0)'>script</a>\
             <form action='/post'><button>submit</button></form>\
             <div style='height:900px'></div>",
        );
        let scale = 2.0;
        let layout = ChromeLayout::new(800, 600, scale, app.tabs.tabs());
        let top = layout.chrome_height as f32;
        app.layout = Some(layout);
        let page = app.pages.get_mut(&tab).unwrap();
        let rendered = page
            .page
            .document()
            .render_reference(DocumentRenderOptions {
                layout: LayoutOptions {
                    viewport: PhysicalSize {
                        width: 800.0 / scale,
                        height: (600.0 - top) / scale,
                    },
                    ..LayoutOptions::default()
                },
                ..DocumentRenderOptions::default()
            });
        let fragments = rendered.layout.fragments;
        page.scroll.update_metrics(
            fragments.scrollable_content_size.height,
            (600.0 - top) / scale,
        );
        assert!(page.scroll.scroll_to(100.0));
        let dom = page.page.document().dom();
        let point = |value: &str| {
            let rect = fragments.reachable_fragments().find(|fragment| {
                matches!(fragment.kind, FragmentKind::Text(_))
                    && matches!(fragment.source.and_then(|node| dom.node(node)).map(render_core::dom::Node::kind),
                        Some(NodeKind::Text(text)) if text == value)
            }).unwrap().rect;
            Point {
                x: scale * (rect.origin.x + rect.size.width / 2.0),
                y: top + scale * (rect.origin.y + rect.size.height / 2.0 - page.scroll.offset_y()),
            }
        };
        let [link, plain, script, submit] = ["link", "plain", "script", "submit"].map(point);
        page.fragments = Some(fragments.into());
        page.display_list = Some(rendered.display.list.into());
        app.cursor = plain;
        let expected = "https://example.test/docs/page?a=1&b=2#top";
        assert_eq!(app.context_link_url(link).unwrap().as_str(), expected);
        for other in [plain, script, submit, Point { x: 20.0, y: 2.0 }] {
            assert!(app.context_link_url(other).is_none());
        }
        app.pages.get_mut(&tab).unwrap().display_list = None;
        assert_eq!(app.context_link_url(link).unwrap().as_str(), expected);
        assert_eq!(app.pages[&tab].history.len(), 1);
        assert!(!app.page_copy_available());
    }
}
