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

//! `HTMLVideoElement` surface: the global `Video` constructor,
//! `play`/`pause`/`load`/`canPlayType`, and the plain playback properties
//! (`src`, `width`/`height`, `currentTime`, `duration`,
//! `videoWidth`/`videoHeight`, `readyState`, `paused`, `ended`).
//!
//! The runtime never performs I/O. A `play()`/`load()` on an unloaded
//! element queues one media transfer in the shared network pending queue;
//! the embedding drains it through `JsRuntime::take_pending_fetch_requests`
//! like any `fetch()` and completes it through
//! [`JsRuntime::settle_video_fetch`], which demuxes the bytes, publishes
//! `duration`/`videoWidth`/`videoHeight`/`readyState`, resolves pending
//! `play()` promises, and queues the `loadedmetadata`/`error` callbacks of
//! the `on*` properties at the next microtask checkpoint.
//!
//! The embedding drives the presentation clock through
//! [`JsRuntime::advance_video_playback`] with the page's virtual clock on
//! every turn, which advances `currentTime`, pulls decoded frames up to the
//! clock position, fires the throttled `timeupdate` plus the
//! `play`/`pause`/`ended`/`error` callbacks, and returns the frame
//! publications the paint phase keys to the connected DOM `<video>` node.
//! Detached legacy `Video` objects retain the older URL-binding fallback.
//!
//! Progressive AAC-LC audio requires a sink supplied by the embedding.
//!
//! Media elements are `EventTarget`s: `addEventListener` registrations are
//! kept in a runtime map and receive the same queued events as the `on<event>`
//! properties. `playbackRate` stays fixed at 1.0; the property slot exists for
//! a later phase.

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::types::FetchOutcome;
use crate::runtime::types::JsMicrotask;
use crate::runtime::types::PendingFetch;
use crate::utf16::JsString;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use crate::value::VideoElementState;
use crate::value::VideoMedia;
use crate::value::VideoPlayPromise;
use crate::video::PlaybackSignal;
use crate::video::VideoPipeline;
use crate::video::present::FramePublication;
use render_dom::Dom;
use render_dom::Namespace;
use render_dom::NodeId;
use render_dom::NodeKind;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_video_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::VideoPlay => {
                if let Some(node) = self.node_media_element(dom, receiver) {
                    self.node_media_play(dom, receiver, node)
                } else {
                    self.video_play(receiver)
                }
            }
            NativeFunction::VideoPause => {
                if self.node_media_element(dom, receiver).is_some()
                    && !self.dom_video_states.contains_key(&receiver)
                {
                    self.realm
                        .set_property(receiver, "paused".to_owned(), JsValue::Boolean(true));
                    Ok(JsValue::Undefined)
                } else {
                    self.video_pause(receiver)
                }
            }
            NativeFunction::VideoLoad => {
                if let Some(node) = self.node_media_element(dom, receiver) {
                    if self.prepare_dom_video(dom, receiver, node)? {
                        self.video_load(receiver)
                    } else {
                        Ok(JsValue::Undefined)
                    }
                } else {
                    self.video_load(receiver)
                }
            }
            NativeFunction::VideoCanPlayType => {
                if self.node_media_element(dom, receiver).is_some() {
                    Ok(self.node_media_can_play_type(arguments))
                } else {
                    self.video_can_play_type(receiver, arguments)
                }
            }
            other => self.dispatch_events_native(dom, other, receiver, arguments),
        }
    }

    /// `new Video(width, height)`: an instance in the `HAVE_NOTHING` state,
    /// mirroring the `Image` constructor's optional size arguments.
    pub(in crate::runtime) fn video_constructor(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let prototype = match self.realm.get_property(constructor, "prototype") {
            Some(JsValue::Object(prototype)) => prototype,
            _ => {
                return Err(JsError::type_error(
                    "Video constructor is missing its prototype object",
                ));
            }
        };
        self.ensure_heap_capacity(1)?;
        let instance = self.realm.create_object(Some(prototype));
        *self
            .realm
            .host_mut(instance)
            .expect("newly created Video has host storage") =
            ObjectHost::VideoElement(Box::default());
        for (name, value) in [
            ("src", JsValue::String((String::new()).into())),
            ("videoWidth", JsValue::Number(0.0)),
            ("videoHeight", JsValue::Number(0.0)),
            ("currentTime", JsValue::Number(0.0)),
            ("duration", JsValue::Number(f64::NAN)),
            ("readyState", JsValue::Number(0.0)),
            ("paused", JsValue::Boolean(true)),
            ("ended", JsValue::Boolean(false)),
            ("autoplay", JsValue::Boolean(false)),
            ("loop", JsValue::Boolean(false)),
            ("muted", JsValue::Boolean(false)),
            ("controls", JsValue::Boolean(false)),
            ("volume", JsValue::Number(1.0)),
            ("playbackRate", JsValue::Number(1.0)),
            ("error", JsValue::Null),
            ("onloadedmetadata", JsValue::Null),
            ("onerror", JsValue::Null),
            ("ontimeupdate", JsValue::Null),
            ("onplay", JsValue::Null),
            ("onpause", JsValue::Null),
            ("onended", JsValue::Null),
        ] {
            self.realm.set_property(instance, name.to_owned(), value);
        }
        for (index, name) in [(0_usize, "width"), (1_usize, "height")] {
            if let Some(value) = arguments.get(index)
                && !matches!(value, JsValue::Undefined)
            {
                let number = self.to_number_value(dom, value)?.max(0.0).floor();
                self.realm
                    .set_property(instance, name.to_owned(), JsValue::Number(number));
            } else {
                self.realm
                    .set_property(instance, name.to_owned(), JsValue::Number(0.0));
            }
        }
        Ok(JsValue::Object(instance))
    }

    /// `new Audio(src)`: the legacy audio constructor. It shares the media
    /// element surface with [`Self::video_constructor`] and takes its source
    /// from the first argument, like the platform's `Audio` (HTML §4.8.5).
    pub(in crate::runtime) fn audio_constructor(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let instance = self.video_constructor(dom, constructor, &[])?;
        let JsValue::Object(instance_object) = instance else {
            return Ok(instance);
        };
        if let Some(value) = arguments.first()
            && !matches!(value, JsValue::Undefined)
            && !matches!(value, JsValue::Null)
        {
            let src = self.to_string_value(dom, value)?;
            self.realm
                .set_property(instance_object, "src".to_owned(), JsValue::String(src));
        }
        Ok(JsValue::Object(instance_object))
    }

    /// The `<video>` or `<audio>` node a media method receiver wraps, if it is
    /// a DOM element rather than a `new Video()` host object.
    fn node_media_element(&self, dom: &Dom, receiver: ObjectId) -> Option<NodeId> {
        let ObjectHost::Node(node) = self.realm.host(receiver)? else {
            return None;
        };
        match dom.node(node).map(render_dom::Node::kind) {
            Some(NodeKind::Element(element))
                if element.namespace == Namespace::Html
                    && matches!(element.local_name.as_str(), "video" | "audio") =>
            {
                Some(node)
            }
            _ => None,
        }
    }

    const MAX_DOM_VIDEO_STATES: usize = 8;
    const MAX_ACTIVE_VIDEO_LOADS: usize = 2;

    fn standalone_media(&self) -> impl Iterator<Item = (ObjectId, &VideoElementState)> {
        self.active_standalone_media.iter().filter_map(|&id| {
            let ObjectHost::VideoElement(state) = self.realm.host_ref(id)? else {
                return None;
            };
            Some((id, state.as_ref()))
        })
    }

    fn active_video_count_except(&self, receiver: ObjectId) -> usize {
        self.dom_video_states
            .iter()
            .filter(|(id, state)| {
                **id != receiver
                    && (state.load_id.is_some()
                        || state.media.is_some()
                        || self.media_source_registry.attachment(**id).is_some())
            })
            .count()
            + self
                .standalone_media()
                .filter(|(id, _)| *id != receiver)
                .count()
    }

    fn dom_video_source(&self, dom: &Dom, node: NodeId) -> String {
        if let Ok(Some(source)) = dom.attribute(node, "src") {
            return source.to_owned();
        }
        // First supported progressive source, in DOM tree order.
        for child in dom.children(node).unwrap_or_default() {
            if !matches!(dom.node(*child).map(render_dom::Node::kind),
                Some(NodeKind::Element(element)) if element.namespace == Namespace::Html && element.local_name == "source")
            {
                continue;
            }
            let mime = dom.attribute(*child, "type").ok().flatten().unwrap_or("");
            if !mime.is_empty()
                && self
                    .node_media_can_play_type(&[JsValue::String(mime.into())])
                    .to_js_string()
                    .is_empty()
            {
                continue;
            }
            if let Ok(Some(source)) = dom.attribute(*child, "src")
                && !source.is_empty()
            {
                return source.to_owned();
            }
        }
        String::new()
    }

    /// Bind only genuine connected video DOM wrappers to a bounded media
    /// state while preserving their Node identity and generic `EventTarget`.
    fn prepare_dom_video(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        node: NodeId,
    ) -> Result<bool, JsError> {
        if !dom.is_connected(node)
            || !matches!(dom.node(node).map(render_dom::Node::kind),
            Some(NodeKind::Element(element)) if element.local_name == "video")
        {
            return Ok(false);
        }
        if !self.dom_video_states.contains_key(&receiver)
            && self.dom_video_states.len() >= Self::MAX_DOM_VIDEO_STATES
        {
            return Ok(false);
        }
        self.dom_video_states.entry(receiver).or_default();
        let source = self.dom_video_source(dom, node);
        let resolved = self
            .resolve_fetch_url(&source)
            .ok()
            .filter(|_| !source.is_empty());
        let previous = self
            .with_video_state(receiver, |state| state.resolved_src.clone())
            .flatten();
        self.realm.set_property(
            receiver,
            "src".to_owned(),
            JsValue::String(source.clone().into()),
        );
        if previous.is_some() && previous != resolved {
            self.video_reset(receiver)?;
        }
        if source.starts_with("blob:") {
            self.attach_mse_video(dom, receiver, node, &source)?;
        }
        Ok(true)
    }

    fn node_media_play(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        node: NodeId,
    ) -> Result<JsValue, JsError> {
        if self.prepare_dom_video(dom, receiver, node)? {
            return self.video_play(receiver);
        }
        let (promise, value) = self.create_promise()?;
        let reason = self.media_rejection(
            DomExceptionName::NotSupported,
            "Only connected progressive video is supported by this media backend",
        );
        self.reject_promise(promise, &reason);
        Ok(value)
    }

    fn node_media_can_play_type(&self, arguments: &[JsValue]) -> JsValue {
        let requested = arguments
            .first()
            .map(JsValue::to_js_string)
            .unwrap_or_default();
        let requested = requested.to_lossy().trim().to_ascii_lowercase();
        let answer = if requested.is_empty() {
            ""
        } else {
            let mut parts = requested.split(';');
            let mime = parts.next().unwrap_or("").trim();
            let codecs = parts
                .next()
                .and_then(|parameter| parameter.split_once('='))
                .filter(|(name, _)| name.trim() == "codecs")
                .map(|(_, value)| value.trim().trim_matches('"').to_ascii_lowercase());
            match (mime, codecs) {
                ("video/mp4", None) => "maybe",
                ("video/mp4", Some(codecs))
                    if codecs.is_empty()
                        || supports_avc(codecs.as_str(), self.audio_output.is_some()) =>
                {
                    "maybe"
                }
                _ => "",
            }
        };
        JsValue::String(JsString::from(answer))
    }

    /// `video.play()`: starts playback when media is ready, otherwise queues
    /// the media transfer and returns a promise resolved by
    /// [`Self::settle_video_fetch`].
    fn video_play(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        if self.with_video_state(receiver, |_| ()).is_none() {
            return Err(JsError::type_error(
                "incompatible Video method receiver (entry point VideoPlay)",
            ));
        }
        if self.media_source_registry.attachment(receiver).is_some() {
            return self.mse_play(receiver);
        }
        let (promise, value) = self.create_promise()?;
        if self.number_property(receiver, "readyState") >= 1.0 {
            // HAVE_METADATA or better: playback starts immediately.
            // Restarting after the end rewinds to the start (the play()
            // restart rule), including the script-visible position so the
            // next advance does not read the stale value as a seek.
            if let Some(pipeline) = self.video_pipeline_handle(receiver) {
                let mut pipeline = pipeline.borrow_mut();
                if pipeline.playback_ended() {
                    pipeline.seek_to(0.0);
                    self.realm.set_property(
                        receiver,
                        "currentTime".to_owned(),
                        JsValue::Number(0.0),
                    );
                    self.realm
                        .set_property(receiver, "ended".to_owned(), JsValue::Boolean(false));
                }
                pipeline.start_playback();
            }
            self.realm
                .set_property(receiver, "paused".to_owned(), JsValue::Boolean(false));
            self.queue_video_event(receiver, "play");
            self.resolve_promise(promise, &JsValue::Undefined);
            return Ok(value);
        }
        let src = self.string_property(receiver, "src");
        if src.is_empty() {
            let reason = self.media_rejection(
                DomExceptionName::NotSupported,
                "HTMLVideoElement has no src set",
            );
            self.reject_promise(promise, &reason);
            return Ok(value);
        }
        if src.starts_with("blob:") {
            let reason = self.media_rejection(
                DomExceptionName::NotSupported,
                "unregistered or invalid media object URL",
            );
            self.reject_promise(promise, &reason);
            return Ok(value);
        }
        let already_loading = self
            .with_video_state(receiver, |state| state.load_id.is_some())
            .unwrap_or(false);
        if already_loading {
            // A load is already queued; this play() joins its waiters.
            if let JsValue::Object(object) = value {
                self.with_video_state_mut(receiver, |state| {
                    state.pending_play_promises.push(VideoPlayPromise {
                        record: promise,
                        object,
                    });
                });
            }
            self.realm
                .set_property(receiver, "paused".to_owned(), JsValue::Boolean(false));
            return Ok(value);
        }
        let resolved = match self.resolve_fetch_url(&src) {
            Ok(resolved) => resolved,
            Err(message) => {
                let reason = self.media_rejection(
                    DomExceptionName::NotSupported,
                    &format!("HTMLVideoElement src is invalid: {message}"),
                );
                self.reject_promise(promise, &reason);
                return Ok(value);
            }
        };
        if !self.queue_media_load(receiver, resolved) {
            let reason = self.media_rejection(
                DomExceptionName::NotSupported,
                "active video decoder budget reached",
            );
            self.reject_promise(promise, &reason);
            return Ok(value);
        }
        self.with_video_state_mut(receiver, |state| {
            if let JsValue::Object(object) = value {
                state.pending_play_promises.push(VideoPlayPromise {
                    record: promise,
                    object,
                });
            }
        });
        self.realm
            .set_property(receiver, "paused".to_owned(), JsValue::Boolean(false));
        Ok(value)
    }

    /// `video.pause()`: freezes the presentation clock at the last published
    /// position and queues the `pause` callback on the paused->transition.
    fn video_pause(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        if self.with_video_state(receiver, |_| ()).is_none() {
            return Err(JsError::type_error(
                "incompatible Video method receiver (entry point VideoPause)",
            ));
        }
        let was_playing = self
            .video_pipeline_handle(receiver)
            .is_some_and(|pipeline| pipeline.borrow().is_playing())
            || (self.media_source_registry.attachment(receiver).is_some()
                && matches!(
                    self.realm.get_property(receiver, "paused"),
                    Some(JsValue::Boolean(false))
                ));
        if let Some(pipeline) = self.video_pipeline_handle(receiver) {
            pipeline.borrow_mut().pause_playback();
        }
        self.realm
            .set_property(receiver, "paused".to_owned(), JsValue::Boolean(true));
        if self.media_source_registry.attachment(receiver).is_some() {
            self.abort_mse_play_waiters(receiver, "play was interrupted by pause");
        }
        if was_playing {
            self.queue_video_event(receiver, "pause");
        }
        Ok(JsValue::Undefined)
    }

    /// `video.load()`: drops loaded media and pending play waiters, then
    /// re-queues a media transfer when a source is set.
    pub(in crate::runtime) fn video_reset(&mut self, receiver: ObjectId) -> Result<(), JsError> {
        self.close_mse_attachment(receiver);
        self.active_standalone_media.retain(|id| *id != receiver);
        if self.with_video_state(receiver, |_| ()).is_none() {
            return Err(JsError::type_error(
                "incompatible Video method receiver (entry point VideoLoad)",
            ));
        }
        let pending = self
            .with_video_state_mut(receiver, |state| {
                state.resolved_src = None;
                state.load_id = None;
                state.generation += 1;
                state.media = None;
                state.mse_initial_seek = false;
                state.mse_waiting = false;
                state.mse_playing_task_queued = false;
                std::mem::take(&mut state.pending_play_promises)
            })
            .unwrap_or_default();
        for play_promise in pending {
            let reason = self.media_rejection(
                DomExceptionName::Abort,
                "HTMLVideoElement.load() aborted playback",
            );
            self.reject_promise(play_promise.record, &reason);
        }
        for (name, value) in [
            ("readyState", JsValue::Number(0.0)),
            ("duration", JsValue::Number(f64::NAN)),
            ("videoWidth", JsValue::Number(0.0)),
            ("videoHeight", JsValue::Number(0.0)),
            ("currentTime", JsValue::Number(0.0)),
            ("ended", JsValue::Boolean(false)),
            ("paused", JsValue::Boolean(true)),
            ("currentSrc", JsValue::String("".into())),
            ("error", JsValue::Null),
        ] {
            self.realm.set_property(receiver, name.to_owned(), value);
        }
        Ok(())
    }

    fn video_load(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        self.video_reset(receiver)?;
        let src = self.string_property(receiver, "src");
        if !src.is_empty()
            && !src.starts_with("blob:")
            && let Ok(resolved) = self.resolve_fetch_url(&src)
            && !self.queue_media_load(receiver, resolved)
        {
            self.queue_video_event(receiver, "error");
        }
        Ok(JsValue::Undefined)
    }

    /// Test a previously attached video against its exact selected blob URL.
    pub(in crate::runtime) fn mse_attachment_is_current(
        &self,
        dom: &Dom,
        receiver: ObjectId,
    ) -> bool {
        let Some((_, url)) = self.media_source_registry.attachment(receiver) else {
            return false;
        };
        matches!(self.realm.host_ref(receiver), Some(ObjectHost::Node(node)) if dom.is_connected(*node) && self.dom_video_source(dom, *node) == url)
    }

    fn attach_mse_video(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        node: NodeId,
        source: &str,
    ) -> Result<(), JsError> {
        if self.media_source_registry.attachment(receiver).is_some() {
            return Ok(());
        }
        let realm = self.realm_of_node(dom, node);
        if self
            .media_source_registry
            .resolve_url(realm, source)
            .is_none()
        {
            return Ok(());
        }
        if self.active_video_count_except(receiver) >= Self::MAX_ACTIVE_VIDEO_LOADS
            || (!self.dom_video_states.contains_key(&receiver)
                && self.dom_video_states.len() >= Self::MAX_DOM_VIDEO_STATES)
        {
            return Err(self.dom_exception(
                DomExceptionName::QuotaExceeded,
                "active media decoder budget reached",
            ));
        }
        if !dom.is_connected(node) {
            return Ok(());
        }
        let parsed =
            url::Url::parse(source).map_err(|_| JsError::type_error("invalid blob URL"))?;
        // Selecting a new source first aborts any older network load.
        self.dom_video_states.entry(receiver).or_default();
        if self
            .dom_video_states
            .get(&receiver)
            .is_some_and(|state| state.resolved_src.is_some())
        {
            self.video_reset(receiver)?;
        }
        let source_object = self
            .media_source_registry
            .attach(realm, source, receiver)
            .map_err(|_| {
                self.dom_exception(
                    DomExceptionName::InvalidState,
                    "media source is already attached",
                )
            })?;
        self.with_video_state_mut(receiver, |state| state.resolved_src = Some(parsed));
        self.realm
            .set_property(receiver, "src".to_owned(), JsValue::String(source.into()));
        self.realm.set_property(
            receiver,
            "currentSrc".to_owned(),
            JsValue::String(source.into()),
        );
        self.queue_mse_event(source_object, "sourceopen");
        Ok(())
    }

    /// Run resource selection on actual DOM revision changes, including a
    /// source assigned by idle script without a subsequent `play()/load()`.
    fn sync_mse_attachments(&mut self, dom: &Dom) {
        if !self.media_source_registry.has_urls_or_attachments()
            || self.media_source_observed_revision == Some(dom.revision())
        {
            return;
        }
        let active: Vec<_> = self.media_source_registry.attached_media().collect();
        for receiver in active {
            if !self.mse_attachment_is_current(dom, receiver) {
                let _ = self.video_reset(receiver);
                self.dom_video_states.remove(&receiver);
            }
        }
        for (node, source) in Self::collect_video_src_nodes(dom) {
            if !source.starts_with("blob:")
                || self
                    .media_source_registry
                    .resolve_url(self.realm_of_node(dom, node), &source)
                    .is_none()
            {
                continue;
            }
            if let Ok(JsValue::Object(receiver)) = self.wrap_node(dom, node) {
                let _ = self.attach_mse_video(dom, receiver, node, &source);
            }
        }
        self.media_source_observed_revision = Some(dom.revision());
    }

    pub(in crate::runtime) fn close_mse_attachment(&mut self, receiver: ObjectId) {
        let Some((source, _)) = self.media_source_registry.attachment(receiver) else {
            return;
        };
        let was_updating = self
            .media_source_registry
            .buffer(source)
            .and_then(|buffer| self.media_source_registry.stream(buffer))
            .is_some_and(crate::video::source_buffer::AvcSourceBuffer::updating);
        if let Some((source, buffer)) = self.media_source_registry.detach(receiver) {
            if was_updating && let Some(buffer) = buffer {
                self.queue_mse_event(buffer, "abort");
                self.queue_mse_event(buffer, "updateend");
            }
            self.sync_mse_lists(source);
            self.queue_mse_event(source, "sourceclose");
        }
        self.media_source_observed_revision = None;
    }

    fn mse_play(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        let (promise, value) = self.create_promise()?;
        if !matches!(
            self.realm.get_property(receiver, "error"),
            None | Some(JsValue::Null | JsValue::Undefined)
        ) {
            let reason = self.media_rejection(
                DomExceptionName::NotSupported,
                "media source has a decode error",
            );
            self.reject_promise(promise, &reason);
            return Ok(value);
        }
        if self
            .with_video_state(receiver, |state| state.pending_play_promises.len())
            .unwrap_or(0)
            >= 64
        {
            let reason = self.media_rejection(
                DomExceptionName::QuotaExceeded,
                "pending play promise budget reached",
            );
            self.reject_promise(promise, &reason);
            return Ok(value);
        }
        if let JsValue::Object(object) = value {
            self.with_video_state_mut(receiver, |state| {
                state.pending_play_promises.push(VideoPlayPromise {
                    record: promise,
                    object,
                });
            });
        }
        let already_unpaused = matches!(
            self.realm.get_property(receiver, "paused"),
            Some(JsValue::Boolean(false))
        );
        self.realm
            .set_property(receiver, "paused".to_owned(), JsValue::Boolean(false));
        if !already_unpaused {
            self.queue_video_event(receiver, "play");
        }
        if let Some(pipeline) = self.video_pipeline_handle(receiver) {
            let mut pipeline = pipeline.borrow_mut();
            if pipeline.playback_ended() {
                pipeline.seek_to(0.0);
                self.realm
                    .set_property(receiver, "currentTime".to_owned(), JsValue::Number(0.0));
                self.realm
                    .set_property(receiver, "ended".to_owned(), JsValue::Boolean(false));
            }
            pipeline.start_playback();
        }
        if self.number_property(receiver, "readyState") < 2.0 {
            let previous = self.with_video_state_mut(receiver, |state| {
                std::mem::replace(&mut state.mse_waiting, true)
            });
            if previous == Some(false) {
                self.queue_video_event(receiver, "waiting");
            }
        }
        // Pending play resolves only when a real decoded picture is available
        // and the playback clock has actually begun to advance.
        Ok(value)
    }

    fn abort_mse_play_waiters(&mut self, receiver: ObjectId, message: &str) {
        let pending = self
            .with_video_state_mut(receiver, |state| {
                std::mem::take(&mut state.pending_play_promises)
            })
            .unwrap_or_default();
        if !pending.is_empty() {
            let reason = self.media_rejection(DomExceptionName::Abort, message);
            for promise in pending {
                self.reject_promise(promise.record, &reason);
            }
        }
        self.with_video_state_mut(receiver, |state| state.mse_waiting = false);
    }

    /// Native shell opts into background MSE decoding. Headless and typed
    /// media retain deterministic synchronous virtual-clock behavior.
    pub fn set_native_background_mse(&mut self, enabled: bool) {
        self.native_background_mse = enabled;
    }

    /// Supply a stereo output factory for progressive MP4 with AAC-LC.
    /// The device opens only when a track is playing and audible.
    pub fn set_audio_output(&mut self, factory: crate::video::AudioOutputFactory) {
        self.audio_output = Some(factory);
    }

    /// Native media results may arrive between video frame deadlines.
    #[must_use]
    pub fn media_wake_interval(&self) -> Duration {
        let active_background = self.native_background_mse
            && self.media_source_registry.attached_media().any(|receiver| {
                self.video_pipeline_handle(receiver)
                    .is_some_and(|pipeline| {
                        let pipeline = pipeline.borrow();
                        pipeline.is_playing() || pipeline.is_seeking()
                    })
            });
        Duration::from_millis(if active_background { 16 } else { 33 })
    }

    /// Preserve the one decoder created by the append controller. Publish
    /// metadata only after initialization and a frame only after real decode.
    pub(in crate::runtime) fn mse_sync_video_after_append(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
        pipeline: &Rc<RefCell<VideoPipeline>>,
        initialized: bool,
        committed_samples: usize,
    ) {
        let Some(ObjectHost::Node(node)) = self.realm.host(receiver) else {
            return;
        };
        if !self.mse_attachment_is_current(dom, receiver) {
            return;
        }
        if initialized {
            if self.native_background_mse {
                let enabled = pipeline.borrow_mut().enable_background_decode();
                if let Err(error) = enabled {
                    self.fail_mse_video(receiver, &error.to_string());
                    return;
                }
            }
            pipeline.borrow_mut().bind_to_node(node);
            self.with_video_state_mut(receiver, |state| {
                state.media = Some(VideoMedia::from_pipeline(pipeline.clone()));
            });
            let (width, height, duration) = {
                let pipeline = pipeline.borrow();
                let info = &pipeline.track().info;
                (
                    info.width,
                    info.height,
                    info.duration_seconds.unwrap_or(f64::INFINITY),
                )
            };
            for (name, value) in [
                ("readyState", JsValue::Number(1.0)),
                ("duration", JsValue::Number(duration)),
                ("videoWidth", JsValue::Number(f64::from(width))),
                ("videoHeight", JsValue::Number(f64::from(height))),
                ("currentTime", JsValue::Number(0.0)),
                ("ended", JsValue::Boolean(false)),
                ("error", JsValue::Null),
            ] {
                self.realm.set_property(receiver, name.to_owned(), value);
            }
            self.queue_video_event(receiver, "durationchange");
            self.queue_video_event(receiver, "loadedmetadata");
            if matches!(
                self.realm.get_property(receiver, "paused"),
                Some(JsValue::Boolean(false))
            ) {
                pipeline.borrow_mut().start_playback();
            }
        }
        if committed_samples > 0
            && pipeline.borrow().current_frame_timestamp().is_none()
            && !pipeline.borrow().is_seeking()
        {
            pipeline.borrow_mut().seek_to(0.0);
            self.with_video_state_mut(receiver, |state| {
                state.mse_initial_seek = pipeline.borrow().is_seeking();
            });
        }
        if pipeline.borrow().presentation_failed() {
            self.fail_mse_video(receiver, "AVC failed to decode the appended media");
        }
    }

    fn update_mse_play_readiness(
        &mut self,
        receiver: ObjectId,
        pipeline: &Rc<RefCell<VideoPipeline>>,
    ) {
        let (playing, frame, waiting, failed) = {
            let p = pipeline.borrow();
            (
                p.is_playing(),
                p.current_frame_timestamp().is_some(),
                p.waiting_for_fragment(),
                p.presentation_failed(),
            )
        };
        if failed || !playing {
            return;
        }
        let starved = !frame || waiting;
        let previous = self
            .with_video_state_mut(receiver, |state| {
                std::mem::replace(&mut state.mse_waiting, starved)
            })
            .unwrap_or(false);
        if starved {
            if frame {
                self.realm
                    .set_property(receiver, "readyState".to_owned(), JsValue::Number(2.0));
            }
            if !previous {
                self.queue_video_event(receiver, "waiting");
            }
            return;
        }
        self.realm
            .set_property(receiver, "readyState".to_owned(), JsValue::Number(3.0));
        let notify = self
            .with_video_state_mut(receiver, |state| {
                if state.mse_playing_task_queued
                    || (!previous && state.pending_play_promises.is_empty())
                {
                    return None;
                }
                state.mse_playing_task_queued = true;
                Some(state.generation)
            })
            .flatten();
        if let Some(generation) = notify {
            self.pending_microtasks
                .push(JsMicrotask::MediaSourcePlaying(receiver, generation));
        }
    }

    pub(in crate::runtime) fn dispatch_mse_video_event(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        generation: u64,
        event_type: &str,
    ) -> Result<(), JsError> {
        if !self.mse_attachment_is_current(dom, receiver)
            || self.with_video_state(receiver, |state| state.generation) != Some(generation)
        {
            return Ok(());
        }
        if let Some(ObjectHost::Node(node)) = self.realm.host(receiver) {
            self.dispatch_dom_event(dom, node, event_type, false, false, false, &[])?;
        }
        Ok(())
    }

    pub(in crate::runtime) fn notify_mse_playing(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        generation: u64,
    ) -> Result<(), JsError> {
        if self.with_video_state(receiver, |state| state.generation) != Some(generation) {
            return Ok(());
        }
        self.with_video_state_mut(receiver, |state| state.mse_playing_task_queued = false);
        if !self.mse_attachment_is_current(dom, receiver)
            || !self
                .video_pipeline_handle(receiver)
                .is_some_and(|pipeline| {
                    let pipeline = pipeline.borrow();
                    pipeline.is_playing()
                        && pipeline.current_frame_timestamp().is_some()
                        && !pipeline.waiting_for_fragment()
                        && !pipeline.presentation_failed()
                })
        {
            return Ok(());
        }
        self.dispatch_mse_video_event(dom, receiver, generation, "playing")?;
        if self.with_video_state(receiver, |state| state.generation) == Some(generation) {
            let pending = self
                .with_video_state_mut(receiver, |state| {
                    std::mem::take(&mut state.pending_play_promises)
                })
                .unwrap_or_default();
            for promise in pending {
                self.resolve_promise(promise.record, &JsValue::Undefined);
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn fail_mse_video(&mut self, receiver: ObjectId, message: &str) {
        if let Some((source, _)) = self.media_source_registry.attachment(receiver)
            && self.media_source_registry.source_state(source)
                == Some(crate::video::source_registry::SourceReadyState::Open)
            && let Some(buffer) = self.media_source_registry.buffer(source)
            && let Some(stream) = self.media_source_registry.stream_mut(buffer)
        {
            let updating = stream.updating();
            stream.mark_decode_failed();
            if updating {
                self.queue_mse_event(buffer, "error");
                self.queue_mse_event(buffer, "updateend");
            }
            self.queue_mse_event(source, "sourceended");
        }
        if let Some(pipeline) = self.video_pipeline_handle(receiver) {
            let mut pipeline = pipeline.borrow_mut();
            pipeline.pause_playback();
            pipeline.abort_background_decode();
        }
        self.realm
            .set_property(receiver, "paused".to_owned(), JsValue::Boolean(true));
        if !matches!(
            self.realm.get_property(receiver, "error"),
            None | Some(JsValue::Null | JsValue::Undefined)
        ) {
            return;
        }
        if self.ensure_heap_capacity(1).is_ok() {
            let error = self.realm.create_ordinary_object();
            self.realm
                .set_property(error, "code".to_owned(), JsValue::Number(3.0));
            self.realm
                .set_property(error, "message".to_owned(), JsValue::String(message.into()));
            self.realm
                .set_property(receiver, "error".to_owned(), JsValue::Object(error));
        }
        let pending = self
            .with_video_state_mut(receiver, |state| {
                std::mem::take(&mut state.pending_play_promises)
            })
            .unwrap_or_default();
        let reason = self.media_rejection(DomExceptionName::NotSupported, message);
        for promise in pending {
            self.reject_promise(promise.record, &reason);
        }
        self.queue_video_event(receiver, "error");
    }

    /// Conservative capability response for progressive AVC MP4. A profile
    /// claim is not equivalent to successful decoding of every bitstream.
    fn video_can_play_type(
        &self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if !matches!(
            self.realm.host_ref(receiver),
            Some(ObjectHost::VideoElement(_))
        ) {
            return Err(JsError::type_error(
                "incompatible Video method receiver (entry point VideoCanPlayType)",
            ));
        }
        Ok(self.node_media_can_play_type(arguments))
    }

    /// Queue one media transfer for `receiver` and record it as the
    /// element's pending load.
    fn queue_media_load(&mut self, receiver: ObjectId, resolved: url::Url) -> bool {
        if self.active_video_count_except(receiver) >= Self::MAX_ACTIVE_VIDEO_LOADS {
            return false;
        }
        let id = self.next_fetch_id;
        self.next_fetch_id += 1;
        self.pending_fetch_requests.push(PendingFetch {
            id,
            url: resolved.to_string(),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: None,
            credentials: crate::runtime::types::FetchCredentials::SameOrigin,
        });
        // Keeping the element as the transfer target roots it (and, through
        // its state, the pending play promises) until the load settles.
        self.pending_fetch_targets.insert(id, receiver);
        if matches!(
            self.realm.host_ref(receiver),
            Some(ObjectHost::VideoElement(_))
        ) && !self.active_standalone_media.contains(&receiver)
        {
            self.active_standalone_media.push(receiver);
            // Preserve the old heap order when two standalone players can
            // claim the same DOM video, including after object slot reuse.
            self.active_standalone_media
                .sort_unstable_by_key(|id| self.realm.objects().live_slot(*id));
        }
        self.with_video_state_mut(receiver, |state| {
            state.resolved_src = Some(resolved);
            state.load_id = Some(id);
            state.generation += 1;
            state.media = None;
        });
        true
    }

    /// Complete one video media transfer previously drained from
    /// [`Self::take_pending_fetch_requests`].
    ///
    /// A 2xx response is demuxed on the spot: track metadata becomes
    /// `duration`/`videoWidth`/`videoHeight`, `readyState` reaches
    /// `HAVE_METADATA`, pending `play()` promises fulfill, and the
    /// `onloadedmetadata` callback runs at the next microtask checkpoint.
    /// Transport failures and demux failures reject the pending `play()`
    /// promises and queue `onerror`. Unknown ids (page navigated between
    /// queueing and settling, or a stale generation) are ignored silently.
    pub fn settle_video_fetch(
        &mut self,
        dom: &mut Dom,
        id: u64,
        outcome: Result<FetchOutcome, String>,
    ) {
        let element = self.find_video_element_by_load_id(id);
        self.pending_fetch_promises.remove(&id);
        self.pending_fetch_targets.remove(&id);
        let Some(element) = element else {
            return;
        };
        match outcome {
            Ok(outcome) if (200..300).contains(&outcome.status) => {
                #[cfg(test)]
                let opened = take_test_video_decoder().map_or_else(
                    || VideoPipeline::open(&outcome.body),
                    |decoder| VideoPipeline::with_decoder(&outcome.body, decoder),
                );
                #[cfg(not(test))]
                let opened = VideoPipeline::open(&outcome.body);
                match opened {
                    Ok(mut pipeline) => {
                        if let Some(ObjectHost::Node(node)) = self.realm.host(element) {
                            let valid = self
                                .with_video_state(element, |state| state.resolved_src.clone())
                                .flatten()
                                .is_some_and(|url| {
                                    dom.is_connected(node)
                                        && self.video_node_matches(dom, node, &url)
                                });
                            if !valid {
                                let _ = self.video_reset(element);
                                return;
                            }
                            pipeline.bind_to_node(node);
                        }
                        let (duration, width, height) = {
                            let track = pipeline.track();
                            (
                                track.info.duration_seconds,
                                f64::from(track.info.width),
                                f64::from(track.info.height),
                            )
                        };
                        pipeline.seek_to(0.0);
                        if pipeline.presentation_failed() {
                            self.fail_video_load(
                                element,
                                id,
                                "AVC decoder failed during initial frame",
                            );
                            return;
                        }
                        if let Some(factory) = self.audio_output {
                            pipeline.install_audio(factory);
                        }
                        let first_ready = pipeline.current_frame_timestamp().is_some();
                        let media = VideoMedia::new(pipeline);
                        let applied = self
                            .with_video_state_mut(element, |state| {
                                if state.load_id != Some(id) {
                                    return false;
                                }
                                state.load_id = None;
                                state.media = Some(media);
                                true
                            })
                            .unwrap_or(false);
                        if !applied {
                            return;
                        }
                        let current_src = self
                            .with_video_state(element, |state| {
                                state
                                    .resolved_src
                                    .as_ref()
                                    .map(url::Url::as_str)
                                    .unwrap_or("")
                                    .to_owned()
                            })
                            .unwrap_or_default();
                        self.realm.set_property(
                            element,
                            "currentSrc".to_owned(),
                            JsValue::String(current_src.into()),
                        );
                        for (name, value) in [
                            (
                                "readyState",
                                JsValue::Number(if first_ready { 2.0 } else { 1.0 }),
                            ),
                            ("duration", JsValue::Number(duration.unwrap_or(f64::NAN))),
                            ("videoWidth", JsValue::Number(width)),
                            ("videoHeight", JsValue::Number(height)),
                            ("currentTime", JsValue::Number(0.0)),
                            ("ended", JsValue::Boolean(false)),
                            ("error", JsValue::Null),
                        ] {
                            self.realm.set_property(element, name.to_owned(), value);
                        }
                        let pending = self
                            .with_video_state_mut(element, |state| {
                                std::mem::take(&mut state.pending_play_promises)
                            })
                            .unwrap_or_default();
                        for play_promise in pending {
                            self.resolve_promise(play_promise.record, &JsValue::Undefined);
                        }
                        self.queue_video_event(element, "loadedmetadata");
                        if first_ready {
                            self.queue_video_event(element, "loadeddata");
                            self.queue_video_event(element, "canplay");
                        }
                        // A `play()` that initiated this load begins playback
                        // once metadata is available (it already unpaused the
                        // element when its promise joined the load).
                        if matches!(
                            self.realm.get_property(element, "paused"),
                            Some(JsValue::Boolean(false))
                        ) && let Some(pipeline) = self.video_pipeline_handle(element)
                        {
                            pipeline.borrow_mut().start_playback();
                            self.queue_video_event(element, "play");
                        }
                    }
                    Err(error) => self.fail_video_load(element, id, &error.to_string()),
                }
            }
            Ok(outcome) => self.fail_video_load(
                element,
                id,
                &format!("media response status {}", outcome.status),
            ),
            Err(message) => self.fail_video_load(element, id, &message),
        }
    }

    /// Whether a drained fetch transfer belongs to a video media load and
    /// must be settled through [`Self::settle_video_fetch`] instead of
    /// [`Self::settle_fetch`].
    #[must_use]
    pub fn is_pending_video_fetch(&self, id: u64) -> bool {
        self.find_video_element_by_load_id(id).is_some()
    }

    /// Shared pipeline handle of a loaded video element, for the paint
    /// phase's frame consumption.
    #[must_use]
    pub fn video_pipeline(&self, element: ObjectId) -> Option<Rc<RefCell<VideoPipeline>>> {
        self.video_pipeline_handle(element)
    }

    /// Cloned pipeline handle of a loaded video element, or `None` while no
    /// media is loaded.
    fn video_pipeline_handle(&self, element: ObjectId) -> Option<Rc<RefCell<VideoPipeline>>> {
        self.with_video_state(element, |state| {
            state.media.as_ref().map(|media| media.pipeline().clone())
        })
        .flatten()
    }

    /// Whether media playback requires a future presentation wake even in a
    /// page that has no unrelated script timers.
    #[must_use]
    pub fn has_playing_video(&self) -> bool {
        if self.active_standalone_media.is_empty() && self.dom_video_states.is_empty() {
            return false;
        }
        self.dom_video_states
            .values()
            .chain(self.standalone_media().map(|(_, state)| state))
            .any(|state| {
                state.media.as_ref().is_some_and(|media| {
                    let pipeline = media.pipeline().borrow();
                    pipeline.is_playing() || pipeline.is_seeking()
                })
            })
    }

    /// Advance every loaded video element's presentation clock to the page's
    /// current virtual instant and return the paint-phase publications.
    ///
    /// Each step: honor script `currentTime` writes as seeks (within the
    /// decoded-frame window), run the clock, pull frames up to the position,
    /// publish `currentTime`/`ended`, and queue the `on*` callbacks
    /// (`timeupdate` throttled to ~250 ms, then `ended`/`error`). The
    /// publications are keyed to the real DOM node when present; legacy
    /// standalone objects retain the URL-based fallback.
    pub fn advance_video_playback(&mut self, dom: &Dom, now: Duration) -> Vec<FramePublication> {
        self.sync_mse_attachments(dom);
        if self.active_standalone_media.is_empty() && self.dom_video_states.is_empty() {
            return Vec::new();
        }
        let mut handles: Vec<(ObjectId, Rc<RefCell<VideoPipeline>>)> = Vec::new();
        for (id, state) in self.standalone_media() {
            if let Some(media) = &state.media {
                handles.push((id, media.pipeline().clone()));
            }
        }
        let stale: Vec<_> = self
            .dom_video_states
            .keys()
            .copied()
            .filter(|element| {
                let Some(ObjectHost::Node(node)) = self.realm.host(*element) else {
                    return true;
                };
                if !dom.is_connected(node) {
                    return true;
                }
                self.dom_video_states
                    .get(element)
                    .and_then(|state| state.resolved_src.as_ref())
                    .is_some_and(|url| !self.video_node_matches(dom, node, url))
            })
            .collect();
        for element in stale {
            let _ = self.video_reset(element);
            self.dom_video_states.remove(&element);
        }
        handles.extend(self.dom_video_states.iter().filter_map(|(element, state)| {
            state
                .media
                .as_ref()
                .map(|media| (*element, media.pipeline().clone()))
        }));
        if handles.is_empty() {
            return Vec::new();
        }
        let managed: HashSet<NodeId> = self
            .dom_video_states
            .iter()
            .filter_map(|(element, state)| {
                state.media.as_ref()?;
                if let Some(ObjectHost::Node(node)) = self.realm.host(*element) {
                    Some(node)
                } else {
                    None
                }
            })
            .collect();
        let mut claimed: HashSet<NodeId> = managed.clone();
        for (_, pipeline) in &handles {
            if let Some(node) = pipeline.borrow().bound_node() {
                claimed.insert(node);
            }
        }
        let mut candidates: Option<Vec<(NodeId, url::Url)>> = None;
        let mut publications = Vec::new();
        for (element, pipeline) in handles {
            let resolved_src = self
                .with_video_state(element, |state| state.resolved_src.clone())
                .flatten();
            let dom_node = match self.realm.host_ref(element) {
                Some(ObjectHost::Node(node)) => Some(*node),
                _ => None,
            };
            // Keep the DOM node binding current: a node whose `src` no longer
            // resolves to this element's media is released, and an unbound
            // element claims a matching node once.
            let mut bound = pipeline.borrow().bound_node();
            let binding_valid = bound.is_some_and(|node| {
                (dom_node.is_some() || !managed.contains(&node))
                    && resolved_src
                        .as_ref()
                        .is_some_and(|resolved| self.video_node_matches(dom, node, resolved))
            });
            if !binding_valid {
                if let Some(node) = bound.take()
                    && !managed.contains(&node)
                {
                    claimed.remove(&node);
                }
                pipeline.borrow_mut().unbind_node();
            }
            if let Some(node) = dom_node {
                pipeline.borrow_mut().bind_to_node(node);
                claimed.insert(node);
                bound = Some(node);
            } else if bound.is_none() && resolved_src.is_some() {
                let entries = candidates.get_or_insert_with(|| {
                    Self::collect_video_src_nodes(dom)
                        .into_iter()
                        .filter(|(node, _)| !claimed.contains(node))
                        .filter_map(|(node, source)| {
                            self.resolve_fetch_url(&source).ok().map(|url| (node, url))
                        })
                        .collect()
                });
                if let Some((node, _)) = entries.iter().find(|(node, url)| {
                    Some(url) == resolved_src.as_ref() && !claimed.contains(node)
                }) {
                    pipeline.borrow_mut().bind_to_node(*node);
                    claimed.insert(*node);
                    bound = Some(*node);
                }
            }
            // A script `currentTime` write diverges from the published
            // position only when script moved it.
            let requested = self.number_property(element, "currentTime");
            let published = pipeline.borrow().published_position();
            let mut completed_seek_immediately = false;
            if requested.is_finite() && requested != published {
                self.with_video_state_mut(element, |state| state.mse_initial_seek = false);
                self.queue_video_event(element, "seeking");
                pipeline.borrow_mut().seek_to(requested);
                if !pipeline.borrow().is_seeking() && !pipeline.borrow().presentation_failed() {
                    self.queue_video_event(element, "timeupdate");
                    self.queue_video_event(element, "seeked");
                    completed_seek_immediately = true;
                }
                self.realm.set_property(
                    element,
                    "seeking".to_owned(),
                    JsValue::Boolean(pipeline.borrow().is_seeking()),
                );
            }
            let looping = dom_node.map_or_else(
                || {
                    matches!(
                        self.realm.get_property(element, "loop"),
                        Some(JsValue::Boolean(true))
                    )
                },
                |node| dom.attribute(node, "loop").ok().flatten().is_some(),
            );
            let was_seeking = pipeline.borrow().is_seeking();
            let signals = pipeline.borrow_mut().advance_playback(now, looping);
            if self.audio_output.is_some() {
                let muted = self.realm.get_property(element, "muted").map_or_else(
                    || {
                        dom_node.is_some_and(|node| {
                            dom.attribute(node, "muted").ok().flatten().is_some()
                        })
                    },
                    |value| value.is_truthy(),
                );
                let gain = match self.realm.get_property(element, "volume") {
                    _ if muted => 0.0,
                    Some(JsValue::Number(v)) if v.is_finite() => v.clamp(0.0, 1.0) as f32,
                    _ => 1.0,
                };
                pipeline.borrow_mut().advance_audio(gain);
            }
            let seek_finished = was_seeking && !pipeline.borrow().is_seeking();
            let initial_mse_seek = self
                .with_video_state(element, |state| state.mse_initial_seek)
                .unwrap_or(false);
            if seek_finished {
                self.with_video_state_mut(element, |state| state.mse_initial_seek = false);
            }
            if seek_finished {
                self.realm
                    .set_property(element, "seeking".to_owned(), JsValue::Boolean(false));
            }
            if self.number_property(element, "readyState") < 2.0
                && pipeline.borrow().current_frame_timestamp().is_some()
            {
                self.realm
                    .set_property(element, "readyState".to_owned(), JsValue::Number(2.0));
                self.queue_video_event(element, "loadeddata");
                self.queue_video_event(element, "canplay");
            }
            if self.media_source_registry.attachment(element).is_some() {
                self.update_mse_play_readiness(element, &pipeline);
            }
            let position = pipeline.borrow().published_position();
            if position != self.number_property(element, "currentTime") {
                self.realm.set_property(
                    element,
                    "currentTime".to_owned(),
                    JsValue::Number(position),
                );
            }
            let ended_now = pipeline.borrow().playback_ended();
            let ended_before = matches!(
                self.realm.get_property(element, "ended"),
                Some(JsValue::Boolean(true))
            );
            if ended_now && !ended_before {
                self.realm
                    .set_property(element, "paused".to_owned(), JsValue::Boolean(true));
            }
            if ended_now != ended_before {
                self.realm
                    .set_property(element, "ended".to_owned(), JsValue::Boolean(ended_now));
            }
            for signal in signals {
                match signal {
                    PlaybackSignal::TimeUpdate if !completed_seek_immediately => {
                        self.queue_video_event(element, "timeupdate");
                    }
                    PlaybackSignal::TimeUpdate => {}
                    PlaybackSignal::Ended => self.queue_video_event(element, "ended"),
                    PlaybackSignal::DecodeFailed => {
                        if self.media_source_registry.attachment(element).is_some() {
                            self.fail_mse_video(element, "AVC decode failed during playback");
                            continue;
                        }
                        self.realm.set_property(
                            element,
                            "paused".to_owned(),
                            JsValue::Boolean(true),
                        );
                        self.queue_video_event(element, "error");
                    }
                }
            }
            // For a bounded multi-turn seek, the decode-completion
            // timeupdate signal precedes seeked; a decoder error cannot
            // report successful completion.
            if seek_finished && !initial_mse_seek && !pipeline.borrow().presentation_failed() {
                self.queue_video_event(element, "seeked");
            }
            if let (Some(node), Some(media_url)) = (bound, resolved_src) {
                let (changed, frame) = pipeline.borrow_mut().take_frame_publication();
                publications.push(FramePublication {
                    node,
                    media_url,
                    frame,
                    changed,
                });
            }
        }
        publications
    }

    /// Whether the `<video>` element at `node` still carries `resolved` as
    /// its current `src`.
    fn video_node_matches(&self, dom: &Dom, node: NodeId, resolved: &url::Url) -> bool {
        if !matches!(
            dom.node(node).map(render_dom::Node::kind),
            Some(NodeKind::Element(element))
                if element.namespace == Namespace::Html && element.local_name == "video"
        ) {
            return false;
        }
        let source = self.dom_video_source(dom, node);
        !source.is_empty()
            && self
                .resolve_fetch_url(&source)
                .is_ok_and(|url| &url == resolved)
    }

    /// DOM `<video>` elements with a non-empty `src` attribute, tree order.
    fn collect_video_src_nodes(dom: &Dom) -> Vec<(NodeId, String)> {
        let mut found = Vec::new();
        let mut pending = vec![dom.document()];
        while let Some(node) = pending.pop() {
            let Some(current) = dom.node(node) else {
                continue;
            };
            if matches!(
                current.kind(),
                NodeKind::Element(element)
                    if element.namespace == Namespace::Html && element.local_name == "video"
            ) && let Ok(Some(source)) = dom.attribute(node, "src")
                && !source.is_empty()
            {
                found.push((node, source.to_owned()));
            }
            pending.extend(current.children().iter().rev().copied());
        }
        found
    }

    /// Reject a pending load: pending `play()` promises get a `TypeError`
    /// and `onerror` runs at the microtask checkpoint.
    fn fail_video_load(&mut self, element: ObjectId, id: u64, message: &str) {
        let applied = self
            .with_video_state_mut(element, |state| {
                if state.load_id != Some(id) {
                    return false;
                }
                state.load_id = None;
                true
            })
            .unwrap_or(false);
        if !applied {
            return;
        }
        self.active_standalone_media.retain(|id| *id != element);
        let pending = self
            .with_video_state_mut(element, |state| {
                std::mem::take(&mut state.pending_play_promises)
            })
            .unwrap_or_default();
        let reason = self.media_rejection(
            DomExceptionName::NotSupported,
            &format!("loading media failed: {message}"),
        );
        for play_promise in pending {
            self.reject_promise(play_promise.record, &reason);
        }
        self.queue_video_event(element, "error");
    }

    /// The element whose queued load carries `id`, if any.
    fn find_video_element_by_load_id(&self, id: u64) -> Option<ObjectId> {
        let element = *self.pending_fetch_targets.get(&id)?;
        // A reset can leave an older transfer in flight for this element.
        self.with_video_state(element, |state| state.load_id == Some(id))?
            .then_some(element)
    }

    /// Resolve the actual registrations at delivery time.
    pub(in crate::runtime) fn queue_video_event(&mut self, receiver: ObjectId, event_type: &str) {
        if let Some(ObjectHost::Node(node)) = self.realm.host(receiver) {
            if self.media_source_registry.attachment(receiver).is_some() {
                if let Some(generation) = self.with_video_state(receiver, |state| state.generation)
                {
                    self.pending_microtasks
                        .push(JsMicrotask::MediaSourceVideoEvent(
                            receiver,
                            generation,
                            event_type.to_owned(),
                        ));
                }
            } else {
                self.pending_microtasks
                    .push(JsMicrotask::MediaElementEvent(node, event_type.to_owned()));
            }
            return;
        }
        self.pending_microtasks
            .push(JsMicrotask::ObjectEvent(receiver, event_type.to_owned()));
    }

    fn with_video_state<T>(
        &self,
        receiver: ObjectId,
        apply: impl FnOnce(&VideoElementState) -> T,
    ) -> Option<T> {
        match self.realm.host_ref(receiver) {
            Some(ObjectHost::VideoElement(state)) => Some(apply(state)),
            Some(ObjectHost::Node(_)) => self.dom_video_states.get(&receiver).map(apply),
            _ => None,
        }
    }

    fn with_video_state_mut<T>(
        &mut self,
        receiver: ObjectId,
        apply: impl FnOnce(&mut VideoElementState) -> T,
    ) -> Option<T> {
        match self.realm.host_mut(receiver) {
            Some(ObjectHost::VideoElement(state)) => Some(apply(state)),
            Some(ObjectHost::Node(_)) => self.dom_video_states.get_mut(&receiver).map(apply),
            _ => None,
        }
    }

    fn number_property(&self, receiver: ObjectId, name: &str) -> f64 {
        match self.realm.get_property(receiver, name) {
            Some(JsValue::Number(number)) => number,
            _ => 0.0,
        }
    }

    fn string_property(&self, receiver: ObjectId, name: &str) -> String {
        match self.realm.get_property(receiver, name) {
            Some(value) => (value.to_js_string()).to_lossy(),
            None => String::new(),
        }
    }

    /// A throw-ready rejection reason for `HTMLMediaElement.play()`.
    ///
    /// HTML §"media load algorithm" rejects a `play()` promise with a
    /// `DOMException`, never with a plain `Error`:
    ///
    /// - no `src`, or a `src` that does not parse, or media data that cannot
    ///   be fetched at all: "reject promise with a `NotSupportedError`
    ///   `DOMException`";
    /// - a `load()` that supersedes an in-flight one: "reject promise with an
    ///   `AbortError` `DOMException`".
    ///
    /// Both used to be ECMAScript `TypeError`s, which is why the engine could
    /// not answer `e instanceof DOMException` for any of them.
    fn media_rejection(&mut self, name: DomExceptionName, message: &str) -> JsValue {
        self.construct_dom_exception(name, message)
            .unwrap_or_else(|_| JsValue::String((format!("{}: {message}", name.as_str())).into()))
    }
}

/// Whether a `codecs=` parameter value names an H.264 codec this build can
/// demux (`avc1...`, `avc3...`, or `h264`).
fn supports_avc(codecs: &str, audio: bool) -> bool {
    let mut avc = false;
    let mut aac = false;
    for codec in codecs.split(',').map(str::trim) {
        if matches!(codec, "avc1" | "avc3" | "h264")
            || codec.starts_with("avc1.")
            || codec.starts_with("avc3.")
        {
            avc = true;
        } else if audio && !aac && codec == "mp4a.40.2" {
            aac = true;
        } else {
            return false;
        }
    }
    avc
}

#[cfg(test)]
thread_local! {
    /// Decoder backends queued by tests and consumed one per settled media
    /// load, so unit tests can exercise controlled playback and error paths
    /// alongside tests of the actual H.264 backend.
    static TEST_VIDEO_DECODERS: RefCell<std::collections::VecDeque<Box<dyn crate::video::VideoDecoder>>> =
        RefCell::new(std::collections::VecDeque::new());
}

/// Queue a decoder backend the next settled media load will use (tests).
#[cfg(test)]
pub(crate) fn push_test_video_decoder(decoder: Box<dyn crate::video::VideoDecoder>) {
    TEST_VIDEO_DECODERS.with(|queue| queue.borrow_mut().push_back(decoder));
}

#[cfg(test)]
fn take_test_video_decoder() -> Option<Box<dyn crate::video::VideoDecoder>> {
    TEST_VIDEO_DECODERS.with(|queue| queue.borrow_mut().pop_front())
}

#[cfg(test)]
mod tests {
    use crate::JsRuntime;
    use crate::JsValue;
    use crate::runtime::types::FetchOutcome;
    use crate::runtime::types::PendingFetch;
    use crate::video::VideoPipeline;
    use crate::video::test_mp4::ColorTestDecoder;
    use crate::video::test_mp4::TestMp4Builder;
    use render_dom::Dom;
    use render_html::parse_document;
    use std::cell::RefCell;
    use std::time::Duration;
    use url::Url;

    /// A runtime on `https://example.test/watch` with microtask and media
    /// settlement helpers, mirroring the runtime test harness.
    struct Harness {
        runtime: JsRuntime,
        dom: Dom,
    }

    impl Harness {
        fn new() -> Self {
            Self::with_html("<!doctype html><p>video</p>")
        }

        fn with_html(html: &str) -> Self {
            let mut parsed = parse_document(html);
            let url = Url::parse("https://example.test/watch").expect("test URL");
            let runtime = JsRuntime::with_url(&parsed.dom, &url);
            let dom = std::mem::take(&mut parsed.dom);
            Self { runtime, dom }
        }

        fn execute(&mut self, source: &str) -> JsValue {
            self.runtime
                .execute(&mut self.dom, source)
                .map(|outcome| outcome.value)
                .expect("script executes")
        }

        fn string(&mut self, source: &str) -> String {
            match self.execute(source) {
                JsValue::String(text) => text.to_lossy(),
                other => panic!("script returned {other:?}, expected a string"),
            }
        }

        /// Evaluate a primitive-valued expression and render it as a string.
        fn scalar(&mut self, source: &str) -> String {
            match self.execute(&format!("String({source})")) {
                JsValue::String(text) => text.to_lossy(),
                other => panic!("script returned {other:?}, expected a string"),
            }
        }

        fn drain_microtasks(&mut self) {
            loop {
                let pending = self.runtime.take_pending_microtasks();
                if pending.is_empty() {
                    return;
                }
                for microtask in pending {
                    self.runtime
                        .invoke_microtask(&mut self.dom, microtask)
                        .expect("microtask executes");
                }
            }
        }

        fn take_video_fetch(&mut self) -> PendingFetch {
            let requests = self.runtime.take_pending_fetch_requests();
            assert_eq!(requests.len(), 1, "exactly one media transfer queued");
            let request = requests.into_iter().next().expect("one request");
            assert_eq!(request.method, "GET");
            assert!(self.runtime.is_pending_video_fetch(request.id));
            request
        }

        fn settle_ok(&mut self, id: u64, body: Vec<u8>) {
            self.runtime.settle_video_fetch(
                &mut self.dom,
                id,
                Ok(FetchOutcome {
                    status: 200,
                    status_text: "OK".to_owned(),
                    headers: Vec::new(),
                    body,
                }),
            );
            self.drain_microtasks();
        }

        fn settle_failed(&mut self, id: u64, message: &str) {
            self.runtime
                .settle_video_fetch(&mut self.dom, id, Err(message.to_owned()));
            self.drain_microtasks();
        }

        /// Advance the presentation clocks to `now` and run the callbacks
        /// the step queued.
        fn advance(&mut self, now: Duration) -> Vec<crate::video::present::FramePublication> {
            let publications = self.runtime.advance_video_playback(&self.dom, now);
            self.drain_microtasks();
            publications
        }

        fn advance_ms(&mut self, millis: u64) -> Vec<crate::video::present::FramePublication> {
            self.advance(Duration::from_millis(millis))
        }

        fn pipeline(&mut self, variable: &str) -> std::rc::Rc<RefCell<VideoPipeline>> {
            match self.execute(variable) {
                JsValue::Object(element) => self
                    .runtime
                    .video_pipeline(element)
                    .expect("media is loaded"),
                other => panic!("video element is {other:?}"),
            }
        }

        /// The `NodeId` of the first DOM `<video>` element.
        fn video_node(&self) -> render_dom::NodeId {
            let dom = &self.dom;
            let mut pending = vec![dom.document()];
            while let Some(node) = pending.pop() {
                if matches!(
                    dom.node(node).map(render_dom::Node::kind),
                    Some(render_dom::NodeKind::Element(element))
                        if element.namespace == render_dom::Namespace::Html
                            && element.local_name == "video"
                ) {
                    return node;
                }
                pending.extend(dom.children(node).unwrap_or_default().iter().rev().copied());
            }
            panic!("test markup has no <video> element");
        }
    }

    #[test]
    fn constructor_exposes_default_playback_properties() {
        let mut harness = Harness::new();
        harness.execute("var v = new Video();");
        assert_eq!(
            harness.string(
                "typeof v + ':' + v.readyState + ':' + v.paused + ':' + \
                 isNaN(v.duration) + ':' + v.videoWidth + ':' + v.videoHeight + ':' + \
                 v.currentTime + ':' + v.src + ':' + (v instanceof Object)"
            ),
            "object:0:true:true:0:0:0::true"
        );
        assert_eq!(
            harness.string("new Video(640, 480).width + 'x' + new Video(640, 480).height"),
            "640x480"
        );
        // Image-style legacy call without `new` also constructs.
        assert_eq!(harness.string("typeof Video()"), "object");
    }

    #[test]
    fn progressive_avc_aac_requires_an_output_backend_and_a_video_codec() {
        let mut h = Harness::new();
        h.execute("var v = document.createElement('video')");
        let query = r#"v.canPlayType('video/mp4; codecs="avc1.42001E, mp4a.40.2"')"#;
        assert_eq!(h.string(query), "");
        h.runtime.set_audio_output(|_| None);
        assert_eq!(h.string(query), "maybe");
        assert_eq!(h.string("v.canPlayType('video/mp4; codecs=mp4a.40.2')"), "");
        assert_eq!(
            h.string("v.canPlayType('video/mp4; codecs=avc1.42001E,mp4a.40.5')"),
            ""
        );
    }

    #[test]
    fn can_play_type_answers_for_demuxable_containers() {
        let mut harness = Harness::new();
        harness.execute("var v = new Video();");
        assert_eq!(harness.string("v.canPlayType('video/mp4')"), "maybe");
        assert_eq!(
            harness.string("v.canPlayType('video/mp4;codecs=')"),
            "maybe"
        );
        assert_eq!(
            harness.string("v.canPlayType('video/mp4;codecs=avc1.64001e')"),
            "maybe"
        );

        assert_eq!(
            harness.string("v.canPlayType('video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\"')"),
            ""
        );
        assert_eq!(harness.string("v.canPlayType('video/mp4; codecs=vp9')"), "");
        assert_eq!(harness.string("v.canPlayType('video/webm')"), "");
        assert_eq!(harness.string("v.canPlayType('')"), "");
    }

    #[test]
    fn play_without_source_rejects_the_promise() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(); var outcome = 'pending'; \
             v.play().then(function () { outcome = 'resolved'; }, \
             function () { outcome = 'rejected'; });",
        );
        assert_eq!(harness.string("outcome"), "pending");
        harness.drain_microtasks();
        assert_eq!(harness.string("outcome"), "rejected");
        assert_eq!(harness.scalar("v.paused"), "true");
    }

    #[test]
    fn play_queues_media_load_and_settlement_publishes_metadata() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(); v.src = 'movie.mp4'; \
             var events = []; var resolved = false; \
             v.onloadedmetadata = function (event) { \
                 events.push(event.type + ':' + (this === v)); }; \
             v.play().then(function () { resolved = true; });",
        );
        assert_eq!(harness.scalar("v.paused"), "false");
        let request = harness.take_video_fetch();
        assert_eq!(request.url, "https://example.test/movie.mp4");
        // Metadata is not published before settlement.
        assert_eq!(harness.scalar("v.readyState"), "0");
        assert_eq!(harness.scalar("isNaN(v.duration)"), "true");

        super::push_test_video_decoder(Box::new(ColorTestDecoder::new(64, 48)));
        harness.settle_ok(request.id, TestMp4Builder::new().build());
        assert_eq!(
            harness.string(
                "v.readyState + ':' + v.duration + ':' + v.videoWidth + ':' + \
                 v.videoHeight + ':' + v.currentTime + ':' + resolved + ':' + \
                 events.join('|')"
            ),
            "2:2:64:48:0:true:loadedmetadata:true"
        );

        // Once media is ready, play() resolves immediately and playback
        // starts (unpauses) without another transfer.
        harness.execute("var again = false;");
        assert_eq!(
            harness
                .string("(v.play().then(function () { again = true; }), v.paused + ':' + again)"),
            "false:false"
        );
        harness.drain_microtasks();
        assert_eq!(harness.scalar("again"), "true");
        assert!(harness.runtime.pending_fetch_queue_empty());

        // The demuxed pipeline is reachable for the future paint phase.
        let element = match harness.execute("v") {
            JsValue::Object(object) => object,
            other => panic!("video element is {other:?}"),
        };
        let pipeline = harness
            .runtime
            .video_pipeline(element)
            .expect("media loaded");
        assert_eq!(pipeline.borrow().track().info.sample_count, 4);
        assert_eq!(pipeline.borrow().track().info.width, 64);
    }

    #[test]
    fn concurrent_play_calls_join_one_transfer() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(); v.src = 'movie.mp4'; \
             var resolved = 0; \
             v.play().then(function () { resolved += 1; }); \
             v.play().then(function () { resolved += 1; });",
        );
        let request = harness.take_video_fetch();
        super::push_test_video_decoder(Box::new(ColorTestDecoder::new(64, 48)));
        harness.settle_ok(request.id, TestMp4Builder::new().build());
        assert_eq!(harness.scalar("resolved"), "2");
    }

    #[test]
    fn undecodable_bytes_reject_and_fire_error() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(); v.src = 'movie.mp4'; \
             var events = []; var reason = ''; \
             v.onerror = function () { events.push('error'); }; \
             v.play().then(function () {}, function (error) { reason = String(error); });",
        );
        let request = harness.take_video_fetch();
        harness.settle_ok(request.id, b"definitely not an mp4".to_vec());
        assert_eq!(
            harness.string("v.readyState + ':' + events.join(',')"),
            "0:error"
        );
        assert!(harness.string("reason").contains("loading media failed"));
        assert_eq!(harness.scalar("isNaN(v.duration)"), "true");
    }

    #[test]
    fn transport_failure_rejects_and_non_2xx_status_fails_too() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(); v.src = 'movie.mp4'; \
             var failures = 0; v.onerror = function () { failures += 1; }; \
             v.play().then(function () {}, function () { failures += 10; });",
        );
        let request = harness.take_video_fetch();
        harness.settle_failed(request.id, "connection reset");
        assert_eq!(harness.scalar("failures"), "11");

        harness.execute("v.play()");
        let request = harness.take_video_fetch();
        // A 404 is a completed transfer but a failed media load.
        harness.runtime.settle_video_fetch(
            &mut harness.dom,
            request.id,
            Ok(FetchOutcome {
                status: 404,
                status_text: "Not Found".to_owned(),
                headers: Vec::new(),
                body: Vec::new(),
            }),
        );
        harness.drain_microtasks();
        assert_eq!(harness.scalar("failures"), "12");
    }

    #[test]
    fn load_resets_state_and_requeues() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(); v.src = 'movie.mp4'; \
             var aborted = false; \
             v.play().then(function () {}, function () { aborted = true; });",
        );
        let first = harness.take_video_fetch();
        harness.execute("v.load()");
        harness.drain_microtasks();
        assert_eq!(harness.scalar("aborted"), "true");
        assert_eq!(harness.scalar("v.readyState"), "0");
        // The aborted transfer settles silently: its element moved on.
        harness.runtime.settle_video_fetch(
            &mut harness.dom,
            first.id,
            Ok(FetchOutcome {
                status: 200,
                status_text: "OK".to_owned(),
                headers: Vec::new(),
                body: TestMp4Builder::new().build(),
            }),
        );
        harness.drain_microtasks();
        assert_eq!(harness.scalar("v.readyState"), "0");
        // load() with a source queued a fresh transfer.
        let second = harness.take_video_fetch();
        super::push_test_video_decoder(Box::new(ColorTestDecoder::new(64, 48)));
        harness.settle_ok(second.id, TestMp4Builder::new().build());
        assert_eq!(harness.string("v.readyState + ':' + v.duration"), "2:2");
    }

    #[test]
    #[ignore = "manual media dispatch benchmark with a large JavaScript heap"]
    fn media_dispatch_with_many_unrelated_objects() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(), a = new Audio('audio.mp4'); \
             v.src = 'movie.mp4'; v.play();",
        );
        let request = harness.take_video_fetch();
        for _ in 0..200_000 {
            harness.runtime.realm.create_ordinary_object();
        }
        let start = std::time::Instant::now();
        for i in 0..64 {
            assert!(harness.runtime.is_pending_video_fetch(request.id));
            assert!(!harness.runtime.is_pending_video_fetch(request.id + i + 1));
            assert!(!harness.runtime.has_playing_video());
            assert!(harness.advance_ms(i * 16).is_empty());
        }
        eprintln!("media dispatch 64 turns: {:?}", start.elapsed());
        std::hint::black_box(harness);
    }

    #[test]
    fn pending_load_locates_a_video_in_a_recycled_slot() {
        let mut harness = Harness::new();
        harness.execute("void 0");
        harness.runtime.collect_garbage();
        let dead = harness.runtime.realm.create_object(None);
        let slot = harness.runtime.realm.objects().live_slot(dead);
        harness.runtime.collect_garbage();
        let JsValue::Object(video) = harness.execute("var v = new Video(); v") else {
            panic!("Video must construct an object");
        };
        assert_ne!(video, dead);
        assert_eq!(harness.runtime.realm.objects().live_slot(video), slot);
        harness.execute("v.src = 'movie.mp4'; v.play();");
        let request = harness.take_video_fetch();
        assert_eq!(
            harness.runtime.find_video_element_by_load_id(request.id),
            Some(video)
        );
        assert_eq!(harness.runtime.active_video_count_except(video), 0);
    }

    #[test]
    fn standalone_load_index_tracks_active_hosts_without_rooting_their_pipelines() {
        let mut harness = Harness::new();
        harness.execute("var a = new Audio('sound.mp4'), v = new Video(); a.load();");
        let first = harness.take_video_fetch();
        assert_eq!(harness.runtime.active_standalone_media.len(), 1);
        harness.execute("a.load();");
        let second = harness.take_video_fetch();
        assert!(!harness.runtime.is_pending_video_fetch(first.id));
        harness.settle_failed(first.id, "stale");
        assert!(harness.runtime.is_pending_video_fetch(second.id));
        assert_eq!(harness.runtime.active_standalone_media.len(), 1);
        harness.settle_failed(second.id, "offline");
        assert!(harness.runtime.active_standalone_media.is_empty());
        harness.execute("v.src = 'movie.mp4'; v.play(); v = null;");
        let next = harness.take_video_fetch();
        harness.runtime.collect_garbage();
        assert_eq!(harness.runtime.active_standalone_media.len(), 1);
        super::push_test_video_decoder(Box::new(ColorTestDecoder::new(64, 48)));
        harness.settle_ok(next.id, TestMp4Builder::new().build());
        assert!(harness.runtime.has_playing_video());
        harness.runtime.collect_garbage();
        assert!(harness.runtime.active_standalone_media.is_empty());
        assert!(!harness.runtime.has_playing_video());
    }

    #[test]
    fn pending_play_promises_survive_garbage_collection() {
        let mut harness = Harness::new();
        harness.execute(
            "(function () { \
                 var v = new Video(); v.src = 'movie.mp4'; \
                 v.onloadedmetadata = function () { window.__loaded = true; }; \
                 v.play().then(function () { window.__resolved = true; }); \
             })();",
        );
        let request = harness.take_video_fetch();
        // The element is now unreachable from script; only the pending
        // transfer (and, through its state, the play promise) roots it.
        harness.runtime.collect_garbage();
        super::push_test_video_decoder(Box::new(ColorTestDecoder::new(64, 48)));
        harness.settle_ok(request.id, TestMp4Builder::new().build());
        assert_eq!(
            harness.string("window.__resolved + ':' + window.__loaded"),
            "true:true"
        );
    }

    #[test]
    fn receiver_mismatch_names_the_entry_point() {
        let mut harness = Harness::new();
        let error = harness
            .runtime
            .execute(
                &mut harness.dom,
                "var fake = {}; fake.play = Video.prototype.play; fake.play();",
            )
            .expect_err("receiver mismatch throws");
        assert!(
            error.to_string().contains("Video method receiver"),
            "unexpected error: {error}"
        );
    }

    /// Drive one loaded, playing element through settlement.
    fn playing_harness(html: &str, script: &str) -> Harness {
        super::push_test_video_decoder(Box::new(ColorTestDecoder::new(64, 48)));
        let mut harness = Harness::with_html(html);
        harness.execute(script);
        let request = harness.take_video_fetch();
        harness.settle_ok(request.id, TestMp4Builder::new().build());
        harness
    }

    #[test]
    fn native_mse_wake_setting_does_not_change_progressive_clock_cadence() {
        let mut harness = playing_harness(
            "<!doctype html><p>video</p>",
            "var v = new Video(); v.src='movie.mp4'; v.play();",
        );
        harness.runtime.set_native_background_mse(true);
        assert!(harness.runtime.has_playing_video());
        assert_eq!(
            harness.runtime.media_wake_interval(),
            Duration::from_millis(33)
        );
    }

    #[test]
    fn playback_clock_advances_current_time_and_frames() {
        let mut harness = playing_harness(
            "<!doctype html><p>video</p>",
            "var v = new Video(); v.src = 'movie.mp4'; \
             var updates = 0; v.ontimeupdate = function () { updates += 1; }; \
             v.play();",
        );
        harness.advance_ms(0);
        assert_eq!(
            harness.scalar("v.paused + ':' + v.ended + ':' + updates"),
            "false:false:1"
        );
        harness.advance_ms(700);
        assert_eq!(harness.scalar("v.currentTime + ':' + updates"), "0.7:2");
        let pipeline = harness.pipeline("v");
        assert_eq!(pipeline.borrow().current_frame_timestamp(), Some(0.5));
        assert_eq!(
            pipeline
                .borrow()
                .current_frame_rgba()
                .expect("frame presented")
                .bytes[0],
            2
        );
    }

    #[test]
    fn pause_and_resume_fire_events_and_freeze_position() {
        let mut harness = playing_harness(
            "<!doctype html><p>video</p>",
            "var v = new Video(); v.src = 'movie.mp4'; \
             var events = ''; v.onplay = function () { events += 'p'; }; \
             v.onpause = function () { events += 'P'; }; v.play();",
        );
        harness.advance_ms(0);
        harness.advance_ms(600);
        assert_eq!(harness.scalar("v.currentTime"), "0.6");
        harness.execute("v.pause()");
        harness.advance_ms(1_200);
        assert_eq!(harness.scalar("v.paused + ':' + v.currentTime"), "true:0.6");
        harness.execute("v.play()");
        harness.advance_ms(1_300);
        assert_eq!(
            harness.scalar("v.paused + ':' + v.currentTime"),
            "false:0.6"
        );
        harness.advance_ms(1_500);
        assert_eq!(harness.scalar("v.currentTime"), "0.8");
        // Settlement started playback (p), the pause fired P, and the
        // explicit resume fired p again.
        assert_eq!(harness.scalar("events"), "pPp");
    }

    #[test]
    fn ended_transitions_once_and_restarts_on_play() {
        let mut harness = playing_harness(
            "<!doctype html><p>video</p>",
            "var v = new Video(); v.src = 'movie.mp4'; \
             var ended = 0; v.onended = function () { ended += 1; }; \
             var updates = 0; v.ontimeupdate = function () { updates += 1; }; \
             v.play();",
        );
        harness.advance_ms(0);
        harness.advance_ms(2_000);
        assert_eq!(
            harness.scalar("v.ended + ':' + v.currentTime + ':' + ended + ':' + updates"),
            "true:2:1:2"
        );
        // The ended state is frozen: further advances change nothing.
        harness.advance_ms(3_000);
        assert_eq!(
            harness.scalar("v.ended + ':' + ended + ':' + updates"),
            "true:1:2"
        );
        // play() restarts from the beginning.
        harness.execute("v.play()");
        harness.advance_ms(2_100);
        harness.advance_ms(2_200);
        assert_eq!(
            harness.scalar("v.ended + ':' + v.currentTime + ':' + ended"),
            "false:0.1:1"
        );
    }

    #[test]
    fn script_current_time_write_seeks_within_decoded_frames() {
        let mut harness = playing_harness(
            "<!doctype html><p>video</p>",
            "var v = new Video(); v.src = 'movie.mp4'; \
             var updates = 0; v.ontimeupdate = function () { updates += 1; }; \
             v.play();",
        );
        harness.advance_ms(0);
        harness.advance_ms(1_000);
        assert_eq!(harness.scalar("v.currentTime"), "1");
        harness.execute("v.currentTime = 0.5");
        harness.advance_ms(1_005);
        assert_eq!(harness.scalar("v.currentTime"), "0.5");
        // The seek fired a prompt timeupdate on top of the clock ticks.
        assert_eq!(harness.scalar("updates"), "3");
        let pipeline = harness.pipeline("v");
        assert_eq!(pipeline.borrow().current_frame_timestamp(), Some(0.5));
        assert_eq!(
            pipeline
                .borrow()
                .current_frame_rgba()
                .expect("frame presented")
                .bytes[0],
            2
        );
        // Playback continues from the seek target.
        harness.advance_ms(1_100);
        assert_eq!(harness.scalar("v.currentTime"), "0.595");
    }

    #[test]
    fn dom_src_binding_publishes_frames_for_paint() {
        let mut harness = playing_harness(
            "<!doctype html><video id=player src='movie.mp4'></video>",
            "var v = new Video(); v.src = 'movie.mp4'; v.play();",
        );
        let node = harness.video_node();
        harness.advance_ms(0);
        let publications = harness.advance_ms(600);
        assert_eq!(publications.len(), 1, "the DOM element binds to the media");
        assert_eq!(publications[0].node, node);
        assert_eq!(
            publications[0].media_url.as_str(),
            "https://example.test/movie.mp4"
        );
        let frame = publications[0]
            .frame
            .as_ref()
            .expect("a frame is presented")
            .rgba();
        assert_eq!((frame.width, frame.height), (64, 48));
        assert_eq!(frame.bytes[0], 2, "the 0.5 s frame is on screen");

        // Losing the src attribute releases the binding and the frame.
        harness
            .dom
            .remove_attribute(node, "src")
            .expect("src is removable");
        assert_eq!(harness.advance_ms(1_200), []);
    }

    #[test]
    fn real_dom_video_play_pause_seek_and_events_use_original_node() {
        let mut harness =
            Harness::with_html("<!doctype html><video id=player src='own-silent.mp4'></video>");
        harness.execute("var v=document.getElementById('player'),loaded=false,played=false;var events=[]; v.addEventListener('loadedmetadata',function(e){loaded=e.target===v;events.push(e.type)}); v.addEventListener('play',function(e){played=e.target===v;events.push(e.type)});var resolved=false;v.play().then(function(){resolved=true})");
        assert_eq!(
            harness.scalar("v.canPlayType('video/mp4;codecs=')"),
            "maybe"
        );
        assert_eq!(
            harness.scalar("v.canPlayType('video/mp4;codecs=avc1.64001e')"),
            "maybe"
        );
        let request = harness.take_video_fetch();
        harness.settle_ok(
            request.id,
            include_bytes!("../../../tests/fixtures/progressive-avc-silent.mp4").to_vec(),
        );
        assert_eq!(
            harness.scalar("resolved + ':' + loaded + ':' + played"),
            "true:true:true"
        );
        assert_eq!(
            harness.scalar("v.videoWidth+':'+v.videoHeight+':'+v.duration"),
            "96:64:2"
        );
        let node = harness.video_node();
        let publications = harness.advance_ms(0);
        assert_eq!(publications[0].node, node);
        assert!(publications[0].frame.is_some());
        harness.advance_ms(800);
        assert_eq!(harness.scalar("v.currentTime"), "0.8");
        harness.execute("v.pause()");
        harness.advance_ms(1500);
        assert_eq!(harness.scalar("v.paused+':'+v.currentTime"), "true:0.8");
        harness.execute("v.currentTime=0.5");
        harness.advance_ms(1510);
        assert_eq!(harness.scalar("v.currentTime"), "0.5");
        assert!(
            (harness
                .pipeline("v")
                .borrow()
                .current_frame_timestamp()
                .unwrap()
                - 0.5)
                .abs()
                < 0.000_01
        );
    }

    #[test]
    fn real_dom_fragmented_mp4_loads_and_presents_frames() {
        let mut harness = Harness::with_html(
            "<!doctype html><video id=player src='own-fragmented-silent.mp4'></video>",
        );
        harness.execute("var v=document.getElementById('player'),loaded=false; v.addEventListener('loadedmetadata',e=>{loaded=e.isTrusted && e.target===v}); var playable=false; v.play().then(()=>{playable=true});");
        let request = harness.take_video_fetch();
        harness.settle_ok(
            request.id,
            include_bytes!("../../../tests/fixtures/fragmented-avc-silent.mp4").to_vec(),
        );
        assert_eq!(
            harness.scalar("playable+':'+loaded+':'+v.duration+':'+v.videoWidth+':'+v.videoHeight"),
            "true:true:4:96:64"
        );
        let node = harness.video_node();
        let first = harness.advance_ms(0);
        assert_eq!(first[0].node, node);
        let first = first[0].frame.as_ref().unwrap().rgba().bytes;
        let later = harness.advance_ms(1200);
        assert_ne!(later[0].frame.as_ref().unwrap().rgba().bytes, first);
        harness.execute("v.pause(); v.currentTime=0.5;");
        harness.advance_ms(1210);
        assert_eq!(harness.scalar("v.currentTime+':'+v.paused"), "0.5:true");
        assert!(
            (harness
                .pipeline("v")
                .borrow()
                .current_frame_timestamp()
                .unwrap()
                - 0.5)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn placeholder_decoder_fires_error_once_and_freezes() {
        let mut harness = Harness::new();
        harness.execute(
            "var v = new Video(); v.src = 'movie.mp4'; \
             var failures = 0; v.onerror = function () { failures += 1; }; \
             v.play();",
        );
        let request = harness.take_video_fetch();
        super::push_test_video_decoder(Box::new(crate::video::PlaceholderDecoder::new()));
        harness.settle_ok(request.id, TestMp4Builder::new().build());
        harness.advance_ms(0);
        assert_eq!(harness.scalar("failures"), "1");
        harness.advance_ms(100);
        assert_eq!(
            harness.scalar("failures + ':' + v.currentTime + ':' + v.ended"),
            "1:0:false"
        );
    }
}
