//! Bounded, incremental `WebM` video demultiplexing groundwork.
//!
//! Follows the `WebM` MSE byte-stream structure:
//! <https://www.w3.org/TR/mse-byte-stream-format-webm/>.
//! The default path does not advertise `WebM`. Only the explicitly opted-in
//! Linux native AV1 worker connects this parser to MSE `SourceBuffer`;
//! VP9 pixel decoding and audio remain separate milestones. The supported
//! initial subset is a single video
//! track, complete finite or unknown-sized clusters, non-laced block samples,
//! no encryption, no track changes, and bounded nondecreasing timestamps.

use super::VideoError;

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_SAMPLE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CODEC_PRIVATE: usize = 1024 * 1024;
const MAX_LEVEL_ELEMENTS: usize = 8192;
const MAX_SAMPLES: usize = 120_000;
const MAX_TIMESTAMP_NS: u64 = (1 << 53) - 1;
const MAX_PIXELS: u32 = 4096 * 2160;

const EBML: u64 = 0x1a45_dfa3;
const SEGMENT: u64 = 0x1853_8067;
const INFO: u64 = 0x1549_a966;
const TRACKS: u64 = 0x1654_ae6b;
const CLUSTER: u64 = 0x1f43_b675;
const CUES: u64 = 0x1c53_bb6b;
const CHAPTERS: u64 = 0x1043_a770;
const TAGS: u64 = 0x1254_c367;
const SEEK_HEAD: u64 = 0x114d_9b74;
const ATTACHMENTS: u64 = 0x1941_a469;
const SIMPLE_BLOCK: u64 = 0xa3;
const BLOCK_GROUP: u64 = 0xa0;

fn invalid(message: &str) -> VideoError {
    VideoError::Container(message.to_owned())
}

fn unsupported(message: &str) -> VideoError {
    VideoError::UnsupportedCodec(message.to_owned())
}

fn reserve_bounded<T>(vec: &mut Vec<T>, additional: usize, max: usize) -> Result<(), VideoError> {
    let needed = vec
        .len()
        .checked_add(additional)
        .filter(|n| *n <= max)
        .ok_or_else(|| invalid("WebM allocation exceeds budget"))?;
    if needed > vec.capacity() {
        let target = vec.capacity().saturating_mul(2).max(needed).min(max);
        vec.try_reserve_exact(target - vec.len())
            .map_err(|_| invalid("WebM allocation failed"))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Vint {
    value: u64,
    width: usize,
    unknown: bool,
}

/// EBML IDs retain the width marker, while sizes/track-number VINTs remove it.
/// A partial header differs from an invalid zero-prefix.
fn vint(bytes: &[u8], element_id: bool) -> Result<Option<Vint>, VideoError> {
    let Some(&first) = bytes.first() else {
        return Ok(None);
    };
    if first == 0 {
        return Err(invalid("invalid EBML VINT prefix"));
    }
    let width = first.leading_zeros() as usize + 1;
    if element_id && width > 4 {
        return Err(invalid("EBML element ID exceeds four bytes"));
    }
    let Some(field) = bytes.get(..width) else {
        return Ok(None);
    };
    let marker = 0x80_u8 >> (width - 1);
    let mut value = u64::from(if element_id { first } else { first & !marker });
    for &byte in &field[1..] {
        value = (value << 8) | u64::from(byte);
    }
    let unknown = !element_id && value == (1_u64 << (7 * width)) - 1;
    Ok(Some(Vint {
        value,
        width,
        unknown,
    }))
}

#[derive(Clone, Copy, Debug)]
struct Element {
    id: u64,
    payload: usize,
    end: Option<usize>,
}

/// Parse the header without requiring its complete payload. A known size
/// exceeding the hard byte budget is a malformed stream, not partial input.
fn element_at(bytes: &[u8], start: usize) -> Result<Option<Element>, VideoError> {
    let rest = bytes
        .get(start..)
        .ok_or_else(|| invalid("invalid EBML offset"))?;
    let Some(id) = vint(rest, true)? else {
        return Ok(None);
    };
    let Some(size) = vint(&rest[id.width..], false)? else {
        return Ok(None);
    };
    let payload = start
        .checked_add(id.width)
        .and_then(|n| n.checked_add(size.width))
        .ok_or_else(|| invalid("EBML header offset overflow"))?;
    let end = if size.unknown {
        None
    } else {
        let length = usize::try_from(size.value).map_err(|_| invalid("EBML size overflow"))?;
        let end = payload
            .checked_add(length)
            .filter(|end| *end <= MAX_BYTES)
            .ok_or_else(|| invalid("EBML declared size exceeds byte budget"))?;
        Some(end)
    };
    Ok(Some(Element {
        id: id.value,
        payload,
        end,
    }))
}

fn complete_children(bytes: &[u8], start: usize, end: usize) -> Result<Vec<Element>, VideoError> {
    if start > end || end > bytes.len() {
        return Err(invalid("invalid EBML child range"));
    }
    let mut cursor = start;
    let mut children = Vec::new();
    while cursor < end {
        if children.len() >= MAX_LEVEL_ELEMENTS {
            return Err(invalid("too many EBML children"));
        }
        let child = element_at(&bytes[..end], cursor)?
            .ok_or_else(|| invalid("truncated EBML child header"))?;
        let child_end = child
            .end
            .filter(|limit| *limit <= end)
            .ok_or_else(|| invalid("unknown or truncated nested EBML element"))?;
        cursor = child_end;
        children.push(child);
    }
    Ok(children)
}

fn one(children: &[Element], id: u64) -> Result<Option<Element>, VideoError> {
    let mut found = children.iter().filter(|e| e.id == id);
    let item = found.next().copied();
    if found.next().is_some() {
        return Err(invalid("duplicate WebM structural field"));
    }
    Ok(item)
}

fn required(children: &[Element], id: u64) -> Result<Element, VideoError> {
    one(children, id)?.ok_or_else(|| invalid("required WebM structural field missing"))
}

fn payload(bytes: &[u8], item: Element) -> &[u8] {
    &bytes[item.payload..item.end.expect("complete child")]
}

fn uint(bytes: &[u8], item: Element) -> Result<u64, VideoError> {
    let data = payload(bytes, item);
    if !(1..=8).contains(&data.len()) {
        return Err(invalid("invalid EBML unsigned integer width"));
    }
    Ok(data
        .iter()
        .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte)))
}

