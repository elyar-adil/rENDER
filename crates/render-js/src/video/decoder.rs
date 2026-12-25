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

//! Decoder backend boundary for the video pipeline.
//!
//! Pure-Rust software decoding behind the existing decoder interface.
//! The selected backend accepts bounded progressive 8-bit 4:2:0 AVC.
//! The metadata-aware reorder queue keeps MP4 presentation timestamps tied
//! to pictures even when B-frames and delayed output are present.

use crate::video::FrameData;
use crate::video::VideoError;
use crate::video::VideoSample;
use crate::video::avc::{
    AvcDecoderConfig, MAX_ACCESS_UNIT_BYTES, MAX_NALS_PER_SAMPLE, SeqParameterSet,
    parse_seq_parameter_set,
};
use ps_rust_h264::decoder::{Decoder, Frame};
use ps_rust_h264::nal::{NalUnitType, parse_annex_b};
use std::time::{Duration, Instant};

/// One decoded picture with its exact original MP4 sample timing.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedPicture {
    /// Pixel payload of the picture.
    pub data: FrameData,
    /// Original container timing, carried through decoder delay and reorder.
    pub sample: VideoSample,
}

/// Pixel decode backend for one configured track.
pub trait VideoDecoder {
    /// Prepare the decoder for a track. Called once before the first
    /// `decode` of a stream.
    ///
    /// # Errors
    ///
    /// Backend-specific; the pipeline propagates the error to the element.
    fn configure(&mut self, config: &AvcDecoderConfig) -> Result<(), VideoError>;

    /// Decode one Annex-B access unit (SPS/PPS may be in-band).
    ///
    /// Returns pictures with their original sample timing; the pipeline
    /// reorders them using the container's exact presentation timeline.
    ///
    /// # Errors
    ///
    /// Backend-specific decode failures.
    fn decode(
        &mut self,
        access_unit: &[u8],
        sample: VideoSample,
    ) -> Result<Vec<DecodedPicture>, VideoError>;

    /// Drain buffered pictures at end of stream. The default returns
    /// nothing.
    ///
    /// # Errors
    ///
    /// Backend-specific flush failures.
    fn flush(&mut self) -> Result<Vec<DecodedPicture>, VideoError> {
        Ok(Vec::new())
    }
}

/// Phase-1 stand-in for a real H.264 pixel decoder.
///
/// Explicit negative backend for error handling tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaceholderDecoder;

impl PlaceholderDecoder {
    /// A placeholder decoder has no configuration state.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl VideoDecoder for PlaceholderDecoder {
    fn configure(&mut self, _config: &AvcDecoderConfig) -> Result<(), VideoError> {
        Err(VideoError::DecoderUnavailable)
    }

    fn decode(
        &mut self,
        _access_unit: &[u8],
        _sample: VideoSample,
    ) -> Result<Vec<DecodedPicture>, VideoError> {
        Err(VideoError::DecoderUnavailable)
    }
}

/// Checked coded limits before any backend allocation. Only the native
/// background worker may opt into UHD after reserving its process-wide tier.
/// Synchronous/headless decoding preserves the original 1080 limits.
const LOW_CODED_PIXELS: u32 = 1920 * 1088;
const UHD_CODED_PIXELS: u32 = 4096 * 2160;
const MAX_REFERENCE_FRAMES: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DecodeLimits {
    max_pixels: u32,
    max_edge: u32,
    picture_bytes: usize,
}
const LOW_LIMITS: DecodeLimits = DecodeLimits {
    max_pixels: LOW_CODED_PIXELS,
    max_edge: 2048,
    picture_bytes: 64 * 1024 * 1024,
};
const UHD_LIMITS: DecodeLimits = DecodeLimits {
    max_pixels: UHD_CODED_PIXELS,
    max_edge: 4096,
    picture_bytes: 128 * 1024 * 1024,
};

impl DecodeLimits {
    fn coded_pixels(self, width: u32, height: u32) -> Option<u32> {
        if width == 0 || height == 0 || width > self.max_edge || height > self.max_edge {
            return None;
        }
        width
            .checked_mul(height)
            .filter(|pixels| *pixels <= self.max_pixels)
    }
}

/// Per-native-worker immutable reservation contract, derived from all avcC
/// SPS records before spawning. Unknown in-band configuration starts low and
/// cannot grow beyond its reserved tier later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NativeDecodeBudget {
    limits: DecodeLimits,
    planar_output: bool,
    pub(super) picture_bytes: usize,
    pub(super) result_bytes: usize,
}

impl NativeDecodeBudget {
    pub(super) fn from_config(config: &AvcDecoderConfig) -> Result<Self, VideoError> {
        // Diagnostic packed mode is reserved only for the existing low tier;
        // never accidentally allocate a 4K full RGBA control frame.
        Self::for_output(
            config,
            std::env::var_os("RENDER_VIDEO_PACKED_SOURCE").is_none(),
        )
    }

