//! Bounded document-scoped identities for actual fragmented AVC media.
//! Revoking an object URL removes its lookup, but does not detach the media.
//! Detaching invalidates the old buffer and drops its real bytes and decoder.

use super::source_buffer::AvcSourceBuffer;
use crate::{ObjectId, RealmId};
use std::collections::BTreeMap;
use std::fmt::Write;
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
}

struct Attachment {
    media: ObjectId,
    url: String,
}

struct Source {
    realm: RealmId,
    attached: Option<Attachment>,
    buffer: Option<(ObjectId, AvcSourceBuffer)>,
    // Removal does not detach the MediaSource or reset the timeline. Preserve
    // the last duration and terminal state even when there is no buffer.
    removed_duration: f64,
    removed_ended: bool,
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
                removed_duration: f64::NAN,
                removed_ended: false,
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
        entry.buffer = Some((
            buffer,
            if av1 {
                AvcSourceBuffer::with_native_av1()
            } else {
                AvcSourceBuffer::with_native_background(native_background)
            },
        ));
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
        Some(&self.sources.get(&source)?.buffer.as_ref()?.1)
    }

    #[must_use]
    pub fn stream_mut(&mut self, buffer: ObjectId) -> Option<&mut AvcSourceBuffer> {
        let source = self.owner(buffer)?;
        Some(&mut self.sources.get_mut(&source)?.buffer.as_mut()?.1)
    }

    /// Actual `MediaSource` duration, retained on removal until detachment.
    #[must_use]
    pub fn duration(&self, source: ObjectId) -> Option<f64> {
        let source = self.sources.get(&source)?;
        if source.attached.is_none() {
            return Some(f64::NAN);
        }
        Some(
            source
                .buffer
                .as_ref()
                .and_then(|(_, stream)| stream.pipeline())
                .map_or(source.removed_duration, |pipeline| {
                    pipeline
                        .borrow()
                        .track()
                        .info
                        .duration_seconds
                        .unwrap_or(f64::INFINITY)
                }),
        )
    }

    /// Remove the exact owned buffer, dropping its parser, pending bytes,
    /// decoder and owner relationship without revoking the source URL.
    /// Returns whether an append was pending and whether a decoder existed.
    pub fn remove_buffer(&mut self, source: ObjectId, buffer: ObjectId) -> Option<(bool, bool)> {
        if self.buffer(source) != Some(buffer) {
            return None;
        }
        let duration = self.duration(source)?;
        let entry = self.sources.get_mut(&source)?;
        let ended = entry.state() == SourceReadyState::Ended;
        let (_, stream) = entry.buffer.take()?;
        let outcome = (stream.updating(), stream.pipeline().is_some());
        entry.removed_duration = duration;
        entry.removed_ended = ended;
        self.buffers.remove(&buffer);
        Some(outcome)
    }

    /// Close a source and invalidate its old buffer. Stale queued append
    /// operations cannot access a detached buffer's identity.
    pub fn detach(&mut self, media: ObjectId) -> Option<(ObjectId, Option<ObjectId>)> {
        let source = self.attached.remove(&media)?;
        let entry = self.sources.get_mut(&source)?;
        entry.attached = None;
        entry.removed_duration = f64::NAN;
        entry.removed_ended = false;
        let old = entry.buffer.take().map(|(buffer, _)| buffer);
        if let Some(buffer) = old {
            self.buffers.remove(&buffer);
        }
        Some((source, old))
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
        self.buffer(object)
            .into_iter()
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
