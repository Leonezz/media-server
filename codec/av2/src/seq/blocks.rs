//! Sequence partition, segment, intra prediction and filtering syntax.

use crate::errors::Av2CodecResult;
use wire_codec::{BitCursor, FieldSpec, WireSchema};

const SB_64: u32 = 64;
const SB_128: u32 = 128;
const SB_256: u32 = 256;

/// Sequence superblock size and block partition tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_partition_config", spec = media_standards::AV2, syntax = "5.4.3", semantics = "6.4.3")]
#[wire_transient(
    reduce_pb_aspect_ratio,
    domain = Flag,
    doc = "Presence of an explicit reduced aspect ratio exponent."
)]
pub struct Av2SequencePartitionConfig {
    /// Use 256 × 256 superblocks for inter frames, otherwise read the smaller-size selector.
    #[wire(domain = Flag)]
    pub use_256x256_superblock: bool,
    /// Use 128 × 128 superblocks instead of 64 × 64 when the larger size is disabled.
    #[wire(domain = Flag)]
    pub use_128x128_superblock: bool,
    /// Allow separate luma and chroma partition trees.
    #[wire(domain = Flag)]
    pub enable_sdp: bool,
    /// Permit separate luma and chroma partitioning in inter frames.
    #[wire(domain = Flag)]
    pub enable_extended_sdp: bool,
    /// Enable extended partition types.
    #[wire(domain = Flag)]
    pub enable_ext_partitions: bool,
    /// Enable asymmetric four-way partitions.
    #[wire(domain = Flag)]
    pub enable_uneven_4way_partitions: bool,
    /// Maximum block aspect ratio exponent minus one. Zero limits the ratio to 2, one to 4.
    #[wire(domain = Numeric)]
    pub max_pb_aspect_ratio_log2_minus_1: Option<bool>,
}

impl Av2SequencePartitionConfig {
    pub(super) fn parse<B: BitCursor>(b: &mut B, mono: bool, single: bool) -> Av2CodecResult<Self> {
        let f = Self::F;
        let use_256x256_superblock = b.bit(f.use_256x256_superblock)?;
        let use_128x128_superblock = !use_256x256_superblock && b.bit(f.use_128x128_superblock)?;
        let enable_sdp = !mono && b.bit(f.enable_sdp)?;
        let enable_extended_sdp = enable_sdp && !single && b.bit(f.enable_extended_sdp)?;
        let enable_ext_partitions = b.bit(f.enable_ext_partitions)?;
        let enable_uneven_4way_partitions =
            enable_ext_partitions && b.bit(f.enable_uneven_4way_partitions)?;
        let reduce_pb_aspect_ratio = b.bit(f.reduce_pb_aspect_ratio)?;
        let max_pb_aspect_ratio_log2_minus_1 = if reduce_pb_aspect_ratio {
            Some(b.bit(f.max_pb_aspect_ratio_log2_minus_1)?)
        } else {
            None
        };
        Ok(Self {
            use_256x256_superblock,
            use_128x128_superblock,
            enable_sdp,
            enable_extended_sdp,
            enable_ext_partitions,
            enable_uneven_4way_partitions,
            max_pb_aspect_ratio_log2_minus_1,
        })
    }
}

impl Av2SequencePartitionConfig {
    pub const fn superblock_size(&self) -> u32 {
        if self.use_256x256_superblock {
            SB_256
        } else if self.use_128x128_superblock {
            SB_128
        } else {
            SB_64
        }
    }
}

const STANDARD_SEGMENTS: usize = 8;
const EXTENDED_SEGMENTS: usize = 16;
const SEG_LVL_ALT_Q: usize = 0;
const SEG_LVL_MAX: usize = 3;

/// Signalled segment features. Only ALT_Q has a nonzero-width value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "seg_info", spec = media_standards::AV2, syntax = "5.4.9", semantics = "6.4.9")]
#[wire_scope(feature, doc = "One segment feature in ALT_Q, SKIP, GLOBALMV order.")]
pub struct Av2Segment {
    /// Enable the indexed feature, in alternate quantizer, skip and global motion order.
    #[wire(domain = Flag)]
    pub feature_enabled: [bool; SEG_LVL_MAX],
    /// Signed raw quantizer adjustment before clipping, inferred zero when disabled.
    #[wire(domain = Numeric)]
    pub feature_value: i16,
}

impl Av2Segment {
    pub(crate) const ALT_Q_SIGNED_BITS: u32 = 10;

    /// The raw signed adjustment remains available for inspection (§5.4.9).
    pub(crate) fn delta_q(&self) -> i16 {
        const MAXQ_BITS: i16 = 255 + 4 * 24;
        self.feature_value.clamp(-MAXQ_BITS, MAXQ_BITS)
    }