    fn for_output(config: &AvcDecoderConfig, planar_output: bool) -> Result<Self, VideoError> {
        if config
            .sequence_parameters
            .len()
            .checked_add(config.picture_parameters.len())
            .is_none_or(|count| count > MAX_NALS_PER_SAMPLE)
            || config
                .sequence_parameters
                .iter()
                .chain(&config.picture_parameters)
                .any(Vec::is_empty)
        {
            return Err(VideoError::Bitstream(
                "AVC native parameter set count or empty NAL exceeds bound".into(),
            ));
        }
        let parameter_bytes = config
            .sequence_parameters
            .iter()
            .chain(&config.picture_parameters)
            .try_fold(0usize, |total, nal| {
                total.checked_add(nal.len())?.checked_add(4)
            });
        if parameter_bytes.is_none_or(|bytes| bytes > 1024 * 1024) {
            return Err(VideoError::Bitstream(
                "AVC parameter sets exceed native configuration budget".into(),
            ));
        }
        let mut limits = LOW_LIMITS;
        for parameters in &config.sequence_parameters {
            if parameters.len() > 65536 {
                return Err(VideoError::Bitstream("AVC SPS exceeds size budget".into()));
            }
            let info = parse_seq_parameter_set(parameters)?;
            let tier = if LOW_LIMITS
                .coded_pixels(info.coded_width, info.coded_height)
                .is_none()
            {
                UHD_LIMITS
            } else {
                LOW_LIMITS
            };
            SoftwareDecoder::check_sps(info, tier)?;
            if tier == UHD_LIMITS {
                limits = UHD_LIMITS;
            }
        }
        if limits == UHD_LIMITS && !planar_output {
            return Err(VideoError::UnsupportedCodec(
                "UHD native video requires planar output".into(),
            ));
        }
        let pixels = usize::try_from(limits.max_pixels)
            .map_err(|_| VideoError::Decode("AVC result pixel budget overflow".into()))?;
        let result_bytes = if planar_output {
            pixels.checked_add(pixels / 2)
        } else {
            pixels.checked_mul(4)
        }
        .ok_or_else(|| VideoError::Decode("AVC result byte budget overflow".into()))?;
        Ok(Self {
            limits,
            planar_output,
            picture_bytes: limits.picture_bytes,
            result_bytes,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColorSpec {
    full_range: bool,
    matrix: u8,
}

/// Immutable, validated 8-bit 4:2:0 picture owned by the native paint path.
/// The original decoder planes move here without a full-resolution RGBA copy.
#[derive(Debug)]
pub struct PlanarVideoFrame {
    frame: Frame,
    color: ColorSpec,
    coefficients: (i32, i32, i32, i32, i32, i32),
}

impl PartialEq for PlanarVideoFrame {
    fn eq(&self, other: &Self) -> bool {
        self.color == other.color
            && self.dimensions() == other.dimensions()
            && self.frame.y == other.frame.y
            && self.frame.u == other.frame.u
            && self.frame.v == other.frame.v
    }
}
impl Eq for PlanarVideoFrame {}

impl PlanarVideoFrame {
    /// Build an owned decoded picture from packed planar 8-bit YUV420.
    /// # Errors
    /// Rejects unsupported matrices, invalid dimensions or mismatched planes.
    pub fn from_planes(
        width: u32,
        height: u32,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
        full_range: bool,
        matrix: u8,
    ) -> Result<Self, VideoError> {
        let frame = Frame {
            width,
            height,
            y,
            u,
            v,
            pic_order_cnt: 0,
        };
        Self::validate(&frame)?;
        if !matches!(matrix, 1 | 2 | 5 | 6) {
            return Err(VideoError::UnsupportedCodec(
                "unsupported planar YUV matrix".into(),
            ));
        }
        Ok(Self::from_validated(
            frame,
            ColorSpec { full_range, matrix },
        ))
    }

    fn from_validated(frame: Frame, color: ColorSpec) -> Self {
        Self {
            frame,
            color,
            coefficients: color.coefficients(),
        }
    }

    fn validate(frame: &Frame) -> Result<usize, VideoError> {
        let width = frame.width as usize;
        let height = frame.height as usize;
        let count = width
            .checked_mul(height)
            .filter(|pixels| *pixels <= UHD_CODED_PIXELS as usize)
            .ok_or_else(|| VideoError::Decode("AVC frame exceeds pixel budget".to_owned()))?;
        if width == 0
            || height == 0
            || width > UHD_LIMITS.max_edge as usize
            || height > UHD_LIMITS.max_edge as usize
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || frame.y.len() != count
            || frame.u.len() != count / 4
            || frame.v.len() != count / 4
        {
            return Err(VideoError::Decode(
                "AVC decoder returned invalid YUV planes".to_owned(),
            ));
        }
        Ok(count)
    }

    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.frame.width, self.frame.height)
    }

    #[cfg(test)]
    pub(crate) fn plane_bytes(&self) -> [&[u8]; 3] {
        [&self.frame.y, &self.frame.u, &self.frame.v]
    }

    /// Charge the actual allocated plane capacities, not just the visible crop.
    #[must_use]
    pub fn decoded_bytes(&self) -> usize {
        self.frame
            .y
            .capacity()
            .saturating_add(self.frame.u.capacity())
            .saturating_add(self.frame.v.capacity())
    }

    /// Convert only the requested integer source pixel, using exactly the same
    /// signed integer rounding as the packed software path. The paint sampler
    /// still interpolates the resulting RGB pixels in its original order.
    #[must_use]
    #[inline]
    pub fn rgba_at(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        let (width, height) = self.dimensions();
        if x >= width || y >= height {
            return None;
        }
        let (x, y, width) = (x as usize, y as usize, width as usize);
        let chroma = (y / 2) * (width / 2) + x / 2;
        Some(self.rgba_with_chroma(y * width + x, self.chroma_add(chroma)))
    }

    #[inline]
    fn chroma_add(&self, index: usize) -> [i32; 3] {
        let u = i32::from(self.frame.u[index]) - 128;
        let v = i32::from(self.frame.v[index]) - 128;
        let (_, _, red, green_u, green_v, blue) = self.coefficients;
        [red * v, green_u * u + green_v * v, blue * u]
    }

    #[inline]
    fn rgba_with_chroma(&self, index: usize, chroma: [i32; 3]) -> [u8; 4] {
        let (y_offset, y_scale, _, _, _, _) = self.coefficients;
        let luma = (i32::from(self.frame.y[index]) - y_offset) * y_scale;
        let byte = |value: i32| ((value + 128) >> 8).clamp(0, 255) as u8;
        [
            byte(luma + chroma[0]),
            byte(luma + chroma[1]),
            byte(luma + chroma[2]),
            255,
        ]
    }

    /// Sample the exact midpoint of an even-aligned 2×2 YUV420 cell.
    /// Each RGB neighbor must be rounded and clipped before averaging; the
    /// midpoint of four already-opaque neighbors is exactly `(sum + 2) / 4`.
    /// Returns `None` for any other cell, so fractional/edge sampling keeps
    /// using the general reference path.
    #[must_use]
    #[inline]
    pub fn rgba_cell_midpoint(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        let (width, height) = self.dimensions();
        if x >= width || y >= height || !x.is_multiple_of(2) || !y.is_multiple_of(2) {
            return None;
        }
        // PlanarVideoFrame::validate guarantees even, nonzero dimensions.
        let (x, y, width) = (x as usize, y as usize, width as usize);
        let start = y * width + x;
        let chroma = self.chroma_add((y / 2) * (width / 2) + x / 2);
        let (offset, scale, ..) = self.coefficients;
        let luma = [start, start + 1, start + width, start + width + 1]
            .map(|index| (i32::from(self.frame.y[index]) - offset) * scale);
        let channel = |add: i32| {
            let sum: i32 = luma
                .iter()
                .map(|value| ((value + add + 128) >> 8).clamp(0, 255))
                .sum();
            ((sum + 2) / 4) as u8
        };
        Some([
            channel(chroma[0]),
            channel(chroma[1]),
            channel(chroma[2]),
            255,
        ])
    }

    /// Sample four integer neighbors in row-major order. Chroma contributions
    /// are shared wherever the two columns or rows belong to the same 2×2
    /// cell; repeated coordinates need not recompute luma. Each input pixel
    /// still rounds and clamps independently before any RGB interpolation.
    #[must_use]
    #[inline]
    pub fn rgba_quad(&self, x0: u32, x1: u32, y0: u32, y1: u32) -> Option<[[u8; 4]; 4]> {
        let (width, height) = self.dimensions();
        if x0 >= width || x1 >= width || y0 >= height || y1 >= height {
            return None;
        }
        let (x0, x1, y0, y1, width) = (
            x0 as usize,
            x1 as usize,
            y0 as usize,
            y1 as usize,
            width as usize,
        );
        let (cx0, cx1) = (x0 / 2, x1 / 2);
        let (cy0, cy1) = ((y0 / 2) * (width / 2), (y1 / 2) * (width / 2));
        let c00 = self.chroma_add(cy0 + cx0);
        let c10 = if cx0 == cx1 {
            c00
        } else {
            self.chroma_add(cy0 + cx1)
        };
        let c01 = if cy0 == cy1 {
            c00
        } else {
            self.chroma_add(cy1 + cx0)
        };
        let c11 = if cy0 == cy1 {
            c10
        } else if cx0 == cx1 {
            c01
        } else {
            self.chroma_add(cy1 + cx1)
        };
        let p00 = self.rgba_with_chroma(y0 * width + x0, c00);
        let p10 = if x0 == x1 {
            p00
        } else {
            self.rgba_with_chroma(y0 * width + x1, c10)
        };
        let p01 = if y0 == y1 {
            p00
        } else {
            self.rgba_with_chroma(y1 * width + x0, c01)
        };
        let p11 = if y0 == y1 {
            p10
        } else if x0 == x1 {
            p01
        } else {
            self.rgba_with_chroma(y1 * width + x1, c11)
        };
        Some([p00, p10, p01, p11])
    }

    /// Explicit compatibility/readback path; ordinary paint uses `rgba_at`.
    #[must_use]
    pub fn to_rgba(&self) -> Vec<u8> {
        SoftwareDecoder::rgba_from_planes(
            &self.frame,
            self.frame.width as usize,
            self.frame.y.len(),
            self.color,
        )
    }
}

impl ColorSpec {
    const fn coefficients(self) -> (i32, i32, i32, i32, i32, i32) {
        match (self.full_range, self.matrix) {
            (false, 1) => (16, 298, 459, -55, -136, 541),
            (true, 1) => (0, 256, 403, -48, -120, 475),
            (false, _) => (16, 298, 409, -100, -208, 516),
            (true, _) => (0, 256, 359, -88, -183, 454),
        }
    }
}

#[derive(Default)]
struct VideoDecodeProfile {
    codec: Duration,
    conversion: Duration,
    pictures: usize,
}

impl VideoDecodeProfile {
    fn emit(&self) {
        eprintln!(
            "render-video-profile decode pictures={} codec_us={} conversion_us={}",
            self.pictures,
            self.codec.as_micros(),
            self.conversion.as_micros()
        );
    }
}

pub struct SoftwareDecoder {
    decoder: Decoder,
    parameters: Option<SeqParameterSet>,
    building_sample: Option<VideoSample>,
    profile: Option<VideoDecodeProfile>,
    planar_output: bool,
    limits: DecodeLimits,
}

impl Default for SoftwareDecoder {
    fn default() -> Self {
        Self::with_limits(LOW_LIMITS, false)
    }
}

impl SoftwareDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_limits(limits: DecodeLimits, planar_output: bool) -> Self {
        Self {
            decoder: Decoder::with_picture_memory_limit(limits.picture_bytes),
            parameters: None,
            building_sample: None,
            profile: std::env::var_os("RENDER_VIDEO_PROFILE")
                .is_some()
                .then(VideoDecodeProfile::default),
            planar_output,
            limits,
        }
    }

    pub(super) fn native_planar(budget: NativeDecodeBudget) -> Self {
        Self::with_limits(budget.limits, budget.planar_output)
    }

    fn check_sps(info: SeqParameterSet, limits: DecodeLimits) -> Result<(), VideoError> {
        if !info.frame_mbs_only
            || info.chroma_format_idc != 1
            || info.bit_depth_luma != 8
            || info.bit_depth_chroma != 8
            || info.width == 0
            || info.height == 0
            || !info.width.is_multiple_of(2)
            || !info.height.is_multiple_of(2)
            || info.width > info.coded_width
            || info.height > info.coded_height
            || !info.coded_width.is_multiple_of(16)
            || !info.coded_height.is_multiple_of(16)
            || limits
                .coded_pixels(info.coded_width, info.coded_height)
                .is_none()
            || info.reference_frames > MAX_REFERENCE_FRAMES
            || !matches!(info.matrix, 1 | 2 | 5 | 6)
        {
            return Err(VideoError::UnsupportedCodec(
                "AVC is outside reserved bounded progressive 8-bit 4:2:0 software support"
                    .to_owned(),
            ));
        }
        // Minimum DPB+working/output plane reservation, checked before the
        // decoder receives untrusted slices. Its own true peak accounting also
        // includes macroblock state, reference metadata, crop and final copies.
        // That dynamic limit remains authoritative; this only rejects an
        // already-impossible reference-plane configuration up front.
        let minimum_peak = limits
            .coded_pixels(info.coded_width, info.coded_height)
            .and_then(|pixels| usize::try_from(pixels).ok())
            .and_then(|pixels| pixels.checked_add(pixels / 2))
            .and_then(|bytes| bytes.checked_mul(info.reference_frames as usize + 2));
        if minimum_peak.is_none_or(|bytes| bytes > limits.picture_bytes) {
            return Err(VideoError::UnsupportedCodec(
                "AVC reference planes exceed reserved decoder picture budget".into(),
            ));
        }
        Ok(())
    }

    fn color(info: SeqParameterSet) -> ColorSpec {
        ColorSpec {
            full_range: info.full_range,
            matrix: if info.matrix == 2 && info.height >= 720 {
                1
            } else {
                info.matrix
            },
        }
    }

    fn decode_inner(
        &mut self,
        access_unit: &[u8],
        sample: VideoSample,
    ) -> Result<Vec<DecodedPicture>, VideoError> {
        if access_unit.len() > MAX_ACCESS_UNIT_BYTES {
            return Err(VideoError::Decode(
                "AVC access unit exceeds decoder byte budget".to_owned(),
            ));
        }
        if access_unit
            .windows(3)
            .filter(|bytes| *bytes == [0, 0, 1])
            .take(MAX_NALS_PER_SAMPLE + 1)
            .count()
            > MAX_NALS_PER_SAMPLE
        {
            return Err(VideoError::Bitstream(
                "AVC access unit exceeds NAL budget".to_owned(),
            ));
        }
        let nals = parse_annex_b(access_unit);
        if nals.is_empty() || nals.len() > MAX_NALS_PER_SAMPLE {
            return Err(VideoError::Bitstream(
                "AVC access unit has invalid NAL count".to_owned(),
            ));
        }
        let mut pictures = Vec::new();
        let mut saw_slice = false;
        for nal in &nals {
            if nal.nal_unit_type == NalUnitType::Sps {
                // Recover the exact original SPS bytes to use our checked
                // dimension/VUI parser. The NAL parser stripped prevention
                // bytes; add them back to avoid double-removing literal 03.
                let mut sps = vec![0x67];
                let mut zeros = 0usize;
                for &byte in nal.rbsp.iter() {
                    if zeros >= 2 && byte <= 3 {
                        sps.push(3);
                        zeros = 0;
                    }
                    sps.push(byte);
                    zeros = if byte == 0 { zeros + 1 } else { 0 };
                }
                let info = parse_seq_parameter_set(&sps)?;
                Self::check_sps(info, self.limits)?;
                if self.parameters.is_some_and(|previous| {
                    (
                        previous.coded_width,
                        previous.coded_height,
                        Self::color(previous),
                    ) != (info.coded_width, info.coded_height, Self::color(info))
                }) {
                    return Err(VideoError::UnsupportedCodec(
                        "in-band AVC dimensions or color matrix changed".to_owned(),
                    ));
                }
                self.parameters = Some(info);
            }
            let slice = matches!(
                nal.nal_unit_type,
                NalUnitType::Slice | NalUnitType::SliceIdr
            );
            if slice && self.parameters.is_none() {
                return Err(VideoError::Bitstream(
                    "AVC slice has no validated SPS".to_owned(),
                ));
            }
            let dropped = self.decoder.dropped_incomplete_pictures();
            let started = self.profile.as_ref().map(|_| Instant::now());
            let decoded = self.decoder.decode_nal(nal);
            if let (Some(profile), Some(started)) = (&mut self.profile, started) {
                profile.codec += started.elapsed();
            }
            let frame =
                decoded.map_err(|error| VideoError::Decode(format!("AVC decode: {error:?}")))?;
            if self.decoder.dropped_incomplete_pictures() != dropped {
                return Err(VideoError::Decode(
                    "AVC dropped incomplete picture".to_owned(),
                ));
            }
            if let Some(frame) = frame {
                // Low-level decoder emits the previous finalized picture,
                // not the sample starting on this NAL. One progressive MP4
                // sample is one picture, potentially multiple slices.
                let timing = self.building_sample.take().ok_or_else(|| {
                    VideoError::Decode(
                        "AVC emitted picture without original sample timing".to_owned(),
                    )
                })?;
                if saw_slice {
                    return Err(VideoError::UnsupportedCodec(
                        "multiple AVC pictures in a single sample".to_owned(),
                    ));
                }
                let info = self.parameters.ok_or_else(|| {
                    VideoError::Decode("AVC picture has no validated SPS".to_owned())
                })?;
                let started = self.profile.as_ref().map(|_| Instant::now());
                let picture = Self::picture(
                    frame,
                    timing,
                    Self::color(info),
                    self.planar_output,
                    self.limits,
                )?;
                if let (Some(profile), Some(started)) = (&mut self.profile, started) {
                    profile.conversion += started.elapsed();
                    profile.pictures += 1;
                    if profile.pictures.is_multiple_of(30) {
                        profile.emit();
                    }
                }
                pictures.push(picture);
            }
            if slice && !saw_slice {
                if self.building_sample.is_some() {
                    return Err(VideoError::Decode(
                        "AVC sample did not start a new picture".to_owned(),
                    ));
                }
                self.building_sample = Some(sample);
                saw_slice = true;
            }
        }
        if !saw_slice {
            return Err(VideoError::Bitstream(
                "AVC sample contains no picture slices".to_owned(),
            ));
        }
        Ok(pictures)
    }

    fn picture(
        frame: Frame,
        sample: VideoSample,
        color: ColorSpec,
        planar_output: bool,
        limits: DecodeLimits,
    ) -> Result<DecodedPicture, VideoError> {
        let width = frame.width as usize;
        let count = PlanarVideoFrame::validate(&frame)?;
        if limits.coded_pixels(frame.width, frame.height).is_none() {
            return Err(VideoError::Decode(
                "AVC output picture exceeds reserved tier".into(),
            ));
        }
        let data = if planar_output {
            FrameData::Planar420(std::sync::Arc::new(PlanarVideoFrame::from_validated(
                frame, color,
            )))
        } else {
            let bytes = Self::rgba_from_planes(&frame, width, count, color);
            FrameData::Rgba {
                width: frame.width,
                height: frame.height,
                bytes: std::sync::Arc::new(bytes),
            }
        };
        Ok(DecodedPicture { data, sample })
    }

    /// Convert validated planar 4:2:0 YUV in 2×2 groups, sharing the three
    /// chroma contributions across each group's four luma samples. Keep the
    /// original integer coefficients, signed rounding and straight alpha;
    /// only the loop organization and output allocation differ.
    fn rgba_from_planes(frame: &Frame, width: usize, count: usize, color: ColorSpec) -> Vec<u8> {
        let mut bytes = vec![0; count * 4];
        let (y_offset, y_scale, red, green_u, green_v, blue) = color.coefficients();
        let byte = |value: i32| ((value + 128) >> 8).clamp(0, 255) as u8;
        let stride = width * 4;
        let chroma_rows = frame
            .u
            .chunks_exact(width / 2)
            .zip(frame.v.chunks_exact(width / 2));
        for ((output, luma), (u_row, v_row)) in bytes
            .chunks_exact_mut(stride * 2)
            .zip(frame.y.chunks_exact(width * 2))
            .zip(chroma_rows)
        {
            let (output_top, output_bottom) = output.split_at_mut(stride);
            let (luma_top, luma_bottom) = luma.split_at(width);
            let top = output_top
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(luma_top.as_chunks::<2>().0);
            let bottom = output_bottom
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(luma_bottom.as_chunks::<2>().0);
            for ((top_pair, bottom_pair), (&u, &v)) in top.zip(bottom).zip(u_row.iter().zip(v_row))
            {
                let chroma_u = i32::from(u) - 128;
                let chroma_v = i32::from(v) - 128;
                let red_add = red * chroma_v;
                let green_add = green_u * chroma_u + green_v * chroma_v;
                let blue_add = blue * chroma_u;
                for (output, luma) in [top_pair, bottom_pair] {
                    for (pixel, &y) in output.as_chunks_mut::<4>().0.iter_mut().zip(luma) {
                        let luma = (i32::from(y) - y_offset) * y_scale;
                        *pixel = [
                            byte(luma + red_add),
                            byte(luma + green_add),
                            byte(luma + blue_add),
                            255,
                        ];
                    }
                }
            }
        }
        bytes
    }
}

impl VideoDecoder for SoftwareDecoder {
    fn configure(&mut self, config: &AvcDecoderConfig) -> Result<(), VideoError> {
        *self = Self::with_limits(self.limits, self.planar_output);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // The access unit converter prepends the avcC parameter sets. Validate
            // configuration up-front as well, before reporting a loaded track.
            for parameters in &config.sequence_parameters {
                if parameters.len() > 65536 {
                    return Err(VideoError::Bitstream(
                        "AVC SPS exceeds size budget".to_owned(),
                    ));
                }
                let info = parse_seq_parameter_set(parameters)?;
                Self::check_sps(info, self.limits)?;
            }
            Ok(())
        }))
        .map_err(|_| {
            VideoError::Bitstream("AVC decoder panicked during configuration".to_owned())
        })?
    }

    fn decode(
        &mut self,
        access_unit: &[u8],
        sample: VideoSample,
    ) -> Result<Vec<DecodedPicture>, VideoError> {
        // The backend is pure Rust but still young. Convert a decoder panic
        // into a media failure rather than aborting the browser's page.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.decode_inner(access_unit, sample)
        }))
        .map_err(|_| VideoError::Decode("AVC decoder panicked on access unit".to_owned()))?
    }

    fn flush(&mut self) -> Result<Vec<DecodedPicture>, VideoError> {
        let Some(info) = self.parameters else {
            return Ok(Vec::new());
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dropped = self.decoder.dropped_incomplete_pictures();
            let started = self.profile.as_ref().map(|_| Instant::now());
            let frame = self.decoder.flush();
            if let (Some(profile), Some(started)) = (&mut self.profile, started) {
                profile.codec += started.elapsed();
            }
            if self.decoder.dropped_incomplete_pictures() != dropped {
                return Err(VideoError::Decode(
                    "AVC dropped incomplete final picture".to_owned(),
                ));
            }
            match (frame, self.building_sample.take()) {
                (Some(frame), Some(sample)) => {
                    let started = self.profile.as_ref().map(|_| Instant::now());
                    let picture = Self::picture(
                        frame,
                        sample,
                        Self::color(info),
                        self.planar_output,
                        self.limits,
                    )?;
                    if let (Some(profile), Some(started)) = (&mut self.profile, started) {
                        profile.conversion += started.elapsed();
                        profile.pictures += 1;
                        profile.emit();
                    }
                    Ok(vec![picture])
                }
                (None, None) => Ok(Vec::new()),
                _ => Err(VideoError::Decode(
                    "AVC final picture/sample timing mismatch".to_owned(),
                )),
            }
        }))
        .map_err(|_| VideoError::Decode("AVC decoder panicked while flushing".to_owned()))?
    }
}

