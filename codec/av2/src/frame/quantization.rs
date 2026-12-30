//! Frame quantization, effective segment features and lossless gates (§5.18).
use wire_codec::{BitCursor, WireSchema};

use super::Av2MultiFrameHeader;
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    seq::{
        Av2BitDepth, Av2ChromaFormat, Av2Segment, Av2SequenceHeader,
        Av2SequenceTransformQuantEntropyConfig as Modes,
    },
};

/// Optional frame delta, including the distinction between zero and omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_read_delta_q", spec = media_standards::AV2, syntax = "5.18.6.3", semantics = "6.17.6.3")]
#[wire_transient(delta_coded, domain = Flag, doc = "Presence of an explicit signed delta.")]
pub struct Av2DeltaQ {
    /// Signed offset relative to the base index.
    #[wire(domain = Numeric)]
    pub delta_q: Option<i8>,
}

impl Av2DeltaQ {
    const BITS: u32 = 7;

    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let delta_q = if b.bit(f.delta_coded)? {
            Some(b.su(f.delta_q, Self::BITS)? as i8)
        } else {
            None
        };
        Ok(Self { delta_q })
    }
}

/// Quantizer syntax in coding order. A TIP output never signals DC offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_quantization_params", spec = media_standards::AV2, syntax = "5.18.6.1", semantics = "6.17.6.1")]
pub struct Av2Quantization {
    /// Base luma AC quantizer index.
    #[wire(domain = Numeric)]
    pub base_q_idx: u16,
    /// Luma DC adjustment.
    #[wire(domain = Structure)]
    pub delta_q_y_dc: Option<Av2DeltaQ>,
    /// Separate V component adjustments are present.
    #[wire(domain = Flag)]
    pub diff_uv_delta: bool,
    /// U DC adjustment.
    #[wire(domain = Structure)]
    pub delta_q_u_dc: Option<Av2DeltaQ>,
    /// U AC adjustment.
    #[wire(domain = Structure)]
    pub delta_q_u_ac: Option<Av2DeltaQ>,
    /// V DC adjustment.
    #[wire(domain = Structure)]
    pub delta_q_v_dc: Option<Av2DeltaQ>,
    /// V AC adjustment.
    #[wire(domain = Structure)]
    pub delta_q_v_ac: Option<Av2DeltaQ>,
}

/// The three quantizer values retained by the reference update in §7.23.
/// The sequence-level chroma offset is added later, in §7.16.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReferenceQuantization {
    pub(super) base_q_idx: u16,
    pub(super) delta_q_uv_ac: [i8; 2],
}

impl From<Av2Quantization> for ReferenceQuantization {
    fn from(q: Av2Quantization) -> Self {
        let delta = |d: Option<Av2DeltaQ>| d.and_then(|v| v.delta_q).unwrap_or_default();
        let u = delta(q.delta_q_u_ac);
        let v = if q.diff_uv_delta {
            delta(q.delta_q_v_ac)
        } else {
            u
        };
        Self {
            base_q_idx: q.base_q_idx,
            delta_q_uv_ac: [u, v],
        }
    }
}

impl ReferenceQuantization {
    pub(super) fn tip_mean([a, b]: [Self; 2]) -> Self {
        Self {
            base_q_idx: (a.base_q_idx + b.base_q_idx).div_ceil(2),
            // §5.18.2 uses Round2, including for a negative odd sum.
            delta_q_uv_ac: std::array::from_fn(|i| {
                let sum = i16::from(a.delta_q_uv_ac[i]) + i16::from(b.delta_q_uv_ac[i]);
                ((sum + 1) >> 1) as i8
            }),
        }
    }
}

