//! Ordered host mouse events and their deferred default actions.
use super::{
    BrowserApp, Duration, ModifiersState, PageDomEvent, Point, RawKeyInput, TabId,
    content_interaction,
};
use render_core::event_loop::TaskId;
use std::collections::VecDeque;
use std::time::Instant;

const MAX_NATIVE_INPUTS: usize = 128;
const MAX_NATIVE_COMPLETIONS_PER_PASS: usize = 16;
type NodeId = render_core::dom::NodeId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(super) tab: TabId,
    pub(super) document: u64,
    pub(super) epoch: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Press {
    pub(super) origin: Origin,
    pub(super) target: NodeId,
    pub(super) hit: Option<NodeId>,
    pub(super) point: Point,
    pub(super) physical: Point,
    pub(super) modifiers: ModifiersState,
    pub(super) pressed_at: Duration,
    pub(super) scale: f32,
    pub(super) dragged: bool,
    /// Consecutive valid physical clicks on this target, not selection mode.
    pub(super) click_count: u16,
}

#[derive(Debug)]
pub(super) enum Completion {
    ContextMenu {
        target: NodeId,
        position: Point,
    },
    None,
    Press(Press),
    Release {
        press: Press,
        point: Option<Point>,
        click: Option<PageDomEvent>,
        double_click: Option<PageDomEvent>,
    },
    Click {
        target: NodeId,
        double_click: Option<PageDomEvent>,
    },
    Submit(NodeId),
    Keyboard {
        key: RawKeyInput,
        modifiers: ModifiersState,
    },
    Wheel {
        target: Option<NodeId>,
        cursor: Point,
        delta: f32,
        queued_at: Option<Instant>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    First,
    Last,
    Other,
    Motion,
    Direct,
}

#[derive(Debug)]
pub(super) struct Work {
    pub(super) origin: Origin,
    pub(super) phase: Phase,
    pub(super) event: Option<PageDomEvent>,
    pub(super) mouse: Option<PageDomEvent>,
    pub(super) completion: Completion,
}

#[derive(Debug)]
struct InFlight {
    work: Work,
    task: TaskId,
    compatibility: bool,
}

#[derive(Default)]
pub(crate) struct NativeInput {
    pub(super) epoch: u64,
    pending: VecDeque<Work>,
    flight: Option<InFlight>,
    /// The last completed non-drag physical click in this document.
    last_click: Option<Press>,
    pub(super) wheel_flush_route: Option<&'static str>,
}

impl NativeInput {
    pub(super) fn next_click_count(
        &self,
        origin: Origin,
        target: NodeId,
        at: Duration,
        physical: Point,
        scale: f32,
    ) -> u16 {
        let limit = 5.0 * scale.max(0.5);
        self.last_click
            .filter(|previous| {
                let dx = physical.x - previous.physical.x;
                let dy = physical.y - previous.physical.y;
                previous.origin == origin
                    && previous.target == target
                    && at.saturating_sub(previous.pressed_at) <= Duration::from_millis(500)
                    && dx.mul_add(dx, dy * dy) <= limit * limit
            })
            .map_or(1, |previous| previous.click_count.saturating_add(1))
    }

    pub(super) fn record_physical_click(&mut self, press: Press, valid: bool) {
        self.last_click = (valid && !press.dragged).then_some(press);
    }

    pub(super) fn reset_click_sequence(&mut self) {
        self.last_click = None;
    }

    #[cfg(test)]
    pub(crate) fn queued_len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn pending(&self) -> bool {
        self.flight.is_some() || !self.pending.is_empty()
    }
}

impl BrowserApp {
    // The native app integration tests are a sibling module. Expose only
    // test adapters, keeping production queue work and completion types local.
    #[cfg(test)]
    pub(crate) fn native_test_origin(&self) -> Option<Origin> {
        self.native_origin()
    }

    #[cfg(test)]
    pub(crate) fn native_test_invalidate(&mut self) {
        self.invalidate_native_input();
    }

    #[cfg(test)]
    pub(crate) fn native_test_enqueue_direct(&mut self, origin: Origin, event: PageDomEvent) {
        self.enqueue_native_work(
            Work {
                origin,
                phase: Phase::Direct,
                event: Some(event),
                mouse: None,
                completion: Completion::None,
            },
            0,
        );
    }

