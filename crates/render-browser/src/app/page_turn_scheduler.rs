//! Fair page-turn ordering independent of the timer and input queues of each page.
use render_browser::model::TabId;

#[derive(Default)]
pub(crate) struct PageTurnScheduler {
    /// The last background page actually offered a turn. IDs are stable even
    /// when tabs are moved or closed.
    after_background: Option<u64>,
    /// The previous pass exhausted its time before a ready background page
    /// received service. At most one such page goes ahead of the active page
    /// next pass, so neither class can permanently starve the other.
    background_owed: bool,
    /// One extra active-first pass for a pending native default action.
    /// This credit cannot repeat until a ready background receives service.
    input_grace_used: bool,
}

impl PageTurnScheduler {
    pub(super) fn order(
        &mut self,
        active: TabId,
        active_input_pending: bool,
        candidates: impl IntoIterator<Item = (TabId, bool)>,
    ) -> Vec<TabId> {
        let mut active_exists = false;
        let mut background = Vec::new();
        for (id, ready) in candidates {
            if id == active {
                active_exists = true;
            } else {
                background.push((id, ready));
            }
        }
        background.sort_unstable_by_key(|(id, _)| id.as_u64());
        if let Some(after) = self.after_background {
            let split = background.partition_point(|(id, _)| id.as_u64() <= after);
            background.rotate_left(split);
        }
        let mut order = Vec::with_capacity(background.len() + usize::from(active_exists));
        if self.background_owed
            && let Some(index) = background.iter().position(|(_, ready)| *ready)
        {
            if active_input_pending && !self.input_grace_used {
                self.input_grace_used = true;
            } else {
                order.push(background.remove(index).0);
            }
        }
        if active_exists {
            order.push(active);
        }
        order.extend(background.into_iter().map(|(id, _)| id));
        order
    }

    pub(super) fn note_background(&mut self, id: TabId) {
        self.after_background = Some(id.as_u64());
    }

    pub(super) fn finish_pass(
        &mut self,
        ready_background_served: bool,
        ready_background_deferred: bool,
    ) {
        self.background_owed = ready_background_deferred && !ready_background_served;
        if !self.background_owed {
            self.input_grace_used = false;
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
    fn exhausted_active_passes_offer_each_ready_background_page_a_turn() {
        let ids = tabs();
        let active = ids[0];
        let mut scheduler = PageTurnScheduler::default();
        let ready = ids.map(|id| (id, true));
        for background in &ids[1..] {
            assert_eq!(scheduler.order(active, false, ready)[0], active);
            // Active consumed the pass before any background could run.
            scheduler.finish_pass(false, true);
            let order = scheduler.order(active, false, ready);
            assert_eq!(order[0], *background);
            assert_eq!(order[1], active);
            assert_eq!(order.len(), ids.len());
            // Even if the owed background consumed the whole next pass,
            // the active page is first again in the following pass.
            scheduler.note_background(*background);
            scheduler.finish_pass(true, true);
        }
    }

    #[test]
    fn native_input_gets_one_grace_pass_without_starving_background() {
        let ids = tabs();
        let active = ids[0];
        let ready = ids.map(|id| (id, true));
        let mut scheduler = PageTurnScheduler::default();
        scheduler.finish_pass(false, true);
        assert_eq!(scheduler.order(active, true, ready)[0], active);
        scheduler.finish_pass(false, true);
        assert_eq!(scheduler.order(active, true, ready)[0], ids[1]);
        scheduler.note_background(ids[1]);
        scheduler.finish_pass(true, true);
        assert_eq!(scheduler.order(active, true, ready)[0], active);
    }

    #[test]
    fn closed_cursor_and_idle_tabs_do_not_steal_an_owed_ready_turn() {
        let [active, closed, idle, ready] = tabs();
        let mut scheduler = PageTurnScheduler::default();
        scheduler.note_background(closed);
        scheduler.finish_pass(false, true);
        assert_eq!(
            scheduler.order(
                active,
                false,
                [(idle, false), (ready, true), (active, true)]
            ),
            [ready, active, idle],
        );
        assert_eq!(
            scheduler.order(active, false, [(active, true), (idle, false)]),
            [active, idle],
        );
    }
}