#[cfg(test)]
mod conversion_tests {
    use super::*;

    // Independent copy of the original per-pixel conversion formula, not a
    // call into the optimized implementation or its chroma calculations.
    fn scalar_reference(frame: &Frame, color: ColorSpec) -> Vec<u8> {
        let width = frame.width as usize;
        let height = frame.height as usize;
        let (y_offset, y_scale, red, green_u, green_v, blue) =
            match (color.full_range, color.matrix) {
                (false, 1) => (16, 298, 459, -55, -136, 541),
                (true, 1) => (0, 256, 403, -48, -120, 475),
                (false, _) => (16, 298, 409, -100, -208, 516),
                (true, _) => (0, 256, 359, -88, -183, 454),
            };
        let byte = |value: i32| ((value + 128) >> 8).clamp(0, 255) as u8;
        let mut output = Vec::with_capacity(width * height * 4);
        for row in 0..height {
            for column in 0..width {
                let luma = (i32::from(frame.y[row * width + column]) - y_offset) * y_scale;
                let uv_index = (row / 2) * (width / 2) + column / 2;
                let u = i32::from(frame.u[uv_index]) - 128;
                let v = i32::from(frame.v[uv_index]) - 128;
                output.extend_from_slice(&[
                    byte(luma + red * v),
                    byte(luma + green_u * u + green_v * v),
                    byte(luma + blue * u),
                    255,
                ]);
            }
        }
        output
    }

