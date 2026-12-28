//! Bounded incremental ISO BMFF parsing for independent single-track AVC
//! fragments. The supported subset follows the movie-fragment-relative
//! addressing in the W3C ISO BMFF byte stream format:
//! <https://www.w3.org/TR/mse-byte-stream-format-isobmff/>
//!
//! This is a real byte-stream parser, not a `MediaSource` DOM surface. A complete
//! initialization segment establishes the track. Complete moof + mdat pairs
//! publish checked sample identities and timestamps atomically. Partial boxes
//! remain buffered until the next append. This first subset requires one AVC
//! track, one traf and one mdat per segment, avc configuration unchanged,
//! independent sync-started fragments with contiguous decode/presentation times.

use super::demuxer::avc_track_metadata;
use super::{DemuxedTrack, VideoDecoderConfig, VideoError, VideoSample};
use std::io::Cursor;

pub(super) const MAX_MEDIA_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_MEDIA_SAMPLES: usize = 120_000;
const MAX_BOXES: usize = 8192;
const MAX_CHILD_BOXES: usize = 128;
const MAX_SAMPLE_BYTES: u32 = 8 * 1024 * 1024;
const MAX_TIMELINE_TICKS: u64 = 1 << 53;

fn container(message: &str) -> VideoError {
    VideoError::Container(message.to_owned())
}

#[derive(Clone, Copy, Debug)]
struct BoxRange {
    kind: [u8; 4],
    start: usize,
    payload: usize,
    end: usize,
}

impl BoxRange {
    fn bytes(self, source: &[u8]) -> &[u8] {
        &source[self.payload..self.end]
    }
}

/// A complete box or an incomplete top-level box. All arithmetic is checked;
/// a declared box larger than the input budget is invalid, not incomplete.
fn box_at(source: &[u8], start: usize, limit: usize) -> Result<Option<BoxRange>, VideoError> {
    let Some(header) = source.get(start..limit) else {
        return Err(container("invalid BMFF box range"));
    };
    if header.len() < 8 {
        return Ok(None);
    }
    let mut size = u64::from(u32::from_be_bytes(header[..4].try_into().unwrap()));
    let kind = header[4..8].try_into().unwrap();
    let header_size = if size == 1 {
        if header.len() < 16 {
            return Ok(None);
        }
        size = u64::from_be_bytes(header[8..16].try_into().unwrap());
        16
    } else {
        8
    };
    if size < header_size || size > MAX_MEDIA_BYTES as u64 {
        return Err(container("invalid or excessive BMFF box size"));
    }
    let size = usize::try_from(size).map_err(|_| container("box exceeds addressable bytes"))?;
    let end = start
        .checked_add(size)
        .ok_or_else(|| container("BMFF box offset overflow"))?;
    if end > limit {
        return Ok(None);
    }
    Ok(Some(BoxRange {
        kind,
        start,
        payload: start + usize::try_from(header_size).unwrap(),
        end,
    }))
}

fn children(source: &[u8], parent: BoxRange) -> Result<Vec<BoxRange>, VideoError> {
    let mut cursor = parent.payload;
    let mut boxes = Vec::new();
    while cursor < parent.end {
        if boxes.len() >= MAX_CHILD_BOXES {
            return Err(container("too many nested BMFF boxes"));
        }
        let child = box_at(source, cursor, parent.end)?
            .ok_or_else(|| container("truncated nested BMFF box"))?;
        cursor = child.end;
        boxes.push(child);
    }
    Ok(boxes)
}

fn exactly_one(boxes: &[BoxRange], kind: [u8; 4]) -> Result<BoxRange, VideoError> {
    let mut found = boxes.iter().filter(|item| item.kind == kind);
    let item = *found
        .next()
        .ok_or_else(|| container("required fragmented BMFF box missing"))?;
    if found.next().is_some() {
        return Err(container("duplicate fragmented BMFF box"));
    }
    Ok(item)
}

struct Fields<'a> {
    remaining: &'a [u8],
}

