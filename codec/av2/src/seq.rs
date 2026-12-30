//! AV2 §5.4 sequence headers. The configuration prefix remains accessible
//! separately from the coding-tool settings and layer dependency maps.

mod blocks;
mod levels;
mod prediction;
pub(crate) use prediction::{
    DELTAWARP, INTERINTRA, MAX_REF_BV_STACK_SIZE, MAX_REF_MV_STACK_SIZE, MOTION_MODES,
};
mod tiles;

pub use blocks::{
    Av2RestorationTools, Av2Segment, Av2SequenceFilterConfig, Av2SequenceIntraConfig,
    Av2SequencePartitionConfig, Av2SequenceSegmentConfig,
};
pub use levels::{
    Av2LevelLimits, Av2ProfileFactors, Av2ScaledRate, Av2SubstreamLimits, Av2TierLimits,
    Av2TileGeometry, defined_av2_limits,
};
pub use prediction::{
    Av2OpticalFlow, Av2SequenceInterConfig, Av2SequenceSccConfig,
    Av2SequenceTransformQuantEntropyConfig,
};
pub use tiles::{
    Av2ExplicitTiles, Av2SequenceTileConfig, Av2TileGrid, Av2TileInfo, Av2TileLayout,
    Av2UniformTiles,
};

use wire_codec::{BitCursor, FieldSpec, WireSchema};

use crate::codes::Av2Tier;
pub use crate::codes::{
    Av2BitDepth, Av2ChromaFormat, Av2Level, Av2Profile, ReservedLevel, ReservedProfile,
};
use crate::errors::{Av2CodecError, Av2CodecResult};
use crate::obu::Av2ObuHeader;

/// Table 6.2. Horizontal and vertical shifts are independent. Luma always
/// has full resolution, including on a monochrome picture.
#[derive(Clone, Copy)]
pub(crate) struct Subsampling {
    pub(crate) x: usize,
    pub(crate) y: usize,
}

impl Subsampling {
    pub(crate) fn plane(chroma: Av2ChromaFormat, component: usize) -> Self {
        match (component, chroma) {
            (0, _) | (_, Av2ChromaFormat::Yuv444) => Self { x: 0, y: 0 },
            (_, Av2ChromaFormat::Yuv422) => Self { x: 1, y: 0 },
            (_, Av2ChromaFormat::Monochrome | Av2ChromaFormat::Yuv420) => Self { x: 1, y: 1 },
        }
    }

    pub(crate) fn size(self, (w, h): (u32, u32)) -> (u32, u32) {
        (w.div_ceil(1 << self.x), h.div_ceil(1 << self.y))
    }
}

impl Av2ChromaFormat {
    pub(crate) fn is_high_chroma(self) -> bool {
        matches!(self, Self::Yuv422 | Self::Yuv444)
    }
}

pub(crate) const MAX_SEQ_NUM: u8 = 16;
pub(crate) const MAX_NUM_MLAYERS: u8 = 8;
pub(crate) const MAX_NUM_TLAYERS: u32 = 4;

/// AV2 §4.11.3 disallows 32 or more leading zero bits (the saturation value).
pub(crate) fn bounded_uvlc<B: BitCursor>(
    b: &mut B,
    field: FieldSpec,
    name: &'static str,
    max: u32,
) -> Av2CodecResult<u32> {
    let value = b.uvlc(field)?;
    if value > max || value == u32::MAX {
        return Err(b.field_error(field, Av2CodecError::invalid(name, value)));
    }
    Ok(value)
}

pub(crate) fn sequence_id<B: BitCursor>(
    b: &mut B,
    field: FieldSpec,
    name: &'static str,
) -> Av2CodecResult<u8> {
    Ok(bounded_uvlc(b, field, name, u32::from(MAX_SEQ_NUM - 1))? as u8)
}

/// Maximum-size luma sample offsets specified in the sequence header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "seq_cropping_window", spec = media_standards::AV2, syntax = "5.4.1", semantics = "6.4.1")]
pub struct Av2CroppingWindow {
    /// Offset from the left edge in luma samples.
    #[wire(domain = Numeric)]
    pub seq_cropping_win_left_offset: u16,
    /// Offset from the right edge in luma samples.
    #[wire(domain = Numeric)]
    pub seq_cropping_win_right_offset: u16,
    /// Offset from the top edge in luma samples.
    #[wire(domain = Numeric)]
    pub seq_cropping_win_top_offset: u16,
    /// Offset from the bottom edge in luma samples.
    #[wire(domain = Numeric)]
    pub seq_cropping_win_bottom_offset: u16,
}