    #[cfg(test)]
    pub(crate) fn native_test_enqueue_wheel_target(
        &mut self,
        origin: Origin,
        cursor: Point,
        target: Option<NodeId>,
        delta: f32,
    ) {
        self.enqueue_native_wheel_target(origin, cursor, target, delta);
    }

    pub(super) fn native_origin(&self) -> Option<Origin> {
        if self.active_preview_visible() {
            return None;
        }
        let tab = self.tabs.active_id();
        Some(Origin {
            tab,
            document: self.pages.get(&tab)?.document_serial,
            epoch: self.native_input.epoch,
        })
    }

    pub(super) fn native_origin_live(&self, origin: Origin) -> bool {
        self.native_origin() == Some(origin)
    }

    pub(super) fn native_target_live(&self, origin: Origin, target: NodeId) -> bool {
        self.native_origin_live(origin)
            && self.pages.get(&origin.tab).is_some_and(|page| {
                let dom = page.page.document().dom();
                dom.is_connected(target) && dom.root_node(target, true) == dom.document()
            })
    }

    /// Discard a stale stream on browser chrome/focus transitions. Already
    /// queued DOM events may execute in the old document, but cannot run a
    /// default action on a different document or interaction.
    pub(super) fn invalidate_native_input(&mut self) {
        self.native_input.epoch = self.native_input.epoch.wrapping_add(1);
        // A wheel queued for the old focus/document/interaction must never
        // scroll the replacement tab or nested element.
        self.pending_scroll_delta = 0.0;
        if let Some(flight) = self.native_input.flight.take()
            && let Some(page) = self.pages.get_mut(&flight.work.origin.tab)
            && page.document_serial == flight.work.origin.document
            && page
                .native_input_task
                .is_some_and(|(id, _)| id == flight.task)
        {
            page.native_input_task = None;
        }
        self.native_input.pending.clear();
        self.native_input.reset_click_sequence();
        self.suppress_compat_mouse = false;
        self.native_mouse_document = None;
        self.native_primary_press = None;
        self.page_gesture = None;
        self.content_selecting = false;
        self.set_content_active(None);
    }