impl<'a> Fields<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], VideoError> {
        let (bytes, rest) = self
            .remaining
            .split_at_checked(N)
            .ok_or_else(|| container("truncated fragment field"))?;
        self.remaining = rest;
        Ok(bytes.try_into().unwrap())
    }

    fn u32(&mut self) -> Result<u32, VideoError> {
        Ok(u32::from_be_bytes(self.take()?))
    }

    fn u64(&mut self) -> Result<u64, VideoError> {
        Ok(u64::from_be_bytes(self.take()?))
    }

    fn fullbox(&mut self) -> Result<(u8, u32), VideoError> {
        let header = self.u32()?;
        Ok(((header >> 24) as u8, header & 0x00ff_ffff))
    }

    fn finish(&self) -> Result<(), VideoError> {
        if self.remaining.is_empty() {
            Ok(())
        } else {
            Err(container("unexpected trailing fragment fields"))
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SampleDefaults {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Clone, Copy)]
struct FragmentTrack {
    track_id: u32,
    timescale: u64,
    timeline_shift: f64,
    defaults: SampleDefaults,
    sample_count: usize,
}

struct Initialization {
    track: DemuxedTrack,
    track_id: u32,
    defaults: SampleDefaults,
    timeline_shift: f64,
}

/// Incremental fragmented AVC byte stream. No bytes or samples are exposed as
/// complete until their entire movie fragment and data box have arrived.
/// Invalid input poisons this stream; a failed parser cannot be resumed.
#[derive(Default)]
pub struct FragmentedAvcParser {
    bytes: Vec<u8>,
    cursor: usize,
    box_count: usize,
    saw_ftyp: bool,
    init: Option<Initialization>,
    pending_moof: Option<BoxRange>,
    last_decode_end: Option<u64>,
    first_presentation: Option<i64>,
    last_presentation_end: Option<i64>,
    ended: bool,
    failed: bool,
}

impl FragmentedAvcParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an arbitrary chunk of an initialization/media segment. The result
    /// is the number of newly committed samples, not the number of bytes.
    ///
    /// # Errors
    /// Invalid format, unknown/non-contiguous tracks, incomplete nested boxes,
    /// sample ranges outside mdat, overlapping timestamps or resource limits.
    pub fn append(&mut self, bytes: &[u8]) -> Result<usize, VideoError> {
        if self.failed || self.ended {
            return Err(container(
                "cannot append to failed or ended fragmented media",
            ));
        }
        if self.bytes.len().saturating_add(bytes.len()) > MAX_MEDIA_BYTES {
            return Err(container("fragmented media exceeds retained byte budget"));
        }
        let before = self.track().map_or(0, |track| track.samples.len());
        self.bytes.extend_from_slice(bytes);
        if let Err(error) = self.parse_available() {
            self.failed = true;
            return Err(error);
        }
        Ok(self.track().map_or(0, |track| track.samples.len()) - before)
    }

    fn parse_available(&mut self) -> Result<(), VideoError> {
        while let Some(next) = box_at(&self.bytes, self.cursor, self.bytes.len())? {
            self.box_count += 1;
            if self.box_count > MAX_BOXES {
                return Err(container("fragmented media exceeds box budget"));
            }
            if self.pending_moof.is_some() && next.kind != *b"mdat" {
                return Err(container("fragment must use adjacent moof and mdat"));
            }
            match &next.kind {
                b"ftyp" if !self.saw_ftyp && self.init.is_none() => self.saw_ftyp = true,
                b"moov" if self.saw_ftyp && self.init.is_none() => {
                    self.init = Some(parse_initialization(&self.bytes, next)?);
                }
                b"moof" if self.init.is_some() => self.pending_moof = Some(next),
                b"mdat" if self.pending_moof.is_some() => {
                    let init = self.init.as_mut().unwrap();
                    let moof = self.pending_moof.take().unwrap();
                    let segment = parse_segment(
                        &self.bytes,
                        FragmentTrack {
                            track_id: init.track_id,
                            timescale: init.track.info.timescale,
                            timeline_shift: init.timeline_shift,
                            defaults: init.defaults,
                            sample_count: init.track.samples.len(),
                        },
                        moof,
                        next,
                        self.last_decode_end,
                        self.last_presentation_end,
                    )?;
                    self.last_decode_end = Some(segment.decode_end);
                    self.first_presentation
                        .get_or_insert(segment.presentation_start);
                    self.last_presentation_end = Some(segment.presentation_end);
                    init.track.samples.extend(segment.samples);
                    init.track.info.sample_count = init.track.samples.len();
                }
                b"free" | b"skip" | b"styp" | b"sidx" | b"mfra" | b"prft" => {}
                _ => return Err(container("unexpected box in fragmented AVC byte stream")),
            }
            self.cursor = next.end;
        }
        Ok(())
    }

    pub(super) fn can_finish(&self) -> bool {
        !self.failed
            && !self.ended
            && self.cursor == self.bytes.len()
            && self.pending_moof.is_none()
            && self.init.is_some()
            && self.last_presentation_end.is_some()
    }

    /// End the byte stream only after every box and at least one media segment
    /// has been completely parsed. Duration is derived from actual sample ends.
    ///
    /// # Errors
    /// Incomplete, failed, already-ended or empty streams.
    pub fn finish(&mut self) -> Result<(), VideoError> {
        if self.failed
            || self.ended
            || self.cursor != self.bytes.len()
            || self.pending_moof.is_some()
        {
            return Err(container(
                "fragmented media ended with incomplete or invalid data",
            ));
        }
        let init = self
            .init
            .as_mut()
            .ok_or_else(|| container("missing AVC initialization"))?;
        let end = self
            .last_presentation_end
            .ok_or_else(|| container("no fragmented AVC samples"))?;
        init.track.info.duration_seconds =
            Some(end as f64 / init.track.info.timescale as f64 + init.timeline_shift);
        self.ended = true;
        Ok(())
    }

    /// Actual retained presentation time range, from the first coded PTS
    /// to the latest complete sample end. The current contiguous subset
    /// yields one range, not an invented range based on declared duration.
    #[must_use]
    pub fn buffered_range(&self) -> Option<(f64, f64)> {
        let init = self.init.as_ref()?;
        let scale = init.track.info.timescale as f64;
        Some((
            self.first_presentation? as f64 / scale + init.timeline_shift,
            self.last_presentation_end? as f64 / scale + init.timeline_shift,
        ))
    }

    #[must_use]
    pub fn track(&self) -> Option<&DemuxedTrack> {
        self.init.as_ref().map(|init| &init.track)
    }

    #[must_use]
    pub const fn is_ended(&self) -> bool {
        self.ended
    }

    pub(super) const fn is_failed(&self) -> bool {
        self.failed
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Detect a real top-level moof, never a string inside a media payload.
pub(super) fn contains_fragment(bytes: &[u8]) -> bool {
    let mut cursor = 0;
    for _ in 0..MAX_BOXES {
        let Ok(Some(item)) = box_at(bytes, cursor, bytes.len()) else {
            return false;
        };
        if item.kind == *b"moof" {
            return true;
        }
        cursor = item.end;
    }
    false
}

fn parse_initialization(bytes: &[u8], moov: BoxRange) -> Result<Initialization, VideoError> {
    let context = mp4parse::read_mp4(&mut Cursor::new(&bytes[..moov.end]))
        .map_err(|error| VideoError::Container(format!("fragmented MP4 init parse: {error}")))?;
    if context.mvex.is_none() || context.tracks.len() != 1 {
        return Err(VideoError::UnsupportedCodec(
            "fragmented subset requires one AVC track and mvex".to_owned(),
        ));
    }
    let track = &context.tracks[0];
    if track.track_type != mp4parse::TrackType::Video {
        return Err(container("fragmented media is not a video track"));
    }
    let track_id = track
        .track_id
        .filter(|id| *id != 0)
        .ok_or_else(|| container("missing track ID"))?;
    let (mut info, avc_config, timeline_shift) = avc_track_metadata(&context, track)?;
    if !timeline_shift.is_finite()
        || timeline_shift.abs() > 1_000_000_000.0
        || info.timescale > u64::from(u32::MAX)
    {
        return Err(container(
            "fragment initialization timeline exceeds supported range",
        ));
    }
    if !context.psshs.is_empty() || track.stsd.as_ref().is_some_and(|stsd| {
        stsd.descriptions.iter().any(|entry| {
            matches!(entry, mp4parse::SampleEntry::Video(video)
                if video.codec_type != mp4parse::CodecType::H264 || !video.protection_info.is_empty())
        })
    }) {
        return Err(VideoError::UnsupportedCodec("protected or encrypted AVC initialization is unsupported".to_owned()));
    }
    if track
        .stsd
        .as_ref()
        .is_none_or(|stsd| stsd.descriptions.len() != 1)
    {
        return Err(container(
            "fragmented subset requires one sample description",
        ));
    }
    // An initialization segment must not carry an ordinary sample table.
    if track
        .stsz
        .as_ref()
        .is_some_and(|sizes| sizes.sample_size != 0 || !sizes.sample_sizes.is_empty())
        || track
            .stts
            .as_ref()
            .is_some_and(|timing| !timing.samples.is_empty())
        || track
            .stco
            .as_ref()
            .is_some_and(|offsets| !offsets.offsets.is_empty())
    {
        return Err(container(
            "fragmented initialization contains ordinary samples",
        ));
    }
    let mvex = exactly_one(&children(bytes, moov)?, *b"mvex")?;
    let trex = exactly_one(&children(bytes, mvex)?, *b"trex")?;
    let mut fields = Fields::new(trex.bytes(bytes));
    let (version, flags) = fields.fullbox()?;
    if version != 0 || flags != 0 || fields.u32()? != track_id || fields.u32()? != 1 {
        return Err(container("invalid fragment track defaults"));
    }
    let defaults = SampleDefaults {
        duration: fields.u32()?,
        size: fields.u32()?,
        flags: fields.u32()?,
    };
    fields.finish()?;
    info.duration_seconds = None;
    Ok(Initialization {
        track: DemuxedTrack {
            info,
            config: VideoDecoderConfig::Avc(avc_config),
            samples: Vec::new(),
        },
        track_id,
        defaults,
        timeline_shift,
    })
}

fn fragment_defaults(data: &[u8], init: FragmentTrack) -> Result<SampleDefaults, VideoError> {
    let mut f = Fields::new(data);
    let (version, flags) = f.fullbox()?;
    // The supported subset uses moof-relative offsets, no absolute file
    // offset and no empty-duration fragments.
    if version != 0
        || flags & !0x0002_003a != 0
        || flags & 0x0002_0000 == 0
        || f.u32()? != init.track_id
    {
        return Err(container("unsupported fragment header addressing or track"));
    }
    if flags & 0x02 != 0 && f.u32()? != 1 {
        return Err(container("fragment changed sample description"));
    }
    let duration = if flags & 0x08 != 0 {
        f.u32()?
    } else {
        init.defaults.duration
    };
    let size = if flags & 0x10 != 0 {
        f.u32()?
    } else {
        init.defaults.size
    };
    let flags = if flags & 0x20 != 0 {
        f.u32()?
    } else {
        init.defaults.flags
    };
    f.finish()?;
    Ok(SampleDefaults {
        duration,
        size,
        flags,
    })
}

fn decode_base(data: &[u8]) -> Result<u64, VideoError> {
    let mut f = Fields::new(data);
    let (version, flags) = f.fullbox()?;
    if flags != 0 {
        return Err(container("invalid fragment decode time flags"));
    }
    let value = match version {
        0 => u64::from(f.u32()?),
        1 => f.u64()?,
        _ => return Err(container("invalid fragment decode time version")),
    };
    f.finish()?;
    if value > MAX_TIMELINE_TICKS {
        return Err(container(
            "fragment decode timeline exceeds exact tick budget",
        ));
    }
    Ok(value)
}

struct Segment {
    samples: Vec<VideoSample>,
    decode_end: u64,
    presentation_start: i64,
    presentation_end: i64,
}

struct SegmentCursor {
    decode: u64,
    data_end: usize,
    min_pts: i64,
    max_pts_end: i64,
    intervals: Vec<(i64, i64)>,
    samples: Vec<VideoSample>,
}

fn parse_segment(
    bytes: &[u8],
    init: FragmentTrack,
    moof: BoxRange,
    mdat: BoxRange,
    previous_decode_end: Option<u64>,
    previous_presentation_end: Option<i64>,
) -> Result<Segment, VideoError> {
    let moof_boxes = children(bytes, moof)?;
    let mfhd = exactly_one(&moof_boxes, *b"mfhd")?;
    let mut sequence = Fields::new(mfhd.bytes(bytes));
    if sequence.fullbox()? != (0, 0) {
        return Err(container("invalid fragment sequence header"));
    }
    let _ = sequence.u32()?;
    sequence.finish()?;
    let traf = exactly_one(&moof_boxes, *b"traf")?;
    let boxes = children(bytes, traf)?;
    if boxes
        .iter()
        .any(|item| matches!(&item.kind, b"senc" | b"saiz" | b"saio"))
    {
        return Err(VideoError::UnsupportedCodec(
            "encrypted fragments are not supported".to_owned(),
        ));
    }
    let defaults = fragment_defaults(exactly_one(&boxes, *b"tfhd")?.bytes(bytes), init)?;
    let decode = decode_base(exactly_one(&boxes, *b"tfdt")?.bytes(bytes))?;
    if previous_decode_end.is_some_and(|end| decode != end) {
        return Err(container("fragment decode timestamps are not contiguous"));
    }
    let mut cursor = SegmentCursor {
        decode,
        data_end: mdat.payload,
        min_pts: i64::MAX,
        max_pts_end: i64::MIN,
        intervals: Vec::new(),
        samples: Vec::new(),
    };
    for trun in boxes.iter().filter(|item| item.kind == *b"trun") {
        parse_run(trun.bytes(bytes), init, defaults, moof, mdat, &mut cursor)?;
    }
    if cursor.samples.is_empty() || !cursor.samples[0].keyframe {
        return Err(container("fragment has no independent random access point"));
    }
    cursor.intervals.sort_unstable();
    if cursor
        .intervals
        .windows(2)
        .any(|pair| pair[1].0 != pair[0].1)
    {
        return Err(container(
            "fragment presentation intervals are not contiguous",
        ));
    }
    if previous_presentation_end.is_some_and(|end| cursor.min_pts != end) {
        return Err(container(
            "fragment presentation timestamps are not contiguous",
        ));
    }
    Ok(Segment {
        samples: cursor.samples,
        decode_end: cursor.decode,
        presentation_start: cursor.min_pts,
        presentation_end: cursor.max_pts_end,
    })
}

fn parse_run(
    data: &[u8],
    init: FragmentTrack,
    defaults: SampleDefaults,
    moof: BoxRange,
    mdat: BoxRange,
    cursor: &mut SegmentCursor,
) -> Result<(), VideoError> {
    let mut f = Fields::new(data);
    let (version, flags) = f.fullbox()?;
    if version > 1 || flags & !0x0f05 != 0 || flags & 0x404 == 0x404 {
        return Err(container("unsupported fragment run fields"));
    }
    let count = usize::try_from(f.u32()?).map_err(|_| container("sample count overflow"))?;
    if count == 0
        || count
            > MAX_MEDIA_SAMPLES
                .saturating_sub(init.sample_count.saturating_add(cursor.samples.len()))
    {
        return Err(container("fragment exceeds sample budget"));
    }
    if flags & 0x01 != 0 {
        let offset = i32::from_be_bytes(f.take()?);
        let start = moof
            .start
            .checked_add_signed(offset as isize)
            .ok_or_else(|| container("fragment data offset overflow"))?;
        if start < cursor.data_end || start > mdat.end {
            return Err(container(
                "fragment run offset outside nonoverlapping mdat data",
            ));
        }
        cursor.data_end = start;
    } else if cursor.samples.is_empty() {
        return Err(container(
            "first fragment run requires moof-relative data offset",
        ));
    }
    let first_flags = if flags & 0x04 != 0 {
        Some(f.u32()?)
    } else {
        None
    };
    for index in 0..count {
        let duration = if flags & 0x100 != 0 {
            f.u32()?
        } else {
            defaults.duration
        };
        let size = if flags & 0x200 != 0 {
            f.u32()?
        } else {
            defaults.size
        };
        let sample_flags = if flags & 0x400 != 0 {
            f.u32()?
        } else if index == 0 {
            first_flags.unwrap_or(defaults.flags)
        } else {
            defaults.flags
        };
        let composition = if flags & 0x800 != 0 {
            let offset = f.take()?;
            if version == 0 {
                i64::from(u32::from_be_bytes(offset))
            } else {
                i64::from(i32::from_be_bytes(offset))
            }
        } else {
            0
        };
        if duration == 0 || size == 0 || size > MAX_SAMPLE_BYTES {
            return Err(container("invalid fragment sample size or duration"));
        }
        let end = cursor
            .data_end
            .checked_add(size as usize)
            .filter(|end| *end <= mdat.end)
            .ok_or_else(|| container("fragment sample overflows mdat"))?;
        let pts = i64::try_from(cursor.decode)
            .ok()
            .and_then(|tick| tick.checked_add(composition))
            .ok_or_else(|| container("fragment composition timestamp overflow"))?;
        let pts_end = pts
            .checked_add(i64::from(duration))
            .filter(|tick| tick.unsigned_abs() <= MAX_TIMELINE_TICKS)
            .ok_or_else(|| container("fragment presentation end exceeds exact tick budget"))?;
        let pts_seconds = pts as f64 / init.timescale as f64 + init.timeline_shift;
        if !pts_seconds.is_finite() || pts_seconds < 0.0 {
            return Err(container(
                "fragment has unsupported negative presentation timestamp",
            ));
        }
        cursor.intervals.push((pts, pts_end));
        cursor.min_pts = cursor.min_pts.min(pts);
        cursor.max_pts_end = cursor.max_pts_end.max(pts_end);
        cursor.samples.push(VideoSample {
            index: init.sample_count + cursor.samples.len(),
            offset: cursor.data_end as u64,
            size,
            decode_timestamp: cursor.decode as f64 / init.timescale as f64 + init.timeline_shift,
            composition_timestamp: pts_seconds,
            keyframe: sample_flags & 0x10000 == 0 && (sample_flags >> 24) & 3 != 1,
        });
        cursor.data_end = end;
        cursor.decode = cursor
            .decode
            .checked_add(u64::from(duration))
            .filter(|tick| *tick <= MAX_TIMELINE_TICKS)
            .ok_or_else(|| container("fragment decode timestamp overflow"))?;
    }
    f.finish()
}

#[path = "fragmented_audio.rs"]
mod audio;
pub use audio::{AacAccessUnit, FragmentedAacParser};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{FrameData, PlaybackSignal, VideoPipeline};
    use std::time::Duration;

    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/fragmented-avc-silent.mp4");

    fn ranges() -> (usize, usize) {
        let mut cursor = 0;
        let mut moov = None;
        while let Some(item) = box_at(FIXTURE, cursor, FIXTURE.len()).unwrap() {
            if item.kind == *b"moov" {
                moov = Some(item.end);
            }
            if item.kind == *b"mdat" {
                return (moov.unwrap(), item.end);
            }
            cursor = item.end;
        }
        panic!("fixture contains no initial media fragment");
    }

    #[test]
    fn actual_fragmented_parser_commits_only_complete_fragments_with_exact_sample_pts() {
        let (init_end, first_end) = ranges();
        let mut stream = FragmentedAvcParser::new();
        assert!(contains_fragment(FIXTURE));
        assert_eq!(stream.append(&FIXTURE[..7]).unwrap(), 0);
        assert!(stream.track().is_none());
        assert_eq!(stream.append(&FIXTURE[7..init_end]).unwrap(), 0);
        assert_eq!(stream.track().unwrap().info.sample_count, 0);
        // A complete moof plus partial mdat is not a committed segment.
        assert_eq!(stream.append(&FIXTURE[init_end..first_end - 1]).unwrap(), 0);
        assert_eq!(stream.track().unwrap().samples.len(), 0);
        assert_eq!(
            stream.append(&FIXTURE[first_end - 1..first_end]).unwrap(),
            12
        );
        assert!(stream.track().unwrap().info.duration_seconds.is_none());
        assert_eq!(stream.buffered_range(), Some((0.0, 2.0)));
        assert_eq!(stream.append(&FIXTURE[first_end..]).unwrap(), 12);
        assert_eq!(stream.buffered_range(), Some((0.0, 4.0)));
        stream.finish().unwrap();
        let track = stream.track().unwrap();
        assert_eq!((track.info.width, track.info.height), (96, 64));
        assert_eq!(track.info.timescale, 12_288);
        assert_eq!(track.info.sample_count, 24);
        // ffprobe -show_packets normalizes this signed-CTS fixture by
        // adding one frame to every presentation time. The W3C/ISO BMFF
        // timeline is raw tfdt + signed trun CTS: first sample = 0,
        // duration = 4 s. Compare the independent packet PTS relative to
        // ffprobe's reported first PTS, not its normalization heuristic.
        let pts_in_sixths = [
            1, 4, 2, 3, 7, 5, 6, 10, 8, 9, 12, 11, 13, 16, 14, 15, 19, 17, 18, 22, 20, 21, 24, 23,
        ];
        for (index, (sample, expected)) in track.samples.iter().zip(pts_in_sixths).enumerate() {
            assert_eq!(sample.index, index);
            assert!((sample.decode_timestamp - index as f64 / 6.0).abs() < 1e-9);
            assert!((sample.composition_timestamp - f64::from(expected - 1) / 6.0).abs() < 1e-9);
            assert_eq!(sample.keyframe, index % 12 == 0);
        }
        assert_eq!(
            (track.samples[0].offset, track.samples[0].size),
            (985, 2485)
        );
        assert_eq!(
            (track.samples[12].offset, track.samples[12].size),
            (9890, 2172)
        );
        assert_eq!(
            (track.samples[23].offset, track.samples[23].size),
            (17634, 402)
        );
        assert!((track.info.duration_seconds.unwrap() - 4.0).abs() < 1e-9);
        assert!(stream.append(&[]).is_err());
        // Chunk boundaries are arbitrary, not an assumption made by ffmpeg.
        let mut tiny = FragmentedAvcParser::new();
        for chunk in FIXTURE.chunks(37) {
            tiny.append(chunk).unwrap();
        }
        tiny.finish().unwrap();
        assert_eq!(tiny.track(), stream.track());
    }

    #[test]
    fn decoder_handoff_preserves_committed_samples_and_partial_pending_segment() {
        let (_, first_end) = ranges();
        let mut parser = FragmentedAvcParser::new();
        // Real append calls may split the init, complete the first segment
        // and leave the next moof header one byte short.
        for chunk in FIXTURE[..first_end + 7].chunks(31) {
            parser.append(chunk).unwrap();
        }
        assert_eq!(parser.track().unwrap().samples.len(), 12);
        let mut pipeline = VideoPipeline::from_fragmented_parser(parser).unwrap();
        assert_eq!(pipeline.fragmented_buffered_range(), Some((0.0, 2.0)));
        assert_eq!(
            pipeline
                .append_fragmented(&FIXTURE[first_end + 7..])
                .unwrap(),
            12
        );
        assert_eq!(pipeline.fragmented_buffered_range(), Some((0.0, 4.0)));
        pipeline.finish_fragmented().unwrap();
        let mut complete = VideoPipeline::open(FIXTURE).unwrap();
        assert_eq!(pipeline.track(), complete.track());

        let mut count = 0;
        loop {
            let handoff = pipeline.decode_next_frame().unwrap();
            let expected = complete.decode_next_frame().unwrap();
            assert_eq!(handoff, expected);
            if handoff.is_none() {
                break;
            }
            count += 1;
        }
        assert_eq!(count, 24);
        assert!(VideoPipeline::from_fragmented_parser(FragmentedAvcParser::new()).is_err());
    }

    #[test]
    fn incomplete_and_malformed_fragment_data_never_publishes_samples() {
        let (init_end, first_end) = ranges();
        let mut stream = FragmentedAvcParser::new();
        stream.append(&FIXTURE[..first_end - 1]).unwrap();
        assert!(stream.finish().is_err());
        assert_eq!(stream.track().unwrap().samples.len(), 0);

        let moof = box_at(FIXTURE, init_end, FIXTURE.len()).unwrap().unwrap();
        let traf = exactly_one(&children(FIXTURE, moof).unwrap(), *b"traf").unwrap();
        let boxes = children(FIXTURE, traf).unwrap();
        let trun = exactly_one(&boxes, *b"trun").unwrap();
        let tfhd = exactly_one(&boxes, *b"tfhd").unwrap();
        for (at, value) in [
            (trun.payload + 4, u32::MAX),        // excessive declared sample count
            (trun.payload + 8, u32::MAX),        // negative data offset into header
            (trun.payload + 8, i32::MAX as u32), // outside mdat
            (trun.payload + 12, 0x0001_0000),    // first sample is non-sync
            (tfhd.payload + 4, 999),             // unexpected track ID
            (tfhd.payload + 8, 0),               // zero sample duration
        ] {
            let mut bad = FIXTURE[..first_end].to_vec();
            bad[at..at + 4].copy_from_slice(&value.to_be_bytes());
            let mut parser = FragmentedAvcParser::new();
            assert!(parser.append(&bad).is_err(), "mutated field at {at}");
            assert_eq!(
                parser.track().unwrap().samples.len(),
                0,
                "mutated field at {at}"
            );
            assert!(parser.append(&FIXTURE[first_end..]).is_err());
        }

        let mut overlap = FragmentedAvcParser::new();
        overlap.append(&FIXTURE[..first_end]).unwrap();
        let second = box_at(FIXTURE, first_end, FIXTURE.len()).unwrap().unwrap();
        let second_traf = exactly_one(&children(FIXTURE, second).unwrap(), *b"traf").unwrap();
        let tfdt = exactly_one(&children(FIXTURE, second_traf).unwrap(), *b"tfdt").unwrap();
        let mut bad = FIXTURE[first_end..].to_vec();
        let time = tfdt.payload + 4 - first_end;
        bad[time..time + 8].copy_from_slice(&0u64.to_be_bytes());
        assert!(overlap.append(&bad).is_err());
        assert_eq!(overlap.track().unwrap().samples.len(), 12);
        let mut oversize = FragmentedAvcParser::new();
        assert!(oversize.append(&[0xff; 8]).is_err());
        assert!(
            FragmentedAvcParser::new()
                .append(&vec![0; MAX_MEDIA_BYTES + 1])
                .is_err()
        );
    }

    #[test]
    fn unsupported_hybrid_file_is_not_silently_truncated() {
        let (init_end, _) = ranges();
        let mut hybrid = include_bytes!("../../tests/fixtures/progressive-avc-silent.mp4").to_vec();
        hybrid.extend_from_slice(&FIXTURE[init_end..]);
        assert!(contains_fragment(&hybrid));
        assert!(VideoPipeline::open(&hybrid).is_err());
    }

    #[test]
    fn malformed_append_poisoned_pipeline_reports_decode_failure_not_eos() {
        let (init_end, first_end) = ranges();
        let mut stream = VideoPipeline::open_fragmented(&FIXTURE[..init_end]).unwrap();
        stream.start_playback();
        assert_eq!(
            stream
                .append_fragmented(&FIXTURE[init_end..first_end])
                .unwrap(),
            12
        );
        stream.advance_playback(Duration::from_millis(500), false);
        assert!(stream.append_fragmented(&[0xff; 8]).is_err());
        assert!(stream.decode_next_frame().is_err());
        assert_eq!(
            stream.advance_playback(Duration::from_millis(600), false),
            vec![PlaybackSignal::DecodeFailed]
        );
        assert_eq!(
            stream.advance_playback(Duration::from_millis(700), false),
            []
        );
        assert!(!stream.playback_ended());
    }

    #[test]
    fn real_fragmented_decoder_appends_incrementally_preserving_pixels_and_pts() {
        let (init_end, first_end) = ranges();
        let mut full = VideoPipeline::open(FIXTURE).expect("real complete fragmented AVC opens");
        let mut expected = Vec::new();
        while let Some(frame) = full.decode_next_frame().unwrap() {
            expected.push(frame);
        }
        assert_eq!(expected.len(), 24);
        for (index, frame) in expected.iter().enumerate() {
            assert!((frame.timestamp - index as f64 / 6.0).abs() < 1e-9);
        }
        // Independent ffmpeg decode, 96×64 RGB24, generic silent pattern.
        let references = [
            (0, 40, 40, [251, 249, 0]),
            (5, 40, 40, [2, 249, 227]),
            (11, 82, 6, [27, 53, 11]),
            (12, 40, 40, [0, 125, 252]),
            (18, 82, 6, [81, 28, 0]),
            (23, 70, 55, [253, 0, 251]),
        ];
        for (index, x, y, reference) in references {
            let FrameData::Rgba {
                width,
                height,
                bytes,
            } = &expected[index].data
            else {
                panic!("software decoder must return RGBA");
            };
            assert_eq!((*width, *height), (96, 64));
            let start = (y * 96 + x) * 4;
            for (&actual, reference) in bytes[start..start + 3].iter().zip(reference) {
                assert!(
                    actual.abs_diff(reference) <= 2,
                    "frame {index}: {actual} vs {reference}"
                );
            }
            assert_eq!(bytes[start + 3], 255);
        }
        let mut streaming = VideoPipeline::open_fragmented(&FIXTURE[..init_end]).unwrap();
        assert!(streaming.is_fragmented_open());
        assert!(streaming.decode_next_frame().unwrap().is_none());
        assert_eq!(
            streaming
                .append_fragmented(&FIXTURE[init_end..first_end - 1])
                .unwrap(),
            0
        );
        assert!(streaming.decode_next_frame().unwrap().is_none());
        assert_eq!(
            streaming
                .append_fragmented(&FIXTURE[first_end - 1..first_end])
                .unwrap(),
            12
        );
        let mut actual = Vec::new();
        while let Some(frame) = streaming.decode_next_frame().unwrap() {
            actual.push(frame);
        }
        assert!(!actual.is_empty() && actual.len() < 12);
        // Temporary lack of bytes must neither flush the decoder nor imply EOS.
        assert!(streaming.is_fragmented_open());
        assert!(streaming.decode_next_frame().unwrap().is_none());
        for chunk in FIXTURE[first_end..].chunks(59) {
            streaming.append_fragmented(chunk).unwrap();
        }
        while let Some(frame) = streaming.decode_next_frame().unwrap() {
            actual.push(frame);
        }
        assert!(actual.len() > 12 && actual.len() < 24);
        streaming.finish_fragmented().unwrap();
        while let Some(frame) = streaming.decode_next_frame().unwrap() {
            actual.push(frame);
        }
        assert_eq!(actual, expected);
        assert!(!streaming.is_fragmented_open());
        assert!(streaming.append_fragmented(&[]).is_err());
    }

    #[test]
    fn clock_stalls_on_missing_fragment_and_only_ends_after_explicit_finish() {
        let (init_end, first_end) = ranges();
        let mut stream = VideoPipeline::open_fragmented(&FIXTURE[..init_end]).unwrap();
        stream.start_playback();
        assert_eq!(stream.advance_playback(Duration::ZERO, false), []);
        assert!(stream.is_playing());
        assert!(!stream.playback_ended());
        stream
            .append_fragmented(&FIXTURE[init_end..first_end])
            .unwrap();
        for step in 1..=12 {
            let signals = stream.advance_playback(Duration::from_millis(step * 250), false);
            assert!(!signals.contains(&PlaybackSignal::Ended));
            assert!(!signals.contains(&PlaybackSignal::DecodeFailed));
        }
        let stalled = stream.published_position();
        assert!(stalled > 0.0 && stalled < 2.1, "position {stalled}");
        stream.advance_playback(Duration::from_millis(3250), false);
        assert_eq!(stream.published_position(), stalled);
        assert!(!stream.playback_ended());
        stream.append_fragmented(&FIXTURE[first_end..]).unwrap();
        stream.advance_playback(Duration::from_millis(3500), false);
        assert!(stream.published_position() > stalled);
        stream.finish_fragmented().unwrap();
        let mut ends = 0;
        for step in 15..=32 {
            let signals = stream.advance_playback(Duration::from_millis(step * 250), false);
            assert!(!signals.contains(&PlaybackSignal::DecodeFailed));
            ends += signals
                .iter()
                .filter(|signal| **signal == PlaybackSignal::Ended)
                .count();
        }
        assert_eq!(ends, 1);
        assert!(stream.playback_ended());
        assert!((stream.published_position() - 4.0).abs() < 1e-9);
    }
}