impl Av2CroppingWindow {
    fn parse<B: BitCursor>(
        b: &mut B,
        width_minus_1: u16,
        height_minus_1: u16,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let w = u32::from(width_minus_1);
        let h = u32::from(height_minus_1);
        Ok(Self {
            seq_cropping_win_left_offset: bounded_uvlc(
                b,
                f.seq_cropping_win_left_offset,
                "seq_cropping_win_left_offset",
                w,
            )? as u16,
            seq_cropping_win_right_offset: bounded_uvlc(
                b,
                f.seq_cropping_win_right_offset,
                "seq_cropping_win_right_offset",
                w,
            )? as u16,
            seq_cropping_win_top_offset: bounded_uvlc(
                b,
                f.seq_cropping_win_top_offset,
                "seq_cropping_win_top_offset",
                h,
            )? as u16,
            seq_cropping_win_bottom_offset: bounded_uvlc(
                b,
                f.seq_cropping_win_bottom_offset,
                "seq_cropping_win_bottom_offset",
                h,
            )? as u16,
        })
    }
}

/// Sequence decoder model delays and operating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "seq_decoder_model_info", spec = media_standards::AV2, syntax = "5.4.13", semantics = "6.4.13")]
pub struct Av2DecoderModelInfo {
    /// Smoothing buffer delay in units of 1/90000 seconds.
    #[wire(domain = Numeric)]
    pub decoder_buffer_delay: u32,
    /// Encoder buffer delay in units of 1/90000 seconds.
    #[wire(domain = Numeric)]
    pub encoder_buffer_delay: u32,
    /// Allow buffer underflow and late decoding in low-delay mode. Clear for strict timing.
    #[wire(domain = Flag)]
    pub low_delay_mode_flag: bool,
}

impl Av2DecoderModelInfo {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            decoder_buffer_delay: bounded_uvlc(
                b,
                f.decoder_buffer_delay,
                "decoder_buffer_delay",
                u32::MAX - 1,
            )?,
            encoder_buffer_delay: bounded_uvlc(
                b,
                f.encoder_buffer_delay,
                "encoder_buffer_delay",
                u32::MAX - 1,
            )?,
            low_delay_mode_flag: b.bit(f.low_delay_mode_flag)?,
        })
    }
}

/// An optional sequence clock. A time scale from the timing information is
/// also needed to derive a duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "decoder_model", spec = media_standards::AV2, syntax = "5.4.1", semantics = "6.4.1")]
#[wire_transient(
    seq_decoder_model_info_present_flag,
    domain = Flag,
    doc = "Presence of sequence-specific decoder buffer parameters."
)]
pub struct Av2DecoderModel {
    /// Nonzero number of time units per decoding tick.
    #[wire(domain = Numeric)]
    pub num_units_in_decoding_tick: std::num::NonZeroU32,
    /// Optional buffering parameters.
    #[wire(domain = Structure)]
    pub seq_decoder_model_info: Option<Av2DecoderModelInfo>,
}

impl Av2DecoderModel {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let units = b.try_map_bits(f.num_units_in_decoding_tick, 32, |value| {
            std::num::NonZeroU32::new(value as u32)
                .ok_or_else(|| Av2CodecError::invalid("num_units_in_decoding_tick", value))
        })?;
        let seq_decoder_model_info = if b.bit(f.seq_decoder_model_info_present_flag)? {
            Some(b.scope(f.seq_decoder_model_info, Av2DecoderModelInfo::parse)?)
        } else {
            None
        };
        Ok(Self {
            num_units_in_decoding_tick: units,
            seq_decoder_model_info,
        })
    }
}

