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
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::convert::required_argument;
use crate::runtime::types::{EventFlags, Listener, ListenerKind, PathEntry, Stop};
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use render_dom::Dom;
use render_dom::{NodeId, NodeKind};

/// The event types whose listeners are passive by default on the window, the
/// document, its root element and its body (DOM §2.10 "default passive value").
fn default_passive_event_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "touchstart" | "touchmove" | "wheel" | "mousewheel"
    )
}

/// The phases of an event's travel (DOM Standard §2.2 `eventPhase`).
const AT_TARGET: f64 = 2.0;
const CAPTURING_PHASE: f64 = 1.0;
const BUBBLING_PHASE: f64 = 3.0;

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_events_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::MarkMouseEvent => {
                let event = Self::require_object(required_argument(arguments, 0, "MouseEvent")?)?;
                if let Some(ObjectHost::Event {
                    mouse_activation, ..
                }) = self.realm.host_mut(event)
                {
                    *mouse_activation = true;
                    Ok(JsValue::Undefined)
                } else {
                    Err(JsError::type_error("incompatible event receiver"))
                }
            }
            NativeFunction::EventPreventDefault => Ok(self.event_prevent_default(receiver)),
            NativeFunction::EventGetCancelBubble => {
                Ok(JsValue::Boolean(self.event_stop_propagation(receiver)))
            }
            // DOM §2.2: the setter only ever sets the stop-propagation flag, so
            // `cancelBubble = false` has no effect.
            NativeFunction::EventSetCancelBubble => {
                if arguments.first().is_some_and(JsValue::is_truthy) {
                    self.with_event_flags(receiver, |_, stop| *stop = true);
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::EventGetReturnValue => {
                Ok(JsValue::Boolean(!self.event_canceled(receiver)))
            }
            // DOM §2.2: `returnValue = false` sets the canceled flag, but only
            // on a cancelable event, and `true` has no effect.
            NativeFunction::EventSetReturnValue => {
                if !arguments.first().is_some_and(JsValue::is_truthy)
                    && self
                        .realm
                        .get_property(receiver, "cancelable")
                        .is_some_and(|value| value.is_truthy())
                {
                    self.with_event_flags(receiver, |canceled, _| *canceled = true);
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::EventGetDefaultPrevented => {
                Ok(JsValue::Boolean(self.event_canceled(receiver)))
            }
            NativeFunction::EventInitEvent => self.event_init(receiver, arguments),
            NativeFunction::EventStopPropagation => {
                self.with_event_flags(receiver, |_, stop| *stop = true);
                Ok(JsValue::Undefined)
            }
            NativeFunction::EventStopImmediatePropagation => {
                self.with_event_flags(receiver, |_, stop| *stop = true);
                // Only a dispatch in progress has transient flags to set.
                if let Some(flags) = self.event_flags.get_mut(&receiver) {
                    flags.stop_immediate = true;
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::EventComposedPath => {
                let path: Vec<JsValue> = self
                    .composed_path(receiver)
                    .into_iter()
                    .map(JsValue::Object)
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&path)?))
            }
            NativeFunction::WindowAddEventListener => self.add_window_listener(receiver, arguments),
            NativeFunction::WindowRemoveEventListener => {
                self.remove_window_listener(receiver, arguments)
            }
            other => self.dispatch_array_native(dom, other, receiver, arguments),
        }
    }
}