impl Av2Quantization {
    fn base_bits(seq: &Av2SequenceHeader) -> u32 {
        match seq.prefix.bit_depth_idc {
            Av2BitDepth::Eight => 8,
            Av2BitDepth::Ten => 9,
        }
    }

    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        tip: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let modes = &seq.sequence_transform_quant_entropy_config;
        let base_q_idx = b.u16_bits(f.base_q_idx, Self::base_bits(seq))?;
        let delta_q_y_dc = (!tip && modes.y_dc_delta_q_enabled)
            .then(|| b.scope(f.delta_q_y_dc, Av2DeltaQ::parse))
            .transpose()?;
        let dc = !tip && modes.uv_dc_delta_q_enabled;
        let ac = modes.uv_ac_delta_q_enabled;
        let diff_uv_delta = (dc || ac) && modes.separate_uv_delta_q && b.bit(f.diff_uv_delta)?;
        let delta_q_u_dc = dc
            .then(|| b.scope(f.delta_q_u_dc, Av2DeltaQ::parse))
            .transpose()?;
        let delta_q_u_ac = ac
            .then(|| b.scope(f.delta_q_u_ac, Av2DeltaQ::parse))
            .transpose()?;
        let delta_q_v_dc = (diff_uv_delta && dc)
            .then(|| b.scope(f.delta_q_v_dc, Av2DeltaQ::parse))
            .transpose()?;
        let delta_q_v_ac = (diff_uv_delta && ac)
            .then(|| b.scope(f.delta_q_v_ac, Av2DeltaQ::parse))
            .transpose()?;
        Ok(Self {
            base_q_idx,
            delta_q_y_dc,
            diff_uv_delta,
            delta_q_u_dc,
            delta_q_u_ac,
            delta_q_v_dc,
            delta_q_v_ac,
        })
    }

    /// §5.18.6.1 and §7.14.2, in the order Y DC, U DC/AC, V DC/AC.
    /// Keep the original deltas for reference refreshes (§7.23).
    pub(crate) fn effective_deltas(&self, modes: &Modes) -> [i16; 5] {
        let delta = |q: Option<Av2DeltaQ>| i16::from(q.and_then(|v| v.delta_q).unwrap_or(0));
        let ydc = Modes::base_delta(modes.base_y_dc_delta_q) + delta(self.delta_q_y_dc);
        let [uac, vac] = ReferenceQuantization::from(*self)
            .delta_q_uv_ac
            .map(|v| Modes::base_delta(modes.base_uv_ac_delta_q) + i16::from(v));
        let dc = |raw, ac| {
            if modes.equal_ac_dc_q {
                ac
            } else {
                Modes::base_delta(modes.base_uv_dc_delta_q) + delta(raw)
            }
        };
        let udc = dc(self.delta_q_u_dc, uac);
        let vdc = if self.diff_uv_delta {
            dc(self.delta_q_v_dc, vac)
        } else {
            udc
        };
        [ydc, udc, uac, vdc, vac]
    }
}

/// Source of the features actually selected for this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Av2SegmentSource {
    Sequence,
    MultiFrame,
    Frame(Vec<Av2Segment>),
}

/// Segment feature selection and segment map signalling.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_segmentation_params", spec = media_standards::AV2, syntax = "5.18.7.1", semantics = "6.17.7.1")]
#[wire_transient(
    reuse_seg_info,
    domain = Flag,
    doc = "Reuse the selected sequence or multi-frame table."
)]
pub struct Av2Segmentation {
    /// Source of the table, including the rows when coded in this frame.
    #[wire(rename = "seg_info", domain = Structure)]
    pub source: Av2SegmentSource,
    /// Update the segment map instead of using a reference map.
    #[wire(domain = Flag)]
    pub segmentation_update_map: bool,
    /// Predict the segment IDs from the previous map.
    #[wire(domain = Flag)]
    pub segmentation_temporal_update: bool,
}