    pub(crate) fn parse_rows<B: BitCursor>(
        b: &mut B,
        field: FieldSpec,
        extended: bool,
    ) -> Av2CodecResult<Vec<Self>> {
        let count = if extended {
            EXTENDED_SEGMENTS
        } else {
            STANDARD_SEGMENTS
        };
        (0..count)
            .map(|i| b.scope_indexed(field, i as u32, Self::parse))
            .collect()
    }

    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut feature_enabled = [false; SEG_LVL_MAX];
        let mut feature_value = 0;
        for (index, enabled) in feature_enabled.iter_mut().enumerate() {
            b.scope_indexed(f.feature, index as u32, |b| {
                *enabled = b.bit(f.feature_enabled)?;
                if *enabled && index == SEG_LVL_ALT_Q {
                    feature_value = b.su(f.feature_value, Self::ALT_Q_SIGNED_BITS)? as i16;
                }
                Ok::<_, crate::errors::Av2CodecError>(())
            })?;
        }
        Ok(Self {
            feature_enabled,
            feature_value,
        })
    }
}

/// Sequence-level segment feature data.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_segment_config", spec = media_standards::AV2, syntax = "5.4.4", semantics = "6.4.4")]
#[wire_transient(
    seq_seg_info_present_flag,
    domain = Flag,
    doc = "Whether the sequence supplies a segment feature table."
)]
pub struct Av2SequenceSegmentConfig {
    /// Increase the segment limit from eight to sixteen.
    #[wire(domain = Flag)]
    pub enable_ext_seg: bool,
    /// Allow frame-level segment changes when a table is present.
    #[wire(domain = Flag)]
    pub seq_allow_seg_info_change: bool,
    /// Feature rows in increasing segment order, empty if omitted.
    #[wire(rename = "seg_info", domain = Structure)]
    pub segments: Vec<Av2Segment>,
}

impl Av2SequenceSegmentConfig {
    pub(crate) const fn max_segments(&self) -> usize {
        if self.enable_ext_seg {
            EXTENDED_SEGMENTS
        } else {
            STANDARD_SEGMENTS
        }
    }

    pub(super) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let enable_ext_seg = b.bit(f.enable_ext_seg)?;
        let mut segments = Vec::new();
        let mut seq_allow_seg_info_change = false;
        if b.bit(f.seq_seg_info_present_flag)? {
            seq_allow_seg_info_change = b.bit(f.seq_allow_seg_info_change)?;
            segments = Av2Segment::parse_rows(b, f.segments, enable_ext_seg)?;
        }
        Ok(Self {
            enable_ext_seg,
            seq_allow_seg_info_change,
            segments,
        })
    }
}

wire_codec::value_table! {
    CflDownsamplingFilter, "av2.cfl_ds_filter_index", media_standards::AV2, "6.4.5",
    [
        (Exact(0), Assigned, "Average", "Average the corresponding luma samples for subsampled chroma."),
        (Exact(1), Assigned, "Horizontal weighting", "Apply horizontal 1:2:1 weights, averaging two rows for 4:2:0."),
        (Exact(2), Assigned, "Centred", "Use a cross-shaped filter for 4:2:0 or the centre sample for 4:2:2."),
        (Exact(3), Assigned, "Average (alternate code)", "Select the same downsampling filters as code 0."),
    ]
}

/// Intra prediction tool selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_intra_config", spec = media_standards::AV2, syntax = "5.4.5", semantics = "6.4.5")]
pub struct Av2SequenceIntraConfig {
    /// Allow the DIP intra prediction mode.
    #[wire(domain = Flag)]
    pub enable_dip: bool,
    /// Filter intra reference samples.
    #[wire(domain = Flag)]
    pub enable_intra_edge_filter: bool,
    /// Allow multiple reference line selection.
    #[wire(domain = Flag)]
    pub enable_mrls: bool,
    /// Allow chroma-from-luma intra prediction.
    #[wire(domain = Flag)]
    pub enable_cfl_intra: bool,
    /// Luma downsampling selector for chroma-from-luma prediction and loop restoration.
    #[wire(values = CflDownsamplingFilter, semantics = "7.13.5")]
    pub cfl_ds_filter_index: u8,
    /// Allow multi-hypothesis cross-component prediction.
    #[wire(domain = Flag)]
    pub enable_mhccp: bool,
    /// Allow the IBP prediction tool.
    #[wire(domain = Flag)]
    pub enable_ibp: bool,
}

impl Av2SequenceIntraConfig {
    pub(super) fn parse<B: BitCursor>(b: &mut B, mono: bool) -> Av2CodecResult<Self> {
        let f = Self::F;
        let enable_dip = b.bit(f.enable_dip)?;
        let enable_intra_edge_filter = b.bit(f.enable_intra_edge_filter)?;
        let enable_mrls = b.bit(f.enable_mrls)?;
        let enable_cfl_intra = b.bit(f.enable_cfl_intra)?;
        let cfl_ds_filter_index = if mono {
            0
        } else {
            b.u8_bits(f.cfl_ds_filter_index, 2)?
        };
        let enable_mhccp = b.bit(f.enable_mhccp)?;
        let enable_ibp = b.bit(f.enable_ibp)?;
        Ok(Self {
            enable_dip,
            enable_intra_edge_filter,
            enable_mrls,
            enable_cfl_intra,
            cfl_ds_filter_index,
            enable_mhccp,
            enable_ibp,
        })
    }
}