/// Sequence-wide configuration up to and including the decoder model.
/// Inferred values are returned for fields omitted in single-picture syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_header_prefix", spec = media_standards::AV2, syntax = "5.4.1", semantics = "6.4.1")]
#[wire_transient(
    seq_cropping_window_present_flag,
    domain = Flag,
    doc = "Presence of all four sequence crop offsets."
)]
#[wire_transient(
    seq_initial_display_delay_present_flag,
    domain = Flag,
    doc = "Presence of an explicit initial display delay."
)]
#[wire_transient(
    decoder_model_info_present_flag,
    domain = Flag,
    doc = "Presence of the decoding tick and optional buffer parameters."
)]
pub struct Av2SequenceHeaderPrefix {
    /// Sequence identifier referenced directly or via a multi-frame header.
    #[wire(domain = Identifier)]
    pub seq_header_id: u8,
    /// Profile carrying tool, chroma and interoperability constraints.
    #[wire(values = Av2Profile)]
    pub seq_profile_idc: Av2Profile,
    /// Omits syntax unnecessary for a single still image.
    #[wire(domain = Flag)]
    pub single_picture_header_flag: bool,
    /// Level in Annex A, including the maximum-parameters level.
    #[wire(values = Av2Level)]
    pub seq_level_idx: Av2Level,
    /// Main or High tier, inferred as Main for a single picture or levels below 4.0.
    #[wire(values = Av2Tier)]
    pub seq_tier: bool,
    /// Chroma subsampling in Table 6.2.
    #[wire(values = Av2ChromaFormat, table = "Table 6.2")]
    pub chroma_format_idc: Av2ChromaFormat,
    /// Sample bit depth in Table 6.3.
    #[wire(values = Av2BitDepth, table = "Table 6.3", constraint = "4.11.3")]
    pub bit_depth_idc: Av2BitDepth,
    /// Layer configuration record identifier, with zero indicating no associated record.
    #[wire(domain = Identifier)]
    pub seq_lcr_id: u8,
    /// The sequence contains exactly one coded frame when set.
    #[wire(domain = Flag)]
    pub still_picture: bool,
    /// Upper bound on the temporal layer identifiers in this sequence.
    #[wire(domain = Numeric)]
    pub max_tlayer_id: u8,
    /// Upper bound on the embedded layer identifiers in this sequence.
    #[wire(domain = Numeric)]
    pub max_mlayer_id: u8,
    /// Maximum number of distinct embedded layers minus one.
    #[wire(domain = Numeric)]
    pub seq_max_mlayer_cnt_minus_1: u8,
    /// Require decoding order for output when set, otherwise allow reordering.
    #[wire(domain = Flag)]
    pub monotonic_output_order_flag: bool,
    /// Width field size minus one in bits.
    #[wire(domain = Numeric)]
    pub frame_width_bits_minus_1: u8,
    /// Height field size minus one in bits.
    #[wire(domain = Numeric)]
    pub frame_height_bits_minus_1: u8,
    /// Maximum coded width minus one in luma samples.
    #[wire(domain = Numeric)]
    pub max_frame_width_minus_1: u16,
    /// Maximum coded height minus one in luma samples.
    #[wire(domain = Numeric)]
    pub max_frame_height_minus_1: u16,
    /// Optional offsets applicable to a maximum-size frame.
    #[wire(domain = Structure)]
    pub cropping_window: Option<Av2CroppingWindow>,
    /// Explicit initial display delay minus one, when signalled.
    #[wire(domain = Numeric)]
    pub seq_initial_display_delay_minus_1: Option<u8>,
    /// Timing and buffer information for the decoder.
    #[wire(domain = Structure)]
    pub decoder_model: Option<Av2DecoderModel>,
}

impl Av2SequenceHeaderPrefix {
    pub(crate) fn contains_layer(&self, header: Av2ObuHeader) -> bool {
        header.mlayer_id() <= self.max_mlayer_id && header.tlayer_id() <= self.max_tlayer_id
    }

    pub const fn max_frame_width(&self) -> u32 {
        self.max_frame_width_minus_1 as u32 + 1
    }
    pub const fn max_frame_height(&self) -> u32 {
        self.max_frame_height_minus_1 as u32 + 1
    }
    pub const fn bit_depth(&self) -> u8 {
        self.bit_depth_idc.bits()
    }

