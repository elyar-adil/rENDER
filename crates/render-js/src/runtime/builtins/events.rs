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
use crate::PropertyDescriptor;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::convert::required_argument;
use crate::runtime::types::{EventFlags, Listener, ListenerKind, ListenerMap, PathEntry, Stop};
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
                if !arguments.first().is_some_and(JsValue::is_truthy) {
                    self.event_prevent_default(receiver);
                }
                Ok(JsValue::Undefined)
            }
            NativeFunction::EventGetDefaultPrevented => {
                Ok(JsValue::Boolean(self.event_canceled(receiver)))
            }
            NativeFunction::EventGetIsTrusted => match self.realm.host_ref(receiver) {
                Some(ObjectHost::Event { trusted, .. }) => Ok(JsValue::Boolean(*trusted)),
                _ => Err(JsError::type_error("incompatible Event receiver")),
            },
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
        self.create_event_object_with_prototype(
            interface, prototype, event_type, bubbles, cancelable, composed, trusted,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::fn_params_excessive_bools,
        reason = "the Event initialization dictionary, interface, and prototype"
    )]
    fn create_event_object_with_prototype(
        &mut self,
        interface: &str,
        prototype: Option<ObjectId>,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
        composed: bool,
        trusted: bool,
    ) -> Result<ObjectId, JsError> {
        self.ensure_heap_capacity(1)?;
        let event = self.realm.create_object(prototype);
        self.set_event_host(event, trusted);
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
    pub(in crate::runtime) fn set_event_host(&mut self, event: ObjectId, trusted: bool) {
        if let Some(host) = self.realm.host_mut(event) {
            *host = ObjectHost::Event {
                initialized: true,
                canceled: false,
                stop_propagation: false,
                mouse_activation: false,
                trusted,
            };
        }
        let getter = self.realm.event_is_trusted_getter(event);
        let defined = self.realm.define_property(
            event,
            "isTrusted",
            PropertyDescriptor {
                getter: Some(getter),
                setter: None,
                value: JsValue::Undefined,
                writable: false,
                enumerable: true,
                configurable: false,
            },
        );
        debug_assert!(defined, "new event installs its unforgeable accessor");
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
        if let Some(ObjectHost::Event {
            initialized,
            trusted,
            ..
        }) = self.realm.host_mut(event)
        {
            *initialized = true;
            *trusted = false;
        }
        let bubbles = arguments.get(1).is_some_and(JsValue::is_truthy);
        let cancelable = arguments.get(2).is_some_and(JsValue::is_truthy);
        self.with_event_flags(event, |canceled, stop| {
            *canceled = false;
            *stop = false;
        });
        for (name, value) in [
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
        dom: &mut Dom,
        constructor: ObjectId,
        target: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let event_type = self.to_string_coerced(dom, required_argument(arguments, 0, "Event")?)?;
        let (bubbles, cancelable, composed) = match arguments.get(1) {
            Some(JsValue::Object(options)) => (
                self.get_member(dom, *options, "bubbles")?.is_truthy(),
                self.get_member(dom, *options, "cancelable")?.is_truthy(),
                self.get_member(dom, *options, "composed")?.is_truthy(),
            ),
            None | Some(JsValue::Undefined | JsValue::Null) => (false, false, false),
            _ => return Err(JsError::type_error("EventInit must be an object")),
        };
        let prototype = match self.get_member(dom, target, "prototype")? {
            JsValue::Object(prototype) => Some(prototype),
            _ => match self.realm.get_property(constructor, "prototype") {
                Some(JsValue::Object(prototype)) => Some(prototype),
                _ => None,
            },
        };
        self.with_transient_roots(prototype.as_slice(), |runtime| {
            let event = runtime.create_event_object_with_prototype(
                "Event",
                prototype,
                &event_type.to_key(),
                bubbles,
                cancelable,
                composed,
                false,
            )?;
            Ok(JsValue::Object(event))
        })
    }

    fn event_target(&self, receiver: ObjectId) -> Result<Stop, JsError> {
        match self.realm.host_ref(receiver) {
            Some(ObjectHost::Document(node) | ObjectHost::Node(node)) => {
                return Ok(Stop::Node(*node));
            }
            Some(
                ObjectHost::Worker(_)
                | ObjectHost::XmlHttpRequest(_)
                | ObjectHost::VideoElement(_)
                | ObjectHost::MediaSource
                | ObjectHost::SourceBuffer
                | ObjectHost::SourceBufferList { .. }
                | ObjectHost::AbortSignal { .. },
            ) => return Ok(Stop::Object(receiver)),
            _ => {}
        }
        if let Some(realm) = self.realm_of_global(receiver) {
            return Ok(Stop::Window(realm));
        }
        // The prelude constructs EventTarget and its subclasses as ordinary
        // objects. Check the intrinsic prototype, independent of global rebinding.
        let intrinsic = self.realm.dom_prototype("EventTarget");
        let mut object = receiver;
        while let Some(prototype) = self.realm.get_prototype(object) {
            if prototype == intrinsic {
                return Ok(Stop::Object(receiver));
            }
            object = prototype;
        }
        Err(JsError::type_error(
            "incompatible EventTarget method receiver",
        ))
    }

    fn is_default_passive_target(dom: &Dom, stop: Stop) -> bool {
        match stop {
            Stop::Window(_) => true,
            Stop::Object(_) => false,
            Stop::Node(target) => {
                let Some(document) = dom.node_document(target) else {
                    return false;
                };
                target == document
                    || dom
                        .children(document)
                        .unwrap_or_default()
                        .iter()
                        .find(|node| {
                            matches!(
                                dom.node(**node).map(render_dom::Node::kind),
                                Some(NodeKind::Element(_))
                            )
                        })
                        == Some(&target)
                    || crate::runtime::body_load::document_body(dom, document) == Some(target)
            }
        }
    }

    pub(in crate::runtime) fn allocate_listener_id(&mut self) -> u64 {
        self.next_listener_id += 1;
        self.next_listener_id
    }

    fn listener_map_mut(&mut self, stop: Stop) -> &mut ListenerMap {
        match stop {
            Stop::Window(realm) => &mut self.window_event_handlers[realm.0],
            Stop::Node(node) => self.event_listeners.entry(node).or_default(),
            Stop::Object(object) => self.object_event_listeners.entry(object).or_default(),
        }
    }

    fn stop_listeners(&self, stop: Stop, event_type: &str) -> &[Listener] {
        let map = match stop {
            Stop::Window(realm) => Some(&self.window_event_handlers[realm.0]),
            Stop::Node(node) => self.event_listeners.get(&node),
            Stop::Object(object) => self.object_event_listeners.get(&object),
        };
        map.and_then(|map| map.get(event_type))
            .map_or(&[], Vec::as_slice)
    }

    fn listener_callback(value: &JsValue) -> Result<Option<ObjectId>, JsError> {
        match value {
            JsValue::Null | JsValue::Undefined => Ok(None),
            JsValue::Object(callback) => Ok(Some(*callback)),
            _ => Err(JsError::type_error(
                "EventListener must be a function or an object",
            )),
        }
    }

    fn listener_capture(
        &mut self,
        dom: &mut Dom,
        option: Option<&JsValue>,
    ) -> Result<bool, JsError> {
        match option {
            Some(JsValue::Object(options)) => {
                Ok(self.get_member(dom, *options, "capture")?.is_truthy())
            }
            other => Ok(other.is_some_and(JsValue::is_truthy)),
        }
    }

    pub(in crate::runtime) fn add_event_listener(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let stop = self.event_target(receiver)?;
        let callback = required_argument(arguments, 1, "addEventListener")?;
        let key = self.to_string_coerced(dom, &arguments[0])?.to_key();
        let callback = Self::listener_callback(callback)?;
        // Web IDL converts the inherited dictionary members first, followed
        // by the remaining members in lexicographic order. Getters may throw.
        let capture = self.listener_capture(dom, arguments.get(2))?;
        let mut once = false;
        let mut passive = None;
        let mut signal = None;
        if let Some(JsValue::Object(options)) = arguments.get(2) {
            once = self.get_member(dom, *options, "once")?.is_truthy();
            let value = self.get_member(dom, *options, "passive")?;
            if !matches!(value, JsValue::Undefined) {
                passive = Some(value.is_truthy());
            }
            match self.get_member(dom, *options, "signal")? {
                JsValue::Undefined => {}
                JsValue::Object(object)
                    if matches!(
                        self.realm.host_ref(object),
                        Some(ObjectHost::AbortSignal { .. })
                    ) =>
                {
                    if self.signal_aborted(object) {
                        return Ok(JsValue::Undefined);
                    }
                    signal = Some(object);
                }
                _ => return Err(JsError::type_error("signal must be an AbortSignal")),
            }
        }
        let Some(callback) = callback else {
            return Ok(JsValue::Undefined);
        };
        let passive = passive.unwrap_or_else(|| {
            default_passive_event_type(&key) && Self::is_default_passive_target(dom, stop)
        });
        if !self.stop_listeners(stop, &key).iter().any(|item| {
            item.callback == callback
                && item.capture == capture
                && item.kind == ListenerKind::Regular
        }) {
            let id = self.allocate_listener_id();
            self.listener_map_mut(stop)
                .entry(key)
                .or_default()
                .push(Listener {
                    id,
                    callback,
                    capture,
                    once,
                    passive,
                    signal,
                    kind: ListenerKind::Regular,
                });
        }
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn remove_event_listener(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let stop = self.event_target(receiver)?;
        let callback = required_argument(arguments, 1, "removeEventListener")?;
        let key = self.to_string_coerced(dom, &arguments[0])?.to_key();
        let callback = Self::listener_callback(callback)?;
        let capture = self.listener_capture(dom, arguments.get(2))?;
        if let Some(callback) = callback
            && let Some(index) = self.stop_listeners(stop, &key).iter().position(|item| {
                item.callback == callback
                    && item.capture == capture
                    && item.kind == ListenerKind::Regular
            })
        {
            self.remove_listener_at(stop, &key, index);
        }
        Ok(JsValue::Undefined)
    }

    fn remove_listener_at(&mut self, stop: Stop, key: &str, index: usize) {
        let map = self.listener_map_mut(stop);
        if let Some(list) = map.get_mut(key) {
            list.remove(index);
            if list.is_empty() {
                map.remove(key);
            }
        }
    }

    /// DOM §3.2 abort steps run before any script can observe the abort event.
    /// A duplicate registration never replaces the original signal.
    pub(in crate::runtime) fn abort_event_listeners(&mut self, signal: ObjectId) {
        for map in self
            .window_event_handlers
            .iter_mut()
            .chain(self.event_listeners.values_mut())
            .chain(self.object_event_listeners.values_mut())
        {
            map.retain(|_, listeners| {
                listeners.retain(|item| item.signal != Some(signal));
                !listeners.is_empty()
            });
        }
    }

    pub(in crate::runtime) fn dispatch_event(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = self.event_target(receiver)?;
        let event = Self::require_object(required_argument(arguments, 0, "dispatchEvent")?)?;
        let Some(ObjectHost::Event { initialized, .. }) = self.realm.host_ref(event) else {
            return Err(JsError::type_error(
                "dispatchEvent argument is not an Event",
            ));
        };
        if !initialized || self.event_flags.contains_key(&event) {
            return Err(self.dom_exception(
                DomExceptionName::InvalidState,
                "event is uninitialized or already being dispatched",
            ));
        }
        if let Some(ObjectHost::Event { trusted, .. }) = self.realm.host_mut(event) {
            *trusted = false;
        }
        let event_type = self
            .realm
            .get_property(event, "type")
            .unwrap_or(JsValue::Undefined)
            .to_js_string()
            .to_key();
        let enabled = if let Stop::Node(node) = target {
            let bubbles = self
                .realm
                .get_property(event, "bubbles")
                .is_some_and(|value| value.is_truthy());
            self.dispatch_prepared_event(dom, node, event, &event_type, bubbles)?
        } else {
            self.dispatch_at_target(dom, target, event, &event_type)?
        };
        Ok(JsValue::Boolean(enabled))
    }

    pub(in crate::runtime) fn fire_object_event(
        &mut self,
        dom: &mut Dom,
        target: ObjectId,
        event_type: &str,
    ) -> Result<(), JsError> {
        let realm = self.realm.object_realm(target);
        if self.current_realm() != realm {
            return self.with_realm(realm, |runtime| {
                runtime.fire_object_event(dom, target, event_type)
            });
        }
        let event = self.create_event_object(event_type, false, false, false, true)?;
        self.dispatch_at_target(dom, Stop::Object(target), event, event_type)
            .map(|_| ())
    }

    pub(in crate::runtime) fn dispatch_at_target(
        &mut self,
        dom: &mut Dom,
        stop: Stop,
        event: ObjectId,
        event_type: &str,
    ) -> Result<bool, JsError> {
        self.with_transient_roots(&[event], |runtime| {
            runtime.dispatch_rooted_at_target(dom, stop, event, event_type)
        })
    }

    fn dispatch_rooted_at_target(
        &mut self,
        dom: &mut Dom,
        stop: Stop,
        event: ObjectId,
        event_type: &str,
    ) -> Result<bool, JsError> {
        let object = self.stop_wrapper(dom, stop)?;
        let error_event = self
            .pending_error_event
            .take_if(|pending| *pending == event)
            .is_some();
        self.realm
            .set_property(event, "target".to_owned(), JsValue::Object(object));
        self.realm
            .set_property(event, "srcElement".to_owned(), JsValue::Object(object));
        self.event_flags.insert(
            event,
            EventFlags {
                error_event,
                path: vec![PathEntry {
                    stop,
                    object,
                    target: object,
                    at_target: true,
                    related: None,
                    root_of_closed_tree: false,
                    invocation_target_in_shadow_tree: false,
                }],
                ..EventFlags::default()
            },
        );
        let result = (|| {
            for capture in [true, false] {
                if !self.event_stop_propagation(event) {
                    self.invoke_stop(dom, 0, event, event_type, AT_TARGET, capture)?;
                }
            }
            Ok::<_, JsError>(())
        })();
        self.finish_dispatch(event);
        result?;
        Ok(!self.event_canceled(event))
    }

    fn stop_wrapper(&mut self, dom: &Dom, stop: Stop) -> Result<ObjectId, JsError> {
        match stop {
            Stop::Window(realm) => Ok(self.realm.global_of(realm)),
            Stop::Object(object) => Ok(object),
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
        // Snapshot the upper bound, not the vector. The common path advances
        // one index per registration. If a callback removes itself or an earlier
        // entry, recover the cursor by ordered id. Later additions are excluded.
        let upper = self.next_listener_id;
        let (mut index, mut previous) = (0, 0);
        loop {
            let list = self.stop_listeners(stop, event_type);
            if index > 0 && list.get(index - 1).is_none_or(|item| item.id != previous) {
                index = list.partition_point(|item| item.id <= previous);
            }
            let Some(listener) = list.get(index).filter(|item| item.id <= upper).cloned() else {
                break;
            };
            previous = listener.id;
            index += 1;
            if listener.capture != capture_pass {
                continue;
            }
            if self
                .event_flags
                .get(&event)
                .is_some_and(|flags| flags.stop_immediate)
            {
                break;
            }
            if listener.once {
                index -= 1;
                self.remove_listener_at(stop, event_type, index);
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
                id: 0,
                signal: None,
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
            Stop::Object(object)
                if matches!(
                    self.realm.host_ref(object),
                    Some(
                        ObjectHost::Worker(_)
                            | ObjectHost::VideoElement(_)
                            | ObjectHost::XmlHttpRequest(_)
                            | ObjectHost::MediaSource
                            | ObjectHost::SourceBuffer
                            | ObjectHost::SourceBufferList { .. }
                    )
                ) || event_type == "abort"
                    && matches!(
                        self.realm.host_ref(object),
                        Some(ObjectHost::AbortSignal { .. })
                    ) =>
            {
                Some(current)
            }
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
                id: 0,
                signal: None,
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

    /// DOM inner invoke: save the callback's associated Window realm's
    /// current event before even looking up a callback-interface operation.
    /// The invocation target's shadow membership is captured on the path,
    /// rather than re-evaluated after a listener mutates the tree.
    fn enter_listener_event(
        &mut self,
        callback: ObjectId,
        event: ObjectId,
    ) -> Option<(crate::RealmId, Option<ObjectId>)> {
        let realm = self.realm.object_realm(callback);
        self.realm.window_location_of(realm)?;
        let old = self.realm.current_window_event(realm);
        let shadowed = self
            .event_flags
            .get(&event)
            .and_then(|flags| flags.path.get(flags.current))
            .is_some_and(|entry| entry.invocation_target_in_shadow_tree);
        if !shadowed {
            self.realm.replace_current_window_event(realm, Some(event));
        }
        Some((realm, old))
    }

    fn leave_listener_event(&mut self, saved: Option<(crate::RealmId, Option<ObjectId>)>) {
        if let Some((realm, old)) = saved {
            self.realm.replace_current_window_event(realm, old);
        }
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
        let saved = self.enter_listener_event(callback, event);
        let result = match self.call_with_this(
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
        };
        self.leave_listener_event(saved);
        result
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
        let saved = self.enter_listener_event(callback, event);
        let result = match self.call_with_this(dom, callback, &arguments, JsValue::Object(window)) {
            Ok(JsValue::Boolean(true)) => {
                self.with_event_flags(event, |canceled, _| *canceled = true);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == crate::JsErrorKind::ResourceLimit => Err(error),
            Err(_) => Ok(()),
        };
        self.leave_listener_event(saved);
        result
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
        let saved = self.enter_listener_event(listener.callback, event);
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
        let result = match outcome {
            Err(error) if error.kind() == crate::JsErrorKind::ResourceLimit => Err(error),
            Err(error) => {
                // An `error` listener that itself throws would recurse forever.
                if event_type != "error" {
                    self.report_uncaught_error(dom, &error);
                }
                Ok(())
            }
            Ok(()) => Ok(()),
        };
        self.event_flags
            .entry(event)
            .or_default()
            .in_passive_listener = false;
        self.leave_listener_event(saved);
        result
    }

    pub(in crate::runtime) fn dispatch_prepared_event(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
        event: ObjectId,
        event_type: &str,
        bubbles: bool,
    ) -> Result<bool, JsError> {
        if !matches!(event_type, "load" | "error")
            || !crate::runtime::nested::is_html_element(dom, target, "script")
        {
            return self.dispatch_event_inner(dom, target, event, event_type, bubbles, None);
        }
        // Compilation may allocate and collect; the native-created Event must
        // remain rooted before dispatch has installed its flags and path.
        self.with_transient_roots(&[event], |runtime| {
            runtime.sync_script_content_handler(dom, target, event_type)?;
            runtime.dispatch_event_inner(dom, target, event, event_type, bubbles, None)
        })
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
        // Building the path can allocate node wrappers and run GC before
        // event_flags is installed. A native-created Event is not otherwise
        // reachable from JavaScript until the first listener is invoked.
        self.with_transient_roots(&[event], |runtime| {
            runtime.dispatch_rooted_event(dom, target, event, event_type, bubbles, page_load)
        })
    }

    fn dispatch_rooted_event(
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
                invocation_target_in_shadow_tree: dom
                    .shadow_host(dom.root_node(step.invocation_target, false))
                    .is_some(),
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
                invocation_target_in_shadow_tree: false,
            });
        } else if event_type != "load"
            && let (Some(realm), Some(last)) = (window, path.last().copied())
        {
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
                invocation_target_in_shadow_tree: false,
            });
        }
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
                if !(entry.at_target || bubbles) {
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

        self.finish_dispatch(event);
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

    fn finish_dispatch(&mut self, event: ObjectId) {
        self.event_flags.remove(&event);
        // DOM §2.10 (dispatch): the dispatch unsets the stop-propagation flag.
        // The canceled flag stays set, so `defaultPrevented` reads true afterwards.
        self.with_event_flags(event, |_, stop| *stop = false);
        self.realm
            .set_property(event, "currentTarget".to_owned(), JsValue::Null);
        self.realm
            .set_property(event, "eventPhase".to_owned(), JsValue::Number(0.0));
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
