//! Narrow real MSE binding; independent AAC+AVC is explicit host-opt-in only.
use crate::runtime::JsRuntime;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::runtime::types::JsMicrotask;
use crate::value::ObjectHost;
use crate::video::source_buffer::SourceBufferError;
use crate::video::source_registry::{BufferRole, SourceReadyState, SourceRegistryError};
use crate::{JsError, JsValue, ObjectId, PropertyDescriptor};
use render_dom::Dom;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MseOp {
    IsTypeSupported,
    ReadyState,
    Duration,
    AddSourceBuffer,
    RemoveSourceBuffer,
    EndOfStream,
    AppendBuffer,
    Updating,
    Buffered,
    ListLength,
    RangeLength,
    RangeStart,
    RangeEnd,
    VideoBuffered,
    VideoSeekable,
}

// Explicit experimental native-only AV1 admission. Verify a bounded
// worker exists and accept the actual narrow Main 8-bit 4:2:0, level<=5.1
// codec string. No broad/default VP9/AV1 compatibility claim.
fn native_av1_type(mime: &str, native_background: bool) -> bool {
    if !native_background || !crate::video::av1_ipc::enabled() {
        return false;
    }
    let mut parts = mime.split(';');
    if !parts
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("video/webm")
    {
        return false;
    }
    let Some(parameter) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let Some((name, value)) = parameter.split_once('=') else {
        return false;
    };
    if !name.trim().eq_ignore_ascii_case("codecs") {
        return false;
    }
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(value);
    let code = value.to_ascii_lowercase();
    let mut fields = code.split('.');
    if fields.next() != Some("av01") || fields.next() != Some("0") {
        return false;
    }
    let Some(level_tier) = fields.next() else {
        return false;
    };
    let Some(level) = level_tier.strip_suffix('m') else {
        return false;
    };
    level.len() == 2
        && level.bytes().all(|b| b.is_ascii_digit())
        && level.parse::<u8>().is_ok_and(|level| level <= 13)
        && fields.next() == Some("08")
        && fields.next().is_none()
}

fn paired_aac_type(mime: &str) -> bool {
    let mut parts = mime.split(';');
    if !parts
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("audio/mp4")
    {
        return false;
    }
    let Some(parameter) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let Some((name, value)) = parameter.split_once('=') else {
        return false;
    };
    if !name.trim().eq_ignore_ascii_case("codecs") {
        return false;
    }
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(value);
    value.eq_ignore_ascii_case("mp4a.40.2")
}

fn supported_type(mime: &str, native_background: bool) -> bool {
    if native_av1_type(mime, native_background) {
        return true;
    }
    let mut parts = mime.split(';');
    if !parts
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("video/mp4")
    {
        return false;
    }
    let Some(parameter) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let Some((name, value)) = parameter.split_once('=') else {
        return false;
    };
    if !name.trim().eq_ignore_ascii_case("codecs") {
        return false;
    }
    let value = value.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(value);
    let value = value.to_ascii_lowercase();
    let Some(code) = value.strip_prefix("avc1.") else {
        return value == "avc1";
    };
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(profile) = u8::from_str_radix(&code[..2], 16) else {
        return false;
    };
    let Ok(level) = u8::from_str_radix(&code[4..], 16) else {
        return false;
    };
    // The actual backend validates SPS size, chroma, bit depth and reference
    // count after initialization. Do not advertise unsupported codecs or
    // profiles, multiplexed audio, encrypted or adaptive streams.
    // Native bounded UHD decoding can accept level 5.2 (4K60 streams);
    // synchronous/headless admission retains its existing level 5.1 cap.
    let max_level = if native_background { 52 } else { 51 };
    matches!(profile, 0x42 | 0x4d | 0x64) && (10..=max_level).contains(&level)
}

