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

use super::dom_exception::DomExceptionName;
use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::convert::required_argument;
use crate::runtime::types::ElementRect;
use crate::runtime::types::JsMicrotask;
use crate::utf16::JsString;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use crate::value::ResizeWatch;
use crate::value::{IntersectionMargin, IntersectionWatch, MutationWatch};
use render_css::selector::MatchContext;
use render_dom::Dom;
use render_dom::MutationKind;
use render_dom::NodeId;

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_observers_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::IntersectionObserve => self.intersection_observe(receiver, arguments),
            NativeFunction::IntersectionUnobserve => {
                self.intersection_unobserve(receiver, arguments)
            }
            NativeFunction::IntersectionDisconnect => self.intersection_disconnect(receiver),
            NativeFunction::IntersectionTakeRecords => self.intersection_take_records(receiver),
            NativeFunction::ResizeObserve => self.resize_observe(receiver, arguments),
            NativeFunction::ResizeUnobserve => self.resize_unobserve(receiver, arguments),
            NativeFunction::ResizeDisconnect => self.resize_disconnect(receiver),
            NativeFunction::ResizeTakeRecords => self.resize_take_records(dom, receiver),
            NativeFunction::MutationObserve => self.mutation_observe(dom, receiver, arguments),
            NativeFunction::MutationDisconnect => self.mutation_disconnect(receiver),
            NativeFunction::MutationTakeRecords => self.mutation_take_records(dom, receiver),
            NativeFunction::WindowMatchMedia => self.window_match_media(arguments),
            NativeFunction::MediaQueryListMediaGetter => {
                self.media_query_list_attribute(receiver, false)
            }
            NativeFunction::MediaQueryListMatchesGetter => {
                self.media_query_list_attribute(receiver, true)
            }
            NativeFunction::MediaQueryListAddEventListener => {
                self.media_query_list_add_event_listener(receiver, arguments)
            }
            NativeFunction::MediaQueryListRemoveEventListener => {
                self.media_query_list_remove_event_listener(receiver, arguments)
            }
            NativeFunction::MediaQueryListAddListener => {
                self.media_query_list_add_listener(receiver, arguments)
            }
            NativeFunction::MediaQueryListRemoveListener => {
                Ok(self.media_query_list_remove_listener(receiver, arguments))
            }
            other => self.dispatch_residual_native(dom, other, receiver, arguments),
        }
    }
}

impl JsRuntime {
    pub(in crate::runtime) fn intersection_observer_constructor(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let callback = Self::require_callable_object(
            required_argument(arguments, 0, "IntersectionObserver")?,
            &self.realm,
        )?;
        let prototype = self
            .realm
            .get_property(constructor, "prototype")
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        let options = arguments.get(1).and_then(|value| match value {
            JsValue::Object(object) => Some(*object),
            _ => None,
        });
        let root = options
            .and_then(|object| self.realm.get_property(object, "root"))
            .filter(|value| !matches!(value, JsValue::Undefined))
            .unwrap_or(JsValue::Null);
        let margin_text = match options.and_then(|o| self.realm.get_property(o, "rootMargin")) {
            Some(value) if !matches!(value, JsValue::Undefined) => {
                self.to_string_value(dom, &value)?.to_lossy()
            }
            _ => String::new(),
        };
        let root_margin = parse_intersection_margin(&margin_text)
            .ok_or_else(|| self.dom_exception(DomExceptionName::Syntax, "Invalid rootMargin"))?;
        let thresholds =
            match options.and_then(|object| self.realm.get_property(object, "threshold")) {
                Some(JsValue::Object(array)) => self.array_elements_for(dom, array)?,
                Some(value) if !matches!(value, JsValue::Undefined) => vec![value],
                _ => Vec::new(),
            };
        let mut thresholds = thresholds
            .iter()
            .map(|value| self.to_number_value(dom, value))
            .collect::<Result<Vec<_>, _>>()?;
        if thresholds.iter().any(|value| !value.is_finite()) {
            return Err(JsError::type_error(
                "IntersectionObserver threshold must be finite",
            ));
        }
        if thresholds.iter().any(|value| !(0.0..=1.0).contains(value)) {
            return Err(self.range_error("IntersectionObserver threshold must be between 0 and 1"));
        }
        if thresholds.is_empty() {
            thresholds.push(0.0);
        }
        thresholds.sort_by(f64::total_cmp);
        let threshold_values = thresholds
            .iter()
            .map(|&value| JsValue::Number(value))
            .collect::<Vec<_>>();
        self.ensure_heap_capacity(2)?;
        let observer = self.realm.create_object(prototype);
        *self
            .realm
            .host_mut(observer)
            .expect("newly created observer has host storage") = ObjectHost::IntersectionObserver {
            callback,
            targets: Vec::new(),
            thresholds,
            root_margin,
            viewport_root: matches!(root, JsValue::Null),
        };
        self.with_transient_roots(&[observer], |runtime| {
            let threshold_array = runtime.create_array_from_values(&threshold_values)?;
            for (name, value) in [
                ("root", root),
                (
                    "rootMargin",
                    JsValue::String(serialize_intersection_margin(root_margin).into()),
                ),
                ("thresholds", JsValue::Object(threshold_array)),
            ] {
                runtime.realm.set_property(observer, name.to_owned(), value);
            }
            Ok::<_, JsError>(())
        })?;
        Ok(JsValue::Object(observer))
    }