    fn patterned_frame(width: u32, height: u32) -> Frame {
        let count = width as usize * height as usize;
        Frame {
            width,
            height,
            y: (0..count)
                .map(|i| (i.wrapping_mul(37).wrapping_add(i / 103) % 256) as u8)
                .collect(),
            u: (0..count / 4)
                .map(|i| (i.wrapping_mul(13).wrapping_add(1) % 256) as u8)
                .collect(),
            v: (0..count / 4)
                .map(|i| (i.wrapping_mul(71).wrapping_add(255) % 256) as u8)
                .collect(),
            pic_order_cnt: 0,
        }
    }

    #[test]
    fn grouped_yuv420_conversion_matches_all_supported_color_matrix_bytes() {
        for (width, height) in [(2, 2), (6, 4), (128, 72), (1920, 1080)] {
            let frame = patterned_frame(width, height);
            let count = frame.y.len();
            for full_range in [false, true] {
                for matrix in [1, 2, 5, 6] {
                    let color = ColorSpec { full_range, matrix };
                    assert_eq!(
                        SoftwareDecoder::rgba_from_planes(&frame, width as usize, count, color),
                        scalar_reference(&frame, color),
                        "{width}x{height}, {color:?}",
                    );
                }
            }
        }
    }

    #[test]
    fn native_uhd_sps_reserves_checked_tier_without_weakening_sync_or_unknown_config() {
        // avcC extracted from independently generated silent UHD30 AVC fixture.
        let config = crate::video::avc::parse_avc_decoder_config(&[
            0x01, 0x64, 0x00, 0x33, 0xff, 0xe1, 0x00, 0x1e, 0x67, 0x64, 0x00, 0x33, 0xac, 0xd9,
            0x40, 0x3c, 0x00, 0x43, 0xec, 0x05, 0xa8, 0x10, 0x10, 0x0a, 0x00, 0x00, 0x03, 0x00,
            0x02, 0x00, 0x00, 0x03, 0x00, 0x78, 0x1e, 0x30, 0x63, 0x2c, 0x01, 0x00, 0x06, 0x68,
            0xea, 0xe1, 0x12, 0xc8, 0xb0, 0xfd, 0xf8, 0xf8, 0x00,
        ])
        .unwrap();
        let info = parse_seq_parameter_set(&config.sequence_parameters[0]).unwrap();
        assert_eq!((info.width, info.height), (3840, 2160));
        let budget = NativeDecodeBudget::for_output(&config, true).unwrap();
        assert_eq!(budget.limits, UHD_LIMITS);
        assert_eq!(budget.picture_bytes, 128 * 1024 * 1024);
        assert_eq!(budget.result_bytes, 4096 * 2160 * 3 / 2);
        assert!(NativeDecodeBudget::for_output(&config, false).is_err());
        assert!(
            SoftwareDecoder::new().configure(&config).is_err(),
            "synchronous typed/headless path remains low tier"
        );
        let mut native = SoftwareDecoder::native_planar(budget);
        native.configure(&config).unwrap();
        assert_eq!(native.limits, UHD_LIMITS);
        let empty = AvcDecoderConfig {
            sequence_parameters: Vec::new(),
            picture_parameters: Vec::new(),
            ..config.clone()
        };
        let low = NativeDecodeBudget::for_output(&empty, true).unwrap();
        assert_eq!(low.limits, LOW_LIMITS);
        assert!(
            SoftwareDecoder::check_sps(info, low.limits).is_err(),
            "unknown first in-band SPS cannot grow reserved tier"
        );
        let bad = [
            SeqParameterSet {
                coded_width: 4096,
                coded_height: 4096,
                ..info
            },
            SeqParameterSet {
                coded_width: u32::MAX,
                coded_height: 2160,
                ..info
            },
            SeqParameterSet { width: 0, ..info },
            SeqParameterSet {
                reference_frames: 9,
                ..info
            },
            SeqParameterSet {
                bit_depth_luma: 10,
                ..info
            },
        ];
        for info in bad {
            assert!(SoftwareDecoder::check_sps(info, UHD_LIMITS).is_err());
        }
        let huge = AvcDecoderConfig {
            picture_parameters: vec![vec![0; 1024 * 1024]],
            ..config
        };
        assert!(NativeDecodeBudget::for_output(&huge, true).is_err());
    }

