//! Native popup commands. Keep a link snapshot so moving the pointer onto
//! the menu cannot retarget an action to the document below it.
use super::{
    BrowserApp, Completion, CursorIcon, Key, ModifiersState, NamedKey, NavigationIntent, Phase,
    Point, TabIntent, Url, Work, key_character_is,
};
use render_browser::chrome::{
    HitTarget, ToolbarButton,
    popup::{Command, Popup},
};

pub(crate) struct OpenMenu {
    pub(crate) list: Popup,
    link: Option<Url>,
}

impl BrowserApp {
    pub(super) fn repaint_popup(&mut self) {
        self.frame_damage.mark_full();
        self.repaint_chrome();
    }

    pub(super) fn dismiss_popup(&mut self) {
        if self.popup.take().is_some() {
            self.hot = self
                .layout
                .as_ref()
                .map_or(HitTarget::Chrome, |layout| layout.hit_test(self.cursor));
            self.frame_damage.mark_full();
        }
    }

    fn show_popup(
        &mut self,
        anchor: Point,
        rows: &[(Command, bool)],
        right: bool,
        link: Option<Url>,
    ) {
        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let list = Popup::new(
            anchor,
            self.frame_size.width,
            self.frame_size.height,
            layout.scale,
            rows,
            right,
        );
        self.address_menu = None;
        self.popup = Some(OpenMenu { list, link });
        self.cursor_icon = CursorIcon::Default;
        if let Some(window) = &self.window {
            window.set_cursor(self.cursor_icon);
        }
        self.repaint_popup();
    }

    fn menu_history(&self) -> [(Command, bool); 3] {
        let page = self.pages.get(&self.tabs.active_id());
        [
            (Command::Back, page.is_some_and(|p| p.history.can_go_back())),
            (
                Command::Forward,
                page.is_some_and(|p| p.history.can_go_forward()),
            ),
            (Command::Reload, true),
        ]
    }

    pub(super) fn open_browser_menu(&mut self) {
        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let Some(button) = layout
            .buttons
            .iter()
            .find(|b| b.button == ToolbarButton::Menu)
        else {
            return;
        };
        let anchor = Point {
            x: button.bounds.x + button.bounds.width,
            y: button.bounds.y + button.bounds.height + 4.0 * layout.scale,
        };
        let [back, forward, reload] = self.menu_history();
        let zoom = self.page_zoom(self.tabs.active_id());
        self.show_popup(
            anchor,
            &[
                (Command::NewTab, true),
                (Command::CloseTab, true),
                (Command::ReopenTab, !self.closed_tabs.is_empty()),
                back,
                forward,
                reload,
                (Command::Home, true),
                (Command::ZoomOut, zoom.step(false) != zoom),
                (
                    Command::ZoomReset(zoom.percent()),
                    zoom != super::PageZoom::default(),
                ),
                (Command::ZoomIn, zoom.step(true) != zoom),
                (Command::CopyAddress, true),
                (Command::Settings, true),
            ],
            true,
            None,
        );
    }

    pub(super) fn request_page_menu(&mut self) {
        if let Some(origin) = self.native_origin()
            && let Some(target) = self.content_pointer_target()
            && let Some(event) =
                self.native_mouse_event(target, "contextmenu", 2.0, Point::default(), 0.0, true)
        {
            self.enqueue_native_work(
                Work {
                    origin,
                    phase: Phase::Direct,
                    event: Some(event),
                    mouse: None,
                    completion: Completion::ContextMenu {
                        target,
                        position: self.cursor,
                    },
                },
                2,
            );
        } else {
            self.open_page_menu(self.cursor);
        }
    }

    pub(super) fn open_page_menu(&mut self, position: Point) {
        let link = self.context_link_url(position);
        let mut rows = vec![(Command::Copy, self.page_copy_available())];
        if let Some(url) = &link {
            rows.push((Command::OpenLink, matches!(url.scheme(), "http" | "https")));
            rows.push((Command::CopyLink, true));
        }
        rows.extend(self.menu_history());
        rows.push((Command::CopyAddress, true));
        self.show_popup(position, &rows, false, link);
    }

    pub(super) fn finish_popup(&mut self, command: Option<Command>) {
        let link = self.popup.as_mut().and_then(|p| p.link.take());
        self.dismiss_popup();
        match command {
            Some(Command::NewTab) => self.handle_tab_intent(TabIntent::New),
            Some(Command::ReopenTab) => self.reopen_closed_tab(),
            Some(Command::CloseTab) => {
                self.handle_tab_intent(TabIntent::Close(self.tabs.active_id()));
            }
            Some(Command::ZoomIn) => self.adjust_zoom(super::ZoomAction::In),
            Some(Command::ZoomOut) => self.adjust_zoom(super::ZoomAction::Out),
            Some(Command::ZoomReset(_)) => self.adjust_zoom(super::ZoomAction::Reset),
            Some(Command::Home) => self.emit_navigation(NavigationIntent::Home),
            Some(Command::Settings) => self.emit_navigation(NavigationIntent::Settings),
            Some(Command::Reload) => self.emit_navigation(NavigationIntent::Reload),
            Some(Command::Back) => self.emit_navigation(NavigationIntent::Back),
            Some(Command::Forward) => self.emit_navigation(NavigationIntent::Forward),
            Some(Command::Copy) => {
                self.copy_context_selection();
            }
            Some(Command::CopyAddress) => {
                self.clipboard.write_text(&self.tabs.active().address);
            }
            Some(Command::CopyLink) => {
                if let Some(url) = link {
                    self.clipboard.write_text(url.as_str());
                }
            }
            Some(Command::OpenLink) => {
                if let Some(url) = link {
                    self.open_web_tab(url);
                }
            }
            None => {}
        }
        self.repaint_popup();
    }

    pub(super) fn handle_menu_key(&mut self, key: &Key) -> bool {
        if let Some(menu) = &mut self.popup {
            match key {
                Key::Named(NamedKey::ArrowUp | NamedKey::ArrowDown | NamedKey::Tab) => {
                    menu.list.step(
                        matches!(key, Key::Named(NamedKey::ArrowUp)) || self.modifiers.shift_key(),
                    );
                    self.repaint_popup();
                }
                Key::Named(NamedKey::Enter | NamedKey::Space) => {
                    let command = menu.list.selected();
                    if command.is_some() {
                        self.finish_popup(command);
                    }
                }
                Key::Named(NamedKey::Escape) => self.finish_popup(None),
                _ if !self.modifiers.is_empty() => {
                    self.finish_popup(None);
                    return false;
                }
                _ => {}
            }
            return true;
        }
        if self.modifiers == ModifiersState::ALT && key_character_is(key, "f") {
            self.invalidate_native_input();
            self.open_browser_menu();
            return true;
        }
        false
    }
}
