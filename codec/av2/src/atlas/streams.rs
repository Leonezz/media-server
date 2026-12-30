//! Basic and multistream rectangles (§§5.9.3–5, 6.9.4–6). These modes
//! signal dimensions directly, unlike the minus-one enhanced and single modes.

use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{entries, segment_count, uvlc};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::GLOBAL_XLAYER_ID,
};

const STREAM_ID_BITS: u32 = 5;
const BACKGROUND_BITS: u32 = 8;
const DEFAULT_BACKGROUND_COMPONENT: u8 = 16;

/// Each input identifies one actual extended layer. §6.9.4 applies the
/// uniqueness rule in §6.9.6 to both multistream descriptions as well.
#[derive(Default)]
struct InputStreams(u32);

impl InputStreams {
    fn read<B: BitCursor>(&mut self, b: &mut B, field: FieldSpec) -> Av2CodecResult<u8> {
        b.try_map_bits(field, STREAM_ID_BITS, |value| {
            let mask = 1u32 << value;
            if value == u64::from(GLOBAL_XLAYER_ID) || self.0 & mask != 0 {
                return Err(Av2CodecError::invalid(field.descriptor().name, value));
            }
            self.0 |= mask;
            Ok(value as u8)
        })
    }
}

/// Rectangular layout optionally identifying the input of each segment.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ats_basic_info", spec = media_standards::AV2, syntax = "5.9.5", semantics = "6.9.6")]
#[wire_transient(
    ats_stream_id_present,
    domain = Flag,
    doc = "Each segment explicitly identifies its input stream."
)]
#[wire_transient(ats_num_atlas_segments_minus_1, domain = Numeric, doc = "Number of segments minus one.")]
pub struct Av2BasicAtlas {
    /// Width of the atlas.
    #[wire(domain = Numeric)]
    pub ats_width: u32,
    /// Height of the atlas.
    #[wire(domain = Numeric)]
    pub ats_height: u32,
    /// Direct segment positions and sizes in signalling order.
    #[wire(rename = "segment", domain = Structure)]
    pub segments: Vec<Av2BasicAtlasSegment>,
}

/// One direct rectangle and its optional input extended layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_basic_atlas_segment", spec = media_standards::AV2, syntax = "5.9.5", semantics = "6.9.6")]
pub struct Av2BasicAtlasSegment {
    /// Input extended layer, if explicit stream association is enabled.
    #[wire(domain = Identifier)]
    pub ats_input_stream_id: Option<u8>,
    /// Horizontal coordinate of the top-left corner.
    #[wire(domain = Numeric)]
    pub ats_segment_top_left_pos_x: u32,
    /// Vertical coordinate of the top-left corner.
    #[wire(domain = Numeric)]
    pub ats_segment_top_left_pos_y: u32,
    /// Width of the segment.
    #[wire(domain = Numeric)]
    pub ats_segment_width: u32,
    /// Height of the segment.
    #[wire(domain = Numeric)]
    pub ats_segment_height: u32,
}

impl Av2BasicAtlas {
    pub(super) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let explicit = b.bit(f.ats_stream_id_present)?;
        let ats_width = uvlc(b, f.ats_width)?;
        let ats_height = uvlc(b, f.ats_height)?;
        let count = segment_count(b, f.ats_num_atlas_segments_minus_1)?;
        let mut inputs = InputStreams::default();
        let segments = entries(b, f.segments, count, |b, _| {
            let s = Av2BasicAtlasSegment::F;
            Ok(Av2BasicAtlasSegment {
                ats_input_stream_id: explicit
                    .then(|| inputs.read(b, s.ats_input_stream_id))
                    .transpose()?,
                ats_segment_top_left_pos_x: uvlc(b, s.ats_segment_top_left_pos_x)?,
                ats_segment_top_left_pos_y: uvlc(b, s.ats_segment_top_left_pos_y)?,
                ats_segment_width: uvlc(b, s.ats_segment_width)?,
                ats_segment_height: uvlc(b, s.ats_segment_height)?,
            })
        })?;
        Ok(Self {
            ats_width,
            ats_height,
            segments,
        })
    }
}

/// Background components quantized according to ITU-R BT.709.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_atlas_background", spec = media_standards::AV2, syntax = "5.9.3", syntax = "5.9.4", semantics = "6.9.4")]
pub struct Av2AtlasBackground {
    /// Eight-bit red component.
    #[wire(domain = Numeric)]
    pub ats_msi_background_red_value: u8,
    /// Eight-bit green component.
    #[wire(domain = Numeric)]
    pub ats_msi_background_green_value: u8,
    /// Eight-bit blue component.
    #[wire(domain = Numeric)]
    pub ats_msi_background_blue_value: u8,
}

impl Av2AtlasBackground {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            ats_msi_background_red_value: b
                .u8_bits(f.ats_msi_background_red_value, BACKGROUND_BITS)?,
            ats_msi_background_green_value: b
                .u8_bits(f.ats_msi_background_green_value, BACKGROUND_BITS)?,
            ats_msi_background_blue_value: b
                .u8_bits(f.ats_msi_background_blue_value, BACKGROUND_BITS)?,
        })
    }
}

