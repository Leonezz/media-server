//! Deterministic tail of a single-tile closed-loop key (§§5.18.2, 5.19).
//! Stop at the first unsupported conditional branch. In particular, a filter
//! enable is never interpreted as a later zero alignment bit.

use super::Av2MultiFrameHeader;
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    seq::{Av2ChromaFormat, Av2SequenceHeader},
};
use wire_codec::{BitCursor, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "deblocking_filter_params", spec = media_standards::AV2, syntax = "5.18.5.2", semantics = "6.17.5.2")]
#[wire_scope(filter, doc = "One plane and direction combination.")]
#[wire_scope(delta, doc = "Quantizer adjustment for an enabled direction.")]
#[wire_transient(
    df_delta_q_present,
    domain = Flag,
    doc = "Presence of a coded deblocking filter adjustment."
)]
pub struct Av2Deblocking {
    /// Effective vertical Y, horizontal Y, U and V filter flags.
    #[wire(domain = Flag)]
    pub apply_deblocking_filter: [bool; 4],
    /// Subtract half the range set by df_par_bits_minus_2 + 2 bits to recover each signed adjustment.
    #[wire(domain = Contextual)]
    pub df_delta_q: [Option<u8>; 4],
}

impl Av2Deblocking {
    fn parse<B: BitCursor>(
        b: &mut B,
        mfh: Option<&Av2MultiFrameHeader>,
        chroma: bool,
        width: u32,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let inherited = mfh.and_then(|h| h.mfh_apply_deblocking_filter);
        let mut filters = [false; 4];
        for i in 0..filters.len() {
            if i == 2 && !(chroma && (filters[0] || filters[1])) {
                break;
            }
            filters[i] = if let Some(enabled) = inherited {
                enabled[i]
            } else {
                b.scope_indexed(f.filter, i as u32, |b| b.bit(f.apply_deblocking_filter))?
            };
        }
        let mut df_delta_q = [None; 4];
        for (i, enabled) in filters.iter().enumerate() {
            if *enabled {
                df_delta_q[i] = b.scope_indexed(f.delta, i as u32, |b| {
                    b.bit(f.df_delta_q_present)?
                        .then(|| b.u8_bits(f.df_delta_q, width))
                        .transpose()
                })?;
            }
        }
        Ok(Self {
            apply_deblocking_filter: filters,
            df_delta_q,
        })
    }
}

// The bit selects one of two modes. Lossless ONLY_4X4 transmits no selector.
wire_codec::value_table! {
    TransformSizeMode, "av2.tx_mode_select", media_standards::AV2, "5.18.8.1",
    [
        (Exact(0), Assigned, "TX_MODE_LARGEST", "Use the largest transform that fits each block."),
        (Exact(1), Assigned, "TX_MODE_SELECT", "Signal the transform size for each eligible block."),
    ]
}

wire_codec::value_table! {
    TransformSetRestriction, "av2.reduced_tx_set", media_standards::AV2, "5.20.8.3",
    [
        (Exact(0), Assigned, "Full set", "Apply the ordinary luma transform rules for the block size and prediction mode."),
        (Exact(1), Assigned, "Reduced inter and intra", "Select DCT_IDTX for inter or INTRA_2 for intra when size permits."),
        (Exact(2), Assigned, "DCT and identity", "Select DCT_IDTX for either prediction mode when size permits."),
        (Exact(3), Assigned, "Reduced with IDDCT", "Select DCT_IDTX_IDDCT for inter or INTRA_2 for intra when size permits."),
    ]
}

/// Resolved fields after the base quantizer. A partial tail retains the last
/// signalled decision. Only a located tile payload establishes completion.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "key_frame_tail", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_scope(
    plane,
    syntax = "5.18.7.11",
    doc = "Restoration tool selection for a plane."
)]
#[wire_scope(alignment, syntax = "5.2.4", doc = "One bit of tile-group alignment.")]
#[wire_transient(
    zero_bit,
    domain = Reserved,
    syntax = "5.2.4",
    doc = "Must be zero before the tile payload."
)]
pub struct Av2KeyFrameTail {
    /// Frame uses per-segment parameters.
    #[wire(syntax = "5.18.7.1", semantics = "6.17.7.1", domain = Flag)]
    pub segmentation_enabled: bool,
    /// Frame uses quantization matrices.
    #[wire(syntax = "5.18.6.2", semantics = "6.17.6.2", domain = Flag)]
    pub using_qmatrix: Option<bool>,
    /// Per-block quantizer adjustments are present.
    #[wire(syntax = "5.18.7.8", semantics = "6.17.7.4", domain = Flag)]
    pub delta_q_present: Option<bool>,
    /// Left shift applied to decoded quantizer index deltas.
    #[wire(syntax = "5.18.7.8", semantics = "6.17.7.4", domain = Numeric)]
    pub delta_q_res: Option<u8>,
    /// Effective trellis-coded quantization decision.
    #[wire(domain = Flag)]
    pub allow_tcq: Option<bool>,
    /// Effective parity hiding decision.
    #[wire(domain = Flag)]
    pub allow_parity_hiding: Option<bool>,
    /// Deblocking controls for non-lossless frames.
    #[wire(domain = Structure)]
    pub deblocking: Option<Av2Deblocking>,
    /// Guided filtering enable.
    #[wire(syntax = "5.18.7.9", semantics = "6.17.7.5", domain = Flag)]
    pub gdf_frame_enable: Option<bool>,
    /// Constrained directional enhancement enable.
    #[wire(syntax = "5.18.7.10", semantics = "6.17.7.6", domain = Flag)]
    pub cdef_frame_enable: Option<bool>,
    /// Index in the restoration tools enabled for this plane by the sequence. Zero selects no filter.
    #[wire(syntax = "5.18.7.11", semantics = "6.17.7.7", domain = Contextual)]
    pub tool_index: [Option<u8>; 3],
    /// Cross-component sample offset enable.
    #[wire(syntax = "5.18.7.12", semantics = "6.17.7.8", domain = Flag)]
    pub ccso_frame_flag: Option<bool>,
    /// Select per-block transform sizes or use the largest fitting size on non-lossless frames.
    #[wire(syntax = "5.18.8.1", semantics = "6.17.8.1", values = TransformSizeMode)]
    pub tx_mode_select: Option<bool>,
    /// Luma transform restriction subject to block size and inter or intra prediction.
    #[wire(values = TransformSetRestriction)]
    pub reduced_tx_set: Option<u8>,
}