impl JsRuntime {
    fn mse_registry_error(&mut self, error: SourceRegistryError) -> JsError {
        match error {
            SourceRegistryError::InvalidState => self.dom_exception(
                DomExceptionName::InvalidState,
                "media source is not in the required state",
            ),
            SourceRegistryError::QuotaExceeded => self.dom_exception(
                DomExceptionName::QuotaExceeded,
                "media source registry capacity exceeded",
            ),
            SourceRegistryError::NoEntropy => {
                JsError::resource("could not allocate a distinct media object URL")
            }
            SourceRegistryError::NotSupported => self.dom_exception(
                DomExceptionName::NotSupported,
                "incompatible independent track types",
            ),
        }
    }

    fn mse_append_error(&mut self, error: SourceBufferError) -> JsError {
        match error {
            SourceBufferError::InvalidState => self.dom_exception(
                DomExceptionName::InvalidState,
                "source buffer is updating, removed or ended",
            ),
            SourceBufferError::QuotaExceeded => self.dom_exception(
                DomExceptionName::QuotaExceeded,
                "source buffer retained byte budget exceeded",
            ),
            SourceBufferError::Decode(error) => {
                self.dom_exception(DomExceptionName::InvalidState, error.to_string())
            }
        }
    }

    fn mse_interface_prototype(&self, name: &str) -> Option<ObjectId> {
        let JsValue::Object(ctor) = self.realm.global(name)? else {
            return None;
        };
        let JsValue::Object(prototype) = self.realm.get_property(ctor, "prototype")? else {
            return None;
        };
        Some(prototype)
    }

    pub(in crate::runtime) fn media_source_constructor(
        &mut self,
        constructor: ObjectId,
    ) -> Result<JsValue, JsError> {
        if !self.media_source_registry.has_source_capacity() {
            self.collect_garbage();
        }
        self.ensure_heap_capacity(3)?;
        let prototype = match self.realm.get_property(constructor, "prototype") {
            Some(JsValue::Object(prototype)) => Some(prototype),
            _ => self.mse_interface_prototype("MediaSource"),
        };
        let source = self.realm.create_object(prototype);
        *self
            .realm
            .host_mut(source)
            .ok_or_else(|| JsError::resource("missing media source identity"))? =
            ObjectHost::MediaSource;
        let realm = self.current_realm();
        self.media_source_registry
            .register(source, realm)
            .map_err(|e| self.mse_registry_error(e))?;
        self.media_tasks_active = true;
        for (name, active) in [("sourceBuffers", false), ("activeSourceBuffers", true)] {
            let list = self
                .realm
                .create_object(self.mse_interface_prototype("SourceBufferList"));
            *self
                .realm
                .host_mut(list)
                .ok_or_else(|| JsError::resource("missing buffer list identity"))? =
                ObjectHost::SourceBufferList {
                    owner: source,
                    active,
                };
            self.realm.define_property(
                source,
                name,
                PropertyDescriptor {
                    value: JsValue::Object(list),
                    writable: false,
                    getter: None,
                    setter: None,
                    enumerable: true,
                    configurable: false,
                },
            );
        }
        Ok(JsValue::Object(source))
    }

    pub(in crate::runtime) fn create_media_source_url(
        &mut self,
        source: ObjectId,
    ) -> Result<JsValue, JsError> {
        let realm = self.current_realm();
        let document = self.document_base_url();
        let url = self
            .media_source_registry
            .create_url(source, realm, document.as_ref())
            .map_err(|e| self.mse_registry_error(e))?;
        self.media_source_observed_revision = None;
        Ok(JsValue::String(url.into()))
    }

    pub(in crate::runtime) fn revoke_media_source_url(&mut self, url: &str) {
        self.media_source_registry
            .revoke_url(self.current_realm(), url);
    }

    pub(in crate::runtime) fn queue_mse_event(&mut self, target: ObjectId, name: &str) {
        self.pending_microtasks
            .push(JsMicrotask::MediaSourceEvent(target, name.to_owned()));
    }

