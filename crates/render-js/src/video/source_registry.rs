//! Bounded document-scoped identities for actual fragmented video, with one opt-in independent AAC role.
//! Revoking an object URL removes its lookup, but does not detach the media.
//! Detaching invalidates the old buffer and drops its real bytes and decoder.

use super::audio_output::paired_track_range;
use super::source_buffer::{AppendOutcome, AvcSourceBuffer, SourceBufferError};
use super::{AacSourceBuffer, AudioOutputFactory, VideoError, VideoPipeline};
use crate::{ObjectId, RealmId};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::rc::Rc;
use url::Url;

const MAX_SOURCES: usize = 8;
const MAX_URLS: usize = 32;
const MAX_ATTACHED: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceReadyState {
    Closed,
    Open,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceRegistryError {
    InvalidState,
    QuotaExceeded,
    NoEntropy,
    NotSupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BufferRole {
    Video,
    Audio,
}

struct Attachment {
    media: ObjectId,
    url: String,
}

struct Source {
    realm: RealmId,
    attached: Option<Attachment>,
    buffer: Option<(ObjectId, AvcSourceBuffer)>,
    audio: Option<(ObjectId, AacSourceBuffer)>,
    order: Vec<ObjectId>,
    video_av1: bool,
    // Removal does not detach the MediaSource or reset the timeline. Preserve
    // the last duration and terminal state even when there is no buffer.
    removed_duration: f64,
    removed_ended: bool,
    paired_eos_duration: Option<f64>,
}

impl Source {
    fn state(&self) -> SourceReadyState {
        if self.attached.is_none() {
            SourceReadyState::Closed
        } else if self.removed_ended
            || self
                .buffer
                .as_ref()
                .is_some_and(|(_, stream)| stream.ended() || stream.failed())
            || self
                .audio
                .as_ref()
                .is_some_and(|(_, stream)| stream.ended() || stream.failed())
        {
            SourceReadyState::Ended
        } else {
            SourceReadyState::Open
        }
    }
}

/// External URL/attachment roots and hidden source/buffer relationships are
/// exposed for the runtime collector. Unattached sources are not permanent roots.
#[derive(Default)]
pub struct MediaSourceRegistry {
    sources: BTreeMap<ObjectId, Source>,
    urls: BTreeMap<String, ObjectId>,
    attached: BTreeMap<ObjectId, ObjectId>,
    buffers: BTreeMap<ObjectId, ObjectId>,
}

impl std::fmt::Debug for MediaSourceRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaSourceRegistry")
            .field("sources", &self.sources.len())
            .field("urls", &self.urls.len())
            .field("attached", &self.attached.len())
            .field("buffers", &self.buffers.len())
            .finish()
    }
}

impl MediaSourceRegistry {
    #[must_use]
    pub fn has_source_capacity(&self) -> bool {
        self.sources.len() < MAX_SOURCES
    }

    /// Create a source identity, initially closed.
    ///
    /// # Errors
    /// Duplicate identity or source budget.
    pub fn register(
        &mut self,
        source: ObjectId,
        realm: RealmId,
    ) -> Result<(), SourceRegistryError> {
        if self.sources.contains_key(&source) {
            return Err(SourceRegistryError::InvalidState);
        }
        if self.sources.len() >= MAX_SOURCES {
            return Err(SourceRegistryError::QuotaExceeded);
        }
        self.sources.insert(
            source,
            Source {
                realm,
                attached: None,
                buffer: None,
                audio: None,
                order: Vec::new(),
                video_av1: false,
                removed_duration: f64::NAN,
                removed_ended: false,
                paired_eos_duration: None,
            },
        );
        Ok(())
    }