impl Av2KeyFrameTail {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
        base_q_idx: u16,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut tail = Self {
            segmentation_enabled: b.bit(f.segmentation_enabled)?,
            ..Self::default()
        };
        if tail.segmentation_enabled {
            return Ok(tail);
        }
        let using_qmatrix = b.bit(f.using_qmatrix)?;
        tail.using_qmatrix = Some(using_qmatrix);
        if using_qmatrix {
            return Ok(tail);
        }
        let delta = base_q_idx > 0 && b.bit(f.delta_q_present)?;
        tail.delta_q_present = Some(delta);
        if delta {
            tail.delta_q_res = Some(b.u8_bits(f.delta_q_res, 2)?);
        }
        // With segmentation off and a positive base index no segment can
        // satisfy the lossless test. Otherwise filter syntax may be absent.
        if base_q_idx == 0 {
            return Ok(tail);
        }
        let modes = &seq.sequence_transform_quant_entropy_config;
        let tcq = if modes.choose_tcq_per_frame {
            b.bit(f.allow_tcq)?
        } else {
            modes.enable_tcq
        };
        tail.allow_tcq = Some(tcq);
        tail.allow_parity_hiding =
            Some(!tcq && modes.enable_parity_hiding && b.bit(f.allow_parity_hiding)?);
        let filter = &seq.sequence_filter_config;
        let chroma = seq.prefix.chroma_format_idc != Av2ChromaFormat::Monochrome;
        tail.deblocking = Some(b.scope(f.deblocking, |b| {
            Av2Deblocking::parse(b, mfh, chroma, u32::from(filter.df_par_bits_minus_2) + 2)
        })?);
        let single = seq.prefix.single_picture_header_flag;
        if filter.enable_gdf {
            let enabled = single || b.bit(f.gdf_frame_enable)?;
            tail.gdf_frame_enable = Some(enabled);
            if enabled {
                return Ok(tail);
            }
        }
        if filter.enable_cdef {
            let enabled = single || b.bit(f.cdef_frame_enable)?;
            tail.cdef_frame_enable = Some(enabled);
            if enabled {
                return Ok(tail);
            }
        }
        if let Some(tools) = filter.lr_tools_disable {
            let planes = if chroma { 3 } else { 1 };
            for plane in 0..planes {
                // RESTORE_NONE, any enabled filters and, if two filters are
                // available, an additional RESTORE_SWITCHABLE option.
                let count = if plane == 0 {
                    1 + u32::from(!tools.luma_pc_wiener_disabled)
                        + u32::from(!tools.luma_nonsep_disabled)
                } else {
                    1 + u32::from(!tools.chroma_nonsep_disabled)
                };
                let n = count + u32::from(count > 2);
                let tool = if n == 1 {
                    0
                } else {
                    b.scope_indexed(f.plane, plane as u32, |b| b.ns(f.tool_index, n))? as u8
                };
                tail.tool_index[plane] = Some(tool);
                if tool != 0 {
                    return Ok(tail);
                }
            }
        }
        if filter.enable_ccso {
            let enabled = single || b.bit(f.ccso_frame_flag)?;
            tail.ccso_frame_flag = Some(enabled);
            if enabled {
                return Ok(tail);
            }
        }
        tail.tx_mode_select = Some(b.bit(f.tx_mode_select)?);
        tail.reduced_tx_set = Some(b.u8_bits(f.reduced_tx_set, 2)?);
        // No inter-reference, global motion or film-grain fields remain on
        // this branch. One tile implies no explicit tile start/end fields.
        let mut index = 0;
        while !b.is_byte_aligned() {
            b.scope_indexed(f.alignment, index, |b| {
                b.try_map_bit(f.zero_bit, |one| {
                    if one {
                        Err(Av2CodecError::invalid("zero_bit", one))
                    } else {
                        Ok(())
                    }
                })
            })?;
            index += 1;
        }
        Ok(tail)
    }
}