/// Restoration disables for luma and chroma.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "restoration_tools", spec = media_standards::AV2, syntax = "5.4.10", semantics = "6.4.10")]
pub struct Av2RestorationTools {
    /// Disable PC Wiener for luma.
    #[wire(domain = Flag)]
    pub luma_pc_wiener_disabled: bool,
    /// Disable nonseparable Wiener for luma.
    #[wire(domain = Flag)]
    pub luma_nonsep_disabled: bool,
    /// Chroma restoration control is independently signalled.
    #[wire(domain = Flag)]
    pub lr_tools_uv_present: bool,
    /// Disable nonseparable Wiener for chroma.
    #[wire(domain = Flag)]
    pub chroma_nonsep_disabled: bool,
}

impl Av2RestorationTools {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let luma_pc_wiener_disabled = b.bit(f.luma_pc_wiener_disabled)?;
        let luma_nonsep_disabled = b.bit(f.luma_nonsep_disabled)?;
        let lr_tools_uv_present = b.bit(f.lr_tools_uv_present)?;
        let chroma_nonsep_disabled = if lr_tools_uv_present {
            b.bit(f.chroma_nonsep_disabled)?
        } else {
            luma_nonsep_disabled
        };
        Ok(Self {
            luma_pc_wiener_disabled,
            luma_nonsep_disabled,
            lr_tools_uv_present,
            chroma_nonsep_disabled,
        })
    }
}

/// Loop filters and deblocking parameter syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_filter_config", spec = media_standards::AV2, syntax = "5.4.10", semantics = "6.4.10")]
pub struct Av2SequenceFilterConfig {
    /// Prevent filtering across tile boundaries.
    #[wire(domain = Flag)]
    pub disable_loopfilters_across_tiles: bool,
    /// Enable constrained directional enhancement filtering.
    #[wire(domain = Flag)]
    pub enable_cdef: bool,
    /// Enable the GDF loop filter.
    #[wire(domain = Flag)]
    pub enable_gdf: bool,
    /// Use the superblock size for GDF units, otherwise derive their size from tile alignment.
    #[wire(domain = Flag)]
    pub gdf_unit_matches_sb_size: bool,
    /// Enable loop restoration.
    #[wire(domain = Flag)]
    pub enable_restoration: bool,
    /// Luma PC Wiener, luma nonseparable Wiener and optional chroma nonseparable Wiener disable flags.
    #[wire(domain = Structure)]
    pub lr_tools_disable: Option<Av2RestorationTools>,
    /// Enable cross-component sample offset.
    #[wire(domain = Flag)]
    pub enable_ccso: bool,
    /// Use the superblock size for CCSO units, otherwise derive their size from tile alignment.
    #[wire(domain = Flag)]
    pub ccso_unit_matches_sb_size: bool,
    /// Apply CDEF on skipped transforms unconditionally.
    #[wire(domain = Flag)]
    pub cdef_on_skip_txfm_always_on: bool,
    /// Disable CDEF on skipped transforms when set, otherwise defer to the frame setting.
    #[wire(domain = Flag)]
    pub cdef_on_skip_txfm_disabled: bool,
    /// Deblocking parameter width minus two.
    #[wire(domain = Numeric)]
    pub df_par_bits_minus_2: u8,
}

impl Av2SequenceFilterConfig {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        single: bool,
        sb_size: u32,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let disable_loopfilters_across_tiles = b.bit(f.disable_loopfilters_across_tiles)?;
        let enable_cdef = b.bit(f.enable_cdef)?;
        let enable_gdf = b.bit(f.enable_gdf)?;
        let gdf_unit_matches_sb_size =
            enable_gdf && sb_size == SB_64 && b.bit(f.gdf_unit_matches_sb_size)?;
        let enable_restoration = b.bit(f.enable_restoration)?;
        let lr_tools_disable = if enable_restoration {
            Some(b.scope(f.lr_tools_disable, Av2RestorationTools::parse)?)
        } else {
            None
        };
        let enable_ccso = b.bit(f.enable_ccso)?;
        let ccso_unit_matches_sb_size = enable_ccso && b.bit(f.ccso_unit_matches_sb_size)?;
        let cdef_on_skip_txfm_always_on = !single && b.bit(f.cdef_on_skip_txfm_always_on)?;
        let cdef_on_skip_txfm_disabled =
            !single && !cdef_on_skip_txfm_always_on && b.bit(f.cdef_on_skip_txfm_disabled)?;
        let df_par_bits_minus_2 = b.u8_bits(f.df_par_bits_minus_2, 2)?;
        Ok(Self {
            disable_loopfilters_across_tiles,
            enable_cdef,
            enable_gdf,
            gdf_unit_matches_sb_size,
            enable_restoration,
            lr_tools_disable,
            enable_ccso,
            ccso_unit_matches_sb_size,
            cdef_on_skip_txfm_always_on,
            cdef_on_skip_txfm_disabled,
            df_par_bits_minus_2,
        })
    }
}