    fn parse<B: BitCursor>(
        b: &mut B,
        mark: &mut impl FnMut(SequenceBoundary, &B),
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let seq_header_id = sequence_id(b, f.seq_header_id, "seq_header_id")?;
        let seq_profile_idc =
            b.try_map_bits(f.seq_profile_idc, 5, |v| Av2Profile::try_from(v as u8))?;
        let single_picture_header_flag = b.bit(f.single_picture_header_flag)?;
        let seq_level_idx = b.try_map_bits(f.seq_level_idx, 5, |v| Av2Level::try_from(v as u8))?;
        let seq_tier =
            seq_level_idx.allows_high_tier() && !single_picture_header_flag && b.bit(f.seq_tier)?;

        let chroma_id = bounded_uvlc(
            b,
            f.chroma_format_idc,
            "chroma_format_idc",
            Av2ChromaFormat::Yuv422.as_u8().into(),
        )?;
        let chroma_format_idc = Av2ChromaFormat::try_from(chroma_id as u8)?;
        if !seq_profile_idc.allows_chroma(chroma_format_idc) {
            return Err(b.field_error(
                f.chroma_format_idc,
                Av2CodecError::invalid("chroma_format_idc", chroma_id),
            ));
        }
        let bit_depth_idc = Av2BitDepth::try_from(bounded_uvlc(
            b,
            f.bit_depth_idc,
            "bit_depth_idc",
            Av2BitDepth::Eight.as_u8().into(),
        )? as u8)?;
        let (
            seq_lcr_id,
            still_picture,
            max_tlayer_id,
            max_mlayer_id,
            seq_max_mlayer_cnt_minus_1,
            monotonic_output_order_flag,
        ) = if single_picture_header_flag {
            (0, true, 0, 0, 0, true)
        } else {
            let lcr = b.u8_bits(f.seq_lcr_id, 3)?;
            let still = b.bit(f.still_picture)?;
            let tmax = b.u8_bits(f.max_tlayer_id, 2)?;
            let mmax = b.u8_bits(f.max_mlayer_id, 3)?;
            let count = if mmax == 0 {
                0
            } else {
                b.try_map_bits(f.seq_max_mlayer_cnt_minus_1, mmax.ilog2() + 1, |v| {
                    if v > u64::from(mmax) || !seq_profile_idc.allows_embedded_layers(v as u8 + 1) {
                        Err(Av2CodecError::invalid("seq_max_mlayer_cnt_minus_1", v))
                    } else {
                        Ok(v as u8)
                    }
                })?
            };
            (
                lcr,
                still,
                tmax,
                mmax,
                count,
                b.bit(f.monotonic_output_order_flag)?,
            )
        };
        let frame_width_bits_minus_1 = b.u8_bits(f.frame_width_bits_minus_1, 4)?;
        let frame_height_bits_minus_1 = b.u8_bits(f.frame_height_bits_minus_1, 4)?;
        mark(SequenceBoundary::MaxFrameSize, b);
        let max_frame_width_minus_1 = b.u16_bits(
            f.max_frame_width_minus_1,
            u32::from(frame_width_bits_minus_1) + 1,
        )?;
        let max_frame_height_minus_1 = b.u16_bits(
            f.max_frame_height_minus_1,
            u32::from(frame_height_bits_minus_1) + 1,
        )?;
        let cropping_window = if b.bit(f.seq_cropping_window_present_flag)? {
            Some(b.scope(f.cropping_window, |b| {
                Av2CroppingWindow::parse(b, max_frame_width_minus_1, max_frame_height_minus_1)
            })?)
        } else {
            None
        };
        let seq_initial_display_delay_minus_1 =
            if !single_picture_header_flag && b.bit(f.seq_initial_display_delay_present_flag)? {
                Some(b.u8_bits(f.seq_initial_display_delay_minus_1, 4)?)
            } else {
                None
            };
        let decoder_model =
            if !single_picture_header_flag && b.bit(f.decoder_model_info_present_flag)? {
                Some(b.scope(f.decoder_model, Av2DecoderModel::parse)?)
            } else {
                None
            };
        Ok(Self {
            seq_header_id,
            seq_profile_idc,
            single_picture_header_flag,
            seq_level_idx,
            seq_tier,
            chroma_format_idc,
            bit_depth_idc,
            seq_lcr_id,
            still_picture,
            max_tlayer_id,
            max_mlayer_id,
            seq_max_mlayer_cnt_minus_1,
            monotonic_output_order_flag,
            frame_width_bits_minus_1,
            frame_height_bits_minus_1,
            max_frame_width_minus_1,
            max_frame_height_minus_1,
            cropping_window,
            seq_initial_display_delay_minus_1,
            decoder_model,
        })
    }
}