/// Recognized `WebM` video codec identity. This is demux metadata, not playback support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebmCodec {
    /// VP9 video track.
    Vp9,
    /// AV1 video track.
    Av1,
}

/// Checked metadata from the single `WebM` video track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebmTrack {
    /// Codec signaled by the container.
    pub codec: WebmCodec,
    /// Unique positive track number.
    pub number: u64,
    /// Pixel width, before presentation scaling.
    pub width: u32,
    /// Pixel height, before presentation scaling.
    pub height: u32,
    /// Nanoseconds per timestamp tick.
    pub timecode_scale_ns: u64,
    /// Optional default sample duration in nanoseconds.
    pub default_duration_ns: Option<u64>,
    /// Bounded codec initialization bytes, if present.
    pub codec_private: Vec<u8>,
}

/// One complete non-laced `WebM` block payload with exact integer timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebmSample {
    /// Decode order in the stream.
    pub index: usize,
    /// Absolute byte offset in retained input.
    pub offset: usize,
    /// Payload byte length.
    pub size: usize,
    /// Presentation timestamp in nanoseconds.
    pub timestamp_ns: u64,
    /// Random access point signaled by the container.
    pub keyframe: bool,
    /// Invisible coded picture, which must not be presented.
    pub invisible: bool,
}

