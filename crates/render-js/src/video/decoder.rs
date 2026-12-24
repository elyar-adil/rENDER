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
use crate::video::avc::{AvcDecoderConfig, SeqParameterSet, parse_seq_parameter_set};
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

/// Limits keep decoder allocation bounded before untrusted SPS and slice data
/// are passed to the third-party pure-Rust backend. This first software path
/// intentionally targets progressive 1080p or smaller, not every AVC profile.
const MAX_CODED_PIXELS: u32 = 1920 * 1088;
const MAX_ACCESS_UNIT_BYTES: usize = 8 * 1024 * 1024;
const MAX_NALS_PER_SAMPLE: usize = 512;
const MAX_REFERENCE_FRAMES: u32 = 8;
const MAX_DECODER_PICTURE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColorSpec {
    full_range: bool,
    matrix: u8,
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
}

impl Default for SoftwareDecoder {
    fn default() -> Self {
        Self {
            decoder: Decoder::with_picture_memory_limit(MAX_DECODER_PICTURE_BYTES),
            parameters: None,
            building_sample: None,
            profile: std::env::var_os("RENDER_VIDEO_PROFILE")
                .is_some()
                .then(VideoDecodeProfile::default),
        }
    }
}

impl SoftwareDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn check_sps(info: SeqParameterSet) -> Result<(), VideoError> {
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
            || info.coded_width > 2048
            || info.coded_height > 2048
            || info
                .coded_width
                .checked_mul(info.coded_height)
                .is_none_or(|pixels| pixels > MAX_CODED_PIXELS)
            || info.reference_frames > MAX_REFERENCE_FRAMES
            || !matches!(info.matrix, 1 | 2 | 5 | 6)
        {
            return Err(VideoError::UnsupportedCodec(
                "AVC is outside bounded progressive 8-bit 4:2:0 software support".to_owned(),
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
                Self::check_sps(info)?;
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
                let picture = Self::picture(&frame, timing, Self::color(info))?;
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
        frame: &Frame,
        sample: VideoSample,
        color: ColorSpec,
    ) -> Result<DecodedPicture, VideoError> {
        let width = frame.width as usize;
        let height = frame.height as usize;
        let count = width
            .checked_mul(height)
            .filter(|pixels| *pixels <= MAX_CODED_PIXELS as usize)
            .ok_or_else(|| VideoError::Decode("AVC frame exceeds pixel budget".to_owned()))?;
        if width == 0
            || height == 0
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
        let mut bytes = Vec::with_capacity(count * 4);
        let (y_offset, y_scale, red, green_u, green_v, blue) =
            match (color.full_range, color.matrix) {
                (false, 1) => (16, 298, 459, -55, -136, 541),
                (true, 1) => (0, 256, 403, -48, -120, 475),
                (false, _) => (16, 298, 409, -100, -208, 516),
                (true, _) => (0, 256, 359, -88, -183, 454),
            };
        let byte = |value: i32| ((value + 128) >> 8).clamp(0, 255) as u8;
        for row in 0..height {
            for column in 0..width {
                let luma = (i32::from(frame.y[row * width + column]) - y_offset) * y_scale;
                let uv_index = (row / 2) * (width / 2) + column / 2;
                let chroma_u = i32::from(frame.u[uv_index]) - 128;
                let chroma_v = i32::from(frame.v[uv_index]) - 128;
                bytes.extend_from_slice(&[
                    byte(luma + red * chroma_v),
                    byte(luma + green_u * chroma_u + green_v * chroma_v),
                    byte(luma + blue * chroma_u),
                    255,
                ]);
            }
        }
        Ok(DecodedPicture {
            data: FrameData::Rgba {
                width: frame.width,
                height: frame.height,
                bytes: std::sync::Arc::new(bytes),
            },
            sample,
        })
    }
}

impl VideoDecoder for SoftwareDecoder {
    fn configure(&mut self, config: &AvcDecoderConfig) -> Result<(), VideoError> {
        *self = Self::new();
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
                Self::check_sps(info)?;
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
                    let picture = Self::picture(&frame, sample, Self::color(info))?;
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