    pub(in crate::runtime) fn intersection_observe(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.value_as_node(required_argument(arguments, 0, "observe")?)?;
        let Some(ObjectHost::IntersectionObserver { targets, .. }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible IntersectionObserver receiver",
            ));
        };
        if !targets.iter().any(|watch| watch.target == target) {
            targets.push(IntersectionWatch {
                target,
                previous: None,
            });
            if !self.intersection_observers.contains(&receiver) {
                self.intersection_observers.push(receiver);
            }
            self.queue_intersection_observer(receiver);
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn intersection_unobserve(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.value_as_node(required_argument(arguments, 0, "unobserve")?)?;
        let Some(ObjectHost::IntersectionObserver { targets, .. }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible IntersectionObserver receiver",
            ));
        };
        targets.retain(|watch| watch.target != target);
        if targets.is_empty() {
            self.intersection_observers.retain(|&id| id != receiver);
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn intersection_disconnect(
        &mut self,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::IntersectionObserver { targets, .. }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible IntersectionObserver receiver",
            ));
        };
        targets.clear();
        self.intersection_observers.retain(|&id| id != receiver);
        // A scheduled delivery sees an empty target list and does nothing.
        // Do not remove tasks from before the shared microtask cursor.
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn intersection_take_records(
        &mut self,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        if !matches!(
            self.realm.host(receiver),
            Some(ObjectHost::IntersectionObserver { .. })
        ) {
            return Err(JsError::type_error(
                "incompatible IntersectionObserver receiver",
            ));
        }
        Ok(JsValue::Object(self.create_array_from_values(&[])?))
    }

    pub(in crate::runtime) fn resize_observer_constructor(
        &mut self,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let callback = Self::require_callable_object(
            required_argument(arguments, 0, "ResizeObserver")?,
            &self.realm,
        )?;
        let prototype = self
            .realm
            .get_property(constructor, "prototype")
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        self.ensure_heap_capacity(2)?;
        let observer = self.realm.create_object(prototype);
        *self
            .realm
            .host_mut(observer)
            .expect("newly created observer has host storage") = ObjectHost::ResizeObserver {
            callback,
            targets: Vec::new(),
            queued: Vec::new(),
        };
        self.resize_observers.push(observer);
        Ok(JsValue::Object(observer))
    }

    pub(in crate::runtime) fn resize_observe(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.value_as_node(required_argument(arguments, 0, "observe")?)?;
        let rect = self.installed_element_rect(target);
        let Some(ObjectHost::ResizeObserver {
            targets, queued, ..
        }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error("incompatible ResizeObserver receiver"));
        };
        // Re-observing an active target is a no-op, not a second initial
        // notification (Resize Observer §2.2 `observe`).
        let added = if targets.iter().any(|watch| watch.target == target) {
            false
        } else {
            let watch = ResizeWatch { target, rect };
            targets.push(watch);
            // The initial size is delivered through the same queue a later
            // change uses: `observe()` must call back even before layout runs.
            queued.push(watch);
            true
        };
        if added {
            self.queue_resize_observer(receiver);
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn resize_unobserve(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.value_as_node(required_argument(arguments, 0, "unobserve")?)?;
        let Some(ObjectHost::ResizeObserver {
            targets, queued, ..
        }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error("incompatible ResizeObserver receiver"));
        };
        targets.retain(|watch| watch.target != target);
        // An entry already queued for a target that is no longer observed
        // must not be delivered.
        queued.retain(|watch| watch.target != target);
        let empty = targets.is_empty();
        if empty {
            self.pending_microtasks
                .retain(|task| !matches!(task, JsMicrotask::ResizeObserver(id) if *id == receiver));
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn resize_disconnect(
        &mut self,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::ResizeObserver {
            targets, queued, ..
        }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error("incompatible ResizeObserver receiver"));
        };
        targets.clear();
        queued.clear();
        self.pending_microtasks
            .retain(|task| !matches!(task, JsMicrotask::ResizeObserver(id) if *id == receiver));
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn resize_take_records(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::ResizeObserver { queued, .. }) = self.realm.host_mut(receiver) else {
            return Err(JsError::type_error("incompatible ResizeObserver receiver"));
        };
        let drained = std::mem::take(queued);
        self.pending_microtasks
            .retain(|task| !matches!(task, JsMicrotask::ResizeObserver(id) if *id == receiver));
        let values = drained
            .iter()
            .map(|watch| self.resize_observer_entry(dom, watch.target, watch.rect))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(JsValue::Object(self.create_array_from_values(&values)?))
    }

    /// The border-box geometry currently installed for `target`, or zero when
    /// the embedding has not laid the node out. The same zero is what
    /// `getBoundingClientRect` reports for an unlaid-out element, so the
    /// initial observation and a later geometry pass agree on the baseline.
    fn installed_element_rect(&self, target: NodeId) -> ElementRect {
        self.element_geometry
            .get(&target.as_u64())
            .copied()
            .unwrap_or(ElementRect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            })
    }

    /// Compare every observed target against the geometry the last delivery
    /// used, queueing one entry per changed target and exactly one delivery
    /// microtask for the observer.
    pub(in crate::runtime) fn queue_resize_observers(&mut self) {
        if self.resize_observers.is_empty() {
            return;
        }
        for observer in std::mem::take(&mut self.resize_observers) {
            let current = match self.realm.host(observer) {
                Some(ObjectHost::ResizeObserver { targets, .. }) => targets
                    .iter()
                    .map(|watch| (watch.target, self.installed_element_rect(watch.target)))
                    .collect::<Vec<_>>(),
                _ => continue,
            };
            let changed = if let Some(ObjectHost::ResizeObserver {
                targets, queued, ..
            }) = self.realm.host_mut(observer)
            {
                let mut changed = false;
                for (target, rect) in current {
                    let Some(watch) = targets.iter_mut().find(|watch| watch.target == target)
                    else {
                        continue;
                    };
                    if rect != watch.rect {
                        watch.rect = rect;
                        // One entry per target per delivery: a second layout
                        // pass before the microtask runs updates the pending
                        // entry instead of appending a duplicate.
                        if let Some(queued) =
                            queued.iter_mut().find(|queued| queued.target == target)
                        {
                            queued.rect = rect;
                        } else {
                            queued.push(ResizeWatch { target, rect });
                        }
                        changed = true;
                    }
                }
                changed
            } else {
                false
            };
            self.resize_observers.push(observer);
            if changed {
                self.queue_resize_observer(observer);
            }
        }
    }

    pub(in crate::runtime) fn queue_resize_observer(&mut self, observer: ObjectId) {
        if !self
            .pending_microtasks
            .iter()
            .any(|task| matches!(task, JsMicrotask::ResizeObserver(id) if *id == observer))
        {
            self.pending_microtasks
                .push(JsMicrotask::ResizeObserver(observer));
        }
    }

    pub(in crate::runtime) fn notify_resize_observer(
        &mut self,
        dom: &mut Dom,
        observer: ObjectId,
    ) -> Result<JsValue, JsError> {
        let callback = match self.realm.host(observer) {
            Some(ObjectHost::ResizeObserver { callback, .. }) => callback,
            _ => return Ok(JsValue::Undefined),
        };
        let drained = match self.realm.host_mut(observer) {
            Some(ObjectHost::ResizeObserver { queued, .. }) => std::mem::take(queued),
            _ => Vec::new(),
        };
        if drained.is_empty() {
            return Ok(JsValue::Undefined);
        }
        let entries = drained
            .iter()
            .map(|watch| self.resize_observer_entry(dom, watch.target, watch.rect))
            .collect::<Result<Vec<_>, _>>()?;
        let entries = self.create_array_from_values(&entries)?;
        self.call_with_this(
            dom,
            callback,
            &[JsValue::Object(entries), JsValue::Object(observer)],
            JsValue::Object(observer),
        )
    }

    fn resize_observer_entry(
        &mut self,
        dom: &Dom,
        target: NodeId,
        rect: ElementRect,
    ) -> Result<JsValue, JsError> {
        let constructor = self
            .realm
            .global("ResizeObserverEntry")
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        let prototype = constructor
            .and_then(|object| self.realm.get_property(object, "prototype"))
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        // Build the values first and the entry last, so no allocation after the
        // entry exists can force a collection that the entry is not rooted for.
        self.ensure_heap_capacity(8)?;
        let target = self.wrap_node(dom, target)?;
        let content_rect = self.rect_value(rect);
        let border_box = self.resize_size_array(rect)?;
        let content_box = self.resize_size_array(rect)?;
        let entry = self.realm.create_object(prototype);
        for (name, value) in [
            ("target", target),
            ("contentRect", content_rect),
            ("borderBoxSize", JsValue::Object(border_box)),
            ("contentBoxSize", JsValue::Object(content_box)),
        ] {
            self.realm.set_property(entry, name.to_owned(), value);
        }
        Ok(JsValue::Object(entry))
    }

    /// One `ResizeObserverSize` array: the interface exposes a sequence even
    /// though every current box has exactly one entry.
    fn resize_size_array(&mut self, rect: ElementRect) -> Result<ObjectId, JsError> {
        let size = self.realm.create_ordinary_object();
        for (name, value) in [("inlineSize", rect.width), ("blockSize", rect.height)] {
            self.realm
                .set_property(size, name.to_owned(), JsValue::Number(f64::from(value)));
        }
        self.create_array_from_values(&[JsValue::Object(size)])
    }

    pub(in crate::runtime) fn mutation_observer_constructor(
        &mut self,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let callback = Self::require_callable_object(
            required_argument(arguments, 0, "MutationObserver")?,
            &self.realm,
        )?;
        let prototype = self
            .realm
            .get_property(constructor, "prototype")
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        self.ensure_heap_capacity(2)?;
        let observer = self.realm.create_object(prototype);
        *self
            .realm
            .host_mut(observer)
            .expect("newly created observer has host storage") = ObjectHost::MutationObserver {
            callback,
            targets: Vec::new(),
            queued: Vec::new(),
        };
        self.mutation_observers.push(observer);
        Ok(JsValue::Object(observer))
    }

    pub(in crate::runtime) fn mutation_observe(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.value_as_node(required_argument(arguments, 0, "observe")?)?;
        let options = arguments.get(1).and_then(|value| match value {
            JsValue::Object(object) => Some(*object),
            _ => None,
        });
        let enabled = |name: &str| {
            options
                .and_then(|object| self.realm.get_property(object, name))
                .is_some_and(|value| matches!(value, JsValue::Boolean(true)))
        };
        let watch = MutationWatch {
            target,
            subtree: enabled("subtree"),
            child_list: enabled("childList"),
            attributes: enabled("attributes"),
            character_data: enabled("characterData"),
        };
        // Flush earlier records against the watches that existed when they
        // were produced, before adding a new watch in this same script turn.
        if matches!(
            self.realm.host_ref(receiver),
            Some(ObjectHost::MutationObserver { .. })
        ) {
            self.queue_mutation_deliveries(dom);
        }
        let Some(ObjectHost::MutationObserver { targets, .. }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible MutationObserver receiver",
            ));
        };
        if !targets.contains(&watch) {
            targets.push(watch);
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn mutation_disconnect(
        &mut self,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::MutationObserver {
            targets, queued, ..
        }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible MutationObserver receiver",
            ));
        };
        targets.clear();
        queued.clear();
        self.pending_microtasks.retain(
            |task| !matches!(task, JsMicrotask::MutationObserver(observer) if *observer == receiver),
        );
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn mutation_take_records(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
    ) -> Result<JsValue, JsError> {
        // takeRecords() reads the current queue, including mutations already
        // performed in this script before the microtask checkpoint.
        if matches!(
            self.realm.host_ref(receiver),
            Some(ObjectHost::MutationObserver { .. })
        ) {
            self.queue_mutation_deliveries(dom);
        }
        let Some(ObjectHost::MutationObserver { queued, .. }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible MutationObserver receiver",
            ));
        };
        let drained = std::mem::take(queued);
        let values = drained
            .iter()
            .map(|record| self.mutation_record_value(dom, record))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(JsValue::Object(self.create_array_from_values(&values)?))
    }

    /// Copy journal records newer than the last seen revision into every
    /// registered observer's queue, then schedule one delivery microtask per
    /// observer with pending records.
    pub(in crate::runtime) fn queue_mutation_deliveries(&mut self, dom: &Dom) {
        if self.mutation_observers.is_empty() {
            self.mutation_seen_revision = dom.revision();
            return;
        }
        let Ok(batch) = dom.mutations_since(self.mutation_seen_revision) else {
            return;
        };
        self.mutation_seen_revision = batch.to_revision;
        if batch.records.is_empty() {
            return;
        }
        for observer in std::mem::take(&mut self.mutation_observers) {
            let watches = match self.realm.host(observer) {
                Some(ObjectHost::MutationObserver { targets, .. }) => targets.clone(),
                _ => continue,
            };
            if watches.is_empty() {
                self.mutation_observers.push(observer);
                continue;
            }
            let mut delivered = Vec::new();
            for watch in &watches {
                for record in &batch.records {
                    let target = record.kind.target();
                    let relevant = target == watch.target
                        || (watch.subtree && Self::has_ancestor(dom, target, watch.target));
                    let matches = match &record.kind {
                        MutationKind::ChildList { .. } => watch.child_list,
                        MutationKind::Attribute { .. } => watch.attributes,
                        MutationKind::CharacterData { .. } => watch.character_data,
                        // Shadow attachment and live form state queue no authored
                        // record: they are only rendering invalidations.
                        MutationKind::ShadowRootAttached { .. }
                        | MutationKind::InputStateChanged { .. } => false,
                    };
                    if relevant && matches {
                        delivered.push(record.clone());
                    }
                }
            }
            self.mutation_observers.push(observer);
            if delivered.is_empty() {
                continue;
            }
            if let Some(ObjectHost::MutationObserver { queued, .. }) = self.realm.host_mut(observer)
            {
                queued.extend(delivered);
            }
            if !self
                .pending_microtasks
                .iter()
                .any(|task| matches!(task, JsMicrotask::MutationObserver(id) if *id == observer))
            {
                self.pending_microtasks
                    .push(JsMicrotask::MutationObserver(observer));
            }
        }
    }

    pub(in crate::runtime) fn notify_mutation_observer(
        &mut self,
        dom: &mut Dom,
        observer: ObjectId,
    ) -> Result<JsValue, JsError> {
        let callback = match self.realm.host(observer) {
            Some(ObjectHost::MutationObserver { callback, .. }) => callback,
            _ => return Ok(JsValue::Undefined),
        };
        let drained = match self.realm.host_mut(observer) {
            Some(ObjectHost::MutationObserver { queued, .. }) => std::mem::take(queued),
            _ => Vec::new(),
        };
        if drained.is_empty() {
            return Ok(JsValue::Undefined);
        }
        let records = drained
            .iter()
            .map(|record| self.mutation_record_value(dom, record))
            .collect::<Result<Vec<_>, _>>()?;
        let records = self.create_array_from_values(&records)?;
        self.call_with_this(
            dom,
            callback,
            &[JsValue::Object(records), JsValue::Object(observer)],
            JsValue::Object(observer),
        )
    }

    pub(in crate::runtime) fn mutation_record_value(
        &mut self,
        dom: &Dom,
        record: &render_dom::MutationRecord,
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let object = self.realm.create_object(None);
        let kind = &record.kind;
        let (type_name, target, attribute_name, added, removed) = match kind {
            // Never queued for script: `queue_mutation_deliveries` filters it out,
            // so this record never reaches a converted value.
            MutationKind::ShadowRootAttached { .. } | MutationKind::InputStateChanged { .. } => {
                return Ok(JsValue::Null);
            }
            MutationKind::ChildList {
                target,
                added,
                removed,
            } => (
                "childList",
                *target,
                None,
                added.as_slice(),
                removed.as_slice(),
            ),
            MutationKind::Attribute { target, local_name } => (
                "attributes",
                *target,
                Some(local_name.clone()),
                &[][..],
                &[][..],
            ),
            MutationKind::CharacterData { target } => {
                ("characterData", *target, None, &[][..], &[][..])
            }
        };
        self.realm.set_property(
            object,
            "type".to_owned(),
            JsValue::String((type_name.to_owned()).into()),
        );
        let wrapper = self.wrap_node(dom, target)?;
        self.realm
            .set_property(object, "target".to_owned(), wrapper);
        self.realm.set_property(
            object,
            "attributeName".to_owned(),
            attribute_name.map_or(JsValue::Null, |name| JsValue::String(JsString::from(name))),
        );
        for (name, nodes) in [("addedNodes", added), ("removedNodes", removed)] {
            let values = nodes
                .iter()
                .map(|node| self.wrap_node(dom, *node))
                .collect::<Result<Vec<_>, _>>()?;
            let list = self.create_array_from_values(&values)?;
            self.realm
                .set_property(object, name.to_owned(), JsValue::Object(list));
        }
        for name in [
            "previousSibling",
            "nextSibling",
            "attributeNamespace",
            "oldValue",
        ] {
            self.realm
                .set_property(object, name.to_owned(), JsValue::Null);
        }
        Ok(JsValue::Object(object))
    }

    pub(in crate::runtime) fn has_ancestor(dom: &Dom, node: NodeId, ancestor: NodeId) -> bool {
        let mut current = Some(node);
        while let Some(candidate) = current {
            if candidate == ancestor {
                return true;
            }
            current = dom.parent(candidate);
        }
        false
    }

    pub(in crate::runtime) fn queue_intersection_observer(&mut self, observer: ObjectId) {
        if !self.pending_microtasks[self.microtask_cursor..]
            .iter()
            .any(|task| matches!(task, JsMicrotask::IntersectionObserver(id) if *id == observer))
        {
            self.pending_microtasks
                .push(JsMicrotask::IntersectionObserver(observer));
        }
    }

    pub(in crate::runtime) fn queue_intersection_observers(&mut self) {
        for observer in self.intersection_observers.clone() {
            if matches!(
                self.realm.host_ref(observer),
                Some(ObjectHost::IntersectionObserver { targets, .. }) if !targets.is_empty()
            ) {
                self.queue_intersection_observer(observer);
            }
        }
    }

    pub(in crate::runtime) fn notify_intersection_observer(
        &mut self,
        dom: &mut Dom,
        observer: ObjectId,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::IntersectionObserver {
            callback,
            targets,
            thresholds,
            root_margin,
            viewport_root,
        }) = self.realm.host_ref(observer)
        else {
            return Ok(JsValue::Undefined);
        };
        let callback = *callback;
        let root_margin = if *viewport_root {
            *root_margin
        } else {
            // Existing explicit-root fallback is still viewport-only. Do not
            // pretend its rootMargin is correct for a nested clipping root.
            [IntersectionMargin::Pixels(0.0); 4]
        };
        let root_bounds = intersection_root_bounds(self.viewport, root_margin);
        let mut changed = Vec::new();
        for (watch_index, watch) in targets.iter().enumerate() {
            if dom.node(watch.target).is_none() {
                continue;
            }
            let geometry = self.element_geometry.get(&watch.target.as_u64()).copied();
            let observation = intersection_geometry(geometry, self.viewport, root_bounds);
            let index = thresholds.partition_point(|value| *value <= observation.ratio);
            let state = (index, observation.is_intersecting);
            if watch.previous != Some(state) {
                changed.push((watch_index, watch.target, state, observation));
            }
        }
        let mut entries = Vec::with_capacity(changed.len());
        // Only allocate JS entry objects for genuine state crossings. Keep
        // intermediate entries rooted while constructing a batched callback.
        let mark = self.transient_roots.len();
        let result = (|| {
            for &(_, target, _, observation) in &changed {
                let entry = self.intersection_entry(dom, target, observation)?;
                if let JsValue::Object(id) = entry {
                    self.transient_roots.push(id);
                }
                entries.push(entry);
            }
            if let Some(ObjectHost::IntersectionObserver { targets, .. }) =
                self.realm.host_mut(observer)
            {
                for (index, target, state, _) in changed {
                    if let Some(watch) = targets
                        .get_mut(index)
                        .filter(|watch| watch.target == target)
                    {
                        watch.previous = Some(state);
                    }
                }
            }
            Ok::<_, JsError>(())
        })();
        if let Err(error) = result {
            self.transient_roots.truncate(mark);
            return Err(error);
        }
        let result = if entries.is_empty() {
            Ok(JsValue::Undefined)
        } else {
            self.create_array_from_values(&entries).and_then(|entries| {
                self.transient_roots.push(entries);
                self.call_with_this(
                    dom,
                    callback,
                    &[JsValue::Object(entries), JsValue::Object(observer)],
                    JsValue::Object(observer),
                )
            })
        };
        self.transient_roots.truncate(mark);
        result
    }

    /// `window.matchMedia(query)` (CSSOM View §"matchMedia").
    ///
    /// The `matches` value is `render_css::cascade::media_query_list_matches`
    /// against the viewport this realm was last given, which is the *same*
    /// function the cascade uses to decide whether a `@media` rule applies. One
    /// evaluator, one answer: a query whose `@media` rule is live and a
    /// `matchMedia` built from the same text cannot disagree, and a hardcoded
    /// `false` would hand every responsive site the wrong branch on first
    /// paint.
    pub(in crate::runtime) fn window_match_media(
        &mut self,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let media = required_argument(arguments, 0, "matchMedia")?.to_js_string();
        let matches = self.media_query_matches(&(media).to_lossy());
        let prototype = self.realm.media_query_list_prototype();
        self.ensure_heap_capacity(1)?;
        let list = self.realm.create_object(Some(prototype));
        *self
            .realm
            .host_mut(list)
            .expect("a freshly created object has host storage") = ObjectHost::MediaQueryList {
            media: media.to_lossy(),
            matches,
            listeners: Vec::new(),
        };
        // `media` and `matches` are accessors on `MediaQueryList.prototype`
        // reading the host, so the list carries no own copy of either. A
        // `readonly attribute` that is an own data property would have to be
        // rewritten on every viewport change, and a property that is only
        // correct until someone forgets to rewrite it is the failure this
        // interface is supposed to avoid.
        self.media_query_lists.push(list);
        Ok(JsValue::Object(list))
    }

    /// The `MediaQueryList.prototype` `media` and `matches` accessors.
    pub(in crate::runtime) fn media_query_list_attribute(
        &self,
        receiver: ObjectId,
        want_matches: bool,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::MediaQueryList { media, matches, .. }) = self.realm.host(receiver)
        else {
            return Err(JsError::type_error(
                "MediaQueryList attribute read on an incompatible receiver",
            ));
        };
        Ok(if want_matches {
            JsValue::Boolean(matches)
        } else {
            JsValue::String((media).into())
        })
    }

    /// Evaluate one media query against the current viewport, through the
    /// cascade's own oracle.
    fn media_query_matches(&self, media: &str) -> bool {
        render_css::cascade::media_query_list_matches(
            media,
            &MatchContext {
                viewport_width: Some(self.viewport.width),
                viewport_height: Some(self.viewport.height),
                resolution: Some(self.device_pixel_ratio as f32),
                ..MatchContext::default()
            },
        )
    }

    /// Re-evaluate every live list and queue a `change` dispatch for each one
    /// whose answer flipped.
    ///
    /// The diff is against the *stored* value rather than against the previous
    /// call, which is what makes it correct under repeated evaluation: calling
    /// this twice with the same viewport queues nothing the second time, and a
    /// list that flips true-then-false-then-true across three frames fires once
    /// per flip rather than once per frame.
    pub(in crate::runtime) fn queue_media_query_list_changes(&mut self) {
        if self.media_query_lists.is_empty() {
            return;
        }
        for list in std::mem::take(&mut self.media_query_lists) {
            let (media, previous) = match self.realm.host(list) {
                Some(ObjectHost::MediaQueryList { media, matches, .. }) => (media.clone(), matches),
                // Swept since the last call. Drop it rather than resurrect it.
                _ => continue,
            };
            let current = self.media_query_matches(&media);
            if let Some(ObjectHost::MediaQueryList { matches, .. }) = self.realm.host_mut(list) {
                *matches = current;
            }
            if current == previous {
                self.media_query_lists.push(list);
                continue;
            }
            if let Some(ObjectHost::MediaQueryList { matches, .. }) = self.realm.host_mut(list) {
                *matches = current;
            }
            self.media_query_lists.push(list);
            if !self
                .pending_microtasks
                .iter()
                .any(|task| matches!(task, JsMicrotask::MediaQueryListChange(id) if *id == list))
            {
                self.pending_microtasks
                    .push(JsMicrotask::MediaQueryListChange(list));
            }
        }
    }

    /// Fire one `MediaQueryList`'s `change` notification.
    ///
    /// CSSOM View fires the `change` event at the list itself, so `this` is the
    /// list and the event carries the list's new `matches` and its `media`. The
    /// three registration mechanisms are all honoured, in the order a browser
    /// uses: the `onchange` attribute handler, then the `change` listeners, then
    /// the deprecated `addListener` callbacks - the last because a `MediaQueryList`
    /// is the one interface in wide use where a library may still be using the
    /// pre-2018 API and dropping it would silently break exactly the responsive
    /// code that only works through the listener.
    pub(in crate::runtime) fn notify_media_query_list(
        &mut self,
        dom: &mut Dom,
        list: ObjectId,
    ) -> Result<JsValue, JsError> {
        let (media, matches, listeners) = match self.realm.host(list) {
            Some(ObjectHost::MediaQueryList {
                media,
                matches,
                listeners,
            }) => (media.clone(), matches, listeners.clone()),
            _ => return Ok(JsValue::Undefined),
        };
        let event = self.media_query_list_event(&media, matches)?;
        let mut outcome = Ok(JsValue::Undefined);
        let onchange = self.realm.get_property(list, "onchange");
        if let Some(handler) = onchange.and_then(|value| match value {
            JsValue::Object(handler) if Self::is_callable_object(handler, &self.realm) => {
                Some(handler)
            }
            _ => None,
        }) {
            outcome = self.call_with_this(
                dom,
                handler,
                &[JsValue::Object(event)],
                JsValue::Object(list),
            );
        }
        for listener in listeners {
            let call = self.call_with_this(
                dom,
                listener,
                &[JsValue::Object(event)],
                JsValue::Object(list),
            );
            // A listener that throws does not cancel the remaining listeners, and
            // the first failure is what the caller reports.
            if outcome.is_ok() {
                outcome = call;
            }
        }
        outcome
    }

    /// A `MediaQueryListEvent` (CSSOM View): an `Event` with `type: "change"`,
    /// the list's `media`, and its new `matches`.
    fn media_query_list_event(&mut self, media: &str, matches: bool) -> Result<ObjectId, JsError> {
        let prototype = self.realm.global("Event").and_then(|value| match value {
            JsValue::Object(constructor) => self
                .realm
                .get_property(constructor, "prototype")
                .and_then(|value| match value {
                    JsValue::Object(prototype) => Some(prototype),
                    _ => None,
                }),
            _ => None,
        });
        self.ensure_heap_capacity(1)?;
        let event = self.realm.create_object(prototype);
        for (name, value) in [
            ("type", JsValue::String(("change".to_owned()).into())),
            ("media", JsValue::String((media.to_owned()).into())),
            ("matches", JsValue::Boolean(matches)),
        ] {
            self.realm.set_property(event, name.to_owned(), value);
        }
        Ok(event)
    }

    /// `MediaQueryList.addEventListener(type, listener)`. Only `change` has an
    /// observable effect, so any other type is accepted and ignored rather than
    /// refused: a `MediaQueryList` is an `EventTarget`, and a target that threw
    /// on an unrelated type would break `addEventListener` in generic code.
    pub(in crate::runtime) fn media_query_list_add_event_listener(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let event_type = required_argument(arguments, 0, "addEventListener")?.to_js_string();
        let listener = Self::require_callable_object(
            required_argument(arguments, 1, "addEventListener")?,
            &self.realm,
        )?;
        if event_type != "change" {
            return Ok(JsValue::Undefined);
        }
        let Some(ObjectHost::MediaQueryList { listeners, .. }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "addEventListener called on an incompatible MediaQueryList receiver",
            ));
        };
        // DOM §"add an event listener" is a set, so a second registration of the
        // same function is not two notifications.
        if !listeners.contains(&listener) {
            listeners.push(listener);
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn media_query_list_remove_event_listener(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let listener = Self::require_callable_object(
            required_argument(arguments, 1, "removeEventListener")?,
            &self.realm,
        )?;
        let Some(ObjectHost::MediaQueryList { listeners, .. }) = self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "removeEventListener called on an incompatible MediaQueryList receiver",
            ));
        };
        listeners.retain(|candidate| *candidate != listener);
        Ok(JsValue::Undefined)
    }

    /// The deprecated `addListener`. It shares the listener list with
    /// `addEventListener("change", ...)` and returns the callback, which is what
    /// the pre-2018 contract was: a `MediaQueryList` is the one object whose
    /// listener registration returned its argument.
    pub(in crate::runtime) fn media_query_list_add_listener(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let listener = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        if let JsValue::Object(callback) = listener
            && Self::is_callable_object(callback, &self.realm)
        {
            let Some(ObjectHost::MediaQueryList { listeners, .. }) = self.realm.host_mut(receiver)
            else {
                return Err(JsError::type_error(
                    "addListener called on an incompatible MediaQueryList receiver",
                ));
            };
            if !listeners.contains(&callback) {
                listeners.push(callback);
            }
        }
        Ok(listener)
    }

    pub(in crate::runtime) fn media_query_list_remove_listener(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> JsValue {
        if let Some(JsValue::Object(callback)) = arguments.first()
            && let Some(ObjectHost::MediaQueryList { listeners, .. }) =
                self.realm.host_mut(receiver)
        {
            listeners.retain(|candidate| candidate != callback);
        }
        arguments.first().cloned().unwrap_or(JsValue::Undefined)
    }

    fn intersection_entry(
        &mut self,
        dom: &Dom,
        target: NodeId,
        observation: IntersectionGeometry,
    ) -> Result<JsValue, JsError> {
        let constructor = self
            .realm
            .global("IntersectionObserverEntry")
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        let prototype = constructor
            .and_then(|object| self.realm.get_property(object, "prototype"))
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        self.ensure_heap_capacity(5)?;
        let entry = self.realm.create_object(prototype);
        self.with_transient_roots(&[entry], |runtime| {
            for (name, rect) in [
                ("boundingClientRect", observation.target_bounds),
                ("intersectionRect", observation.intersection),
                ("rootBounds", observation.root_bounds),
            ] {
                let value = runtime.rect_value(rect);
                runtime.realm.set_property(entry, name.to_owned(), value);
            }
            let target = runtime.wrap_node(dom, target)?;
            for (name, value) in [
                ("time", JsValue::Number(Self::monotonic_now_ms())),
                ("target", target),
                (
                    "isIntersecting",
                    JsValue::Boolean(observation.is_intersecting),
                ),
                ("intersectionRatio", JsValue::Number(observation.ratio)),
            ] {
                runtime.realm.set_property(entry, name.to_owned(), value);
            }
            Ok::<_, JsError>(())
        })?;
        Ok(JsValue::Object(entry))
    }
}