fn parse_track(bytes: &[u8], tracks: Element, scale: u64) -> Result<WebmTrack, VideoError> {
    let children = complete_children(bytes, tracks.payload, tracks.end.unwrap())?;
    let entry = required(&children, 0xae)?;
    let fields = complete_children(bytes, entry.payload, entry.end.unwrap())?;
    if uint(bytes, required(&fields, 0x83)?)? != 1 {
        return Err(unsupported("only one WebM video track is accepted"));
    }
    if one(&fields, 0x6d80)?.is_some() {
        return Err(unsupported(
            "WebM content encodings/encryption are not supported",
        ));
    }
    let number = uint(bytes, required(&fields, 0xd7)?)?;
    if number == 0 {
        return Err(invalid("WebM track number must be positive"));
    }
    let codec = match payload(bytes, required(&fields, 0x86)?) {
        b"V_VP9" => WebmCodec::Vp9,
        b"V_AV1" => WebmCodec::Av1,
        _ => return Err(unsupported("WebM video codec is not VP9 or AV1")),
    };
    let config = one(&fields, 0x63a2)?.map_or(&[][..], |item| payload(bytes, item));
    if config.len() > MAX_CODEC_PRIVATE {
        return Err(invalid("WebM codec private exceeds size budget"));
    }
    let video = required(&fields, 0xe0)?;
    let video_fields = complete_children(bytes, video.payload, video.end.unwrap())?;
    let dim = |id| {
        u32::try_from(uint(bytes, required(&video_fields, id)?)?)
            .map_err(|_| invalid("WebM pixel dimension overflow"))
    };
    let width = dim(0xb0)?;
    let height = dim(0xba)?;
    if width == 0
        || height == 0
        || width > 4096
        || height > 4096
        || width.checked_mul(height).is_none_or(|n| n > MAX_PIXELS)
    {
        return Err(unsupported("WebM video dimensions exceed budget"));
    }
    for crop in [0x54aa, 0x54bb, 0x54cc, 0x54dd] {
        if let Some(item) = one(&video_fields, crop)?
            && uint(bytes, item)? != 0
        {
            return Err(unsupported("WebM cropping is not yet supported"));
        }
    }
    let default_duration_ns = one(&fields, 0x0023_e383)?
        .map(|item| uint(bytes, item))
        .transpose()?;
    if default_duration_ns.is_some_and(|n| n == 0 || n > MAX_TIMESTAMP_NS) {
        return Err(invalid("invalid WebM default duration"));
    }
    Ok(WebmTrack {
        codec,
        number,
        width,
        height,
        timecode_scale_ns: scale,
        default_duration_ns,
        codec_private: config.to_vec(),
    })
}