    pub(in crate::runtime) fn dispatch_mse_event(
        &mut self,
        dom: &mut Dom,
        target: ObjectId,
        event_type: &str,
    ) -> Result<(), JsError> {
        if !matches!(
            self.realm.host_ref(target),
            Some(
                ObjectHost::MediaSource
                    | ObjectHost::SourceBuffer
                    | ObjectHost::SourceBufferList { .. }
            )
        ) {
            return Ok(());
        }
        let realm = self.realm.object_realm(target);
        if self.current_realm() != realm {
            return self.with_realm(realm, |runtime| {
                runtime.dispatch_mse_event(dom, target, event_type)
            });
        }
        self.fire_object_event(dom, target, event_type)
    }

    /// Update the same live list objects from exact registry membership.
    /// Reindex surviving entries without spuriously adding/removing them.
    pub(in crate::runtime) fn sync_mse_lists(&mut self, source: ObjectId) {
        for (name, active) in [("activeSourceBuffers", true), ("sourceBuffers", false)] {
            let Some(JsValue::Object(list)) = self.realm.get_property(source, name) else {
                continue;
            };
            let previous = (0..2)
                .filter_map(
                    |index| match self.realm.get_property(list, &index.to_string()) {
                        Some(JsValue::Object(id)) => Some(id),
                        _ => None,
                    },
                )
                .collect::<Vec<_>>();
            let next = self.media_source_registry.buffer_ids(source, active);
            for (index, item) in next.iter().copied().enumerate() {
                let key = index.to_string();
                if self.realm.get_property(list, &key) != Some(JsValue::Object(item)) {
                    self.realm.define_property(
                        list,
                        key.as_str(),
                        PropertyDescriptor {
                            value: JsValue::Object(item),
                            writable: false,
                            getter: None,
                            setter: None,
                            enumerable: true,
                            configurable: true,
                        },
                    );
                }
            }
            for index in next.len()..2 {
                let key = index.to_string();
                if self.realm.get_property(list, &key).is_some() {
                    self.realm.delete_property(list, &key);
                }
            }
            for item in &previous {
                if !next.contains(item) {
                    self.queue_mse_event(list, "removesourcebuffer");
                }
            }
            for item in &next {
                if !previous.contains(item) {
                    self.queue_mse_event(list, "addsourcebuffer");
                }
            }
        }
    }

    fn paired_mse_available(&self) -> bool {
        self.experimental_paired_mse && self.audio_output.is_some()
    }

    fn add_mse_source_buffer(
        &mut self,
        receiver: ObjectId,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if !matches!(self.realm.host_ref(receiver), Some(ObjectHost::MediaSource)) {
            return Err(JsError::type_error("incompatible MediaSource receiver"));
        }
        let Some(mime) = args.first() else {
            return Err(JsError::type_error("addSourceBuffer requires a type"));
        };
        let mime = mime.to_js_string().to_lossy();
        if mime.trim().is_empty() {
            return Err(JsError::type_error("empty SourceBuffer type"));
        }
        let av1 = native_av1_type(&mime, self.native_background_mse);
        let audio = self.paired_mse_available() && paired_aac_type(&mime);
        if !audio && !av1 && !supported_type(&mime, self.native_background_mse) {
            return Err(self.dom_exception(
                DomExceptionName::NotSupported,
                "only an available bounded single video codec is supported",
            ));
        }
        self.ensure_heap_capacity(1)?;
        let buffer = self
            .realm
            .create_object(self.mse_interface_prototype("SourceBuffer"));
        *self
            .realm
            .host_mut(buffer)
            .ok_or_else(|| JsError::resource("missing source buffer identity"))? =
            ObjectHost::SourceBuffer;
        if audio {
            self.media_source_registry
                .add_audio_buffer(receiver, buffer)
                .map_err(|e| self.mse_registry_error(e))?;
            let factory = self
                .audio_output
                .ok_or_else(|| JsError::resource("missing experimental host audio output"))?;
            if let Err(error) = self.media_source_registry.attach_audio(receiver, factory) {
                self.media_source_registry.remove_buffer(receiver, buffer);
                return Err(self.dom_exception(DomExceptionName::NotSupported, error.to_string()));
            }
        } else {
            self.media_source_registry
                .add_buffer_with_native(receiver, buffer, self.native_background_mse, av1)
                .map_err(|e| self.mse_registry_error(e))?;
        }
        self.sync_mse_lists(receiver);
        Ok(JsValue::Object(buffer))
    }