    /// Allocate an unpredictable URL with the document's serialized origin.
    ///
    /// # Errors
    /// Wrong/dead source identity, quota or unavailable system entropy.
    pub fn create_url(
        &mut self,
        source: ObjectId,
        realm: RealmId,
        document_url: Option<&Url>,
    ) -> Result<String, SourceRegistryError> {
        if self
            .sources
            .get(&source)
            .is_none_or(|entry| entry.realm != realm)
        {
            return Err(SourceRegistryError::InvalidState);
        }
        if self.urls.len() >= MAX_URLS {
            return Err(SourceRegistryError::QuotaExceeded);
        }
        let origin = document_url.map_or_else(
            || "null".to_owned(),
            |url| url.origin().ascii_serialization(),
        );
        let mut entropy = [0_u8; 16];
        getrandom::fill(&mut entropy).map_err(|_| SourceRegistryError::NoEntropy)?;
        entropy[6] = (entropy[6] & 0x0f) | 0x40;
        entropy[8] = (entropy[8] & 0x3f) | 0x80;
        let mut url = format!("blob:{origin}/");
        for (index, byte) in entropy.into_iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                url.push('-');
            }
            // String's fmt::Write cannot fail; propagate an error instead
            // of panicking in this public API.
            write!(url, "{byte:02x}").map_err(|_| SourceRegistryError::NoEntropy)?;
        }
        if self.urls.contains_key(&url) {
            return Err(SourceRegistryError::NoEntropy);
        }
        self.urls.insert(url.clone(), source);
        Ok(url)
    }

    #[must_use]
    pub fn resolve_url(&self, realm: RealmId, url: &str) -> Option<ObjectId> {
        let source = *self.urls.get(url)?;
        (self.sources.get(&source)?.realm == realm).then_some(source)
    }

    /// Revocation does not affect a source already attached to a media element.
    pub fn revoke_url(&mut self, realm: RealmId, url: &str) {
        if self.resolve_url(realm, url).is_some() {
            self.urls.remove(url);
        }
    }

    /// Attach via a live URL in the same realm, transitioning closed to open.
    ///
    /// # Errors
    /// Unknown URL, attached source/element or quota.
    pub fn attach(
        &mut self,
        realm: RealmId,
        url: &str,
        media: ObjectId,
    ) -> Result<ObjectId, SourceRegistryError> {
        let source = self
            .resolve_url(realm, url)
            .ok_or(SourceRegistryError::InvalidState)?;
        if self.attached.contains_key(&media)
            || self
                .sources
                .get(&source)
                .is_some_and(|source| source.attached.is_some())
        {
            return Err(SourceRegistryError::InvalidState);
        }
        if self.attached.len() >= MAX_ATTACHED {
            return Err(SourceRegistryError::QuotaExceeded);
        }
        let entry = self
            .sources
            .get_mut(&source)
            .ok_or(SourceRegistryError::InvalidState)?;
        entry.attached = Some(Attachment {
            media,
            url: url.to_owned(),
        });
        self.attached.insert(media, source);
        Ok(source)
    }

    /// The already attached source and exact URL, even after revocation.
    #[must_use]
    pub fn attachment(&self, media: ObjectId) -> Option<(ObjectId, &str)> {
        let source = *self.attached.get(&media)?;
        let attachment = self.sources.get(&source)?.attached.as_ref()?;
        Some((source, &attachment.url))
    }

    #[must_use]
    pub fn media(&self, source: ObjectId) -> Option<ObjectId> {
        Some(self.sources.get(&source)?.attached.as_ref()?.media)
    }

    #[must_use]
    pub fn source_state(&self, source: ObjectId) -> Option<SourceReadyState> {
        Some(self.sources.get(&source)?.state())
    }

    #[must_use]
    pub fn source_realm(&self, source: ObjectId) -> Option<RealmId> {
        Some(self.sources.get(&source)?.realm)
    }

    /// Create the actual AVC stream for an attached/open source.
    ///
    /// # Errors
    /// Wrong source state, duplicate buffer identity or single-buffer limit.
    pub fn add_buffer(
        &mut self,
        source: ObjectId,
        buffer: ObjectId,
    ) -> Result<(), SourceRegistryError> {
        self.add_buffer_with_native(source, buffer, false, false)
    }

    pub(crate) fn add_buffer_with_native(
        &mut self,
        source: ObjectId,
        buffer: ObjectId,
        native_background: bool,
        av1: bool,
    ) -> Result<(), SourceRegistryError> {
        let entry = self
            .sources
            .get_mut(&source)
            .ok_or(SourceRegistryError::InvalidState)?;
        if entry.state() != SourceReadyState::Open {
            return Err(SourceRegistryError::InvalidState);
        }
        if entry.buffer.is_some() || self.buffers.contains_key(&buffer) {
            return Err(SourceRegistryError::QuotaExceeded);
        }
        if av1 && !native_background {
            return Err(SourceRegistryError::InvalidState);
        }
        if av1 && entry.audio.is_some() {
            return Err(SourceRegistryError::NotSupported);
        }
        entry.video_av1 = av1;
        entry.buffer = Some((
            buffer,
            if av1 {
                AvcSourceBuffer::with_native_av1()
            } else {
                AvcSourceBuffer::with_native_background(native_background)
            },
        ));
        entry.order.push(buffer);
        self.buffers.insert(buffer, source);
        Ok(())
    }

    pub(crate) fn add_audio_buffer(
        &mut self,
        source: ObjectId,
        buffer: ObjectId,
    ) -> Result<(), SourceRegistryError> {
        let entry = self
            .sources
            .get_mut(&source)
            .ok_or(SourceRegistryError::InvalidState)?;
        if entry.state() != SourceReadyState::Open {
            return Err(SourceRegistryError::InvalidState);
        }
        if entry.audio.is_some() || self.buffers.contains_key(&buffer) {
            return Err(SourceRegistryError::QuotaExceeded);
        }
        if entry.video_av1 {
            return Err(SourceRegistryError::NotSupported);
        }
        entry.audio = Some((buffer, AacSourceBuffer::new()));
        entry.order.push(buffer);
        self.buffers.insert(buffer, source);
        Ok(())
    }

    #[must_use]
    pub fn buffer(&self, source: ObjectId) -> Option<ObjectId> {
        Some(self.sources.get(&source)?.buffer.as_ref()?.0)
    }

    #[must_use]
    pub fn owner(&self, buffer: ObjectId) -> Option<ObjectId> {
        self.buffers.get(&buffer).copied()
    }

    #[must_use]
    pub fn stream(&self, buffer: ObjectId) -> Option<&AvcSourceBuffer> {
        let source = self.owner(buffer)?;
        let (id, stream) = self.sources.get(&source)?.buffer.as_ref()?;
        (*id == buffer).then_some(stream)
    }

    #[must_use]
    pub fn stream_mut(&mut self, buffer: ObjectId) -> Option<&mut AvcSourceBuffer> {
        let source = self.owner(buffer)?;
        let (id, stream) = self.sources.get_mut(&source)?.buffer.as_mut()?;
        (*id == buffer).then_some(stream)
    }

    fn audio_stream(&self, buffer: ObjectId) -> Option<&AacSourceBuffer> {
        let (id, stream) = self.sources.get(&self.owner(buffer)?)?.audio.as_ref()?;
        (*id == buffer).then_some(stream)
    }

    fn audio_stream_mut(&mut self, buffer: ObjectId) -> Option<&mut AacSourceBuffer> {
        let source = self.owner(buffer)?;
        let (id, stream) = self.sources.get_mut(&source)?.audio.as_mut()?;
        (*id == buffer).then_some(stream)
    }

    pub(crate) fn has_audio(&self, source: ObjectId) -> bool {
        self.sources.get(&source).is_some_and(|s| s.audio.is_some())
    }

    pub(crate) fn buffer_ids(&self, source: ObjectId, active: bool) -> Vec<ObjectId> {
        self.sources.get(&source).map_or_else(Vec::new, |s| {
            s.order
                .iter()
                .copied()
                .filter(|id| {
                    !active
                        || self
                            .stream(*id)
                            .and_then(AvcSourceBuffer::pipeline)
                            .is_some()
                        || self
                            .audio_stream(*id)
                            .is_some_and(AacSourceBuffer::initialized)
                })
                .collect()
        })
    }

    pub(crate) fn buffer_updating(&self, buffer: ObjectId) -> bool {
        self.stream(buffer).is_some_and(AvcSourceBuffer::updating)
            || self
                .audio_stream(buffer)
                .is_some_and(AacSourceBuffer::updating)
    }

    pub(crate) fn buffer_range(&self, buffer: ObjectId) -> Option<(f64, f64)> {
        self.stream(buffer)
            .and_then(AvcSourceBuffer::buffered_range)
            .or_else(|| {
                self.audio_stream(buffer)
                    .and_then(AacSourceBuffer::buffered_range)
            })
    }

    pub(crate) fn check_append(
        &self,
        buffer: ObjectId,
        len: usize,
    ) -> Result<(), SourceBufferError> {
        let Some(source) = self.owner(buffer) else {
            return Err(SourceBufferError::InvalidState);
        };
        if self.source_state(source) != Some(SourceReadyState::Open) {
            return Err(SourceBufferError::InvalidState);
        }
        if let Some(stream) = self.stream(buffer) {
            stream.check_append(len)
        } else {
            self.audio_stream(buffer)
                .ok_or(SourceBufferError::InvalidState)?
                .check_append(len)
        }
    }

    pub(crate) fn queue_append(
        &mut self,
        buffer: ObjectId,
        bytes: Vec<u8>,
    ) -> Result<(), SourceBufferError> {
        self.check_append(buffer, bytes.len())?;
        if let Some(stream) = self.stream_mut(buffer) {
            stream.queue_append(bytes)
        } else {
            self.audio_stream_mut(buffer)
                .ok_or(SourceBufferError::InvalidState)?
                .queue_append(bytes)
        }
    }

    pub(crate) fn complete_append(
        &mut self,
        buffer: ObjectId,
    ) -> Result<(BufferRole, AppendOutcome), SourceBufferError> {
        let Some(source) = self.owner(buffer) else {
            return Err(SourceBufferError::InvalidState);
        };
        if self.source_state(source) != Some(SourceReadyState::Open) {
            return Err(SourceBufferError::InvalidState);
        }
        if let Some(stream) = self.stream_mut(buffer) {
            stream.complete_append().map(|out| (BufferRole::Video, out))
        } else {
            self.audio_stream_mut(buffer)
                .ok_or(SourceBufferError::InvalidState)?
                .complete_append()
                .map(|out| (BufferRole::Audio, out))
        }
    }

    pub(crate) fn video_pipeline(&self, source: ObjectId) -> Option<Rc<RefCell<VideoPipeline>>> {
        self.stream(self.buffer(source)?)
            .and_then(AvcSourceBuffer::pipeline)
    }

    // Audio-first and video-first both use the same exact AAC identity and
    // the existing actual AVC pipeline. Never allocate a second decoder.
    pub(crate) fn attach_audio(
        &mut self,
        source: ObjectId,
        factory: AudioOutputFactory,
    ) -> Result<(), VideoError> {
        let Some(pipeline) = self.video_pipeline(source) else {
            return Ok(());
        };
        if let Some((_, audio)) = self.sources.get_mut(&source).and_then(|s| s.audio.as_mut())
            && !audio.attached()
        {
            audio.attach(&mut pipeline.borrow_mut(), factory)?;
        }
        Ok(())
    }

    pub(crate) fn common_buffered_range(&self, source: ObjectId) -> Option<(f64, f64)> {
        let entry = self.sources.get(&source)?;
        let (_, video) = entry.buffer.as_ref()?;
        let video_range = video.buffered_range()?;
        if let Some((_, audio)) = &entry.audio {
            paired_track_range(
                video_range,
                audio.buffered_range()?,
                video.ended() && audio.ended() && !video.failed() && !audio.failed(),
            )
        } else {
            Some(video_range)
        }
    }

    pub(crate) fn finish_all(&mut self, source: ObjectId) -> Result<(), SourceBufferError> {
        let entry = self
            .sources
            .get_mut(&source)
            .ok_or(SourceBufferError::InvalidState)?;
        if entry.state() != SourceReadyState::Open {
            return Err(SourceBufferError::InvalidState);
        }
        let (_, video) = entry
            .buffer
            .as_mut()
            .ok_or(SourceBufferError::InvalidState)?;
        if let Some((_, audio)) = &mut entry.audio {
            // Both independently coded tracks must finish cleanly. Their
            // actual ranges stay unchanged; the media element's terminal
            // duration is the highest coded endpoint.
            let v = video
                .buffered_range()
                .ok_or(SourceBufferError::InvalidState)?;
            let a = audio
                .buffered_range()
                .ok_or(SourceBufferError::InvalidState)?;
            let (_, end) = paired_track_range(v, a, true).ok_or(SourceBufferError::InvalidState)?;
            if !video.can_finish_avc() || !audio.can_finish() {
                return Err(SourceBufferError::InvalidState);
            }
            let pipeline = video.pipeline().ok_or(SourceBufferError::InvalidState)?;
            video.finish()?;
            audio.finish()?;
            pipeline.borrow_mut().set_paired_terminal_duration(end);
            entry.paired_eos_duration = Some(end);
            Ok(())
        } else {
            video.finish()
        }
    }

    // On any actual decoding/append failure stop all pending work of this
    // exact source. Return the other outstanding receives for error events.
    pub(crate) fn fail_all(&mut self, source: ObjectId) -> (bool, Vec<ObjectId>) {
        let mut pending = Vec::new();
        let mut sourceended = false;
        if let Some(entry) = self.sources.get_mut(&source) {
            sourceended = !entry.removed_ended
                && !entry.buffer.as_ref().is_some_and(|(_, v)| v.ended())
                && !entry.audio.as_ref().is_some_and(|(_, a)| a.ended());
            entry.removed_ended = true;
            if let Some((id, video)) = &mut entry.buffer {
                if video.updating() {
                    pending.push(*id);
                }
                video.mark_decode_failed();
            }
            if let Some((id, audio)) = &mut entry.audio {
                if audio.updating() {
                    pending.push(*id);
                }
                audio.mark_decode_failed();
            }
        }
        (sourceended, pending)
    }

    /// Actual `MediaSource` duration, retained on removal until detachment.
    #[must_use]
    pub fn duration(&self, source: ObjectId) -> Option<f64> {
        let source = self.sources.get(&source)?;
        if source.attached.is_none() {
            return Some(f64::NAN);
        }
        if let Some(duration) = source.paired_eos_duration {
            return Some(duration);
        }
        Some(
            source
                .buffer
                .as_ref()
                .and_then(|(_, stream)| stream.pipeline())
                .map_or_else(
                    || {
                        if source.removed_duration.is_nan()
                            && source
                                .audio
                                .as_ref()
                                .is_some_and(|(_, audio)| audio.initialized())
                        {
                            f64::INFINITY
                        } else {
                            source.removed_duration
                        }
                    },
                    |pipeline| {
                        pipeline
                            .borrow()
                            .track()
                            .info
                            .duration_seconds
                            .unwrap_or(f64::INFINITY)
                    },
                ),
        )
    }

    // Release the exact companion device before deleting either identity.
    fn detach_companion(entry: &mut Source) -> bool {
        let Some((_, audio)) = &mut entry.audio else {
            return true;
        };
        if !audio.attached() {
            return true;
        }
        let Some(pipeline) = entry
            .buffer
            .as_ref()
            .and_then(|(_, video)| video.pipeline())
        else {
            return false;
        };
        let result = audio.detach(&mut pipeline.borrow_mut()).is_ok();
        if !result {
            pipeline.borrow_mut().pause_playback();
        }
        result
    }

    /// Remove the exact owned role, dropping pending data and decoder
    /// relationships without revoking the media source URL.
    pub(crate) fn remove_owned_buffer(
        &mut self,
        source: ObjectId,
        buffer: ObjectId,
    ) -> Option<(BufferRole, bool, bool)> {
        if self.owner(buffer) != Some(source) {
            return None;
        }
        let duration = self.duration(source)?;
        let entry = self.sources.get_mut(&source)?;
        let ended = entry.state() == SourceReadyState::Ended;
        if !Self::detach_companion(entry) {
            return None;
        }
        let outcome = if entry.buffer.as_ref().is_some_and(|(id, _)| *id == buffer) {
            let (_, stream) = entry.buffer.take()?;
            entry.video_av1 = false;
            (
                BufferRole::Video,
                stream.updating(),
                stream.pipeline().is_some(),
            )
        } else if entry.audio.as_ref().is_some_and(|(id, _)| *id == buffer) {
            let (_, stream) = entry.audio.take()?;
            (BufferRole::Audio, stream.updating(), stream.initialized())
        } else {
            return None;
        };
        entry.removed_duration = duration;
        entry.removed_ended = ended;
        entry.order.retain(|id| *id != buffer);
        self.buffers.remove(&buffer);
        Some(outcome)
    }

    /// Remove an exact owned buffer, preserving the original typed
    /// (updating, initialized) result for single-track callers.
    pub fn remove_buffer(&mut self, source: ObjectId, buffer: ObjectId) -> Option<(bool, bool)> {
        self.remove_owned_buffer(source, buffer)
            .map(|(_, updating, initialized)| (updating, initialized))
    }

    /// Close both exact roles, collecting queued operations that need abort
    /// events. All stale queued operations lose their registry owner.
    pub(crate) fn detach_all(
        &mut self,
        media: ObjectId,
    ) -> Option<(ObjectId, Vec<(ObjectId, bool)>)> {
        let source = self.attached.remove(&media)?;
        let ids = self
            .buffer_ids(source, false)
            .into_iter()
            .map(|id| (id, self.buffer_updating(id)))
            .collect::<Vec<_>>();
        let entry = self.sources.get_mut(&source)?;
        Self::detach_companion(entry);
        if let Some(pipeline) = entry.buffer.as_ref().and_then(|(_, v)| v.pipeline()) {
            pipeline.borrow_mut().pause_playback();
            pipeline.borrow_mut().abort_background_decode();
        }
        entry.attached = None;
        entry.removed_duration = f64::NAN;
        entry.removed_ended = false;
        entry.paired_eos_duration = None;
        entry.video_av1 = false;
        entry.buffer = None;
        entry.audio = None;
        entry.order.clear();
        for (id, _) in &ids {
            self.buffers.remove(id);
        }
        Some((source, ids))
    }

    /// Existing single-video host detachment contract. The DOM uses
    /// `detach_all` so independently branded audio is also invalidated.
    pub fn detach(&mut self, media: ObjectId) -> Option<(ObjectId, Option<ObjectId>)> {
        let source = *self.attached.get(&media)?;
        let video = self.buffer(source);
        self.detach_all(media)?;
        Some((source, video))
    }

    #[must_use]
    pub fn has_urls_or_attachments(&self) -> bool {
        !self.urls.is_empty() || !self.attached.is_empty()
    }

    pub fn attached_media(&self) -> impl Iterator<Item = ObjectId> + '_ {
        self.attached.keys().copied()
    }

    pub fn roots(&self) -> impl Iterator<Item = ObjectId> + '_ {
        self.urls
            .values()
            .copied()
            .chain(self.attached.keys().copied())
            .chain(self.attached.values().copied())
    }

    pub fn references(&self, object: ObjectId) -> impl Iterator<Item = ObjectId> + '_ {
        self.sources
            .get(&object)
            .into_iter()
            .flat_map(|source| source.order.iter().copied())
            .chain(self.media(object))
            .chain(self.owner(object))
    }

    /// Drop dead source identities after tracing external and hidden references.
    pub fn retain_marked(&mut self, mut marked: impl FnMut(ObjectId) -> bool) {
        self.sources.retain(|source, _| marked(*source));
        self.buffers
            .retain(|_, source| self.sources.contains_key(source));
        self.urls
            .retain(|_, source| self.sources.contains_key(source));
        self.attached
            .retain(|_, source| self.sources.contains_key(source));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_urls_are_document_scoped_and_revocation_keeps_active_attachment() {
        let mut registry = MediaSourceRegistry::default();
        let (source, media, buffer) = (ObjectId(1), ObjectId(2), ObjectId(3));
        let (realm, other) = (RealmId(0), RealmId(1));
        let document = Url::parse("https://example.test/player").unwrap();
        registry.register(source, realm).unwrap();
        assert_eq!(
            registry.source_state(source),
            Some(SourceReadyState::Closed)
        );
        let url = registry.create_url(source, realm, Some(&document)).unwrap();
        let second = registry.create_url(source, realm, Some(&document)).unwrap();
        assert!(url.starts_with("blob:https://example.test/"));
        assert_ne!(url, second);
        assert_eq!(registry.resolve_url(other, &url), None);
        assert_eq!(
            registry.attach(other, &url, media),
            Err(SourceRegistryError::InvalidState)
        );
        registry.revoke_url(other, &url);
        assert_eq!(registry.resolve_url(realm, &url), Some(source));
        assert_eq!(registry.attach(realm, &url, media).unwrap(), source);
        assert_eq!(registry.source_state(source), Some(SourceReadyState::Open));
        assert_eq!(
            registry.attach(realm, &second, ObjectId(4)),
            Err(SourceRegistryError::InvalidState)
        );
        registry.add_buffer(source, buffer).unwrap();
        assert_eq!(registry.owner(buffer), Some(source));
        assert_eq!(
            registry.add_buffer(source, ObjectId(4)),
            Err(SourceRegistryError::QuotaExceeded)
        );
        registry.revoke_url(realm, &url);
        assert_eq!(registry.resolve_url(realm, &url), None);
        assert_eq!(registry.attachment(media), Some((source, url.as_str())));
        assert_eq!(
            registry.roots().collect::<Vec<_>>(),
            vec![source, media, source]
        );
        assert_eq!(
            registry.references(source).collect::<Vec<_>>(),
            vec![buffer, media]
        );
        assert_eq!(
            registry.references(buffer).collect::<Vec<_>>(),
            vec![source]
        );
        assert_eq!(registry.detach(media), Some((source, Some(buffer))));
        assert_eq!(
            registry.source_state(source),
            Some(SourceReadyState::Closed)
        );
        assert!(registry.stream(buffer).is_none());
        assert_eq!(
            registry.attach(realm, &url, media),
            Err(SourceRegistryError::InvalidState)
        );
        assert_eq!(registry.attach(realm, &second, media).unwrap(), source);
        registry.detach(media);
        registry.revoke_url(realm, &second);
        assert_eq!(registry.roots().count(), 0);
        registry.retain_marked(|_| false);
        assert_eq!(registry.source_state(source), None);
    }

    #[test]
    fn source_capacity_is_bounded_and_dead_entries_reclaimable() {
        let mut registry = MediaSourceRegistry::default();
        let realm = RealmId(0);
        for i in 0..MAX_SOURCES {
            registry.register(ObjectId(i), realm).unwrap();
        }
        assert_eq!(
            registry.register(ObjectId(MAX_SOURCES), realm),
            Err(SourceRegistryError::QuotaExceeded)
        );
        registry.retain_marked(|source| source == ObjectId(0));
        registry.register(ObjectId(MAX_SOURCES), realm).unwrap();
        let opaque = registry
            .create_url(ObjectId(MAX_SOURCES), realm, None)
            .unwrap();
        assert!(opaque.starts_with("blob:null/"));
        assert_eq!(
            registry.resolve_url(realm, &opaque),
            Some(ObjectId(MAX_SOURCES))
        );
    }
}
