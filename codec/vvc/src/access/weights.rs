//! H.266 V4 §§7.3.8, 7.4.9. The flags are grouped by component on
//! the wire, but their signed values follow in reference picture order.
use super::{VvcConfig, config::allocation, se_range};
use crate::{VvcChromaFormat, VvcCodecError, VvcCodecResult, params::bounded_ue};
use wire_codec::{BitCursor, FieldSpec, ScopeSpec, WireSchema};

const MAX_WEIGHTS: u8 = 15;
const MAX_WEIGHT_FLAGS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "pred_weight_table", spec = media_standards::H266_V4, syntax = "7.3.8", semantics = "7.4.9")]
#[wire_transient(
    num_l0_weights,
    domain = Numeric,
    doc = "Number of L0 reference weights in a picture header."
)]
#[wire_transient(
    luma_weight_l0_flag,
    domain = Flag,
    doc = "Luma parameters follow for this L0 reference."
)]
#[wire_transient(
    chroma_weight_l0_flag,
    domain = Flag,
    doc = "Chroma parameters follow for this L0 reference."
)]
#[wire_scope(l0_luma_flag, doc = "One L0 luma presence flag.")]
#[wire_scope(l0_chroma_flag, doc = "One L0 chroma presence flag.")]
#[wire_scope(l0_weight, doc = "One L0 reference with explicit parameters.")]
#[wire_transient(
    num_l1_weights,
    domain = Numeric,
    doc = "Number of L1 reference weights in a picture header."
)]
#[wire_transient(
    luma_weight_l1_flag,
    domain = Flag,
    doc = "Luma parameters follow for this L1 reference."
)]
#[wire_transient(
    chroma_weight_l1_flag,
    domain = Flag,
    doc = "Chroma parameters follow for this L1 reference."
)]
#[wire_scope(l1_luma_flag, doc = "One L1 luma presence flag.")]
#[wire_scope(l1_chroma_flag, doc = "One L1 chroma presence flag.")]
#[wire_scope(l1_weight, doc = "One L1 reference with explicit parameters.")]
#[wire_scope(component, doc = "Cb or Cr prediction values.")]
pub struct VvcPredictionWeights {
    /// Denominator exponent for all luma components.
    #[wire(domain = Numeric)]
    pub luma_log2_weight_denom: u8,
    /// Change in denominator exponent for chroma.
    #[wire(domain = Numeric)]
    pub delta_chroma_log2_weight_denom: Option<i8>,
    /// Luma weight deltas indexed by L0 reference.
    #[wire(domain = Numeric)]
    pub delta_luma_weight_l0: Vec<Option<i8>>,
    /// Luma sample offsets indexed by L0 reference.
    #[wire(domain = Numeric)]
    pub luma_offset_l0: Vec<Option<i8>>,
    /// Cb and Cr weight deltas indexed by L0 reference.
    #[wire(domain = Numeric)]
    pub delta_chroma_weight_l0: Vec<Option<[i8; 2]>>,
    /// Cb and Cr sample offset deltas indexed by L0 reference.
    #[wire(domain = Numeric)]
    pub delta_chroma_offset_l0: Vec<Option<[i16; 2]>>,
    /// Luma weight deltas indexed by L1 reference.
    #[wire(domain = Numeric)]
    pub delta_luma_weight_l1: Vec<Option<i8>>,
    /// Luma sample offsets indexed by L1 reference.
    #[wire(domain = Numeric)]
    pub luma_offset_l1: Vec<Option<i8>>,
    /// Cb and Cr weight deltas indexed by L1 reference.
    #[wire(domain = Numeric)]
    pub delta_chroma_weight_l1: Vec<Option<[i8; 2]>>,
    /// Cb and Cr sample offset deltas indexed by L1 reference.
    #[wire(domain = Numeric)]
    pub delta_chroma_offset_l1: Vec<Option<[i16; 2]>>,
}

struct ListFields {
    count: FieldSpec,
    luma_flag: (ScopeSpec, FieldSpec),
    chroma_flag: (ScopeSpec, FieldSpec),
    weight: ScopeSpec,
    luma: [FieldSpec; 2],
    chroma: [FieldSpec; 2],
}

struct List {
    luma_delta: Vec<Option<i8>>,
    luma_offset: Vec<Option<i8>>,
    chroma_delta: Vec<Option<[i8; 2]>>,
    chroma_offset: Vec<Option<[i16; 2]>>,
}