/// Inter-layer dependencies and coding tools signalled for this sequence.
/// Missing maps use the default dependencies determined by the layer identifiers.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_header_obu", spec = media_standards::AV2, syntax = "5.4.1", semantics = "6.4.1")]
#[wire_transient(
    mlayer_dependency_present_flag,
    domain = Flag,
    doc = "An explicit embedded-layer dependency map follows."
)]
#[wire_transient(
    tlayer_dependency_present_flag,
    domain = Flag,
    doc = "An explicit temporal-layer dependency map follows."
)]
#[wire_transient(
    multi_tlayer_dependency_map_present_flag,
    domain = Flag,
    doc = "Each embedded layer has an independent temporal dependency map."
)]
#[wire_transient(
    seq_tile_info_present_flag,
    domain = Flag,
    syntax = "5.4.2",
    doc = "Tile parameters are signalled at sequence level."
)]
#[wire_scope(
    embedded_layer,
    doc = "Set of temporal dependencies for an embedded layer."
)]
#[wire_scope(current_layer, doc = "The layer that selects its references.")]
#[wire_scope(reference_layer, doc = "A candidate reference layer.")]
pub struct Av2SequenceHeader {
    /// Configuration fields preceding the dependency maps.
    #[wire(skip)]
    pub prefix: Av2SequenceHeaderPrefix,
    /// Each set bit permits the current embedded layer to depend on the indexed reference layer.
    #[wire(domain = Flag)]
    pub mlayer_dependency_map: Option<Vec<u8>>,
    /// Each set bit permits a temporal-layer dependency in the shared or per-embedded-layer map.
    #[wire(domain = Flag)]
    pub tlayer_dependency_map: Vec<Vec<u8>>,
    /// Block size and partitioning constraints.
    #[wire(domain = Structure)]
    pub sequence_partition_config: Av2SequencePartitionConfig,
    /// Optional segment feature data.
    #[wire(domain = Structure)]
    pub sequence_segment_config: Av2SequenceSegmentConfig,
    /// Intra prediction tools.
    #[wire(domain = Structure)]
    pub sequence_intra_config: Av2SequenceIntraConfig,
    /// Inter prediction and motion tools.
    #[wire(domain = Structure)]
    pub sequence_inter_config: Av2SequenceInterConfig,
    /// Screen-content tool selection.
    #[wire(domain = Structure)]
    pub sequence_scc_config: Av2SequenceSccConfig,
    /// Transform, quantizer and entropy settings.
    #[wire(domain = Structure)]
    pub sequence_transform_quant_entropy_config: Av2SequenceTransformQuantEntropyConfig,
    /// Loop filter selection.
    #[wire(domain = Structure)]
    pub sequence_filter_config: Av2SequenceFilterConfig,
    /// Optional sequence-wide tile arrangement.
    #[wire(domain = Structure)]
    pub sequence_tile_config: Option<Av2SequenceTileConfig>,
    /// Film grain may be present in this sequence.
    #[wire(domain = Flag)]
    pub film_grain_params_present: bool,
}

/// A selected layer omits one or more lower layers it depends on.
/// The bits of `missing` are reference layer IDs in the indicated dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av2LayerMapError {
    Embedded {
        mlayer_id: u8,
        missing: u8,
    },
    Temporal {
        mlayer_id: u8,
        tlayer_id: u8,
        missing: u8,
    },
}

/// Locations in sequence_header_obu() used by the pixel backend adapter.
/// The same parser defines the boundaries for all conditional syntax.
pub(crate) enum SequenceBoundary {
    MaxFrameSize,
    PrefixEnd,
    SegmentConfig,
    ExplicitFlag,
    TileConfigStart,
    TileConfigEnd,
}