impl JsRuntime {
    /// A new `Event` object with the standard data properties.
    #[allow(
        clippy::fn_params_excessive_bools,
        reason = "the four flags are the Event initialisation dictionary's own booleans"
    )]
    pub(in crate::runtime) fn create_event_object(
        &mut self,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
        composed: bool,
        trusted: bool,
    ) -> Result<ObjectId, JsError> {
        self.create_event_object_of("Event", event_type, bubbles, cancelable, composed, trusted)
    }

    /// A new event object whose prototype is the one of `interface` (`Event`, or a
    /// subclass such as `FocusEvent`), with the standard data properties.
    #[allow(
        clippy::fn_params_excessive_bools,
        reason = "the four flags are the Event initialisation dictionary's own booleans"
    )]
    pub(in crate::runtime) fn create_event_object_of(
        &mut self,
        interface: &str,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
        composed: bool,
        trusted: bool,
    ) -> Result<ObjectId, JsError> {
        let constructor = self
            .realm
            .global(interface)
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            })
            .ok_or_else(|| JsError::type_error("event constructor is unavailable"))?;
        let prototype = self
            .realm
            .get_property(constructor, "prototype")
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            });
        self.ensure_heap_capacity(1)?;
        let event = self.realm.create_object(prototype);
        self.set_event_host(event);
        if matches!(interface, "MouseEvent" | "PointerEvent" | "WheelEvent")
            && let Some(ObjectHost::Event {
                mouse_activation, ..
            }) = self.realm.host_mut(event)
        {
            *mouse_activation = true;
        }
        for (name, value) in [
            ("type", JsValue::String((event_type.to_owned()).into())),
            ("bubbles", JsValue::Boolean(bubbles)),
            ("cancelable", JsValue::Boolean(cancelable)),
            ("composed", JsValue::Boolean(composed)),
            ("eventPhase", JsValue::Number(0.0)),
            ("isTrusted", JsValue::Boolean(trusted)),
            // HR-Time §5.4: the time is coarsened to 100 µs for a context that is not
            // cross-origin isolated, so it cannot expose the clock's finer resolution.
            (
                "timeStamp",
                JsValue::Number((Self::monotonic_now_ms() * 10.0).floor() / 10.0),
            ),
            ("target", JsValue::Null),
            ("srcElement", JsValue::Null),
            ("currentTarget", JsValue::Null),
        ] {
            self.realm.set_property(event, name.to_owned(), value);
        }
        Ok(event)
    }

    /// Give `event` the `Event` host, whose flags the `cancelBubble`,
    /// `returnValue` and `defaultPrevented` accessors read.
    pub(in crate::runtime) fn set_event_host(&mut self, event: ObjectId) {
        if let Some(host) = self.realm.host_mut(event) {
            *host = ObjectHost::Event {
                canceled: false,
                stop_propagation: false,
                mouse_activation: false,
            };
        }
    }

    /// `PointerEvent` fields for a click not originating from a physical pointer.
    /// Native callers can override them with the actual pointer data.
    pub(in crate::runtime) fn initialize_click_properties(&mut self, event: ObjectId) {
        for name in [
            "screenX",
            "screenY",
            "clientX",
            "clientY",
            "pageX",
            "pageY",
            "offsetX",
            "offsetY",
            "x",
            "y",
            "movementX",
            "movementY",
            "button",
            "buttons",
            "detail",
            "pressure",
            "tangentialPressure",
            "tiltX",
            "tiltY",
            "twist",
        ] {
            self.realm
                .set_property(event, name.to_owned(), JsValue::Number(0.0));
        }
        for name in ["ctrlKey", "shiftKey", "altKey", "metaKey", "isPrimary"] {
            self.realm
                .set_property(event, name.to_owned(), JsValue::Boolean(false));
        }
        for (name, value) in [
            ("pointerId", JsValue::Number(-1.0)),
            ("width", JsValue::Number(1.0)),
            ("height", JsValue::Number(1.0)),
            ("pointerType", JsValue::String(String::new().into())),
            ("relatedTarget", JsValue::Null),
            ("view", JsValue::Object(self.realm.global_object())),
        ] {
            self.realm.set_property(event, name.to_owned(), value);
        }
    }

    /// HTML `click()`: disabled controls and recursive `click()` calls do nothing.
    pub(in crate::runtime) fn synthetic_click(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
    ) -> Result<(), JsError> {
        if dom.is_disabled_form_control(target) || !self.click_in_progress.insert(target) {
            return Ok(());
        }
        let result = (|| {
            let event =
                self.create_event_object_of("PointerEvent", "click", true, true, true, false)?;
            self.initialize_click_properties(event);
            self.dispatch_prepared_event(dom, target, event, "click", true)
                .map(|_| ())
        })();
        self.click_in_progress.remove(&target);
        result
    }

    /// The node an event's `relatedTarget` names, or `None` when it names none,
    /// or names something that is not a node.
    fn event_related_node(&self, event: ObjectId) -> Option<NodeId> {
        match self.realm.get_property(event, "relatedTarget")? {
            JsValue::Object(object) => match self.realm.host(object) {
                Some(ObjectHost::Node(node) | ObjectHost::Document(node)) => Some(node),
                _ => None,
            },
            _ => None,
        }
    }

    /// `composedPath()` (DOM §2.9): the objects the current listener's event
    /// visits, in path order. A step is hidden from the current listener when a
    /// closed shadow root lies from that step up to, but not including, the
    /// current step: the listener is outside that root, so it cannot see in.
    /// Steps that are the current one, or past it, are never hidden by this.
    pub(in crate::runtime) fn composed_path(&self, event: ObjectId) -> Vec<ObjectId> {
        let Some(flags) = self.event_flags.get(&event) else {
            return Vec::new();
        };
        let path = &flags.path;
        if path.is_empty() {
            return Vec::new();
        }
        let current = flags.current.min(path.len() - 1);
        path.iter()
            .enumerate()
            .filter(|(index, _)| !(*index..current).any(|inner| path[inner].root_of_closed_tree))
            .map(|(_, entry)| entry.object)
            .collect()
    }

    /// Run `update` on the canceled and stop-propagation flags of `event`.
    /// Does nothing for an object that is not an event.
    pub(in crate::runtime) fn with_event_flags(
        &mut self,
        event: ObjectId,
        update: impl FnOnce(&mut bool, &mut bool),
    ) {
        if let Some(ObjectHost::Event {
            canceled,
            stop_propagation,
            ..
        }) = self.realm.host_mut(event)
        {
            update(canceled, stop_propagation);
        }
    }

    fn event_canceled(&self, event: ObjectId) -> bool {
        matches!(
            self.realm.host_ref(event),
            Some(ObjectHost::Event { canceled: true, .. })
        )
    }

    fn event_stop_propagation(&self, event: ObjectId) -> bool {
        matches!(
            self.realm.host_ref(event),
            Some(ObjectHost::Event {
                stop_propagation: true,
                ..
            })
        )
    }

    /// `Event.prototype.initEvent` (DOM §2.2): reinitialise the event, which
    /// clears its flags. A dispatch in progress makes this a no-op.
    fn event_init(&mut self, event: ObjectId, arguments: &[JsValue]) -> Result<JsValue, JsError> {
        if self.event_flags.contains_key(&event) {
            return Ok(JsValue::Undefined);
        }
        let event_type = required_argument(arguments, 0, "initEvent")?.to_js_string();
        let bubbles = arguments.get(1).is_some_and(JsValue::is_truthy);
        let cancelable = arguments.get(2).is_some_and(JsValue::is_truthy);
        self.with_event_flags(event, |canceled, stop| {
            *canceled = false;
            *stop = false;
        });
        for (name, value) in [
            ("isTrusted", JsValue::Boolean(false)),
            ("target", JsValue::Null),
            ("srcElement", JsValue::Null),
            ("type", JsValue::String(event_type)),
            ("bubbles", JsValue::Boolean(bubbles)),
            ("cancelable", JsValue::Boolean(cancelable)),
        ] {
            self.realm.set_property(event, name.to_owned(), value);
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn event_constructor(
        &mut self,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let event_type = required_argument(arguments, 0, "Event")?.to_js_string();
        if event_type.is_empty() {
            return Err(JsError::type_error("Event type must not be empty"));
        }
        let options = arguments.get(1).and_then(|value| match value {
            JsValue::Object(object) => Some(*object),
            _ => None,
        });
        let flag = |runtime: &Self, name: &str| {
            options
                .and_then(|object| runtime.realm.get_property(object, name))
                .is_some_and(|value| value.is_truthy())
        };
        let event = self.create_event_object(
            &(event_type).to_key(),
            flag(self, "bubbles"),
            flag(self, "cancelable"),
            flag(self, "composed"),
            false,
        )?;
        Ok(JsValue::Object(event))
    }

    pub(in crate::runtime) fn event_target_node(
        &self,
        receiver: ObjectId,
    ) -> Result<NodeId, JsError> {
        match self.realm.host(receiver) {
            Some(ObjectHost::Document(node) | ObjectHost::Node(node)) => Ok(node),
            _ => Err(JsError::type_error(
                "incompatible EventTarget method receiver",
            )),
        }
    }

    /// Whether `target` is a node for which the default passive value applies:
    /// the document, its root element or its body (DOM §2.10).
    fn is_default_passive_target(&mut self, dom: &Dom, target: NodeId) -> Result<bool, JsError> {
        let document = dom.document();
        if target == document {
            return Ok(true);
        }
        if self.find_element_by_tag(dom, document, "html")? == Some(target) {
            return Ok(true);
        }
        Ok(self.find_element_by_tag(dom, document, "body")? == Some(target))
    }

    /// The `callback` and options of an `addEventListener` /
    /// `removeEventListener` call. `Ok(None)` means "no callback": a no-op.
    pub(in crate::runtime) fn listener_from_arguments(
        &self,
        arguments: &[JsValue],
        method: &str,
        passive_default: bool,
    ) -> Result<Option<Listener>, JsError> {
        let callback = match arguments.get(1) {
            None | Some(JsValue::Null | JsValue::Undefined) => return Ok(None),
            Some(JsValue::Object(object)) => *object,
            Some(_) => {
                return Err(JsError::type_error(format!(
                    "{method}: the callback provided is not a function or an object"
                )));
            }
        };
        let (mut capture, mut once, mut passive) = (false, false, passive_default);
        match arguments.get(2) {
            Some(JsValue::Object(options)) => {
                let read = |name: &str| {
                    self.realm
                        .get_property(*options, name)
                        .is_some_and(|value| value.is_truthy())
                };
                capture = read("capture");
                once = read("once");
                // An absent (or undefined) `passive` member takes the default
                // passive value; only an explicit value overrides it.
                if let Some(value) = self.realm.get_property(*options, "passive")
                    && !matches!(value, JsValue::Undefined)
                {
                    passive = value.is_truthy();
                }
            }
            Some(other) => capture = other.is_truthy(),
            None => {}
        }
        Ok(Some(Listener {
            callback,
            capture,
            once,
            passive,
            kind: ListenerKind::Regular,
        }))
    }

    /// Insert unless an identical (callback, capture) registration exists.
    pub(in crate::runtime) fn insert_listener(listeners: &mut Vec<Listener>, listener: Listener) {
        if !listeners.iter().any(|existing| {
            existing.callback == listener.callback
                && existing.capture == listener.capture
                && existing.kind == listener.kind
        }) {
            listeners.push(listener);
        }
    }

    pub(in crate::runtime) fn add_event_listener(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.event_target_node(receiver)?;
        let event_type = required_argument(arguments, 0, "addEventListener")?.to_js_string();
        let passive_default = default_passive_event_type(&event_type.to_lossy())
            && self.is_default_passive_target(dom, target)?;
        let Some(listener) =
            self.listener_from_arguments(arguments, "addEventListener", passive_default)?
        else {
            return Ok(JsValue::Undefined);
        };
        let listeners = self
            .event_listeners
            .entry(target)
            .or_default()
            .entry((event_type).to_key())
            .or_default();
        Self::insert_listener(listeners, listener);
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn remove_event_listener(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.event_target_node(receiver)?;
        let event_type = required_argument(arguments, 0, "removeEventListener")?.to_js_string();
        let Some(listener) =
            self.listener_from_arguments(arguments, "removeEventListener", false)?
        else {
            return Ok(JsValue::Undefined);
        };
        if let Some(listeners) = self
            .event_listeners
            .get_mut(&target)
            .and_then(|listeners| listeners.get_mut(&event_type.to_key()))
        {
            listeners.retain(|candidate| {
                !(candidate.callback == listener.callback
                    && candidate.capture == listener.capture
                    && candidate.kind == listener.kind)
            });
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn dispatch_event(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.event_target_node(receiver)?;
        let event = Self::require_object(required_argument(arguments, 0, "dispatchEvent")?)?;
        if self.event_flags.contains_key(&event) {
            return Err(self.dom_exception(
                DomExceptionName::InvalidState,
                "event is already being dispatched",
            ));
        }
        if matches!(self.realm.host_ref(event), Some(ObjectHost::Event { .. })) {
            self.realm
                .set_property(event, "isTrusted".to_owned(), JsValue::Boolean(false));
        }
        let event_type = self
            .realm
            .get_property(event, "type")
            .map(|value| value.to_js_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| JsError::type_error("dispatchEvent argument is not an Event"))?;
        let bubbles = self
            .realm
            .get_property(event, "bubbles")
            .is_some_and(|value| value.is_truthy());
        let not_canceled =
            self.dispatch_prepared_event(dom, target, event, &(event_type).to_key(), bubbles)?;
        Ok(JsValue::Boolean(not_canceled))
    }

    pub(in crate::runtime) fn add_window_listener(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(realm) = self.realm_of_global(receiver) else {
            return Err(JsError::type_error(
                "window listeners must be added on the global object",
            ));
        };
        let event_type = required_argument(arguments, 0, "addEventListener")?.to_js_string();
        // The window is always an eligible target for the default passive value.
        let passive_default = default_passive_event_type(&event_type.to_lossy());
        let Some(listener) =
            self.listener_from_arguments(arguments, "addEventListener", passive_default)?
        else {
            return Ok(JsValue::Undefined);
        };
        let listeners = self.window_event_handlers[realm.0]
            .entry((event_type).to_key())
            .or_default();
        Self::insert_listener(listeners, listener);
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn remove_window_listener(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(realm) = self.realm_of_global(receiver) else {
            return Err(JsError::type_error(
                "window listeners must be removed from the global object",
            ));
        };
        let event_type = required_argument(arguments, 0, "removeEventListener")?.to_js_string();
        let Some(listener) =
            self.listener_from_arguments(arguments, "removeEventListener", false)?
        else {
            return Ok(JsValue::Undefined);
        };
        if let Some(listeners) = self.window_event_handlers[realm.0].get_mut(&event_type.to_key()) {
            listeners.retain(|candidate| {
                !(candidate.callback == listener.callback
                    && candidate.capture == listener.capture
                    && candidate.kind == listener.kind)
            });
        }
        Ok(JsValue::Undefined)
    }

    fn stop_wrapper(&mut self, dom: &Dom, stop: Stop) -> Result<ObjectId, JsError> {
        match stop {
            Stop::Window(realm) => Ok(self.realm.global_of(realm)),
            Stop::Node(node) if self.realm_of_document(node).is_some() => {
                let realm = self.realm_of_document(node).expect("checked by the guard");
                Ok(self.realm.document_of(realm))
            }
            Stop::Node(node) => {
                self.ensure_heap_capacity(1)?;
                let interface = super::dom::dom_interface_name(dom, node);
                Ok(self.realm.node_wrapper(node, interface))
            }
        }
    }

    fn stop_listeners(&self, stop: Stop, event_type: &str) -> Vec<Listener> {
        match stop {
            Stop::Window(realm) => self.window_event_handlers[realm.0].get(event_type),
            Stop::Node(node) => self
                .event_listeners
                .get(&node)
                .and_then(|listeners| listeners.get(event_type)),
        }
        .cloned()
        .unwrap_or_default()
    }

    /// Whether `listener` is still registered on `stop`: a listener removed by
    /// an earlier listener of the same dispatch must not run.
    fn listener_is_registered(&self, stop: Stop, event_type: &str, listener: &Listener) -> bool {
        self.stop_listeners(stop, event_type)
            .iter()
            .any(|candidate| {
                candidate.callback == listener.callback
                    && candidate.capture == listener.capture
                    && candidate.kind == listener.kind
            })
    }

    fn remove_listener_record(&mut self, stop: Stop, event_type: &str, listener: &Listener) {
        let listeners = match stop {
            Stop::Window(realm) => self.window_event_handlers[realm.0].get_mut(event_type),
            Stop::Node(node) => self
                .event_listeners
                .get_mut(&node)
                .and_then(|listeners| listeners.get_mut(event_type)),
        };
        if let Some(listeners) = listeners {
            listeners.retain(|candidate| {
                !(candidate.callback == listener.callback
                    && candidate.capture == listener.capture
                    && candidate.kind == listener.kind)
            });
        }
    }

    /// Run the listeners of one stop for one phase. `capture_pass` selects the
    /// capture-flagged ones; at the target both kinds run (capturing first).
    fn invoke_stop(
        &mut self,
        dom: &mut Dom,
        index: usize,
        event: ObjectId,
        event_type: &str,
        phase: f64,
        capture_pass: bool,
    ) -> Result<(), JsError> {
        // DOM §2.9 invoke: the event's target, relatedTarget and currentTarget
        // are those of this step of the path, whatever the step's listeners do.
        let Some(entry) = self
            .event_flags
            .get(&event)
            .and_then(|flags| flags.path.get(index).copied())
        else {
            return Ok(());
        };
        let stop = entry.stop;
        let current = entry.object;
        self.event_flags.entry(event).or_default().current = index;
        self.realm
            .set_property(event, "currentTarget".to_owned(), JsValue::Object(current));
        self.realm
            .set_property(event, "eventPhase".to_owned(), JsValue::Number(phase));
        self.realm
            .set_property(event, "target".to_owned(), JsValue::Object(entry.target));
        self.realm.set_property(
            event,
            "srcElement".to_owned(),
            JsValue::Object(entry.target),
        );
        if let Some(related) = entry.related {
            self.realm
                .set_property(event, "relatedTarget".to_owned(), JsValue::Object(related));
        }
        for listener in self.stop_listeners(stop, event_type) {
            if listener.capture != capture_pass {
                continue;
            }
            if self
                .event_flags
                .get(&event)
                .is_some_and(|flags| flags.stop_immediate)
                || !self.listener_is_registered(stop, event_type, &listener)
            {
                continue;
            }
            if listener.once {
                self.remove_listener_record(stop, event_type, &listener);
            }
            if listener.kind == ListenerKind::WindowLoadHandler {
                if let Some(JsValue::Object(callback)) = self.realm.get_property(current, "onload")
                    && Self::is_callable_object(callback, &self.realm)
                {
                    self.call_window_load_handler(dom, callback, event, current)?;
                }
            } else {
                self.call_listener(dom, &listener, event, current, event_type)?;
            }
        }
        // The `on…` content/IDL attribute handler runs with the non-capturing
        // listeners.
        if !capture_pass
            && let Stop::Node(node) = stop
            && let Some(callback) = self
                .event_handlers
                .get(&node)
                .and_then(|handlers| handlers.get(event_type))
                .copied()
            && !self
                .event_flags
                .get(&event)
                .is_some_and(|flags| flags.stop_immediate)
        {
            let listener = Listener {
                callback,
                capture: false,
                once: false,
                passive: false,
                kind: ListenerKind::Regular,
            };
            self.call_listener(dom, &listener, event, current, event_type)?;
        }
        // Remaining Window and Document IDL attributes still use the
        // legacy fallback after addEventListener registrations. Window load
        // has its own ordered slot above; never call it twice.
        // Each fallback runs with the non-capturing listeners, after the ones
        // registered with addEventListener, as a node's handler does above. Those
        // two objects keep the attribute as an ordinary `on<type>` property that a
        // script assigns directly, so `window.onload = f` and `onload = f` both
        // reach here, as does `document.onreadystatechange = f`.
        //
        // `window.onerror` for an uncaught error. An `ErrorEvent` reaches it in the
        // five-argument form and a true return value cancels the event (HTML
        // 8.1.8.1, OnErrorEventHandler). The generic handler below does not run it
        // for `error` at the window, so it runs once.
        if !capture_pass
            && event_type == "error"
            && matches!(stop, Stop::Window(_))
            && self
                .event_flags
                .get(&event)
                .is_some_and(|flags| flags.error_event && !flags.stop_immediate)
            && let Some(JsValue::Object(callback)) = self.realm.get_property(current, "onerror")
            && Self::is_callable_object(callback, &self.realm)
        {
            self.call_window_onerror(dom, callback, current, event)?;
        }
        // The owner is the object `stop_wrapper` names for this stop, which is
        // already the right realm's window or document.
        let owner = match stop {
            Stop::Window(realm)
                if event_type != "error"
                    && !(event_type == "load" && self.has_window_load_slot(realm)) =>
            {
                Some(current)
            }
            Stop::Node(node) if node == dom.document() => Some(current),
            _ => None,
        };
        if !capture_pass
            && let Some(owner) = owner
            && let Some(JsValue::Object(callback)) =
                self.realm.get_property(owner, &format!("on{event_type}"))
            && Self::is_callable_object(callback, &self.realm)
            && !self
                .event_flags
                .get(&event)
                .is_some_and(|flags| flags.stop_immediate)
        {
            let listener = Listener {
                callback,
                capture: false,
                once: false,
                passive: false,
                kind: ListenerKind::Regular,
            };
            self.call_listener(dom, &listener, event, current, event_type)?;
        }
        Ok(())
    }

    /// HTML event handler processing (ordinary, non-error callback). A false
    /// return cancels a cancelable event, unlike an addEventListener callback.
    fn call_window_load_handler(
        &mut self,
        dom: &mut Dom,
        callback: ObjectId,
        event: ObjectId,
        current: ObjectId,
    ) -> Result<(), JsError> {
        match self.call_with_this(
            dom,
            callback,
            &[JsValue::Object(event)],
            JsValue::Object(current),
        ) {
            Ok(JsValue::Boolean(false)) => {
                self.event_prevent_default(event);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == crate::JsErrorKind::ResourceLimit => Err(error),
            Err(error) => {
                self.report_uncaught_error(dom, &error);
                Ok(())
            }
        }
    }

    /// Call `window.onerror` with the five arguments an `ErrorEvent` carries. A
    /// return value of `true` cancels the event, as the attribute's type says. A
    /// handler that throws is not reported again: `call_listener` avoids the same
    /// recursion for `error` listeners.
    fn call_window_onerror(
        &mut self,
        dom: &mut Dom,
        callback: ObjectId,
        window: ObjectId,
        event: ObjectId,
    ) -> Result<(), JsError> {
        let arguments: Vec<JsValue> = ["message", "filename", "lineno", "colno", "error"]
            .into_iter()
            .map(|name| {
                self.realm
                    .get_property(event, name)
                    .unwrap_or(JsValue::Undefined)
            })
            .collect();
        match self.call_with_this(dom, callback, &arguments, JsValue::Object(window)) {
            Ok(JsValue::Boolean(true)) => {
                self.with_event_flags(event, |canceled, _| *canceled = true);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == crate::JsErrorKind::ResourceLimit => Err(error),
            Err(_) => Ok(()),
        }
    }

    /// Call one listener. A listener that throws is reported and the dispatch
    /// carries on (DOM Standard §2.10 "inner invoke"); only an exhausted
    /// resource budget aborts it.
    pub(in crate::runtime) fn call_listener(
        &mut self,
        dom: &mut Dom,
        listener: &Listener,
        event: ObjectId,
        current: ObjectId,
        event_type: &str,
    ) -> Result<(), JsError> {
        self.event_flags
            .entry(event)
            .or_default()
            .in_passive_listener = listener.passive;
        let outcome = if Self::is_callable_object(listener.callback, &self.realm) {
            self.call_with_this(
                dom,
                listener.callback,
                &[JsValue::Object(event)],
                JsValue::Object(current),
            )
            .map(|_| ())
        } else {
            match self.get_member(dom, listener.callback, "handleEvent") {
                Ok(JsValue::Object(method)) if Self::is_callable_object(method, &self.realm) => {
                    self.call_with_this(
                        dom,
                        method,
                        &[JsValue::Object(event)],
                        JsValue::Object(listener.callback),
                    )
                    .map(|_| ())
                }
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            }
        };
        self.event_flags
            .entry(event)
            .or_default()
            .in_passive_listener = false;
        match outcome {
            Err(error) if error.kind() == crate::JsErrorKind::ResourceLimit => Err(error),
            Err(error) => {
                // An `error` listener that itself throws would recurse forever.
                if event_type != "error" {
                    self.report_uncaught_error(dom, &error);
                }
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    pub(in crate::runtime) fn dispatch_prepared_event(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
        event: ObjectId,
        event_type: &str,
        bubbles: bool,
    ) -> Result<bool, JsError> {
        self.dispatch_event_inner(dom, target, event, event_type, bubbles, None)
    }

    /// HTML "the end": Window is the sole invocation target of a page load,
    /// with the legacy override setting event.target to the Document.
    pub(in crate::runtime) fn dispatch_prepared_page_load(
        &mut self,
        dom: &mut Dom,
        document: NodeId,
        event: ObjectId,
        realm: crate::RealmId,
    ) -> Result<bool, JsError> {
        self.dispatch_event_inner(dom, document, event, "load", false, Some(realm))
    }

    fn dispatch_event_inner(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
        event: ObjectId,
        event_type: &str,
        bubbles: bool,
        page_load: Option<crate::RealmId>,
    ) -> Result<bool, JsError> {
        if self.event_flags.contains_key(&event) {
            return Err(self.dom_exception(
                DomExceptionName::InvalidState,
                "event is already being dispatched",
            ));
        }
        // An uncaught error's event is an `ErrorEvent`. The flag is taken here, so
        // a later dispatch of the same object is not mistaken for it.
        let error_event = self
            .pending_error_event
            .take_if(|pending| *pending == event)
            .is_some();
        let target_wrapper = self.stop_wrapper(dom, Stop::Node(target))?;
        self.realm
            .set_property(event, "target".to_owned(), JsValue::Object(target_wrapper));
        self.realm.set_property(
            event,
            "srcElement".to_owned(),
            JsValue::Object(target_wrapper),
        );

        // DOM §2.9: the path. Each step is the target, an ancestor, or the host a
        // shadow tree's contents are seen from; the event's target and
        // relatedTarget are retargeted at every step. A `relatedTarget` that is
        // not a node is left as the script set it.
        let composed = self
            .realm
            .get_property(event, "composed")
            .is_some_and(|value| value.is_truthy());
        let related = self.event_related_node(event);
        let steps = if page_load.is_some() {
            Vec::new()
        } else {
            dom.event_path(target, related, composed)
        };
        let mut path: Vec<PathEntry> = Vec::with_capacity(steps.len() + 1);
        for step in &steps {
            let object = self.stop_wrapper(dom, Stop::Node(step.invocation_target))?;
            let target_object = self.stop_wrapper(dom, Stop::Node(step.target))?;
            let related_object = match step.related_target {
                Some(node) => Some(self.stop_wrapper(dom, Stop::Node(node))?),
                None => None,
            };
            path.push(PathEntry {
                stop: Stop::Node(step.invocation_target),
                object,
                target: target_object,
                related: related_object,
                at_target: step.at_target,
                root_of_closed_tree: step.root_of_closed_tree,
            });
        }
        // A path that ends at a browsing context's document reaches that
        // context's window. The window is outside every shadow tree, so it reads
        // the target and relatedTarget as the outermost ones.
        let window = steps
            .last()
            .and_then(|step| self.realm_of_document(step.invocation_target));
        if let Some(realm) = page_load {
            path.push(PathEntry {
                stop: Stop::Window(realm),
                object: self.stop_wrapper(dom, Stop::Window(realm))?,
                target: target_wrapper,
                related: None,
                at_target: true,
                root_of_closed_tree: false,
            });
        } else if let (Some(realm), Some(last)) = (window, path.last().copied()) {
            let object = self.stop_wrapper(dom, Stop::Window(realm))?;
            let related_object = match related {
                Some(node) => {
                    let outermost = dom.retarget(node, None);
                    Some(self.stop_wrapper(dom, Stop::Node(outermost))?)
                }
                None => None,
            };
            path.push(PathEntry {
                stop: Stop::Window(realm),
                object,
                target: last.target,
                related: related_object,
                at_target: false,
                root_of_closed_tree: false,
            });
        }
        let bubbles_to_window = bubbles || self.realm_of_document(target).is_some();
        self.event_flags.insert(
            event,
            EventFlags {
                path: path.clone(),
                error_event,
                ..EventFlags::default()
            },
        );

        // DOM dispatch runs legacy pre-activation before capture. Only a real
        // MouseEvent (including PointerEvent), not a generic Event named click,
        // is an activation event. The saved state belongs to this dispatch.
        let checkbox_state = (!path.is_empty()
            && event_type == "click"
            && dom.is_checkbox(target)
            && matches!(
                self.realm.host_ref(event),
                Some(ObjectHost::Event {
                    mouse_activation: true,
                    ..
                })
            ))
        .then(|| {
            let checked = dom.input_checked(target);
            let indeterminate = dom.input_indeterminate(target);
            dom.set_checkbox_checked(target, !checked);
            dom.set_input_indeterminate(target, false);
            (checked, indeterminate)
        });

        let stopped = |runtime: &Self| runtime.event_stop_propagation(event);

        let result = (|| -> Result<(), JsError> {
            // Capture: from the outermost step down to the target. A step whose
            // target is adjusted to it is at the target phase (DOM §2.9 invoke).
            for (index, entry) in path.iter().copied().enumerate().rev() {
                if stopped(self) {
                    return Ok(());
                }
                let phase = if entry.at_target {
                    AT_TARGET
                } else {
                    CAPTURING_PHASE
                };
                self.invoke_stop(dom, index, event, event_type, phase, true)?;
            }
            // Bubble: from the target outward. The target's own step runs its
            // non-capturing listeners, and a step at an adjusted target runs even
            // when the event does not bubble; the rest bubble only if the event does.
            for (index, entry) in path.iter().copied().enumerate() {
                if stopped(self) {
                    return Ok(());
                }
                let is_window = matches!(entry.stop, Stop::Window(_));
                if !(entry.at_target || bubbles || bubbles_to_window && is_window) {
                    continue;
                }
                let phase = if entry.at_target {
                    AT_TARGET
                } else {
                    BUBBLING_PHASE
                };
                self.invoke_stop(dom, index, event, event_type, phase, false)?;
            }
            Ok(())
        })();

        self.event_flags.remove(&event);
        // DOM §2.10 (dispatch): the dispatch unsets the stop-propagation flag.
        // The canceled flag stays set, so `defaultPrevented` reads true afterwards.
        self.with_event_flags(event, |_, stop| *stop = false);
        self.realm
            .set_property(event, "currentTarget".to_owned(), JsValue::Null);
        self.realm
            .set_property(event, "eventPhase".to_owned(), JsValue::Number(0.0));
        let canceled = self.event_canceled(event);
        if let Some((checked, indeterminate)) = checkbox_state
            && dom.is_checkbox(target)
        {
            if canceled || result.is_err() {
                dom.set_checkbox_checked(target, checked);
                dom.set_input_indeterminate(target, indeterminate);
            } else if dom
                .node(dom.shadow_including_root(target))
                .is_some_and(|node| matches!(node.kind(), NodeKind::Document))
            {
                // Input's activation behavior fires trusted input then change.
                // Do not reset the execution budget or leave the outer dispatch.
                for (kind, composed) in [("input", true), ("change", false)] {
                    let event = self.create_event_object(kind, true, false, composed, true)?;
                    self.dispatch_prepared_event(dom, target, event, kind, true)?;
                }
            }
        }
        result?;
        Ok(!canceled)
    }

    pub(in crate::runtime) fn event_prevent_default(&mut self, receiver: ObjectId) -> JsValue {
        let cancelable = self
            .realm
            .get_property(receiver, "cancelable")
            .is_some_and(|value| value.is_truthy());
        // Inside a passive listener, `preventDefault` is ignored (§2.10).
        let passive = self
            .event_flags
            .get(&receiver)
            .is_some_and(|flags| flags.in_passive_listener);
        if cancelable && !passive {
            self.with_event_flags(receiver, |canceled, _| *canceled = true);
        }
        JsValue::Undefined
    }
}