impl Av2Segmentation {
    fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
        has_primary: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let cfg = &seq.sequence_segment_config;
        let inherited = if let Some(mfh) = mfh.filter(|p| !p.segments.is_empty()) {
            (mfh.segments.len() == cfg.max_segments())
                .then_some((Av2SegmentSource::MultiFrame, mfh.mfh_allow_seg_info_change))
        } else {
            (!cfg.segments.is_empty())
                .then_some((Av2SegmentSource::Sequence, cfg.seq_allow_seg_info_change))
        };
        let source = if let Some((source, allow_change)) = inherited
            && (!allow_change || b.bit(f.reuse_seg_info)?)
        {
            source
        } else {
            Av2SegmentSource::Frame(Av2Segment::parse_rows(b, f.source, cfg.enable_ext_seg)?)
        };
        // Intra and SWITCH frames have no derived primary reference.
        let segmentation_update_map = !has_primary || b.bit(f.segmentation_update_map)?;
        let segmentation_temporal_update =
            has_primary && segmentation_update_map && b.bit(f.segmentation_temporal_update)?;
        Ok(Self {
            source,
            segmentation_update_map,
            segmentation_temporal_update,
        })
    }
}

/// One set of plane-specific quantization matrix levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_matrix_levels", spec = media_standards::AV2, syntax = "5.18.6.2", semantics = "6.17.6.2")]
#[wire_transient(qm_uv_same_as_y, domain = Flag, doc = "Use the luma matrix for both chroma planes.")]
pub struct Av2MatrixLevels {
    /// Luma matrix level.
    #[wire(domain = Numeric)]
    pub qm_y: u8,
    /// Explicit U matrix level.
    #[wire(domain = Numeric)]
    pub qm_u: Option<u8>,
    /// Explicit V matrix level.
    #[wire(domain = Numeric)]
    pub qm_v: Option<u8>,
}

impl Av2MatrixLevels {
    fn parse<B: BitCursor>(b: &mut B, seq: &Av2SequenceHeader) -> Av2CodecResult<Self> {
        let f = Self::F;
        let qm_y = b.u8_bits(f.qm_y, 4)?;
        let chroma = seq.prefix.chroma_format_idc != Av2ChromaFormat::Monochrome
            && !b.bit(f.qm_uv_same_as_y)?;
        let qm_u = chroma.then(|| b.u8_bits(f.qm_u, 4)).transpose()?;
        let qm_v = (chroma
            && seq
                .sequence_transform_quant_entropy_config
                .separate_uv_delta_q)
            .then(|| b.u8_bits(f.qm_v, 4))
            .transpose()?;
        Ok(Self { qm_y, qm_u, qm_v })
    }
}

/// Per-segment parameters following the base quantizer.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_segment_quantization", spec = media_standards::AV2, syntax = "5.18.2", semantics = "6.17.2")]
#[wire_transient(
    segmentation_enabled,
    domain = Flag,
    syntax = "5.18.7.1",
    doc = "Enable segment feature syntax."
)]
#[wire_transient(
    using_qmatrix,
    domain = Flag,
    syntax = "5.18.6.2",
    doc = "Enable quantizer matrix levels."
)]
#[wire_transient(
    pic_qm_num_minus_1,
    domain = Numeric,
    syntax = "5.18.6.2",
    doc = "Number of matrix sets minus one."
)]
#[wire_transient(
    delta_q_present,
    domain = Flag,
    syntax = "5.18.7.8",
    doc = "Enable per-block quantizer index deltas."
)]
#[wire_scope(segment, doc = "Matrix selection of one non-lossless segment.")]
pub struct Av2SegmentQuantization {
    /// Segment table and map update syntax, if enabled.
    #[wire(domain = Structure)]
    pub segmentation: Option<Av2Segmentation>,
    /// Signalled matrix sets in coding order.
    #[wire(syntax = "5.18.6.2", semantics = "6.17.6.2", domain = Structure)]
    pub matrices: Vec<Av2MatrixLevels>,
    /// Quantizer delta shift when per-block adjustments are enabled.
    #[wire(syntax = "5.18.7.8", semantics = "6.17.7.4", domain = Numeric)]
    pub delta_q_res: Option<u8>,
    /// Selection for each non-lossless segment when using matrices.
    #[wire(domain = Numeric)]
    pub qm_index: Vec<Option<u8>>,
    /// Effective trellis-coded quantization enable.
    #[wire(domain = Flag)]
    pub allow_tcq: bool,
    /// Effective coefficient parity hiding enable.
    #[wire(domain = Flag)]
    pub allow_parity_hiding: bool,
    #[wire(skip)]
    coded_lossless: bool,
}

