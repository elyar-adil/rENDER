//! Fair page-turn ordering independent of each document's timer and input queues.
use render_browser::model::TabId;

#[derive(Default)]
pub(crate) struct PageTurnScheduler {
    /// Last ready page offered an ordinary turn. Stable IDs survive tab moves.
    after_ready: Option<u64>,
    /// At most one extra active-page input turn before ordinary rotation resumes.
    input_credit_used: bool,
    priority_tab: Option<TabId>,
}

impl PageTurnScheduler {
    pub(super) fn order(
        &mut self,
        active: TabId,
        active_input_pending: bool,
        candidates: impl IntoIterator<Item = (TabId, bool)>,
    ) -> Vec<TabId> {
        let mut ready = Vec::new();
        let mut idle = Vec::new();
        for (id, is_ready) in candidates {
            if is_ready {
                ready.push(id);
            } else {
                idle.push(id);
            }
        }
        ready.sort_unstable_by_key(|id| id.as_u64());
        idle.sort_unstable_by_key(|id| id.as_u64());
        if let Some(after) = self.after_ready {
            let split = ready.partition_point(|id| id.as_u64() <= after);
            ready.rotate_left(split);
        }
        self.priority_tab = None;
        // Chrome input itself already runs between event-loop passes. Boost
        // only an actual document's pending native action, not an unrelated
        // timer merely because its tab happens to be selected.
        if active_input_pending
            && !self.input_credit_used
            && let Some(index) = ready.iter().position(|&id| id == active)
            && index != 0
        {
            let priority = ready.remove(index);
            ready.insert(0, priority);
            self.priority_tab = Some(priority);
        }
        ready.extend(idle);
        ready
    }

    pub(super) fn note_ready_turn(&mut self, id: TabId) {
        if self.priority_tab == Some(id) {
            self.input_credit_used = true;
            self.priority_tab = None;
        } else {
            self.after_ready = Some(id.as_u64());
            self.input_credit_used = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_browser::model::{TabIntent, TabModel};

    fn tabs() -> [TabId; 4] {
        let mut model = TabModel::new("A", "render://home");
        [
            model.active_id(),
            model.apply(TabIntent::New).unwrap(),
            model.apply(TabIntent::New).unwrap(),
            model.apply(TabIntent::New).unwrap(),
        ]
    }

    #[test]
    fn exhausted_pass_rotates_every_ready_page_without_extra_active_turns() {
        let ids = tabs();
        let active = ids[0];
        let mut scheduler = PageTurnScheduler::default();
        let ready = ids.map(|id| (id, true));
        for expected in ids.into_iter().cycle().take(12) {
            let order = scheduler.order(active, false, ready);
            assert_eq!(order[0], expected);
            assert_eq!(order.len(), ids.len());
            scheduler.note_ready_turn(expected);
        }
    }

    #[test]
    fn native_input_gets_one_extra_turn_without_resetting_rotation() {
        let ids = tabs();
        let active = ids[0];
        let mut scheduler = PageTurnScheduler::default();
        let ready = ids.map(|id| (id, true));
        assert_eq!(scheduler.order(active, false, ready)[0], active);
        scheduler.note_ready_turn(active);
        for expected in ids[1..].iter().copied() {
            assert_eq!(scheduler.order(active, true, ready)[0], active);
            scheduler.note_ready_turn(active);
            assert_eq!(scheduler.order(active, true, ready)[0], expected);
            scheduler.note_ready_turn(expected);
        }
    }

    #[test]
    fn closed_cursor_and_idle_tabs_do_not_delay_ready_turn() {
        let [active, closed, idle, ready] = tabs();
        let mut scheduler = PageTurnScheduler::default();
        scheduler.note_ready_turn(closed);
        assert_eq!(
            scheduler.order(
                active,
                false,
                [(idle, false), (ready, true), (active, false)]
            ),
            [ready, active, idle],
        );
        assert_eq!(
            scheduler.order(active, true, [(active, false), (idle, false)]),
            [active, idle],
        );
    }
}