fn parse_intersection_margin(input: &str) -> Option<[IntersectionMargin; 4]> {
    let mut margins = Vec::with_capacity(4);
    for token in input.split_ascii_whitespace() {
        if margins.len() == 4 {
            return None;
        }
        let lower = token.to_ascii_lowercase();
        let (number, percent, scale) = if let Some(number) = lower.strip_suffix('%') {
            (number, true, 1.0)
        } else {
            [
                ("px", 1.0),
                ("cm", 96.0 / 2.54),
                ("mm", 96.0 / 25.4),
                ("in", 96.0),
                ("pt", 96.0 / 72.0),
                ("pc", 16.0),
                ("q", 96.0 / 101.6),
            ]
            .into_iter()
            .find_map(|(unit, scale)| {
                lower
                    .strip_suffix(unit)
                    .map(|number| (number, false, scale))
            })?
        };
        let number = number.parse::<f64>().ok()? * scale;
        if !number.is_finite() || number.abs() > f64::from(f32::MAX) {
            return None;
        }
        // Absolute root margins are serialized as integral CSS pixels by the
        // browser's root geometry conversion, including negative fractions.
        margins.push(if percent {
            IntersectionMargin::Percent(number as f32)
        } else {
            IntersectionMargin::Pixels(number.floor() as f32)
        });
    }
    let zero = IntersectionMargin::Pixels(0.0);
    Some(match margins.as_slice() {
        [] => [zero; 4],
        [a] => [*a; 4],
        [a, b] => [*a, *b, *a, *b],
        [a, b, c] => [*a, *b, *c, *b],
        [a, b, c, d] => [*a, *b, *c, *d],
        _ => return None,
    })
}