impl Av2SegmentQuantization {
    pub const fn coded_lossless(&self) -> bool {
        self.coded_lossless
    }

    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeader,
        mfh: Option<&Av2MultiFrameHeader>,
        q: &Av2Quantization,
        has_primary: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let segmentation = b
            .bit(f.segmentation_enabled)?
            .then(|| {
                b.scope(f.segmentation, |b| {
                    Av2Segmentation::parse(b, seq, mfh, has_primary)
                })
            })
            .transpose()?;
        let mut matrices = Vec::new();
        if b.bit(f.using_qmatrix)? {
            let count = if segmentation.is_some() {
                b.u8_bits(f.pic_qm_num_minus_1, 2)? + 1
            } else {
                1
            };
            matrices.reserve_exact(usize::from(count));
            for i in 0..count {
                matrices.push(
                    b.scope_indexed(f.matrices, u32::from(i), |b| Av2MatrixLevels::parse(b, seq))?,
                );
            }
        }
        let delta_q_res = (q.base_q_idx > 0 && b.bit(f.delta_q_present)?)
            .then(|| b.u8_bits(f.delta_q_res, 2))
            .transpose()?;
        let cfg = &seq.sequence_segment_config;
        let rows = match segmentation.as_ref().map(|s| &s.source) {
            Some(Av2SegmentSource::Sequence) => cfg.segments.as_slice(),
            Some(Av2SegmentSource::MultiFrame) => mfh.expect("selected MFH").segments.as_slice(),
            Some(Av2SegmentSource::Frame(rows)) => rows.as_slice(),
            None => &[],
        };
        let modes = &seq.sequence_transform_quant_entropy_config;
        let eligible =
            delta_q_res.is_none() && q.effective_deltas(modes).into_iter().all(|d| d <= 0);
        let mut coded_lossless = true;
        let mut qm_index = Vec::new();
        let count = matrices.len();
        if count != 0 {
            qm_index.reserve_exact(cfg.max_segments());
        }
        for i in 0..cfg.max_segments() {
            let delta = rows.get(i).map_or(0, Av2Segment::delta_q);
            let qindex = q.base_q_idx as i16 + delta;
            let lossless = eligible && qindex <= 0;
            coded_lossless &= lossless;
            if count != 0 {
                let index = if lossless {
                    None
                } else if count == 1 {
                    Some(0)
                } else {
                    let width = (count - 1).ilog2() + 1;
                    Some(b.scope_indexed(f.segment, i as u32, |b| {
                        b.try_map_bits(f.qm_index, width, |v| {
                            if v as usize >= count {
                                return Err(Av2CodecError::invalid("qm_index", v));
                            }
                            Ok(v as u8)
                        })
                    })?)
                };
                qm_index.push(index);
            }
        }
        let allow_tcq = !coded_lossless
            && if modes.choose_tcq_per_frame {
                b.bit(f.allow_tcq)?
            } else {
                modes.enable_tcq
            };
        let allow_parity_hiding = !coded_lossless
            && !allow_tcq
            && modes.enable_parity_hiding
            && b.bit(f.allow_parity_hiding)?;
        Ok(Self {
            segmentation,
            matrices,
            delta_q_res,
            qm_index,
            allow_tcq,
            allow_parity_hiding,
            coded_lossless,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        let rows = match self.segmentation.as_ref().map(|s| &s.source) {
            Some(Av2SegmentSource::Frame(rows)) => rows.capacity() * size_of::<Av2Segment>(),
            _ => 0,
        };
        rows + self.matrices.capacity() * size_of::<Av2MatrixLevels>()
            + self.qm_index.capacity() * size_of::<Option<u8>>()
    }
}
