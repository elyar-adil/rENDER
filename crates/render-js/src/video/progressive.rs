//! Progressive MP4 over single HTTP byte ranges. The movie box provides the
//! entire sample index. Keep media bytes in a sliding window, and translate
//! absolute sample offsets only when handing data to the decoder.

use super::{SoftwareDecoder, VideoDecoder, VideoError, VideoPipeline, demux_h264_track};
use super::{avc::MAX_ACCESS_UNIT_BYTES, fragmented::MAX_MEDIA_BYTES};

pub(crate) const INITIAL_BYTES: usize = 2 * 1024 * 1024;
const PREFETCH_BYTES: usize = 512 * 1024;
const HISTORY_BYTES: usize = 256 * 1024;
const MAX_METADATA_PROBES: u8 = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MetadataProbe {
    pub(crate) range: MediaRange,
    validator: Option<String>,
    count: u8,
}

impl MetadataProbe {
    /// A later response must be from the same representation and interval.
    pub(crate) fn validate(
        &self,
        range: MediaRange,
        validator: Option<&str>,
    ) -> Result<(), VideoError> {
        if self.range != range
            || self
                .validator
                .as_deref()
                .is_some_and(|v| Some(v) != validator)
        {
            return Err(VideoError::Container(
                "media index interval or validator changed".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn next(
        previous: Option<&Self>,
        range: MediaRange,
        validator: Option<&str>,
    ) -> Result<Self, VideoError> {
        let count = previous.map_or(1, |p| p.count + 1);
        if count > MAX_METADATA_PROBES || previous.is_some_and(|p| p.range == range) {
            return Err(VideoError::Container(
                "media index range budget exceeded".into(),
            ));
        }
        Ok(Self {
            range,
            validator: validator.map(str::to_owned),
            count,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MediaRange {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) total: u64,
}

impl MediaRange {
    pub(crate) fn parse(field: &str, size: usize) -> Result<Self, VideoError> {
        fn number(s: &str) -> Option<u64> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            s.parse().ok()
        }
        let parse = || {
            let (unit, extent) = field.trim().split_once(' ')?;
            if !unit.eq_ignore_ascii_case("bytes") {
                return None;
            }
            let (range, total) = extent.split_once('/')?;
            let (start, end) = range.split_once('-')?;
            let (start, end, total) = (number(start)?, number(end)?, number(total)?);
            (end < total && end.checked_sub(start)?.checked_add(1)? == size as u64)
                .then_some(Self { start, end, total })
        };
        parse().ok_or_else(|| VideoError::Container("invalid media Content-Range".into()))
    }
}

pub(super) struct RangeWindow {
    pub(super) start: u64,
    total: u64,
    request: Option<MediaRange>,
    buffered: Option<(f64, f64)>,
    validator: Option<String>,
}

pub(crate) enum MovieIndex<'a> {
    Complete(&'a [u8]),
    Request(MediaRange),
}

fn complete_range(total: u64) -> Result<MovieIndex<'static>, VideoError> {
    if total == 0 || total > MAX_MEDIA_BYTES as u64 {
        return Err(VideoError::Container(
            "media index requires a complete bounded file".into(),
        ));
    }
    Ok(MovieIndex::Request(MediaRange {
        start: 0,
        end: total - 1,
        total,
    }))
}

/// Follow declared top-level BMFF box sizes, including extended sizes. Never
/// scan compressed media for a box signature. A large mdat can be skipped in
/// one request even when the movie index is at the very end of the file.
pub(crate) fn movie_index(bytes: &[u8], range: MediaRange) -> Result<MovieIndex<'_>, VideoError> {
    let malformed = || VideoError::Container("invalid progressive MP4 box extent".into());
    let total = range.total;
    if range.end >= total
        || range
            .end
            .checked_sub(range.start)
            .and_then(|n| n.checked_add(1))
            != Some(bytes.len() as u64)
        || bytes.len() > MAX_MEDIA_BYTES
    {
        return Err(malformed());
    }
    let mut pos = range.start;
    for _ in 0..8192 {
        if total - pos < 8 {
            return Err(malformed());
        }
        let header = usize::try_from(pos - range.start)
            .ok()
            .and_then(|offset| bytes.get(offset..));
        let needed = |n| {
            MovieIndex::Request(MediaRange {
                start: pos,
                end: pos.saturating_add(n).min(total) - 1,
                total,
            })
        };
        let Some(header) = header.filter(|h| h.len() >= 8) else {
            return Ok(needed(INITIAL_BYTES as u64));
        };
        let (size, header_len) = match u32::from_be_bytes(header[..4].try_into().unwrap()) {
            0 => (total - pos, 8),
            1 => {
                let Some(extended) = header.get(8..16) else {
                    return Ok(needed(INITIAL_BYTES as u64));
                };
                (u64::from_be_bytes(extended.try_into().unwrap()), 16)
            }
            n => (u64::from(n), 8),
        };
        if size < header_len || size > total - pos {
            return Err(malformed());
        }
        if &header[4..8] == b"moov" {
            if size > MAX_MEDIA_BYTES as u64 {
                return Err(VideoError::Container(
                    "movie box exceeds media buffer budget".into(),
                ));
            }
            let Some(movie) = header.get(..size as usize) else {
                return Ok(needed(size));
            };
            // Fragmented and hybrid files still use the existing parser and
            // its complete-file budget. A partial sample index is not enough.
            if super::fragmented::contains_fragment(bytes)
                || contains_mvex(&movie[header_len as usize..])
            {
                return complete_range(total);
            }
            return Ok(MovieIndex::Complete(movie));
        }
        pos += size;
    }
    Err(VideoError::Container(
        "excessive progressive MP4 box count".into(),
    ))
}

fn contains_mvex(mut body: &[u8]) -> bool {
    for _ in 0..8192 {
        if body.len() < 8 {
            return false;
        }
        if &body[4..8] == b"mvex" {
            return true;
        }
        let length = match u32::from_be_bytes(body[..4].try_into().unwrap()) {
            1 if body.len() >= 16 => u64::from_be_bytes(body[8..16].try_into().unwrap()),
            n => u64::from(n),
        };
        if length < 8 || length > body.len() as u64 {
            return false;
        }
        body = &body[length as usize..];
    }
    false
}

impl VideoPipeline {
    /// The index and any subsequent ranges share one bounded byte buffer.
    /// The first decode is driven by the element's initial seek, which may
    /// need another byte range before a picture is available.
    pub(crate) fn open_progressive_range(
        bytes: Vec<u8>,
        range: MediaRange,
        validator: Option<String>,
        decoder: Option<Box<dyn VideoDecoder>>,
        background: bool,
    ) -> Result<Self, VideoError> {
        let MovieIndex::Complete(movie) = movie_index(&bytes, range)? else {
            return Err(VideoError::Container(
                "missing progressive movie box".into(),
            ));
        };
        let track = demux_h264_track(movie)?;
        if track.samples.iter().any(|s| {
            s.size == 0
                || s.size as usize > MAX_ACCESS_UNIT_BYTES
                || s.offset
                    .checked_add(u64::from(s.size))
                    .is_none_or(|end| end > range.total)
        }) {
            return Err(VideoError::Container(
                "invalid progressive sample range".into(),
            ));
        }
        let native = background && decoder.is_none();
        let decoder = decoder.unwrap_or_else(|| Box::new(SoftwareDecoder::new()));
        let mut pipeline = Self::from_track(track, bytes, None, decoder);
        pipeline.progressive = Some(RangeWindow {
            start: range.start,
            total: range.total,
            request: None,
            buffered: None,
            validator,
        });
        pipeline.refresh_buffered_range();
        if native {
            pipeline.enable_background_decode()?;
        }
        Ok(pipeline)
    }

    // Recompute only when bytes change, never on every JS buffered query or
    // display tick. The reported range starts at a decodable sync sample.
    fn refresh_buffered_range(&mut self) {
        let Some(window) = &mut self.progressive else {
            return;
        };
        let end = window.start + self.container.len() as u64;
        let mut start_time: Option<f64> = None;
        let mut end_time: Option<f64> = None;
        let mut last = None;
        for (i, sample) in self.track.samples.iter().enumerate() {
            if sample.offset < window.start || sample.offset + u64::from(sample.size) > end {
                if start_time.is_some() {
                    break;
                }
                continue;
            }
            if start_time.is_none() {
                if !sample.keyframe {
                    continue;
                }
                start_time = Some(sample.composition_timestamp.max(0.0));
            }
            end_time = Some(end_time.map_or(sample.composition_timestamp, |t| {
                t.max(sample.composition_timestamp)
            }));
            last = Some(i);
        }
        window.buffered = start_time
            .zip(end_time)
            .zip(last)
            .and_then(|((first, last_time), i)| {
                let samples = &self.track.samples;
                let duration = self.track.info.duration_seconds;
                let stop = if let Some(next) = samples.get(i + 1) {
                    last_time + (next.decode_timestamp - samples[i].decode_timestamp).max(0.0)
                } else {
                    duration.unwrap_or(last_time)
                };
                let stop = duration.map_or(stop, |t| t.min(stop));
                (first < stop).then_some((first, stop))
            });
    }

    pub(crate) fn buffered_range(&self) -> Option<(f64, f64)> {
        if self.is_fragmented() {
            return self.fragmented_buffered_range();
        }
        if let Some(window) = &self.progressive {
            return window.buffered;
        }
        self.track.info.duration_seconds.map(|t| (0.0, t))
    }

    pub(crate) fn seekable_range(&self) -> Option<(f64, f64)> {
        if self.is_fragmented() {
            return self.fragmented_buffered_range();
        }
        self.track.info.duration_seconds.map(|t| (0.0, t))
    }

    pub(crate) fn fully_buffered(&self) -> bool {
        self.progressive
            .as_ref()
            .is_none_or(|w| w.start == 0 && self.container.len() as u64 == w.total)
    }

    pub(super) fn progressive_metadata(&self) -> Option<&[u8]> {
        let Some(window) = &self.progressive else {
            return Some(&self.container);
        };
        let range = MediaRange {
            start: window.start,
            end: window.start + self.container.len() as u64 - 1,
            total: window.total,
        };
        match movie_index(&self.container, range).ok()? {
            MovieIndex::Complete(movie) => Some(movie),
            MovieIndex::Request(_) => None,
        }
    }

    pub(super) fn progressive_starved(&self) -> bool {
        let (Some(window), Some(sample)) =
            (&self.progressive, self.track.samples.get(self.next_sample))
        else {
            return false;
        };
        sample.offset < window.start
            || sample.offset + u64::from(sample.size) > window.start + self.container.len() as u64
    }

    /// One outstanding interval per element. Seeking may come back to an
    /// evicted keyframe, in which case discard the old window on arrival.
    pub(crate) fn request_media_range(&mut self) -> Option<MediaRange> {
        if self.presentation_failed() || !(self.is_playing() || self.is_seeking()) {
            return None;
        }
        let window = self.progressive.as_mut()?;
        let sample = self.track.samples.get(self.next_sample)?;
        let buffered_end = window.start + self.container.len() as u64;
        let sample_end = sample.offset + u64::from(sample.size);
        if window.request.is_some()
            || (sample.offset >= window.start
                && sample_end <= buffered_end
                && (buffered_end == window.total
                    || buffered_end - sample_end >= PREFETCH_BYTES as u64))
        {
            return None;
        }
        let start = if sample.offset < window.start || sample.offset > buffered_end {
            sample.offset.saturating_sub(HISTORY_BYTES as u64)
        } else {
            buffered_end
        };
        let end = start
            .saturating_add(INITIAL_BYTES as u64)
            .max(sample_end)
            .min(window.total)
            - 1;
        let range = MediaRange {
            start,
            end,
            total: window.total,
        };
        window.request = Some(range);
        Some(range)
    }

    pub(crate) fn supply_media_range(
        &mut self,
        range: MediaRange,
        bytes: Vec<u8>,
        validator: Option<&str>,
    ) -> Result<(), VideoError> {
        let Some(window) = self.progressive.as_mut() else {
            return Err(VideoError::Container(
                "not a progressive range stream".into(),
            ));
        };
        if window.request != Some(range)
            || range.end - range.start + 1 != bytes.len() as u64
            || bytes.len() > MAX_MEDIA_BYTES
            || window
                .validator
                .as_deref()
                .is_some_and(|tag| Some(tag) != validator)
        {
            return Err(VideoError::Container(
                "media range or validator changed".into(),
            ));
        }
        window.request = None;
        if window.start + self.container.len() as u64 != range.start {
            self.container = bytes;
            window.start = range.start;
            self.refresh_buffered_range();
            return Ok(());
        }
        let used = self.container.len() + bytes.len();
        if used > MAX_MEDIA_BYTES {
            let discard = (used - MAX_MEDIA_BYTES).max(self.container.len() / 2);
            let discard = discard.min(self.container.len());
            self.container.drain(..discard);
            window.start += discard as u64;
        }
        if self.container.capacity() < self.container.len() + bytes.len() {
            self.container
                .try_reserve_exact(bytes.len())
                .map_err(|_| VideoError::Container("media buffer allocation failed".into()))?;
        }
        self.container.extend_from_slice(&bytes);
        self.refresh_buffered_range();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::test_mp4::{ColorTestDecoder, TestMp4Builder};

    #[test]
    fn media_range_requires_one_bounded_exact_interval() {
        assert_eq!(
            MediaRange::parse("bytes 8-15/16", 8).unwrap(),
            MediaRange {
                start: 8,
                end: 15,
                total: 16
            },
        );
        for text in [
            "bytes 8-15/15",
            "bytes 8-16/18",
            "bytes -1-6/8",
            "bytes 8-7/8",
            "bytes 0-18446744073709551615/18446744073709551615",
            "bytes 0-7/*",
            "bytes */8",
            "bytes 0-7,8-15/16",
        ] {
            assert!(MediaRange::parse(text, 8).is_err(), "{text}");
        }
    }

    #[test]
    fn extended_size_mdat_skips_to_a_large_tail_index_and_rejects_invalid_extents() {
        let size = 5_u64 * 1024 * 1024 * 1024;
        let mut header = vec![0, 0, 0, 1, b'm', b'd', b'a', b't'];
        header.extend_from_slice(&size.to_be_bytes());
        let total = size + 3 * 1024 * 1024;
        let prefix = MediaRange {
            start: 0,
            end: 15,
            total,
        };
        let MovieIndex::Request(tail) = movie_index(&header, prefix).unwrap() else {
            panic!()
        };
        assert_eq!(
            (tail.start, tail.end),
            (size, size + INITIAL_BYTES as u64 - 1)
        );
        let mut movie = vec![0; INITIAL_BYTES];
        movie[..4].copy_from_slice(&((total - size) as u32).to_be_bytes());
        movie[4..8].copy_from_slice(b"moov");
        let MovieIndex::Request(index) = movie_index(&movie, tail).unwrap() else {
            panic!()
        };
        assert_eq!((index.start, index.end), (size, total - 1));
        let probe = MetadataProbe::next(None, tail, Some("version")).unwrap();
        assert!(probe.validate(tail, Some("changed")).is_err());
        assert!(probe.validate(index, Some("version")).is_err());
        assert!(MetadataProbe::next(Some(&probe), tail, Some("version")).is_err());
        header[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(movie_index(&header, prefix).is_err());
    }

    #[test]
    fn progressive_window_evicts_old_bytes_then_seeks_back_to_an_evicted_keyframe() {
        let movie = TestMp4Builder::new().build();
        let mut prefix = movie.clone();
        prefix.resize(INITIAL_BYTES, 0);
        let total = 20 * 1024 * 1024;
        let initial = MediaRange {
            start: 0,
            end: INITIAL_BYTES as u64 - 1,
            total,
        };
        let mut video = VideoPipeline::open_progressive_range(
            prefix,
            initial,
            None,
            Some(Box::new(ColorTestDecoder::new(64, 48))),
            false,
        )
        .unwrap();
        video.start_playback();
        video.seek_to(0.0);
        assert_eq!(video.current_frame_timestamp(), Some(0.0));
        // Step the next undecoded sample to each boundary, as if the
        // preceding sample payloads had filled the current window.
        let next = video.next_sample;
        for _ in 0..9 {
            let window = video.progressive.as_ref().unwrap();
            let offset = window.start + video.container.len() as u64;
            video.track.samples[next].offset = offset;
            let request = video.request_media_range().unwrap();
            assert_eq!(request.start, offset);
            video
                .supply_media_range(request, vec![0; INITIAL_BYTES], None)
                .unwrap();
            assert!(video.container.len() <= MAX_MEDIA_BYTES);
            assert!(!video.progressive_starved());
        }
        assert!(video.progressive.as_ref().unwrap().start > 0);
        video.reset_decoder_to_sample(0);
        assert!(video.progressive_starved());
        let request = video.request_media_range().unwrap();
        assert_eq!(request.start, 0);
        let mut prefix = movie;
        prefix.resize(INITIAL_BYTES, 0);
        video.supply_media_range(request, prefix, None).unwrap();
        assert_eq!(video.decode_next_frame().unwrap().unwrap().timestamp, 0.0);
    }

    #[test]
    fn progressive_range_pauses_on_missing_samples_and_resumes_without_false_end() {
        let movie = TestMp4Builder::new().build();
        let count = demux_h264_track(&movie).unwrap().samples[1].offset as usize;
        let initial = MediaRange {
            start: 0,
            end: count as u64 - 1,
            total: movie.len() as u64,
        };
        let mut pipeline = VideoPipeline::open_progressive_range(
            movie[..count].to_vec(),
            initial,
            Some("v1".into()),
            Some(Box::new(ColorTestDecoder::new(64, 48))),
            false,
        )
        .unwrap();
        pipeline.seek_to(0.0);
        assert!(pipeline.is_seeking() && pipeline.waiting_for_fragment());
        assert!(!pipeline.playback_ended());
        let request = pipeline.request_media_range().unwrap();
        assert_eq!(request.start, count as u64);
        assert!(pipeline.request_media_range().is_none());
        assert!(
            pipeline
                .supply_media_range(request, movie[count..].to_vec(), Some("v2"))
                .is_err()
        );
        pipeline
            .supply_media_range(request, movie[count..].to_vec(), Some("v1"))
            .unwrap();
        pipeline.advance_playback(std::time::Duration::ZERO, false);
        assert!(!pipeline.is_seeking());
        assert_eq!(pipeline.current_frame_timestamp(), Some(0.0));
        assert!(!pipeline.presentation_failed());
    }
}