fn level_one(id: u64) -> bool {
    matches!(
        id,
        EBML | SEGMENT | INFO | TRACKS | CLUSTER | CUES | CHAPTERS | TAGS | SEEK_HEAD | ATTACHMENTS
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum InputState {
    #[default]
    Ebml,
    Segment,
    Body,
    Failed,
    Finished,
}

#[derive(Clone, Copy, Debug)]
struct ClusterScan {
    start: usize,
    cursor: usize,
    children: usize,
}

/// Incremental bounded `WebM` input. The parser retains source bytes for sample
/// offsets and only commits complete clusters; errors poison the parser.
#[derive(Default)]
pub struct WebmParser {
    bytes: Vec<u8>,
    cursor: usize,
    top_elements: usize,
    state: InputState,
    unknown_scan: Option<ClusterScan>,
    segment_end: Option<usize>,
    timecode_scale_ns: Option<u64>,
    track: Option<WebmTrack>,
    samples: Vec<WebmSample>,
}

impl WebmParser {
    /// New empty parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Initialized video metadata, if complete.
    #[must_use]
    pub const fn track(&self) -> Option<&WebmTrack> {
        self.track.as_ref()
    }

    /// Samples committed by complete clusters.
    #[must_use]
    pub fn samples(&self) -> &[WebmSample] {
        &self.samples
    }

    /// Retained source bytes, for checked sample offsets.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Append another bounded byte chunk.
    ///
    /// # Errors
    /// Invalid EBML structure, unsupported stream features, or exceeded
    /// resource budgets; a failed parser is permanently poisoned.
    pub fn append(&mut self, data: &[u8]) -> Result<(), VideoError> {
        if matches!(self.state, InputState::Failed | InputState::Finished) {
            return Err(invalid("WebM stream is not appendable"));
        }
        let result = self.append_inner(data);
        if result.is_err() {
            self.state = InputState::Failed;
        }
        result
    }

    fn append_inner(&mut self, data: &[u8]) -> Result<(), VideoError> {
        reserve_bounded(&mut self.bytes, data.len(), MAX_BYTES)?;
        self.bytes.extend_from_slice(data);
        self.parse_available(false)
    }

    /// Finalize the input and resolve a final unknown-sized cluster.
    ///
    /// # Errors
    /// Truncated structure, missing required initialization or no samples.
    pub fn finish(&mut self) -> Result<(), VideoError> {
        if matches!(self.state, InputState::Failed | InputState::Finished) {
            return Err(invalid("WebM stream cannot finish"));
        }
        let result = self.parse_available(true).and_then(|()| {
            if self.cursor != self.bytes.len()
                || self.segment_end.is_some_and(|n| n != self.cursor)
                || self.track.is_none()
                || self.samples.is_empty()
            {
                Err(invalid("incomplete WebM stream"))
            } else {
                Ok(())
            }
        });
        self.state = if result.is_ok() {
            InputState::Finished
        } else {
            InputState::Failed
        };
        result
    }

    fn parse_available(&mut self, eof: bool) -> Result<(), VideoError> {
        loop {
            if self.segment_end.is_some_and(|end| self.bytes.len() > end) {
                return Err(invalid("bytes beyond known WebM segment"));
            }
            let Some(item) = element_at(&self.bytes, self.cursor)? else {
                return Ok(());
            };
            if self.state == InputState::Ebml {
                if item.id != EBML {
                    return Err(invalid("WebM must start with EBML header"));
                }
                let end = item
                    .end
                    .ok_or_else(|| invalid("unknown EBML header size"))?;
                if end > self.bytes.len() {
                    return Ok(());
                }
                let fields = complete_children(&self.bytes, item.payload, end)?;
                if payload(&self.bytes, required(&fields, 0x4282)?) != b"webm" {
                    return Err(unsupported("EBML document type is not WebM"));
                }
                self.state = InputState::Segment;
                self.cursor = end;
                continue;
            }
            if self.state == InputState::Segment {
                if item.id != SEGMENT {
                    return Err(invalid("EBML header must precede Segment"));
                }
                self.state = InputState::Body;
                self.segment_end = item.end;
                self.cursor = item.payload;
                continue;
            }
            if item.id == SEGMENT || item.id == EBML {
                return Err(unsupported("WebM reinitialization is not yet supported"));
            }
            let end = match item.end {
                Some(end) if end <= self.bytes.len() => end,
                Some(_) => return Ok(()),
                None if item.id == CLUSTER => {
                    let Some(end) = self.unknown_cluster_end(item.payload, eof)? else {
                        return Ok(());
                    };
                    end
                }
                None => return Err(invalid("unknown EBML size outside Segment or Cluster")),
            };
            if self.segment_end.is_some_and(|limit| end > limit) {
                return Err(invalid("WebM element crosses Segment end"));
            }
            self.top_elements += 1;
            if self.top_elements > MAX_LEVEL_ELEMENTS {
                return Err(invalid("too many WebM top-level elements"));
            }
            match item.id {
                INFO => {
                    if self.timecode_scale_ns.is_some() || self.track.is_some() {
                        return Err(invalid("duplicate or out-of-order WebM Info"));
                    }
                    let fields = complete_children(&self.bytes, item.payload, end)?;
                    let scale = one(&fields, 0x002a_d7b1)?
                        .map(|e| uint(&self.bytes, e))
                        .transpose()?
                        .unwrap_or(1_000_000);
                    if !(1..=1_000_000_000).contains(&scale) {
                        return Err(invalid("WebM TimecodeScale exceeds bound"));
                    }
                    self.timecode_scale_ns = Some(scale);
                }
                TRACKS => {
                    if self.track.is_some() {
                        return Err(unsupported("WebM track reinitialization is not supported"));
                    }
                    let scale = self
                        .timecode_scale_ns
                        .ok_or_else(|| invalid("WebM Tracks precede Info"))?;
                    self.track = Some(parse_track(&self.bytes, item, scale)?);
                }
                CLUSTER => {
                    if self.track.is_none() {
                        return Err(invalid("WebM Cluster precedes initialization"));
                    }
                    self.commit_cluster(item.payload, end)?;
                }
                _ => {} // bounded known-size EBML level-one padding/index metadata
            }
            self.cursor = end;
        }
    }

    fn unknown_cluster_end(
        &mut self,
        start: usize,
        eof: bool,
    ) -> Result<Option<usize>, VideoError> {
        // Remember the last complete child so tiny appends never rescan the
        // whole unknown-sized cluster. Reparse only one partial header/data.
        let mut scan = self
            .unknown_scan
            .take()
            .filter(|scan| scan.start == start)
            .unwrap_or(ClusterScan {
                start,
                cursor: start,
                children: 0,
            });
        loop {
            if scan.cursor == self.bytes.len() {
                if eof {
                    return Ok(Some(scan.cursor));
                }
                self.unknown_scan = Some(scan);
                return Ok(None);
            }
            let Some(item) = element_at(&self.bytes, scan.cursor)? else {
                if eof {
                    return Err(invalid("truncated unknown Cluster header"));
                }
                self.unknown_scan = Some(scan);
                return Ok(None);
            };
            if level_one(item.id) {
                return Ok(Some(scan.cursor));
            }
            let end = item
                .end
                .ok_or_else(|| invalid("unknown size inside WebM Cluster"))?;
            if end > self.bytes.len() {
                if eof {
                    return Err(invalid("truncated unknown Cluster data"));
                }
                self.unknown_scan = Some(scan);
                return Ok(None);
            }
            scan.children += 1;
            if scan.children > MAX_LEVEL_ELEMENTS {
                return Err(invalid("too many elements in unknown WebM Cluster"));
            }
            scan.cursor = end;
        }
    }

    fn commit_cluster(&mut self, start: usize, end: usize) -> Result<(), VideoError> {
        let track = self.track.as_ref().expect("cluster after init");
        let children = complete_children(&self.bytes, start, end)?;
        let mut timestamp = None;
        let mut committed = Vec::new();
        let mut previous = self.samples.last().map(|s| s.timestamp_ns);
        for item in children {
            if item.id == 0xe7 {
                if timestamp.is_some() {
                    return Err(invalid("duplicate WebM Cluster timestamp"));
                }
                timestamp = Some(uint(&self.bytes, item)?);
                continue;
            }
            let (block, group_keyframe) = match item.id {
                SIMPLE_BLOCK => (item, None),
                BLOCK_GROUP => {
                    let children = complete_children(&self.bytes, item.payload, item.end.unwrap())?;
                    let block = required(&children, 0xa1)?;
                    if children
                        .iter()
                        .any(|item| matches!(item.id, 0xa4 | 0x75a1 | 0x75a2))
                    {
                        return Err(unsupported(
                            "WebM block state/additions/padding are not yet supported",
                        ));
                    }
                    let independent = !children.iter().any(|e| e.id == 0xfb);
                    (block, Some(independent))
                }
                _ => continue,
            };
            let timecode =
                timestamp.ok_or_else(|| invalid("WebM block precedes Cluster timestamp"))?;
            let sample = parse_block(
                &self.bytes,
                block,
                group_keyframe,
                track,
                timecode,
                self.samples.len() + committed.len(),
            )?;
            if previous.is_some_and(|value| sample.timestamp_ns < value) {
                return Err(invalid("nonmonotone WebM presentation timestamps"));
            }
            if self.samples.len() + committed.len() >= MAX_SAMPLES {
                return Err(invalid("WebM sample count exceeds budget"));
            }
            previous = Some(sample.timestamp_ns);
            committed.push(sample);
        }
        if timestamp.is_none() || committed.is_empty() {
            return Err(invalid("WebM Cluster needs timestamp and video block"));
        }
        if self.samples.is_empty() && !committed[0].keyframe {
            return Err(unsupported(
                "first WebM Cluster must begin at random access",
            ));
        }
        reserve_bounded(&mut self.samples, committed.len(), MAX_SAMPLES)?;
        self.samples.extend(committed);
        Ok(())
    }
}

fn parse_block(
    bytes: &[u8],
    block: Element,
    group_keyframe: Option<bool>,
    track: &WebmTrack,
    timecode: u64,
    index: usize,
) -> Result<WebmSample, VideoError> {
    let data = payload(bytes, block);
    let number = vint(data, false)?
        .filter(|v| !v.unknown)
        .ok_or_else(|| invalid("invalid WebM block track number"))?;
    if number.value != track.number {
        return Err(unsupported("WebM block belongs to unexpected track"));
    }
    let header = number.width + 3;
    if data.len() <= header {
        return Err(invalid("empty or truncated WebM block"));
    }
    let relative = i16::from_be_bytes(data[number.width..number.width + 2].try_into().unwrap());
    let flags = data[number.width + 2];
    if flags & 0x06 != 0 {
        return Err(unsupported("WebM block lacing is not yet supported"));
    }
    let ticks = timecode
        .checked_add_signed(i64::from(relative))
        .ok_or_else(|| invalid("WebM block timestamp underflow/overflow"))?;
    let timestamp_ns = ticks
        .checked_mul(track.timecode_scale_ns)
        .filter(|n| *n <= MAX_TIMESTAMP_NS)
        .ok_or_else(|| invalid("WebM timestamp exceeds exact budget"))?;
    let size = data.len() - header;
    if size > MAX_SAMPLE_BYTES {
        return Err(invalid("WebM block exceeds sample size budget"));
    }
    Ok(WebmSample {
        index,
        offset: block.payload + header,
        size,
        timestamp_ns,
        keyframe: group_keyframe.unwrap_or(flags & 0x80 != 0),
        invisible: flags & 0x08 != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    const VP9: &[u8] = include_bytes!("../../tests/fixtures/webm-vp9-silent.webm");

    const VP9_ORACLE: &[(usize, &str)] = &[
        (
            440,
            "3e9e7ec93dd85f10eb85af8dc41f2d3efb183716357be83380828ae709480970",
        ),
        (
            1816,
            "b5a9605405e121b405d943bc81e5aefe1f0bc32bbf1322c982386bc609b4cf2e",
        ),
        (
            1877,
            "165de1a05d5cebde3342755afbab42bcff54d4685de8f5106dc7349985cf58b0",
        ),
        (
            1917,
            "eb710ee766ada7d941cef1d1be6b08e4fbf1c41aadefb5c3e32f8df2b6af7d98",
        ),
        (
            1959,
            "a38e9f6a4154c440de48076caa23833f3627b6d0f4046d73c36abc918cc325d1",
        ),
        (
            3352,
            "904520faa884af0902a7c25222ac8513958af3219aa09e87bd47ac67fb3fc0ae",
        ),
        (
            3389,
            "9d4cfcd33d5344f8f1cf7a3cd4d2e80b73f21de8ebcfc1c99af8b4d7f8e21c50",
        ),
        (
            3437,
            "9dbf5e7408ae6a75d98495bac5088fa26c893152a56fbaa0d7280221c76f09b4",
        ),
    ];

    const AV1_ORACLE: &[(usize, &str)] = &[
        (
            986,
            "971aa0336a39944741d42f0e975f03605152bda5c740b3923a48099da1676883",
        ),
        (
            1505,
            "8108380ac1bd67aeac65bf7dce2d872ab8a6d35eaa097bca8360610ce4865096",
        ),
        (
            1582,
            "8768fb3e18f629cba330498a034c981bcb8ff386aea6afc1a11885476d955eca",
        ),
        (
            2035,
            "b4d4e8319fb321d7a7e5c4e2e57d0a81d1779d720e20ffcbe4e1fce2f012e81c",
        ),
    ];

    #[test]
    fn actual_silent_vp9_packets_match_independent_ffprobe_for_partial_appends() {
        for chunk in [1, 7, 257, VP9.len()] {
            let mut parser = WebmParser::new();
            for data in VP9.chunks(chunk) {
                parser.append(data).unwrap();
            }
            parser.finish().unwrap();
            let track = parser.track().unwrap();
            assert_eq!(
                (
                    track.codec,
                    track.width,
                    track.height,
                    track.timecode_scale_ns
                ),
                (WebmCodec::Vp9, 64, 48, 1_000_000)
            );
            let sizes = [1370, 55, 34, 35, 1377, 31, 42, 42];
            assert_eq!(parser.samples().len(), sizes.len());
            for (i, (sample, size)) in parser.samples().iter().zip(sizes).enumerate() {
                assert_eq!(
                    (
                        sample.index,
                        sample.size,
                        sample.timestamp_ns,
                        sample.keyframe
                    ),
                    (i, size, i as u64 * 125_000_000, i % 4 == 0)
                );
                assert_eq!(sample.offset, VP9_ORACLE[i].0);
                assert!(!sample.invisible);
                assert_eq!(
                    format!(
                        "{:x}",
                        Sha256::digest(&parser.bytes()[sample.offset..sample.offset + sample.size])
                    ),
                    VP9_ORACLE[i].1
                );
            }
        }
    }

    #[test]
    fn actual_silent_av1_track_and_codec_private_match_independent_ffprobe() {
        const AV1: &[u8] = include_bytes!("../../tests/fixtures/webm-av1-silent.webm");
        let mut parser = WebmParser::new();
        for chunk in AV1.chunks(13) {
            parser.append(chunk).unwrap();
        }
        parser.finish().unwrap();
        let track = parser.track().unwrap();
        assert_eq!(
            (
                track.codec,
                track.width,
                track.height,
                track.codec_private.len()
            ),
            (WebmCodec::Av1, 64, 48, 16)
        );
        let expected = [
            (513, 0, true),
            (70, 250_000_000, false),
            (438, 500_000_000, true),
            (76, 750_000_000, false),
        ];
        assert_eq!(
            parser
                .samples()
                .iter()
                .map(|s| (s.size, s.timestamp_ns, s.keyframe))
                .collect::<Vec<_>>(),
            expected
        );
        for (sample, &(offset, hash)) in parser.samples().iter().zip(AV1_ORACLE) {
            assert_eq!(sample.offset, offset);
            assert!(!sample.invisible);
            assert_eq!(
                format!(
                    "{:x}",
                    Sha256::digest(&parser.bytes()[offset..offset + sample.size])
                ),
                hash
            );
        }
    }

    #[test]
    fn unknown_cluster_sizes_resolve_only_at_next_element_header_or_eof() {
        let mut bytes = VP9.to_vec();
        let ebml = element_at(&bytes, 0).unwrap().unwrap();
        let segment = element_at(&bytes, ebml.end.unwrap()).unwrap().unwrap();
        let mut cursor = segment.payload;
        let mut clusters = 0;
        while cursor < bytes.len() {
            let item = element_at(&bytes, cursor).unwrap().unwrap();
            let end = item.end.unwrap();
            if item.id == CLUSTER {
                let size_start = cursor + 4;
                let width = item.payload - size_start;
                let marker = 0x80_u8 >> (width - 1);
                bytes[size_start] = marker | (marker - 1);
                bytes[size_start + 1..item.payload].fill(0xff);
                clusters += 1;
            }
            cursor = end;
        }
        assert!(clusters >= 2);
        let mut original = WebmParser::new();
        original.append(VP9).unwrap();
        original.finish().unwrap();
        let mut changed = WebmParser::new();
        for chunk in bytes.chunks(1) {
            changed.append(chunk).unwrap();
        }
        assert!(changed.samples().len() < original.samples().len());
        changed.finish().unwrap();
        assert_eq!(changed.samples(), original.samples());
    }

    #[test]
    fn negative_block_timestamp_rejects_actual_cluster_atomically() {
        let mut parser = WebmParser::new();
        parser.append(VP9).unwrap();
        parser.finish().unwrap();
        let mut bad = VP9.to_vec();
        let start = parser.samples()[0].offset;
        bad[start - 3..start - 1].copy_from_slice(&(-1_i16).to_be_bytes());
        let mut parser = WebmParser::new();
        assert!(parser.append(&bad).and_then(|()| parser.finish()).is_err());
        assert_eq!(parser.samples(), []);
    }

    #[test]
    fn invalid_vint_and_excessive_declared_size_fail_closed() {
        assert!(vint(&[0], false).is_err());
        assert!(vint(&[1], false).unwrap().is_none());
        assert!(vint(&[0xff], false).unwrap().unwrap().unknown);
        assert!(vint(&[8, 0, 0, 0, 0], true).is_err());
        assert!(element_at(&[0xec, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe], 0).is_err());
        let mut parser = WebmParser::new();
        assert!(parser.append(&[0]).is_err());
        assert!(parser.append(VP9).is_err());
    }

    #[test]
    fn truncated_or_laced_actual_source_never_completes() {
        let mut parser = WebmParser::new();
        parser.append(&VP9[..VP9.len() - 1]).unwrap();
        assert!(parser.finish().is_err());
        let mut valid = WebmParser::new();
        valid.append(VP9).unwrap();
        valid.finish().unwrap();
        let first = valid.samples()[0];
        let mut laced = VP9.to_vec();
        laced[first.offset - 1] |= 0x02;
        let mut parser = WebmParser::new();
        assert!(
            parser
                .append(&laced)
                .and_then(|()| parser.finish())
                .is_err()
        );
        assert!(parser.samples().is_empty(), "cluster commit must be atomic");
    }
}