impl Av2SequenceHeader {
    // §5.4.1 initializes each row to all lower layers and self. A single
    // temporal map, when present, is shared by every embedded layer.
    fn default_dependencies(layer: u8) -> u8 {
        let bit = 1u8 << layer;
        bit | (bit - 1)
    }

    pub(crate) fn embedded_dependencies(&self, m: u8) -> u8 {
        self.mlayer_dependency_map
            .as_ref()
            .map_or_else(|| Self::default_dependencies(m), |map| map[usize::from(m)])
    }

    pub(crate) fn temporal_dependencies(&self, m: u8, t: u8) -> u8 {
        match self.tlayer_dependency_map.as_slice() {
            [] => Self::default_dependencies(t),
            [rows] => rows[usize::from(t)],
            maps => maps[usize::from(m)][usize::from(t)],
        }
    }

    /// M/T dependencies inside an already selected §7.6 decoder context.
    /// X identifiers on retained sources may predate an MSDO reassignment.
    pub(crate) fn allows_reference(&self, current: Av2ObuHeader, reference: Av2ObuHeader) -> bool {
        let m = current.mlayer_id();
        let t = current.tlayer_id();
        m <= self.prefix.max_mlayer_id
            && t <= self.prefix.max_tlayer_id
            && self.embedded_dependencies(m) & (1 << reference.mlayer_id()) != 0
            && self.temporal_dependencies(m, t) & (1 << reference.tlayer_id()) != 0
    }