    fn remove_mse_source_buffer(
        &mut self,
        receiver: ObjectId,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if !matches!(self.realm.host_ref(receiver), Some(ObjectHost::MediaSource)) {
            return Err(JsError::type_error("incompatible MediaSource receiver"));
        }
        let Some(JsValue::Object(buffer)) = args.first() else {
            return Err(JsError::type_error(
                "removeSourceBuffer requires a SourceBuffer",
            ));
        };
        if !matches!(self.realm.host_ref(*buffer), Some(ObjectHost::SourceBuffer)) {
            return Err(JsError::type_error(
                "removeSourceBuffer requires a SourceBuffer",
            ));
        }
        let Some((role, updating, initialized)) = self
            .media_source_registry
            .remove_owned_buffer(receiver, *buffer)
        else {
            return Err(self.dom_exception(
                DomExceptionName::NotFound,
                "source buffer is not owned by this media source",
            ));
        };
        if updating {
            self.queue_mse_event(*buffer, "abort");
            self.queue_mse_event(*buffer, "updateend");
        }
        if role == BufferRole::Video
            && initialized
            && let Some(media) = self.media_source_registry.media(receiver)
        {
            self.remove_mse_video_pipeline(media);
        }
        self.sync_mse_lists(receiver);
        Ok(JsValue::Undefined)
    }

    fn queue_mse_append(
        &mut self,
        receiver: ObjectId,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if !matches!(
            self.realm.host_ref(receiver),
            Some(ObjectHost::SourceBuffer)
        ) {
            return Err(JsError::type_error("incompatible SourceBuffer receiver"));
        }
        let Some(JsValue::Object(data)) = args.first() else {
            return Err(JsError::type_error("appendBuffer requires a BufferSource"));
        };
        let (buffer, unit, start, length) = match self.realm.host(*data) {
            Some(ObjectHost::ArrayBufferHost(buffer)) => (buffer, 1, 0, None),
            Some(ObjectHost::TypedArray {
                buffer,
                kind,
                start,
                length,
            }) => (buffer, kind.element_size(), start, length),
            Some(ObjectHost::DataView {
                buffer,
                byte_offset,
                byte_length,
            }) => (buffer, 1, byte_offset, byte_length),
            _ => return Err(JsError::type_error("appendBuffer requires a BufferSource")),
        };
        if buffer.is_shared() {
            return Err(JsError::type_error(
                "shared buffer is not an MSE BufferSource",
            ));
        }
        let count = buffer
            .view_length(unit, start, length)
            .ok_or_else(|| JsError::type_error("detached or out-of-bounds append buffer"))?;
        let bytes = count
            .checked_mul(unit)
            .ok_or_else(|| JsError::resource("append byte length overflow"))?;
        self.media_source_registry
            .check_append(receiver, bytes)
            .map_err(|e| self.mse_append_error(e))?;
        // Check capacity before copying. Later script mutation must not
        // change the pending immutable append snapshot.
        let snapshot = buffer.view_bytes(unit, start, length)?;
        let result = self.media_source_registry.queue_append(receiver, snapshot);
        result.map_err(|e| self.mse_append_error(e))?;
        self.queue_mse_event(receiver, "updatestart");
        self.pending_microtasks
            .push(JsMicrotask::MediaSourceAppend(receiver));
        Ok(JsValue::Undefined)
    }