    /// Reserve one ordered queue slot without discarding a wheel or a
    /// distinct older target. Ordinary motion may be coalesced exactly as
    /// before; a pathological full non-motion queue applies backpressure by
    /// completing older tracked actions first. An invalidated document is
    /// the only reason to cancel this stale input.
    fn make_room_for_wheel_order(&mut self, origin: Origin) -> bool {
        let mut logged = false;
        while self.native_input.pending.len() >= MAX_NATIVE_INPUTS {
            if !self.native_origin_live(origin) {
                return false;
            }
            if let Some(index) = self
                .native_input
                .pending
                .iter()
                .position(|work| work.phase == Phase::Motion)
            {
                self.native_input.pending.remove(index);
                break;
            }
            if !logged {
                eprintln!(
                    "render-browser ordered wheel input backpressure: resolving older native actions"
                );
                logged = true;
            }
            self.pump_native_input(1);
            if self.native_input.pending.len() >= MAX_NATIVE_INPUTS {
                // A tracked DOM action may be behind a transport completion.
                // This exceptional saturation path preserves all wheel input
                // without spinning while older actions are still pending.
                self.poll_network();
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.native_origin_live(origin)
    }

    /// Capture one actual wheel event, and coalesce only contiguous samples
    /// with the same current document and target. Do not pump a new wheel
    /// immediately unless an extreme queue saturation requires backpressure.
    pub(super) fn enqueue_native_wheel(&mut self, origin: Origin, cursor: Point, delta: f32) {
        let same_cursor_target = self.native_input.pending.back().and_then(|last| {
            if last.origin == origin
                && let Completion::Wheel {
                    target,
                    cursor: previous,
                    ..
                } = last.completion
                && previous.x.to_bits() == cursor.x.to_bits()
                && previous.y.to_bits() == cursor.y.to_bits()
            {
                Some(target)
            } else {
                None
            }
        });
        let target = same_cursor_target.unwrap_or_else(|| self.content_hover_node_at_cursor());
        self.enqueue_native_wheel_target(origin, cursor, target, delta);
    }

    pub(super) fn enqueue_native_wheel_target(
        &mut self,
        origin: Origin,
        cursor: Point,
        target: Option<NodeId>,
        delta: f32,
    ) {
        if let Some(last) = self.native_input.pending.back_mut()
            && last.origin == origin
            && let Completion::Wheel {
                target: previous,
                cursor: previous_cursor,
                delta: total,
                ..
            } = &mut last.completion
            && *previous == target
            && (*total + delta).is_finite()
        {
            *total += delta;
            *previous_cursor = cursor;
            return;
        }
        if !self.make_room_for_wheel_order(origin) {
            return;
        }
        self.native_input.pending.push_back(Work {
            origin,
            phase: Phase::Direct,
            event: None,
            mouse: None,
            completion: Completion::Wheel {
                target,
                cursor,
                delta,
                queued_at: std::env::var_os("RENDER_WHEEL_PHASE_TRACE")
                    .is_some()
                    .then(Instant::now),
            },
        });
    }

    /// Snapshot input while it occurs; no native event or default action may
    /// jump ahead of a pending transition. Motion can be coalesced when the
    /// page is busy, but presses/releases/clicks are never coalesced.
    pub(super) fn enqueue_native_work(&mut self, work: Work, synchronous_pumps: usize) {
        if work.phase == Phase::Motion
            && let Some(last) = self.native_input.pending.back_mut()
            && last.phase == Phase::Motion
            && last.origin == work.origin
        {
            *last = work;
        } else {
            if self.native_input.pending.len() >= MAX_NATIVE_INPUTS {
                if let Some(index) = self
                    .native_input
                    .pending
                    .iter()
                    .position(|w| w.phase == Phase::Motion)
                {
                    self.native_input.pending.remove(index);
                } else if work.phase == Phase::Motion {
                    return;
                } else if self
                    .native_input
                    .pending
                    .iter()
                    .any(|entry| matches!(entry.completion, Completion::Wheel { .. }))
                {
                    if !self.make_room_for_wheel_order(work.origin) {
                        return;
                    }
                } else {
                    eprintln!(
                        "render-browser native input queue is full; canceling overflowing gesture"
                    );
                    self.invalidate_native_input();
                    self.page_gesture = None;
                    self.content_selecting = false;
                    self.set_content_active(None);
                    return;
                }
            }
            self.native_input.pending.push_back(work);
        }
        self.pump_native_input(synchronous_pumps);
    }

    fn queue_native_tracked(&mut self, work: Work, event: PageDomEvent, compatibility: bool) {
        let Some(task) = self
            .pages
            .get_mut(&work.origin.tab)
            .and_then(|page| page.queue_native_input(event))
        else {
            eprintln!(
                "render-browser could not queue native DOM input; canceling this input stream"
            );
            self.invalidate_native_input();
            return;
        };
        self.native_input.flight = Some(InFlight {
            work,
            task,
            compatibility,
        });
    }

    fn take_native_result(&mut self, flight: &InFlight) -> Option<bool> {
        self.pages
            .get_mut(&flight.work.origin.tab)?
            .take_native_input_result(flight.task)
    }

    /// Consume one actual event result before scheduling its compatibility
    /// event or default action. A missing outcome is genuinely pending, never
    /// interpreted as canceled or allowed. The normal page pump remains
    /// responsible for outstanding tasks on subsequent event-loop passes.
    pub(crate) fn pump_native_input(&mut self, mut synchronous_pumps: usize) {
        let deadline = Instant::now() + Duration::from_millis(24);
        for step in 0..MAX_NATIVE_COMPLETIONS_PER_PASS {
            // A runnable already executing is not preempted, but a batch of
            // deferred input/defaults must not extend a busy UI pass.
            if step > 0 && Instant::now() >= deadline {
                return;
            }
            if let Some(flight) = self.native_input.flight.take() {
                if !self.native_origin_live(flight.work.origin) {
                    if let Some(page) = self.pages.get_mut(&flight.work.origin.tab)
                        && page.document_serial == flight.work.origin.document
                        && page
                            .native_input_task
                            .is_some_and(|(id, _)| id == flight.task)
                    {
                        page.native_input_task = None;
                    }
                    self.suppress_compat_mouse = false;
                    continue;
                }
                let mut allowed = self.take_native_result(&flight);
                if allowed.is_none() && synchronous_pumps > 0 {
                    synchronous_pumps -= 1;
                    let id = flight.work.origin.tab;
                    let changed = self
                        .pages
                        .get_mut(&id)
                        .is_some_and(|page| page.run_page_turns().0);
                    self.drain_script_navigations(id);
                    self.sync_page_title(id);
                    if changed {
                        self.schedule_page_render_for_tab(id);
                    }
                    if !self.native_origin_live(flight.work.origin) {
                        if let Some(page) = self.pages.get_mut(&flight.work.origin.tab)
                            && page.document_serial == flight.work.origin.document
                            && page
                                .native_input_task
                                .is_some_and(|(id, _)| id == flight.task)
                        {
                            page.native_input_task = None;
                        }
                        self.suppress_compat_mouse = false;
                        continue;
                    }
                    allowed = self.take_native_result(&flight);
                }
                let Some(allowed) = allowed else {
                    self.native_input.flight = Some(flight);
                    return;
                };
                let mut work = flight.work;
                if flight.compatibility {
                    self.finish_native_work(work, allowed);
                } else {
                    if work.phase == Phase::First {
                        self.suppress_compat_mouse = !allowed;
                    }
                    if !self.suppress_compat_mouse
                        && let Some(mouse) = work.mouse.take()
                        && self.native_target_live(work.origin, mouse.target)
                    {
                        self.queue_native_tracked(work, mouse, true);
                        continue;
                    }
                    // A canceled pointerdown suppresses default mousedown
                    // focus/selection; a direct click/submit has its own result.
                    let allowed = work.phase == Phase::Direct && allowed;
                    self.finish_native_work(work, allowed);
                }
                continue;
            }
            let Some(mut work) = self.native_input.pending.pop_front() else {
                return;
            };
            if !self.native_origin_live(work.origin) {
                continue;
            }
            if work.phase == Phase::Motion {
                // Motion is asynchronous as before. Once older transitions
                // have resolved, queue the pair together without a host wait.
                if let Some(event) = work.event.take()
                    && self.native_target_live(work.origin, event.target)
                    && let Some(page) = self.pages.get_mut(&work.origin.tab)
                {
                    let _ = page.page.queue_dom_event(event);
                    if !self.suppress_compat_mouse
                        && let Some(mouse) = work.mouse.take()
                    {
                        let _ = page.page.queue_dom_event(mouse);
                    }
                }
                continue;
            }
            if let Some(event) = work.event.take()
                && self.native_target_live(work.origin, event.target)
            {
                self.queue_native_tracked(work, event, false);
            } else {
                self.finish_native_work(work, false);
            }
        }
    }

    fn finish_native_work(&mut self, work: Work, allowed: bool) {
        if work.phase == Phase::Last {
            self.suppress_compat_mouse = false;
        }
        if !self.native_origin_live(work.origin) {
            return;
        }
        match work.completion {
            Completion::ContextMenu { target, position } => {
                if allowed
                    && self.native_target_live(work.origin, target)
                    && !self.left_pointer_down
                {
                    self.open_page_menu(position);
                }
            }
            Completion::Press(press) => {
                if allowed && self.native_target_live(press.origin, press.target) {
                    self.apply_native_press(press);
                }
            }
            Completion::Release {
                press,
                point,
                click,
                double_click,
            } => {
                self.apply_native_release(press, point, click, double_click);
            }
            Completion::Click {
                target,
                double_click,
            } => {
                // dblclick follows the second click even if its default was
                // canceled. Queue it behind a possible submit continuation;
                // document/target invalidation still discards stale input.
                if let Some(event) = double_click
                    && self.native_target_live(work.origin, event.target)
                {
                    self.native_input.pending.push_front(Work {
                        origin: work.origin,
                        phase: Phase::Direct,
                        event: Some(event),
                        mouse: None,
                        completion: Completion::None,
                    });
                }
                if !allowed || !self.native_target_live(work.origin, target) {
                    return;
                }
                let form = self.pages.get(&work.origin.tab).and_then(|page| {
                    content_interaction::submit_form_for_node(page.page.document().dom(), target)
                });
                if let Some(form) = form {
                    self.native_input.pending.push_front(Work {
                        origin: work.origin,
                        phase: Phase::Direct,
                        event: Some(
                            PageDomEvent::new(form, "submit")
                                .bubbles(true)
                                .cancelable(true),
                        ),
                        mouse: None,
                        completion: Completion::Submit(target),
                    });
                } else {
                    self.perform_content_click_defaults(work.origin.tab, Some(target), true);
                }
            }
            Completion::Submit(target)
                if allowed && self.native_target_live(work.origin, target) =>
            {
                self.perform_content_click_defaults(work.origin.tab, Some(target), true);
            }
            Completion::Keyboard { key, modifiers } => {
                let old_modifiers = self.modifiers;
                self.modifiers = modifiers;
                self.handle_keyboard_now(&key);
                self.modifiers = old_modifiers;
            }
            Completion::Wheel {
                target,
                delta,
                queued_at,
                ..
            } => {
                if target.is_some_and(|target| !self.native_target_live(work.origin, target)) {
                    return;
                }
                if let Some(queued) = queued_at {
                    let route = self
                        .native_input
                        .wheel_flush_route
                        .unwrap_or("ordered-native");
                    eprintln!(
                        "render-browser wheel-flush route={route} queued_us={} delta={delta}",
                        queued.elapsed().as_micros()
                    );
                }
                // Native wheel default scrolling already had no tracked DOM
                // cancellation event. Do not mistake its event-less ordered
                // work for a canceled pointer/key default.
                self.apply_wheel_movement(delta, target);
            }
            Completion::None | Completion::Submit(_) => {}
        }
    }

    pub(super) fn native_document_point(&self) -> Option<Point> {
        let client = self.content_cursor()?;
        let page = self.pages.get(&self.tabs.active_id())?;
        Some(Point {
            x: client.x,
            y: client.y + page.scroll.offset_y(),
        })
    }

    fn physical_point_for_document(&self, point: Point) -> Option<Point> {
        let layout = self.layout.as_ref()?;
        let page = self.pages.get(&self.tabs.active_id())?;
        let scale = page.zoom.scale(layout.scale);
        Some(Point {
            x: point.x * scale,
            y: (point.y - page.scroll.offset_y()) * scale + layout.chrome_height as f32,
        })
    }

    fn apply_native_press(&mut self, press: Press) {
        // Keep the original hit and document position, even if a page script
        // scrolled while the event was queued. Never roll back the scroll.
        let old_cursor = self.cursor;
        let old_modifiers = self.modifiers;
        let physical_press = self.native_primary_press;
        let physical_content = self.primary_press_on_content;
        if let Some(cursor) = self.physical_point_for_document(press.point) {
            self.cursor = cursor;
        }
        self.modifiers = press.modifiers;
        self.native_primary_press = Some(press);
        let hit = press
            .hit
            .filter(|node| self.native_target_live(press.origin, *node))
            .or(Some(press.target));
        self.handle_content_press_for_hit(hit);
        if self.native_origin_live(press.origin) {
            self.native_primary_press = physical_press;
            self.primary_press_on_content = physical_content;
        }
        self.cursor = old_cursor;
        self.modifiers = old_modifiers;
    }

    fn apply_native_release(
        &mut self,
        press: Press,
        point: Option<Point>,
        click: Option<PageDomEvent>,
        double_click: Option<PageDomEvent>,
    ) {
        let old_cursor = self.cursor;
        let physical_press = self.native_primary_press;
        self.native_primary_press = Some(press);
        if let Some(point) = point.and_then(|point| self.physical_point_for_document(point)) {
            self.cursor = point;
        }
        if press.dragged && point.is_some() && self.page_gesture.is_some() {
            if let Some(gesture) = &mut self.page_gesture {
                gesture.dragged = true;
            }
            self.extend_page_selection(press.origin.tab);
        }
        // Selection mode only controls selection/default behavior for the
        // legacy embedding path. A second physical click (including word
        // selection), or a shift-click, still dispatches a trusted DOM click.
        // Retain the existing explicit selection-drag suppression.
        let activate = self.page_gesture.is_none_or(|gesture| !gesture.dragged);
        self.set_content_active(None);
        if self.content_selecting {
            if press.dragged
                && point.is_some()
                && let Some(content) = &self.content_editor
            {
                let index = self.content_index_at_x(content.tab, content.node, self.cursor.x);
                if let Some(content) = &mut self.content_editor {
                    content.editor.extend_pointer_selection(index);
                }
            }
            self.content_selecting = false;
            if let Some(content) = self.content_editor.as_mut() {
                content.editor.finish_pointer_selection();
            }
            self.repaint_chrome();
        }
        if let Some(gesture) = self.page_gesture.take()
            && point.is_some()
        {
            self.finish_page_gesture(gesture);
        }
        self.native_primary_press = physical_press;
        self.cursor = old_cursor;
        if activate && let Some(event) = click {
            self.native_input.pending.push_front(Work {
                origin: press.origin,
                phase: Phase::Direct,
                completion: Completion::Click {
                    target: event.target,
                    double_click,
                },
                event: Some(event),
                mouse: None,
            });
        }
        self.schedule_content_hover();
    }
}