/// Shared global composition syntax. Only the alpha mode codes the alpha presence flag.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_multistream_atlas", spec = media_standards::AV2, syntax = "5.9.3", syntax = "5.9.4", semantics = "6.9.4", semantics = "6.9.5")]
#[wire_transient(
    ats_msi_num_atlas_segments_minus_1,
    domain = Numeric,
    doc = "Number of composed segments minus one."
)]
#[wire_transient(
    ats_msi_background_info_present_flag,
    domain = Flag,
    doc = "Explicit BT.709 background components follow."
)]
pub struct Av2MultistreamAtlas {
    /// Width of the composite canvas.
    #[wire(domain = Numeric)]
    pub ats_msi_width: u32,
    /// Height of the composite canvas.
    #[wire(domain = Numeric)]
    pub ats_msi_height: u32,
    /// Whether non-final segments carry alpha flags. Absent outside the alpha mode.
    #[wire(syntax = "5.9.4", semantics = "6.9.5", domain = Flag)]
    pub ats_msi_alpha_segments_present_flag: Option<bool>,
    /// Explicit background, or absent when all three components are inferred.
    #[wire(domain = Structure)]
    pub background: Option<Av2AtlasBackground>,
    /// One input and rectangle per composed segment.
    #[wire(rename = "segment", domain = Structure)]
    pub segments: Vec<Av2MultistreamAtlasSegment>,
}

/// A rectangle in the composited output, optionally supplying an alpha plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_multistream_atlas_segment", spec = media_standards::AV2, syntax = "5.9.3", syntax = "5.9.4", semantics = "6.9.4", semantics = "6.9.5")]
pub struct Av2MultistreamAtlasSegment {
    /// Extended layer supplying this segment.
    #[wire(domain = Identifier)]
    pub ats_msi_input_stream_id: u8,
    /// Horizontal coordinate of the top-left corner.
    #[wire(domain = Numeric)]
    pub ats_msi_segment_top_left_pos_x: u32,
    /// Vertical coordinate of the top-left corner.
    #[wire(domain = Numeric)]
    pub ats_msi_segment_top_left_pos_y: u32,
    /// Width of the segment before clipping.
    #[wire(domain = Numeric)]
    pub ats_msi_segment_width: u32,
    /// Height of the segment before clipping.
    #[wire(domain = Numeric)]
    pub ats_msi_segment_height: u32,
    /// Explicit alpha decision. The last segment and all unsignalled decisions infer false.
    #[wire(syntax = "5.9.4", semantics = "6.9.5", domain = Flag)]
    pub ats_msi_alpha_segment_flag: Option<bool>,
}

impl Av2MultistreamAtlasSegment {
    pub fn is_alpha(&self) -> bool {
        self.ats_msi_alpha_segment_flag.unwrap_or(false)
    }
}

impl Av2MultistreamAtlas {
    pub(super) fn parse<B: BitCursor>(b: &mut B, alpha_mode: bool) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ats_msi_width = uvlc(b, f.ats_msi_width)?;
        let ats_msi_height = uvlc(b, f.ats_msi_height)?;
        let count = segment_count(b, f.ats_msi_num_atlas_segments_minus_1)?;
        let ats_msi_alpha_segments_present_flag = alpha_mode
            .then(|| b.bit(f.ats_msi_alpha_segments_present_flag))
            .transpose()?;
        let background = b
            .bit(f.ats_msi_background_info_present_flag)?
            .then(|| b.scope(f.background, Av2AtlasBackground::parse))
            .transpose()?;
        let mut inputs = InputStreams::default();
        let segments = entries(b, f.segments, count, |b, index| {
            let s = Av2MultistreamAtlasSegment::F;
            let has_alpha = ats_msi_alpha_segments_present_flag == Some(true) && index + 1 < count;
            Ok(Av2MultistreamAtlasSegment {
                ats_msi_input_stream_id: inputs.read(b, s.ats_msi_input_stream_id)?,
                ats_msi_segment_top_left_pos_x: uvlc(b, s.ats_msi_segment_top_left_pos_x)?,
                ats_msi_segment_top_left_pos_y: uvlc(b, s.ats_msi_segment_top_left_pos_y)?,
                ats_msi_segment_width: uvlc(b, s.ats_msi_segment_width)?,
                ats_msi_segment_height: uvlc(b, s.ats_msi_segment_height)?,
                ats_msi_alpha_segment_flag: has_alpha
                    .then(|| b.bit(s.ats_msi_alpha_segment_flag))
                    .transpose()?,
            })
        })?;
        Ok(Self {
            ats_msi_width,
            ats_msi_height,
            ats_msi_alpha_segments_present_flag,
            background,
            segments,
        })
    }

    /// Resolve the §6.9.4 default without inventing physical background fields.
    pub fn effective_background(&self) -> Av2AtlasBackground {
        self.background.unwrap_or(Av2AtlasBackground {
            ats_msi_background_red_value: DEFAULT_BACKGROUND_COMPONENT,
            ats_msi_background_green_value: DEFAULT_BACKGROUND_COMPONENT,
            ats_msi_background_blue_value: DEFAULT_BACKGROUND_COMPONENT,
        })
    }
}