    pub(in crate::runtime) fn complete_mse_append(
        &mut self,
        dom: &Dom,
        receiver: ObjectId,
    ) -> Result<(), JsError> {
        let Some(source) = self.media_source_registry.owner(receiver) else {
            return Ok(());
        };
        let Some(media) = self.media_source_registry.media(source) else {
            return Ok(());
        };
        // Script may have switched src or disconnected the node since the
        // queued updatestart. Never append/publish to a stale attachment.
        if !self.mse_attachment_is_current(dom, media) {
            self.video_reset(media)?;
            return Ok(());
        }
        if !self.media_source_registry.buffer_updating(receiver) {
            return Ok(());
        }
        let result = self.media_source_registry.complete_append(receiver);
        match result {
            Ok((role, outcome)) => {
                if self.media_source_registry.has_audio(source) {
                    let attached = self
                        .audio_output
                        .ok_or_else(|| JsError::resource("missing experimental host audio output"))
                        .and_then(|factory| {
                            self.media_source_registry
                                .attach_audio(source, factory)
                                .map_err(|e| JsError::resource(e.to_string()))
                        });
                    if let Err(error) = attached {
                        self.queue_mse_event(receiver, "error");
                        self.queue_mse_event(receiver, "updateend");
                        self.fail_mse_video(media, &format!("{error:?}"));
                        return Ok(());
                    }
                }
                if role == BufferRole::Video
                    && let Some(pipeline) = self.media_source_registry.video_pipeline(source)
                {
                    self.mse_sync_video_after_append(
                        dom,
                        media,
                        &pipeline,
                        outcome.initialized_now,
                        outcome.committed_samples,
                    );
                }
                self.sync_mse_lists(source);
                self.queue_mse_event(receiver, "update");
                self.queue_mse_event(receiver, "updateend");
            }
            Err(error) => {
                self.queue_mse_event(receiver, "error");
                self.queue_mse_event(receiver, "updateend");
                self.fail_mse_video(media, &format!("{error:?}"));
            }
        }
        Ok(())
    }

    fn end_mse_stream(&mut self, receiver: ObjectId, args: &[JsValue]) -> Result<JsValue, JsError> {
        if self.media_source_registry.source_state(receiver) != Some(SourceReadyState::Open) {
            return Err(
                self.dom_exception(DomExceptionName::InvalidState, "media source is not open")
            );
        }
        if args
            .first()
            .is_some_and(|value| !matches!(value, JsValue::Undefined))
        {
            return Err(self.dom_exception(
                DomExceptionName::NotSupported,
                "explicit network/decode EOS is not implemented",
            ));
        }
        self.media_source_registry
            .finish_all(receiver)
            .map_err(|e| self.mse_append_error(e))?;
        if let Some(media) = self.media_source_registry.media(receiver)
            && let Some(pipeline) = self.media_source_registry.video_pipeline(receiver)
        {
            let duration = pipeline
                .borrow()
                .track()
                .info
                .duration_seconds
                .unwrap_or(f64::NAN);
            self.realm
                .set_property(media, "duration".to_owned(), JsValue::Number(duration));
            self.queue_video_event(media, "durationchange");
        }
        self.queue_mse_event(receiver, "sourceended");
        Ok(JsValue::Undefined)
    }