    /// §§6.8.9 and 6.10.7 use the same dependency closure for LCR and OPS.
    /// Only selected rows of the activated sequence impose requirements.
    pub(crate) fn check_layer_dependencies(
        &self,
        mlayer_map: u8,
        tlayer_map: impl Fn(u8) -> u8,
    ) -> Result<(), Av2LayerMapError> {
        for m in 0..=self.prefix.max_mlayer_id {
            if mlayer_map & (1 << m) == 0 {
                continue;
            }
            let missing = self.embedded_dependencies(m) & !mlayer_map;
            if missing != 0 {
                return Err(Av2LayerMapError::Embedded {
                    mlayer_id: m,
                    missing,
                });
            }
            let temporal = tlayer_map(m);
            for t in 0..=self.prefix.max_tlayer_id {
                if temporal & (1 << t) != 0 {
                    let missing = self.temporal_dependencies(m, t) & !temporal;
                    if missing != 0 {
                        return Err(Av2LayerMapError::Temporal {
                            mlayer_id: m,
                            tlayer_id: t,
                            missing,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// The transitive closure of embedded dependencies is used when a
    /// switch marks the slots of dependent layers as restricted (§5.4.1).
    pub(crate) fn layer_present(&self, current: u8, reference: u8) -> bool {
        if reference > current || current > self.prefix.max_mlayer_id {
            return false;
        }
        let Some(map) = &self.mlayer_dependency_map else {
            return true;
        };
        let mut active = 1u8 << current;
        for layer in (reference..=current).rev() {
            if active & (1 << layer) != 0 {
                active |= map[usize::from(layer)];
            }
        }
        active & (1 << reference) != 0
    }

    // Keep the existing 4:2:0 reference budget. A 4:2:0 picture has three
    // samples per two luma pixels. Round up after accounting for both chroma
    // planes, including the final column of an odd-width 4:2:2 picture.
    pub(crate) fn reference_samples(&self, width: u32, height: u32) -> u64 {
        let luma = u64::from(width) * u64::from(height);
        if !self.prefix.chroma_format_idc.is_high_chroma() {
            return luma;
        }
        let (w, h) = Subsampling::plane(self.prefix.chroma_format_idc, 1).size((width, height));
        ((luma + 2 * u64::from(w) * u64::from(h)) * 2).div_ceil(3)
    }

    /// Number of active reference slots in §5.4.6, including the two inferred defaults.
    pub(crate) fn reference_slots(&self) -> u8 {
        if self.prefix.single_picture_header_flag {
            2
        } else {
            self.sequence_inter_config
                .num_ref_frames_minus_1
                .map_or(8, |n| n + 1)
        }
    }

    fn dependencies<B: BitCursor>(
        b: &mut B,
        field: FieldSpec,
        max_layer: u8,
    ) -> Av2CodecResult<Vec<u8>> {
        let mut rows = vec![1]; // The base layer references only itself.
        for layer in 1..=max_layer {
            let row = b.scope_indexed(Self::F.current_layer, u32::from(layer), |b| {
                let mut mask = 0u8;
                for reference in (0..=layer).rev() {
                    let bit =
                        b.scope_indexed(Self::F.reference_layer, u32::from(reference), |b| {
                            b.bit(field)
                        })?;
                    mask |= u8::from(bit) << reference;
                }
                Ok::<_, Av2CodecError>(mask)
            })?;
            rows.push(row);
        }
        Ok(rows)
    }

    pub(crate) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        Self::parse_with_boundaries(b, |_, _| {})
    }

    pub(crate) fn parse_with_boundaries<B: BitCursor>(
        b: &mut B,
        mut mark: impl FnMut(SequenceBoundary, &B),
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let prefix = Av2SequenceHeaderPrefix::parse(b, &mut mark)?;
        let mono = prefix.chroma_format_idc == Av2ChromaFormat::Monochrome;
        let single = prefix.single_picture_header_flag;
        mark(SequenceBoundary::PrefixEnd, b);
        let mlayer_dependency_map =
            if prefix.max_mlayer_id > 0 && b.bit(f.mlayer_dependency_present_flag)? {
                Some(Self::dependencies(
                    b,
                    f.mlayer_dependency_map,
                    prefix.max_mlayer_id,
                )?)
            } else {
                None
            };
        let mut tlayer_dependency_map = Vec::new();
        if prefix.max_tlayer_id > 0 && b.bit(f.tlayer_dependency_present_flag)? {
            let separate =
                prefix.max_mlayer_id > 0 && b.bit(f.multi_tlayer_dependency_map_present_flag)?;
            let last = if separate { prefix.max_mlayer_id } else { 0 };
            for layer in 0..=last {
                tlayer_dependency_map.push(b.scope_indexed(
                    f.embedded_layer,
                    u32::from(layer),
                    |b| Self::dependencies(b, f.tlayer_dependency_map, prefix.max_tlayer_id),
                )?);
            }
        }
        let sequence_partition_config = b.scope(f.sequence_partition_config, |b| {
            Av2SequencePartitionConfig::parse(b, mono, single)
        })?;
        let sb = sequence_partition_config.superblock_size();
        mark(SequenceBoundary::SegmentConfig, b);
        let sequence_segment_config =
            b.scope(f.sequence_segment_config, Av2SequenceSegmentConfig::parse)?;
        let sequence_intra_config = b.scope(f.sequence_intra_config, |b| {
            Av2SequenceIntraConfig::parse(b, mono)
        })?;
        let sequence_inter_config = b.scope(f.sequence_inter_config, |b| {
            Av2SequenceInterConfig::parse(b, single, &mut mark)
        })?;
        let sequence_scc_config = b.scope(f.sequence_scc_config, |b| {
            Av2SequenceSccConfig::parse(b, single)
        })?;
        let sequence_transform_quant_entropy_config = b
            .scope(f.sequence_transform_quant_entropy_config, |b| {
                Av2SequenceTransformQuantEntropyConfig::parse(b, mono, single)
            })?;
        let sequence_filter_config = b.scope(f.sequence_filter_config, |b| {
            Av2SequenceFilterConfig::parse(b, single, sb)
        })?;
        mark(SequenceBoundary::TileConfigStart, b);
        let sequence_tile_config = if b.bit(f.seq_tile_info_present_flag)? {
            Some(b.scope(f.sequence_tile_config, |b| {
                Av2SequenceTileConfig::parse(b, &prefix, sb)
            })?)
        } else {
            None
        };
        mark(SequenceBoundary::TileConfigEnd, b);
        let film_grain_params_present = b.bit(f.film_grain_params_present)?;
        Ok(Self {
            prefix,
            mlayer_dependency_map,
            tlayer_dependency_map,
            sequence_partition_config,
            sequence_segment_config,
            sequence_intra_config,
            sequence_inter_config,
            sequence_scc_config,
            sequence_transform_quant_entropy_config,
            sequence_filter_config,
            sequence_tile_config,
            film_grain_params_present,
        })
    }
}