fn serialize_intersection_margin(margins: [IntersectionMargin; 4]) -> String {
    margins
        .map(|margin| match margin {
            IntersectionMargin::Pixels(value) => format!("{value}px"),
            IntersectionMargin::Percent(value) => format!("{value}%"),
        })
        .join(" ")
}

fn intersection_root_bounds(
    viewport: ElementRect,
    margins: [IntersectionMargin; 4],
) -> ElementRect {
    let [top, right, bottom, left] = margins.map(|margin| match margin {
        IntersectionMargin::Pixels(value) => value,
        IntersectionMargin::Percent(value) => value / 100.0 * viewport.width,
    });
    ElementRect {
        x: -left,
        y: -top,
        width: (viewport.width + left + right).max(0.0),
        height: (viewport.height + top + bottom).max(0.0),
    }
}

#[derive(Clone, Copy)]
struct IntersectionGeometry {
    root_bounds: ElementRect,
    target_bounds: ElementRect,
    intersection: ElementRect,
    is_intersecting: bool,
    ratio: f64,
}

fn intersection_geometry(
    geometry: Option<ElementRect>,
    viewport: ElementRect,
    root_bounds: ElementRect,
) -> IntersectionGeometry {
    let mut target_bounds = geometry.unwrap_or_default();
    if geometry.is_some() {
        target_bounds.x -= viewport.x;
        target_bounds.y -= viewport.y;
    }
    let left = target_bounds.x.max(root_bounds.x);
    let top = target_bounds.y.max(root_bounds.y);
    let right = (target_bounds.x + target_bounds.width).min(root_bounds.x + root_bounds.width);
    let bottom = (target_bounds.y + target_bounds.height).min(root_bounds.y + root_bounds.height);
    let is_intersecting = geometry.is_some() && right >= left && bottom >= top;
    let intersection = if is_intersecting {
        ElementRect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    } else {
        ElementRect::default()
    };
    let area = f64::from(target_bounds.width.max(0.0)) * f64::from(target_bounds.height.max(0.0));
    let ratio = if area > 0.0 {
        f64::from(intersection.width) * f64::from(intersection.height) / area
    } else if is_intersecting {
        1.0
    } else {
        0.0
    };
    IntersectionGeometry {
        root_bounds,
        target_bounds,
        intersection,
        is_intersecting,
        ratio,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use render_html::parse_document;

    fn paragraph(dom: &Dom) -> NodeId {
        let body = crate::runtime::builtins::dom::find_body_node(dom, dom.document())
            .expect("document has a body");
        dom.children(body).unwrap_or_default()[0]
    }

    fn install_rect(
        runtime: &mut JsRuntime,
        target: NodeId,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) {
        let mut geometry = BTreeMap::new();
        geometry.insert(
            target.as_u64(),
            ElementRect {
                x,
                y,
                width,
                height,
            },
        );
        runtime.install_element_geometry(geometry);
    }

    fn drain(runtime: &mut JsRuntime, dom: &mut Dom) {
        for _ in 0..8 {
            let tasks = runtime.take_pending_microtasks();
            if tasks.is_empty() {
                return;
            }
            for task in tasks {
                runtime
                    .invoke_microtask(dom, task)
                    .expect("ResizeObserver delivery should execute");
            }
        }
    }

    #[test]
    fn intersection_observer_distinguishes_empty_boxes_from_missing_geometry() {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let target = paragraph(&parsed.dom);
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(800.0, 600.0, 0.0, 100.0);
        runtime
            .execute(
                &mut parsed.dom,
                r#"
            var result;
            new IntersectionObserver(function(entries) {
                result = entries[0].isIntersecting + ":" + entries[0].intersectionRatio;
            }, {threshold:[0,0.5,1]}).observe(document.querySelector("p"));
        "#,
            )
            .unwrap();
        for (rect, expected) in [
            (None, "false:0"),
            (Some((20.0, 180.0, 800.0, 0.0)), "true:1"),
            (Some((20.0, 99.0, 800.0, 0.0)), "false:0"),
            (Some((800.0, 700.0, 0.0, 0.0)), "true:1"),
            (Some((800.0, 200.0, 20.0, 20.0)), "true:0"),
            (Some((790.0, 200.0, 20.0, 20.0)), "true:0.5"),
        ] {
            if let Some((x, y, width, height)) = rect {
                install_rect(&mut runtime, target, x, y, width, height);
            }
            drain(&mut runtime, &mut parsed.dom);
            assert_eq!(
                runtime.execute(&mut parsed.dom, "result").unwrap().value,
                JsValue::String(expected.into()),
                "{rect:?}"
            );
        }
    }

    /// Same authored 800x700 viewport and 100x100 target geometry as the
    /// real browser oracle. An unchanged threshold bucket must not allocate
    /// another entry, even if the ratio itself changes inside that bucket.
    #[test]
    fn intersection_observer_viewport_margin_threshold_transitions() {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let target = paragraph(&parsed.dom);
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(800.0, 700.0, 0.0, 0.0);
        install_rect(&mut runtime, target, 5.0, 800.0, 100.0, 100.0);
        runtime.execute(&mut parsed.dom, r#"
           var log = [], target = document.querySelector('p');
           var observer = new IntersectionObserver(function(entries) {
               for (var e of entries) log.push([e.isIntersecting,e.intersectionRatio,e.rootBounds.height,e.rootBounds.y,e.intersectionRect.x,e.intersectionRect.y,e.intersectionRect.width,e.intersectionRect.height].join(':'));
           }, {rootMargin:'100px 0px',threshold:[1,0.5,0]});
           observer.observe(target);
        "#).unwrap();
        drain(&mut runtime, &mut parsed.dom);
        let evaluate = |runtime: &mut JsRuntime, dom: &mut Dom, source| {
            runtime.execute(dom, source).unwrap().value
        };
        assert_eq!(
            evaluate(
                &mut runtime,
                &mut parsed.dom,
                "[observer.rootMargin,observer.thresholds.join(','),log.splice(0).join('|')].join(';')"
            ),
            JsValue::String("100px 0px 100px 0px;0,0.5,1;true:0:900:-100:5:800:100:0".into())
        );
        for (scroll, expected) in [
            (0.0, ""),
            (25.0, ""),
            (50.0, "true:0.5:900:-100:5:750:100:50"),
            (60.0, ""),
            (100.0, "true:1:900:-100:5:700:100:100"),
            (110.0, ""),
            (900.0, ""),
            (1000.0, "true:0:900:-100:5:-100:100:0"),
            (1001.0, "false:0:900:-100:0:0:0:0"),
            (0.0, "true:0:900:-100:5:800:100:0"),
        ] {
            runtime.install_viewport(800.0, 700.0, 0.0, scroll);
            drain(&mut runtime, &mut parsed.dom);
            assert_eq!(
                evaluate(&mut runtime, &mut parsed.dom, "log.splice(0).join('|')"),
                JsValue::String(expected.into()),
                "scroll={scroll}"
            );
        }
        runtime
            .execute(
                &mut parsed.dom,
                "observer.unobserve(target); observer.observe(target);",
            )
            .unwrap();
        drain(&mut runtime, &mut parsed.dom);
        assert_eq!(
            evaluate(&mut runtime, &mut parsed.dom, "log.splice(0).length"),
            JsValue::Number(1.0)
        );
        runtime
            .execute(&mut parsed.dom, "observer.disconnect();")
            .unwrap();
        runtime.install_viewport(800.0, 700.0, 0.0, 100.0);
        drain(&mut runtime, &mut parsed.dom);
        assert_eq!(
            evaluate(&mut runtime, &mut parsed.dom, "log.length"),
            JsValue::Number(0.0)
        );
        runtime
            .execute(&mut parsed.dom, "observer.observe(target)")
            .unwrap();
        drain(&mut runtime, &mut parsed.dom);
        assert_eq!(
            evaluate(&mut runtime, &mut parsed.dom, "log.length"),
            JsValue::Number(1.0)
        );
    }

    #[test]
    fn intersection_observer_options_and_percentage_root_width() {
        let result = run(
            r#"var vals = ['','0','2cm','10px 5%','-1px','1em','auto','1px 2px 3px 4px 5px','1e2px'];
            var margins = vals.map(function(m){try{return new IntersectionObserver(function(){},{rootMargin:m}).rootMargin}catch(e){return e.name}});
            var thresholds = [[1,.5,0,.5],[],[-.1],[1.1],[NaN],[Infinity],[null],['.5']].map(function(t){try{return new IntersectionObserver(function(){},{threshold:t}).thresholds.join(',')}catch(e){return e.name}});
            margins.join('|')+';'+thresholds.join('|')"#,
        );
        assert_eq!(
            result,
            "0px 0px 0px 0px|SyntaxError|75px 75px 75px 75px|10px 5% 10px 5%|-1px -1px -1px -1px|SyntaxError|SyntaxError|SyntaxError|100px 100px 100px 100px;0,0.5,0.5,1|0|RangeError|RangeError|TypeError|TypeError|0|0.5"
        );
        assert_eq!(
            intersection_root_bounds(
                ElementRect {
                    x: 0.0,
                    y: 0.0,
                    width: 800.0,
                    height: 700.0
                },
                parse_intersection_margin("10% 5%").unwrap()
            ),
            ElementRect {
                x: -40.0,
                y: -80.0,
                width: 880.0,
                height: 860.0
            }
        );
    }

    /// Drive the frame loop the way an embedder does: publish a viewport, then
    /// drain whatever the publish queued. This is the whole of the contract
    /// `matchMedia` needs from the embedding, and it is a contract that already
    /// exists for `IntersectionObserver`, so `MediaQueryList` notification is
    /// not a new frame-ordering question.
    fn frame(runtime: &mut JsRuntime, dom: &mut Dom, width: f32, height: f32) {
        runtime.install_viewport(width, height, 0.0, 0.0);
        for _ in 0..8 {
            let tasks = runtime.take_pending_microtasks();
            if tasks.is_empty() {
                return;
            }
            for task in tasks {
                runtime
                    .invoke_microtask(dom, task)
                    .expect("a MediaQueryList change handler should run");
            }
        }
    }

    fn run(source: &str) -> String {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime
            .execute(&mut parsed.dom, source)
            .expect("script should execute")
            .value
            .to_js_string()
            .to_lossy()
    }

    /// The initial value comes from the cascade's own media-query evaluator, so
    /// a query whose `@media` rule is live and the same text handed to
    /// `matchMedia` cannot disagree. The `false` cases are the load-bearing ones:
    /// a hardcoded `false` would pass them and hand every responsive site the
    /// wrong branch on first paint.
    #[test]
    fn match_media_evaluates_its_query_against_the_installed_viewport() {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(1000.0, 800.0, 0.0, 0.0);
        let outcome = runtime
            .execute(
                &mut parsed.dom,
                r"
                function answer(query) {
                    var mql = matchMedia(query);
                    return mql.matches;
                }
                [
                    answer('(min-width: 900px)'),
                    answer('(min-width: 1100px)'),
                    answer('screen'),
                    answer('(min-width: 100px) and (min-width: 900px)'),
                    answer('not (min-width: 1100px)'),
                    answer('(backdrop-filter: blur(2px))')
                ].join(',')
            ",
            )
            .expect("matchMedia should execute");
        // The last one is a media *feature* rather than a media query, and
        // Media Queries 4 §2.1.1's "unknown means false" fallback is what makes
        // it answer `false` rather than throwing.
        assert_eq!(
            outcome.value.to_js_string().to_lossy(),
            "true,false,true,true,true,false"
        );
    }

    /// `media` echoes the query as given, which is what a script that re-uses the
    /// string to build a `<link media>` or a class name depends on.
    #[test]
    fn a_media_query_list_reports_its_query_and_its_interface() {
        assert_eq!(
            run(r"
                var mql = matchMedia('(min-width: 900px)');
                [
                    mql.media,
                    typeof mql.matches,
                    Object.prototype.toString.call(mql),
                    Object.getPrototypeOf(mql) === MediaQueryList.prototype,
                    mql instanceof MediaQueryList,
                    typeof mql.addEventListener,
                    typeof mql.removeEventListener,
                    typeof mql.addListener,
                    typeof mql.removeListener
                ].join(',')
            "),
            "(min-width: 900px),boolean,[object MediaQueryList],true,true,function,\
function,function,function"
        );
        // The interface object exists because CSSOM View declares the interface
        // `[Exposed=Window]`, but it has no constructor operation, so
        // `new MediaQueryList()` is a `TypeError` rather than a list.
        assert_eq!(
            run(
                "var threw = 'no'; try { new MediaQueryList(); } catch (e) { threw = e.name; } threw"
            ),
            "TypeError"
        );
        // `onchange` starts `null`, as CSSOM's `EventHandler` attribute does, and
        // is assignable.
        assert_eq!(run("matchMedia('screen').onchange === null"), "true");
        assert_eq!(
            run(
                "var mql = matchMedia('screen'); mql.onchange = function () {}; \
                typeof mql.onchange"
            ),
            "function"
        );
    }

    /// **The case the whole interface exists for.** A `MediaQueryList` whose
    /// `matches` is right and which never fires `change` is the failure this
    /// project treats as worst, and it is the one every responsive site's
    /// listener-shaped code depends on - the initial value is read once at
    /// startup, and everything after that is the event.
    ///
    /// The three assertions are the three halves of the contract: the listener
    /// fires, it fires with the *new* value, and it fires only on a flip. The
    /// third is what stops a resize storm from producing a notification per
    /// frame, which is the difference between a notification and a CPU cost.
    #[test]
    fn a_media_query_list_fires_change_when_the_viewport_flips_its_answer() {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        // Subscribe under a viewport the query does not match, so the first
        // publish that matches is a real flip.
        runtime.install_viewport(400.0, 300.0, 0.0, 0.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
            window.log = [];
            window.mql = matchMedia('(min-width: 900px)');
            mql.addEventListener('change', function (event) {
                window.log.push([
                    event.type,
                    event.matches,
                    event.media,
                    this === window.mql,
                    this.matches === event.matches
                ].join('|'));
            });
        ",
            )
            .expect("the subscription should be set up");
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "mql.matches")
                .expect("matches readable")
                .value
                .to_js_string()
                .to_lossy(),
            "false",
            "a 400px viewport must not satisfy a 900px min-width"
        );

        // Publishing a viewport that still does not match is not a flip.
        frame(&mut runtime, &mut parsed.dom, 500.0, 400.0);
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "log.length")
                .expect("log readable")
                .value
                .to_js_string()
                .to_lossy(),
            "0"
        );

        // Crossing the threshold is a flip, and the event carries the new value.
        frame(&mut runtime, &mut parsed.dom, 1000.0, 800.0);
        // A second identical frame must be silent: the diff is against the last
        // *evaluation*, not against the previous call.
        frame(&mut runtime, &mut parsed.dom, 1000.0, 800.0);
        let log = runtime
            .execute(&mut parsed.dom, "log.join(';')")
            .expect("log readable")
            .value
            .to_js_string()
            .to_lossy();
        assert_eq!(
            log, "change|true|(min-width: 900px)|true|true",
            "the event must carry the new matches, this must be the list, and \
             reading `matches` off the list during the handler must agree"
        );

        // And back down again, which is the second flip and not a duplicate.
        frame(&mut runtime, &mut parsed.dom, 800.0, 600.0);
        frame(&mut runtime, &mut parsed.dom, 500.0, 400.0);
        let log = runtime
            .execute(&mut parsed.dom, "log.join(';')")
            .expect("log readable")
            .value
            .to_js_string()
            .to_lossy();
        assert_eq!(
            log,
            "change|true|(min-width: 900px)|true|true;\
             change|false|(min-width: 900px)|true|true"
        );
    }

    /// `matches` is readable *before* the notification runs, because the value is
    /// applied when the viewport is published and the event is queued after it.
    /// A caller that reads `mql.matches` in the same turn as the resize - which
    /// is what code that also re-renders does - must not see the old answer.
    #[test]
    fn matches_is_updated_when_the_viewport_is_published_not_when_the_event_runs() {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(1000.0, 800.0, 0.0, 0.0);
        runtime
            .execute(
                &mut parsed.dom,
                "var mql = matchMedia('(min-width: 900px)');",
            )
            .expect("matchMedia should execute");
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "mql.matches")
                .expect("matches readable")
                .value
                .to_js_string()
                .to_lossy(),
            "true"
        );
        // Publish without draining: the notification is queued, not run, and the
        // value is already the new one.
        runtime.install_viewport(500.0, 400.0, 0.0, 0.0);
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "mql.matches")
                .expect("matches readable")
                .value
                .to_js_string()
                .to_lossy(),
            "false"
        );
    }

    /// All three registration mechanisms, because a `MediaQueryList` is the one
    /// interface where a library may still be on the pre-2018 API and dropping
    /// `addListener` would break exactly the code that only works through a
    /// listener.
    #[test]
    fn onchange_listeners_and_the_deprecated_add_listener_all_fire() {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(1000.0, 800.0, 0.0, 0.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                window.order = [];
                var mql = matchMedia('(min-width: 900px)');
                mql.onchange = function () { order.push('onchange'); };
                mql.addListener(function () { order.push('addListener'); });
                mql.addEventListener('change', function () { order.push('listener'); });
            ",
            )
            .expect("the three registrations should be accepted");
        frame(&mut runtime, &mut parsed.dom, 500.0, 400.0);
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "order.join(',')")
                .expect("order readable")
                .value
                .to_js_string()
                .to_lossy(),
            "onchange,addListener,listener"
        );

        // `addListener` is a set, so registering the same function twice fires it
        // once, and `removeListener` takes it back out.
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(1000.0, 800.0, 0.0, 0.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                window.hits = 0;
                var mql = matchMedia('(min-width: 900px)');
                function listener() { hits += 1; }
                mql.addListener(listener);
                mql.addListener(listener);
                mql.removeListener(listener);
            ",
            )
            .expect("the registrations should be accepted");
        frame(&mut runtime, &mut parsed.dom, 500.0, 400.0);
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "hits")
                .expect("hits readable")
                .value
                .to_js_string()
                .to_lossy(),
            "0"
        );
    }

    /// An `EventTarget` that threw on an unrelated type would break
    /// `addEventListener` in generic code, so a non-`change` type is accepted
    /// and ignored.
    #[test]
    fn a_non_change_event_type_is_accepted_and_ignored() {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(1000.0, 800.0, 0.0, 0.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                window.other = 0;
                var mql = matchMedia('(min-width: 900px)');
                mql.addEventListener('resize', function () { other += 1; });
                mql.addEventListener('change', function () { other += 10; });
            ",
            )
            .expect("the registrations should be accepted");
        frame(&mut runtime, &mut parsed.dom, 500.0, 400.0);
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "other")
                .expect("other readable")
                .value
                .to_js_string()
                .to_lossy(),
            "10"
        );
    }

    /// A query that cannot be answered - a feature Media Queries 4 §2.1.1 has no
    /// evaluation for - must not fire on every frame. It is a constant `false`,
    /// and a constant answer produces no events.
    #[test]
    fn a_query_the_engine_cannot_answer_is_a_constant_false_and_fires_nothing() {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime.install_viewport(1000.0, 800.0, 0.0, 0.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                window.fired = 0;
                var mql = matchMedia('(backdrop-filter: blur(2px))');
                mql.addEventListener('change', function () { fired += 1; });
            ",
            )
            .expect("the subscription should be accepted");
        for width in [1000.0_f32, 500.0, 1200.0, 320.0] {
            frame(&mut runtime, &mut parsed.dom, width, 800.0);
        }
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "fired + ':' + mql.matches")
                .expect("fired readable")
                .value
                .to_js_string()
                .to_lossy(),
            "0:false"
        );
    }

    #[test]
    fn child_list_records_expose_added_nodes_for_modulepreload_observers() {
        let mut parsed = parse_document("<!doctype html><body></body>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        runtime
            .execute(
                &mut parsed.dom,
                r"
            var seen = [];
            var observer = new MutationObserver(function (records) {
                for (var record of records) {
                    if (record.type === 'childList') {
                        for (var node of record.addedNodes) seen.push(node.tagName);
                    }
                }
            });
            observer.observe(document.body, {childList:true, subtree:true});
            document.body.appendChild(document.createElement('link'));
        ",
            )
            .expect("observer setup should execute");
        for _ in 0..16 {
            let tasks = runtime.take_pending_microtasks();
            if tasks.is_empty() {
                break;
            }
            for task in tasks {
                runtime
                    .invoke_microtask(&mut parsed.dom, task)
                    .expect("observer callback should iterate addedNodes");
            }
        }
        let result = runtime
            .execute(&mut parsed.dom, "seen.join(',')")
            .expect("observer result should be readable");
        assert_eq!(result.value, JsValue::String("LINK".into()));
    }

    /// `observe()` must deliver the current size before any layout pass runs,
    /// and the entry must carry the real geometry: `contentRect` for the
    /// rectangle and `borderBoxSize`/`contentBoxSize` as `ResizeObserverSize`
    /// sequences, not bare numbers.
    #[test]
    fn resize_observer_delivers_initial_entry_from_installed_geometry() {
        let mut parsed = parse_document("<!doctype html><body><p id='p'>x</p></body>");
        let target = paragraph(&parsed.dom);
        let mut runtime = JsRuntime::new(&parsed.dom);
        install_rect(&mut runtime, target, 12.0, 34.0, 200.0, 100.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                    window.log = [];
                    window.target = document.getElementById('p');
                    window.observer = new ResizeObserver(function (entries, callbackObserver) {
                        var entry = entries[0];
                        log.push([
                            entries.length,
                            entry.contentRect.width,
                            entry.contentRect.height,
                            entry.contentRect.top,
                            entry.contentRect.left,
                            entry.borderBoxSize.length,
                            entry.borderBoxSize[0].inlineSize,
                            entry.borderBoxSize[0].blockSize,
                            entry.contentBoxSize[0].inlineSize,
                            entry.contentBoxSize[0].blockSize,
                            entry.target === target,
                            callbackObserver === observer,
                            entry instanceof ResizeObserverEntry,
                            Object.getPrototypeOf(entry) === ResizeObserverEntry.prototype,
                            Object.getPrototypeOf(observer) === ResizeObserver.prototype
                        ].join(':'));
                    });
                    observer.observe(target);
                ",
            )
            .expect("ResizeObserver registration should execute");
        let pending = runtime.take_pending_microtasks();
        assert_eq!(
            pending.len(),
            1,
            "the initial observation queues exactly one delivery"
        );
        for task in pending {
            runtime
                .invoke_microtask(&mut parsed.dom, task)
                .expect("ResizeObserver delivery should execute");
        }
        let outcome = runtime
            .execute(&mut parsed.dom, "log.join(';')")
            .expect("log should be readable");
        assert_eq!(
            outcome.value,
            JsValue::String("1:200:100:34:12:1:200:100:200:100:true:true:true:true:true".into())
        );
    }

    /// A layout pass only notifies when a target's installed geometry differs
    /// from the geometry last queued for it. Re-installing the same map is the
    /// common case - an embedder pushes geometry every frame - and it must be
    /// silent, or every page would run observer callbacks forever.
    #[test]
    fn resize_observer_only_notifies_when_geometry_changes() {
        let mut parsed = parse_document("<!doctype html><body><p id='p'>x</p></body>");
        let target = paragraph(&parsed.dom);
        let mut runtime = JsRuntime::new(&parsed.dom);
        install_rect(&mut runtime, target, 0.0, 0.0, 100.0, 50.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                    window.log = [];
                    window.target = document.getElementById('p');
                    window.observer = new ResizeObserver(function (entries) {
                        log.push(entries[0].contentRect.width);
                    });
                    observer.observe(target);
                ",
            )
            .expect("ResizeObserver registration should execute");
        drain(&mut runtime, &mut parsed.dom);

        install_rect(&mut runtime, target, 0.0, 0.0, 100.0, 50.0);
        assert!(
            runtime.take_pending_microtasks().is_empty(),
            "unchanged geometry must not queue a delivery"
        );

        install_rect(&mut runtime, target, 0.0, 0.0, 120.0, 60.0);
        let pending = runtime.take_pending_microtasks();
        assert_eq!(
            pending.len(),
            1,
            "changed geometry queues exactly one delivery"
        );
        for task in pending {
            runtime
                .invoke_microtask(&mut parsed.dom, task)
                .expect("ResizeObserver delivery should execute");
        }

        install_rect(&mut runtime, target, 0.0, 0.0, 120.0, 60.0);
        assert!(
            runtime.take_pending_microtasks().is_empty(),
            "re-installing the new geometry must not loop"
        );
        let outcome = runtime
            .execute(&mut parsed.dom, "log.join(',')")
            .expect("log should be readable");
        assert_eq!(outcome.value, JsValue::String("100,120".into()));
    }

    #[test]
    fn resize_observer_unobserve_and_disconnect_stop_delivery() {
        let mut parsed = parse_document("<!doctype html><body><p id='p'>x</p></body>");
        let target = paragraph(&parsed.dom);
        let mut runtime = JsRuntime::new(&parsed.dom);
        install_rect(&mut runtime, target, 0.0, 0.0, 100.0, 50.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                    window.hits = 0;
                    window.target = document.getElementById('p');
                    window.observer = new ResizeObserver(function () { hits += 1; });
                    observer.observe(target);
                ",
            )
            .expect("ResizeObserver registration should execute");
        drain(&mut runtime, &mut parsed.dom);

        runtime
            .execute(&mut parsed.dom, "observer.unobserve(target);")
            .expect("unobserve should execute");
        install_rect(&mut runtime, target, 0.0, 0.0, 140.0, 70.0);
        assert!(
            runtime.take_pending_microtasks().is_empty(),
            "an unobserved target must not queue a delivery"
        );
        drain(&mut runtime, &mut parsed.dom);

        // Observing again queues the initial entry, and `disconnect()` must
        // clear both the target and that pending delivery.
        runtime
            .execute(&mut parsed.dom, "observer.observe(target);")
            .expect("re-observe should execute");
        runtime
            .execute(&mut parsed.dom, "observer.disconnect();")
            .expect("disconnect should execute");
        assert!(
            runtime.take_pending_microtasks().is_empty(),
            "disconnect clears the queued delivery"
        );
        install_rect(&mut runtime, target, 0.0, 0.0, 160.0, 80.0);
        drain(&mut runtime, &mut parsed.dom);
        let outcome = runtime
            .execute(&mut parsed.dom, "hits")
            .expect("hits should be readable");
        assert_eq!(outcome.value, JsValue::Number(1.0));
    }

    #[test]
    fn resize_observer_take_records_drains_the_queue() {
        let mut parsed = parse_document("<!doctype html><body><p id='p'>x</p></body>");
        let target = paragraph(&parsed.dom);
        let mut runtime = JsRuntime::new(&parsed.dom);
        install_rect(&mut runtime, target, 0.0, 0.0, 200.0, 100.0);
        runtime
            .execute(
                &mut parsed.dom,
                r"
                    window.hits = 0;
                    window.target = document.getElementById('p');
                    window.observer = new ResizeObserver(function () { hits += 1; });
                    observer.observe(target);
                    var records = observer.takeRecords();
                    window.taken = [
                        records.length,
                        records[0].contentRect.width,
                        records[0] instanceof ResizeObserverEntry
                    ].join(':');
                ",
            )
            .expect("takeRecords should execute");
        assert_eq!(
            runtime
                .execute(&mut parsed.dom, "taken")
                .expect("taken should be readable")
                .value,
            JsValue::String("1:200:true".into())
        );
        drain(&mut runtime, &mut parsed.dom);
        let outcome = runtime
            .execute(&mut parsed.dom, "hits")
            .expect("hits should be readable");
        assert_eq!(
            outcome.value,
            JsValue::Number(0.0),
            "takeRecords removes the entry the delivery would have carried"
        );
    }

    #[test]
    fn resize_observer_requires_new_and_node_targets() {
        assert_eq!(
            run("[typeof ResizeObserver, typeof ResizeObserverEntry, \
                 typeof ResizeObserver.prototype.observe, \
                 typeof ResizeObserver.prototype.unobserve, \
                 typeof ResizeObserver.prototype.disconnect, \
                 typeof ResizeObserver.prototype.takeRecords].join(',')"),
            "function,function,function,function,function,function"
        );
        assert_eq!(
            run("var threw = 'no'; try { ResizeObserver(function () {}); } \
                 catch (error) { threw = error.name + ':' + (error instanceof TypeError); } threw"),
            "TypeError:true"
        );
        assert_eq!(
            run(
                "var threw = 'no'; try { new ResizeObserver(function () {}).observe({}); } \
                 catch (error) { threw = error.name; } threw"
            ),
            "TypeError"
        );
    }
}