    fn mse_time_ranges(&mut self, range: Option<(f64, f64)>) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let ranges = self
            .realm
            .create_object(self.mse_interface_prototype("TimeRanges"));
        *self
            .realm
            .host_mut(ranges)
            .ok_or_else(|| JsError::resource("missing time ranges identity"))? =
            ObjectHost::MediaTimeRanges(range);
        Ok(JsValue::Object(ranges))
    }

    pub(in crate::runtime) fn dispatch_mse_native(
        &mut self,
        dom: &mut Dom,
        operation: MseOp,
        receiver: ObjectId,
        args: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match operation {
            MseOp::IsTypeSupported => Ok(JsValue::Boolean(args.first().is_some_and(|v| {
                let mime = v.to_js_string().to_lossy();
                supported_type(&mime, self.native_background_mse)
                    || (self.paired_mse_available() && paired_aac_type(&mime))
            }))),
            MseOp::ReadyState => {
                let state = self
                    .media_source_registry
                    .source_state(receiver)
                    .ok_or_else(|| JsError::type_error("incompatible MediaSource receiver"))?;
                Ok(JsValue::String(
                    match state {
                        SourceReadyState::Closed => "closed",
                        SourceReadyState::Open => "open",
                        SourceReadyState::Ended => "ended",
                    }
                    .into(),
                ))
            }
            MseOp::Duration => {
                if !matches!(self.realm.host_ref(receiver), Some(ObjectHost::MediaSource)) {
                    return Err(JsError::type_error("incompatible MediaSource receiver"));
                }
                let duration = self
                    .media_source_registry
                    .duration(receiver)
                    .unwrap_or(f64::NAN);
                Ok(JsValue::Number(duration))
            }
            MseOp::AddSourceBuffer => self.add_mse_source_buffer(receiver, args),
            MseOp::RemoveSourceBuffer => self.remove_mse_source_buffer(receiver, args),
            MseOp::EndOfStream => self.end_mse_stream(receiver, args),
            MseOp::AppendBuffer => self.queue_mse_append(receiver, args),
            MseOp::Updating => {
                if !matches!(
                    self.realm.host_ref(receiver),
                    Some(ObjectHost::SourceBuffer)
                ) {
                    return Err(JsError::type_error("incompatible SourceBuffer receiver"));
                }
                Ok(JsValue::Boolean(
                    self.media_source_registry.buffer_updating(receiver),
                ))
            }
            MseOp::Buffered => {
                if !matches!(
                    self.realm.host_ref(receiver),
                    Some(ObjectHost::SourceBuffer)
                ) {
                    return Err(JsError::type_error("incompatible SourceBuffer receiver"));
                }
                if self.media_source_registry.owner(receiver).is_none() {
                    return Err(self.dom_exception(
                        DomExceptionName::InvalidState,
                        "source buffer was removed",
                    ));
                }
                let range = self.media_source_registry.buffer_range(receiver);
                self.mse_time_ranges(range)
            }
            MseOp::ListLength => {
                let Some(ObjectHost::SourceBufferList { owner, active }) =
                    self.realm.host(receiver)
                else {
                    return Err(JsError::type_error(
                        "incompatible SourceBufferList receiver",
                    ));
                };
                let length = self.media_source_registry.buffer_ids(owner, active).len();
                Ok(JsValue::Number(length as f64))
            }
            MseOp::RangeLength | MseOp::RangeStart | MseOp::RangeEnd => {
                let Some(ObjectHost::MediaTimeRanges(range)) = self.realm.host(receiver) else {
                    return Err(JsError::type_error("incompatible TimeRanges receiver"));
                };
                if operation == MseOp::RangeLength {
                    return Ok(JsValue::Number(if range.is_some() { 1.0 } else { 0.0 }));
                }
                let Some(arg) = args.first() else {
                    return Err(JsError::type_error("TimeRanges index required"));
                };
                let index = crate::runtime::convert::to_uint32(&JsValue::Number(
                    self.to_number_value(dom, arg)?,
                ))?;
                let Some((start, end)) = range.filter(|_| index == 0) else {
                    return Err(self.dom_exception(
                        DomExceptionName::IndexSize,
                        "TimeRanges index outside range",
                    ));
                };
                Ok(JsValue::Number(if operation == MseOp::RangeStart {
                    start
                } else {
                    end
                }))
            }
            MseOp::VideoBuffered | MseOp::VideoSeekable => {
                let range = if let Some((source, _)) =
                    self.media_source_registry.attachment(receiver)
                    && self.media_source_registry.has_audio(source)
                {
                    self.media_source_registry.common_buffered_range(source)
                } else {
                    self.video_pipeline(receiver).and_then(|pipeline| {
                        let p = pipeline.borrow();
                        if operation == MseOp::VideoSeekable {
                            p.seekable_range()
                        } else {
                            p.buffered_range()
                        }
                    })
                };
                self.mse_time_ranges(range)
            }
        }
    }
}