    #[test]
    fn native_planar_sampling_is_byte_exact_for_every_supported_color_matrix() {
        for full_range in [false, true] {
            for matrix in [1, 2, 5, 6] {
                let frame = patterned_frame(128, 72);
                let color = ColorSpec { full_range, matrix };
                let packed = scalar_reference(&frame, color);
                let planar = PlanarVideoFrame::from_planes(
                    frame.width,
                    frame.height,
                    frame.y,
                    frame.u,
                    frame.v,
                    full_range,
                    matrix,
                )
                .unwrap();
                assert_eq!(planar.to_rgba(), packed);
                for y in 0..72u32 {
                    for x in 0..128u32 {
                        let i = ((y * 128 + x) * 4) as usize;
                        assert_eq!(planar.rgba_at(x, y).unwrap(), packed[i..i + 4]);
                    }
                }
                for y in 0..71u32 {
                    for x in 0..127u32 {
                        for (x1, y1) in [(x, y), (x + 1, y), (x, y + 1), (x + 1, y + 1)] {
                            let actual = planar.rgba_quad(x, x1, y, y1).unwrap();
                            let coordinates = [(x, y), (x1, y), (x, y1), (x1, y1)];
                            for (pixel, (px, py)) in actual.into_iter().zip(coordinates) {
                                let i = ((py * 128 + px) * 4) as usize;
                                assert_eq!(pixel, packed[i..i + 4]);
                            }
                        }
                    }
                }
                assert_eq!(planar.rgba_quad(0, 128, 0, 0), None);
                assert_eq!(planar.rgba_at(128, 0), None);
                assert_eq!(planar.rgba_at(0, 72), None);
            }
        }
        assert!(
            PlanarVideoFrame::from_planes(2, 2, vec![0; 3], vec![0], vec![0], false, 1).is_err()
        );
        assert!(
            PlanarVideoFrame::from_planes(2, 2, vec![0; 4], vec![0], vec![0], false, 9).is_err()
        );
    }

    #[test]
    fn grouped_conversion_accepts_4k_plane_shapes_without_claiming_4k_decode() {
        let frame = patterned_frame(3840, 2160);
        let color = ColorSpec {
            full_range: false,
            matrix: 1,
        };
        let reference = scalar_reference(&frame, color);
        assert_eq!(
            SoftwareDecoder::rgba_from_planes(&frame, 3840, frame.y.len(), color),
            reference
        );
        let planar = PlanarVideoFrame::from_planes(
            frame.width,
            frame.height,
            frame.y,
            frame.u,
            frame.v,
            false,
            1,
        )
        .unwrap();
        assert_eq!(planar.dimensions(), (3840, 2160));
        assert_eq!(planar.to_rgba(), reference);
        assert_eq!(
            planar.rgba_at(3839, 2159).unwrap(),
            reference[reference.len() - 4..]
        );
        assert_eq!(planar.rgba_at(3840, 2159), None);
    }
}