impl List {
    fn read(
        b: &mut impl BitCursor,
        f: ListFields,
        chroma: bool,
        in_ph: bool,
        limit: u8,
    ) -> VvcCodecResult<Self> {
        let n = if in_ph {
            b.try_map_ue(f.count, |v| {
                if (1..=u64::from(MAX_WEIGHTS.min(limit))).contains(&v) {
                    Ok(v as usize)
                } else {
                    Err(VvcCodecError::invalid(f.count, v))
                }
            })?
        } else {
            usize::from(limit)
        };
        let mut flags = [(false, false); MAX_WEIGHTS as usize];
        let flags = &mut flags[..n];
        for (i, (luma, _)) in flags.iter_mut().enumerate() {
            *luma = b.scope_indexed(f.luma_flag.0, i as u32, |b| b.bit(f.luma_flag.1))?;
        }
        if chroma {
            for (i, (_, uv)) in flags.iter_mut().enumerate() {
                *uv = b.scope_indexed(f.chroma_flag.0, i as u32, |b| b.bit(f.chroma_flag.1))?;
            }
        }
        let mut list = Self {
            luma_delta: vec![None; n],
            luma_offset: vec![None; n],
            chroma_delta: vec![None; n],
            chroma_offset: vec![None; n],
        };
        for (i, &(luma, uv)) in flags.iter().enumerate() {
            if !luma && !uv {
                continue;
            }
            b.scope_indexed(f.weight, i as u32, |b| {
                if luma {
                    list.luma_delta[i] = Some(se_range(b, f.luma[0], -128, 127)? as i8);
                    list.luma_offset[i] = Some(se_range(b, f.luma[1], -128, 127)? as i8);
                }
                if uv {
                    let mut delta = [0; 2];
                    let mut offset = [0; 2];
                    for j in 0..2 {
                        b.scope_indexed(VvcPredictionWeights::F.component, j as u32, |b| {
                            delta[j] = se_range(b, f.chroma[0], -128, 127)? as i8;
                            offset[j] = se_range(b, f.chroma[1], -512, 508)? as i16;
                            Ok::<_, VvcCodecError>(())
                        })?;
                    }
                    list.chroma_delta[i] = Some(delta);
                    list.chroma_offset[i] = Some(offset);
                }
                Ok::<_, VvcCodecError>(())
            })?;
        }
        Ok(list)
    }
}

impl VvcPredictionWeights {
    pub(super) fn decode(
        b: &mut impl BitCursor,
        config: &VvcConfig,
        counts: [u8; 2],
    ) -> VvcCodecResult<Box<Self>> {
        let f = &Self::F;
        let chroma = config.sequence().prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome;
        let p = config.picture();
        let in_ph = p.pps_wp_info_in_ph_flag == Some(true);
        let luma_log2_weight_denom = bounded_ue(b, f.luma_log2_weight_denom, 7)?;
        let base = i32::from(luma_log2_weight_denom);
        let delta_chroma_log2_weight_denom = chroma
            .then(|| se_range(b, f.delta_chroma_log2_weight_denom, -base, 7 - base))
            .transpose()?
            .map(|v| v as i8);
        let l0 = List::read(
            b,
            ListFields {
                count: f.num_l0_weights,
                luma_flag: (f.l0_luma_flag, f.luma_weight_l0_flag),
                chroma_flag: (f.l0_chroma_flag, f.chroma_weight_l0_flag),
                weight: f.l0_weight,
                luma: [f.delta_luma_weight_l0, f.luma_offset_l0],
                chroma: [f.delta_chroma_weight_l0, f.delta_chroma_offset_l0],
            },
            chroma,
            in_ph,
            counts[0],
        )?;
        let l1 = List::read(
            b,
            ListFields {
                count: f.num_l1_weights,
                luma_flag: (f.l1_luma_flag, f.luma_weight_l1_flag),
                chroma_flag: (f.l1_chroma_flag, f.chroma_weight_l1_flag),
                weight: f.l1_weight,
                luma: [f.delta_luma_weight_l1, f.luma_offset_l1],
                chroma: [f.delta_chroma_weight_l1, f.delta_chroma_offset_l1],
            },
            chroma,
            in_ph && p.pps_weighted_bipred_flag && counts[1] > 0,
            if p.pps_weighted_bipred_flag {
                counts[1]
            } else {
                0
            },
        )?;
        Ok(Box::new(Self {
            luma_log2_weight_denom,
            delta_chroma_log2_weight_denom,
            delta_luma_weight_l0: l0.luma_delta,
            luma_offset_l0: l0.luma_offset,
            delta_chroma_weight_l0: l0.chroma_delta,
            delta_chroma_offset_l0: l0.chroma_offset,
            delta_luma_weight_l1: l1.luma_delta,
            luma_offset_l1: l1.luma_offset,
            delta_chroma_weight_l1: l1.chroma_delta,
            delta_chroma_offset_l1: l1.chroma_offset,
        }))
    }

    /// The limit in §7.4.9 is per slice, even when weights are shared by a PH.
    pub(super) fn check_active(&self, active: [u8; 2]) -> VvcCodecResult<()> {
        let mut flags = 0;
        for (luma, chroma, n) in [
            (
                &self.delta_luma_weight_l0,
                &self.delta_chroma_weight_l0,
                active[0],
            ),
            (
                &self.delta_luma_weight_l1,
                &self.delta_chroma_weight_l1,
                active[1],
            ),
        ] {
            if usize::from(n) > luma.len() {
                return Err(VvcCodecError::picture(
                    "too few prediction weights for active references",
                ));
            }
            for (y, uv) in luma.iter().zip(chroma).take(usize::from(n)) {
                flags += usize::from(y.is_some()) + 2 * usize::from(uv.is_some());
            }
        }
        if flags > MAX_WEIGHT_FLAGS {
            return Err(VvcCodecError::picture("too many active prediction weights"));
        }
        Ok(())
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        size_of::<Self>()
            + allocation(&self.delta_luma_weight_l0)
            + allocation(&self.luma_offset_l0)
            + allocation(&self.delta_chroma_weight_l0)
            + allocation(&self.delta_chroma_offset_l0)
            + allocation(&self.delta_luma_weight_l1)
            + allocation(&self.luma_offset_l1)
            + allocation(&self.delta_chroma_weight_l1)
            + allocation(&self.delta_chroma_offset_l1)
    }
}
