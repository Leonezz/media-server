//! H.266 V4 D.4.1. Only the applicable BP and the containing NAL's
//! TemporalId determine the grammar. A context-free read preserves the
//! opaque payload and its position until the operation point is known.

use super::{MAX_SEI_DETAIL_HEAP_BYTES, MAX_SUBLAYERS, VvcBufferingPeriod, buffer_bytes, nesting};
use crate::{SeiPayload, SeiReader, SeiRemainder, payload};
use wire_codec::{BitCursor, RbspByteCursor, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AltLayout {
    first: u8,
    width: u8,
    count: u8,
    nal: bool,
    vcl: bool,
}

/// The BP fields that select PT syntax. No delay values or payload bytes
/// are retained. Layouts can therefore be compared across BP targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VvcPictureTimingLayout {
    max: u8,
    cpb: u8,
    dpb: u8,
    deltas: u8,
    alternate: Option<AltLayout>,
    du_cpb: Option<u8>,
    du_dpb: Option<u8>,
    concatenation: bool,
}

impl TryFrom<&VvcBufferingPeriod> for VvcPictureTimingLayout {
    type Error = WireCodecError;
    fn try_from(bp: &VvcBufferingPeriod) -> WireCodecResult<Self> {
        const INVALID: WireCodecError = WireCodecError::InvalidData("invalid VVC PT layout");
        let width = |v: u8| (v < 32).then(|| v + 1).ok_or(INVALID);
        let max = bp.bp_max_sublayers_minus1;
        let deltas = bp.bp_cpb_removal_delay_delta_val.len();
        if usize::from(max) >= MAX_SUBLAYERS || deltas > super::buffering::MAX_DELTAS as usize {
            return Err(INVALID);
        }
        let alternate = if bp.bp_use_alt_cpb_params_flag.is_some() {
            let first = bp.first_sublayer();
            let row = bp.sublayers.first().ok_or(INVALID)?;
            let entry = row.first().ok_or(INVALID)?;
            let nal = bp.nal_hrd_params_present();
            let vcl = entry.bp_vcl_initial_cpb_removal_delay.is_some();
            if bp.du_hrd.is_some()
                || (!nal && !vcl)
                || row.len() > super::buffering::MAX_SCHEDULES as usize
                || bp.sublayers.len() != usize::from(max - first + 1)
                || bp.sublayers.iter().any(|r| {
                    r.len() != row.len()
                        || r.iter().any(|e| {
                            e.bp_nal_initial_cpb_removal_delay.is_some() != nal
                                || e.bp_vcl_initial_cpb_removal_delay.is_some() != vcl
                        })
                })
            {
                return Err(INVALID);
            }
            Some(AltLayout {
                first,
                width: width(bp.bp_cpb_initial_removal_delay_length_minus1)?,
                count: row.len() as u8,
                nal,
                vcl,
            })
        } else {
            None
        };
        let du_cpb = bp
            .du_hrd
            .filter(|du| du.bp_du_cpb_params_in_pic_timing_sei_flag)
            .map(|du| width(du.bp_du_cpb_removal_delay_increment_length_minus1))
            .transpose()?;
        let du_dpb = bp
            .du_hrd
            .filter(|du| du.bp_du_dpb_params_in_pic_timing_sei_flag)
            .map(|du| width(du.bp_dpb_output_delay_du_length_minus1))
            .transpose()?;
        Ok(Self {
            max,
            cpb: width(bp.bp_cpb_removal_delay_length_minus1)?,
            dpb: width(bp.bp_dpb_output_delay_length_minus1)?,
            deltas: deltas as u8,
            alternate,
            du_cpb,
            du_dpb,
            concatenation: bp.bp_max_initial_removal_delay_for_concatenation.is_some(),
        })
    }
}

/// Location of a PT in the original SEI NAL (after its two-byte NAL header).
/// The RBSP offset identifies the message even inside scalable nesting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcPictureTimingPayload {
    pub(super) rbsp_offset: u32,
    pub(super) ebsp_offset: u32,
    pub(super) size: u32,
}

impl VvcPictureTimingPayload {
    pub fn rbsp_offset(self) -> u32 {
        self.rbsp_offset
    }
    pub fn size(self) -> u32 {
        self.size
    }

    /// Decode only this bounded payload from its original EBSP. The PT
    /// payloadType byte is 0x01, so its size field cannot leave two zero
    /// bytes before the payload. An escape cannot straddle this boundary.
    pub fn decode(
        self,
        ebsp: &[u8],
        layout: VvcPictureTimingLayout,
        temporal_id: u8,
    ) -> WireCodecResult<VvcPictureTiming> {
        let tail = ebsp
            .get(self.ebsp_offset as usize..)
            .ok_or(WireCodecError::InvalidData("missing VVC PT payload"))?;
        let header = SeiPayload {
            kind: nesting::PICTURE_TIMING,
            size: self.size,
        };
        wire_codec::decode_rbsp(tail, |c| {
            c.with_rbsp_bytes(self.size as usize, |c| {
                let mut pt = None;
                payload(c, header, false, |c, _| {
                    pt = Some(VvcPictureTiming::read(c, layout, temporal_id)?);
                    Ok(SeiRemainder::Extension)
                })?;
                pt.ok_or(WireCodecError::InvalidData("missing VVC PT syntax"))
            })
        })
    }
}

/// The explicit delay or BP table selection for a lower temporal sublayer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "pt_sublayer", spec = media_standards::H266_V4, syntax = "Annex D.4.1", semantics = "Annex D.4.2")]
#[wire_transient(
    pt_sublayer_delays_present_flag,
    domain = Flag,
    doc = "The sublayer has a delay or a BP table selection."
)]
pub struct VvcPtSublayer {
    /// Present only when the BP provided a delta table.
    #[wire(domain = Flag)]
    pub pt_cpb_removal_delay_delta_enabled_flag: Option<bool>,
    /// Explicit table index. The single-entry case infers zero.
    #[wire(domain = Identifier)]
    pub pt_cpb_removal_delay_delta_idx: Option<u8>,
    /// Explicit delay in clock ticks minus one.
    #[wire(domain = Numeric)]
    pub pt_cpb_removal_delay_minus1: Option<u32>,
}

impl VvcPtSublayer {
    fn decode(
        c: &mut impl BitCursor,
        layout: VvcPictureTimingLayout,
    ) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if !c.bit(f.pt_sublayer_delays_present_flag)? {
            return Ok(None);
        }
        let enabled = (layout.deltas != 0)
            .then(|| c.bit(f.pt_cpb_removal_delay_delta_enabled_flag))
            .transpose()?;
        let delta_idx = if enabled == Some(true) && layout.deltas > 1 {
            let bits = (layout.deltas - 1).ilog2() + 1;
            Some(c.try_map_bits(f.pt_cpb_removal_delay_delta_idx, bits, |v| {
                (v < u64::from(layout.deltas)).then_some(v as u8).ok_or(
                    WireCodecError::InvalidData("VVC PT delta index outside BP table"),
                )
            })?)
        } else {
            None
        };
        Ok(Some(Self {
            pt_cpb_removal_delay_delta_enabled_flag: enabled,
            pt_cpb_removal_delay_delta_idx: delta_idx,
            pt_cpb_removal_delay_minus1: (enabled != Some(true))
                .then(|| c.u32_bits(f.pt_cpb_removal_delay_minus1, layout.cpb.into()))
                .transpose()?,
        }))
    }
}

/// Alternative initial delay and offset deltas at one schedule index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "pt_alternative_cpb", spec = media_standards::H266_V4, syntax = "Annex D.4.1", semantics = "Annex D.4.2")]
pub struct VvcPtAlternativeCpb {
    /// NAL HRD initial delay delta.
    #[wire(domain = Numeric)]
    pub pt_nal_cpb_alt_initial_removal_delay_delta: Option<u32>,
    /// NAL HRD initial offset delta.
    #[wire(domain = Numeric)]
    pub pt_nal_cpb_alt_initial_removal_offset_delta: Option<u32>,
    /// VCL HRD initial delay delta.
    #[wire(domain = Numeric)]
    pub pt_vcl_cpb_alt_initial_removal_delay_delta: Option<u32>,
    /// VCL HRD initial offset delta.
    #[wire(domain = Numeric)]
    pub pt_vcl_cpb_alt_initial_removal_offset_delta: Option<u32>,
}

/// NAL and VCL HRD alternatives for one BP sublayer.
#[derive(Clone, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "pt_alternative", spec = media_standards::H266_V4, syntax = "Annex D.4.1", semantics = "Annex D.4.2")]
pub struct VvcPtAlternative {
    /// Initial delay and offset pairs in BP schedule order.
    #[wire(domain = Structure)]
    pub schedules: Vec<VvcPtAlternativeCpb>,
    /// CPB delay offset for NAL HRD.
    #[wire(domain = Numeric)]
    pub pt_nal_cpb_delay_offset: Option<u32>,
    /// DPB delay offset for NAL HRD.
    #[wire(domain = Numeric)]
    pub pt_nal_dpb_delay_offset: Option<u32>,
    /// CPB delay offset for VCL HRD.
    #[wire(domain = Numeric)]
    pub pt_vcl_cpb_delay_offset: Option<u32>,
    /// DPB delay offset for VCL HRD.
    #[wire(domain = Numeric)]
    pub pt_vcl_dpb_delay_offset: Option<u32>,
}

impl VvcPtAlternative {
    fn decode(
        c: &mut impl BitCursor,
        layout: VvcPictureTimingLayout,
        alt: AltLayout,
    ) -> WireCodecResult<Vec<Self>> {
        let pt = VvcPictureTiming::F;
        let f = Self::F;
        let p = VvcPtAlternativeCpb::F;
        let mut rows = Vec::new();
        // D.4.1 finishes the entire NAL table before starting the VCL table.
        // Allocate only after the selected BP's bounded rows fit this payload.
        let count = usize::from(layout.max + 1 - alt.first);
        let bits = count
            * (usize::from(alt.nal) + usize::from(alt.vcl))
            * (2 * usize::from(alt.count) * usize::from(alt.width)
                + usize::from(layout.cpb)
                + usize::from(layout.dpb));
        if !c.has_bits(bits) {
            return Err(c.field_error(
                pt.pt_cpb_alt_timing_info_present_flag,
                WireCodecError::InvalidData("VVC PT alternatives exceed payload"),
            ));
        }
        rows.resize_with(count, || Self {
            schedules: vec![VvcPtAlternativeCpb::default(); usize::from(alt.count)],
            ..Default::default()
        });
        let w = alt.width.into();
        if alt.nal {
            for (i, row) in (alt.first..=layout.max).zip(&mut rows) {
                c.scope_indexed(pt.nal, i.into(), |c| {
                    for (j, entry) in row.schedules.iter_mut().enumerate() {
                        c.scope_indexed(f.schedules, j as u32, |c| {
                            entry.pt_nal_cpb_alt_initial_removal_delay_delta =
                                Some(c.u32_bits(p.pt_nal_cpb_alt_initial_removal_delay_delta, w)?);
                            entry.pt_nal_cpb_alt_initial_removal_offset_delta =
                                Some(c.u32_bits(p.pt_nal_cpb_alt_initial_removal_offset_delta, w)?);
                            Ok::<_, WireCodecError>(())
                        })?;
                    }
                    row.pt_nal_cpb_delay_offset =
                        Some(c.u32_bits(f.pt_nal_cpb_delay_offset, layout.cpb.into())?);
                    row.pt_nal_dpb_delay_offset =
                        Some(c.u32_bits(f.pt_nal_dpb_delay_offset, layout.dpb.into())?);
                    Ok::<_, WireCodecError>(())
                })?;
            }
        }
        if alt.vcl {
            for (i, row) in (alt.first..=layout.max).zip(&mut rows) {
                c.scope_indexed(pt.vcl, i.into(), |c| {
                    for (j, entry) in row.schedules.iter_mut().enumerate() {
                        c.scope_indexed(f.schedules, j as u32, |c| {
                            entry.pt_vcl_cpb_alt_initial_removal_delay_delta =
                                Some(c.u32_bits(p.pt_vcl_cpb_alt_initial_removal_delay_delta, w)?);
                            entry.pt_vcl_cpb_alt_initial_removal_offset_delta =
                                Some(c.u32_bits(p.pt_vcl_cpb_alt_initial_removal_offset_delta, w)?);
                            Ok::<_, WireCodecError>(())
                        })?;
                    }
                    row.pt_vcl_cpb_delay_offset =
                        Some(c.u32_bits(f.pt_vcl_cpb_delay_offset, layout.cpb.into())?);
                    row.pt_vcl_dpb_delay_offset =
                        Some(c.u32_bits(f.pt_vcl_dpb_delay_offset, layout.dpb.into())?);
                    Ok::<_, WireCodecError>(())
                })?;
            }
        }
        Ok(rows)
    }
}

/// One entry in a multi-DU PT. Increment slots use the actual TemporalId.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "pt_decoding_unit", spec = media_standards::H266_V4, syntax = "Annex D.4.1", semantics = "Annex D.4.2")]
#[wire_scope(sublayer, doc = "Per-DU increment for this temporal sublayer.")]
pub struct VvcPtDecodingUnit {
    /// Number of NAL units assigned to this DU minus one.
    #[wire(domain = Numeric)]
    pub pt_num_nalus_in_du_minus1: u32,
    /// CPB delays when the common increment is absent, except in the last DU.
    #[wire(domain = Numeric)]
    pub pt_du_cpb_removal_delay_increment_minus1: [Option<u32>; MAX_SUBLAYERS],
}

/// The DU CPB parameters of a PT, including the single-DU case.
#[derive(Clone, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "pt_du_cpb", spec = media_standards::H266_V4, syntax = "Annex D.4.1", semantics = "Annex D.4.2")]
#[wire_transient(
    pt_num_decoding_units_minus1,
    domain = Numeric,
    doc = "An empty list signals a single DU."
)]
#[wire_transient(
    pt_du_common_cpb_removal_delay_flag,
    domain = Flag,
    doc = "One set of increments applies to every DU."
)]
#[wire_scope(sublayer, doc = "Common increment for this temporal sublayer.")]
pub struct VvcPtDuCpb {
    /// Increments shared by all DUs, indexed by TemporalId.
    #[wire(domain = Numeric)]
    pub pt_du_common_cpb_removal_delay_increment_minus1: Option<[Option<u32>; MAX_SUBLAYERS]>,
    /// Only signalled for two or more DUs.
    #[wire(domain = Structure, rename = "decoding_unit")]
    pub units: Vec<VvcPtDecodingUnit>,
}

impl VvcPtDuCpb {
    // Budget the entire detail, including its lower sublayer entries.
    // BP alternative tables cannot coexist with DU HRD (D.3.2).
    pub(super) const MAX_UNITS: usize = (MAX_SEI_DETAIL_HEAP_BYTES
        - size_of::<VvcPictureTiming>()
        - MAX_SUBLAYERS * size_of::<Option<VvcPtSublayer>>())
        / size_of::<VvcPtDecodingUnit>();
    fn decode(
        c: &mut impl BitCursor,
        width: u8,
        enabled: &[bool; MAX_SUBLAYERS],
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let count =
            c.try_map_ue(f.pt_num_decoding_units_minus1, |v| {
                (v < Self::MAX_UNITS as u64).then(|| v as usize + 1).ok_or(
                    WireCodecError::InvalidData("VVC PT decoding unit budget exceeded"),
                )
            })?;
        if count == 1 {
            return Ok(Self::default());
        }
        let common = c.bit(f.pt_du_common_cpb_removal_delay_flag)?;
        // At least one bit per NAL count, plus each fixed-width increment.
        let bits = count
            + enabled.iter().filter(|&&v| v).count()
                * usize::from(width)
                * (if common { 1 } else { count - 1 });
        if !c.has_bits(bits) {
            return Err(c.field_error(
                f.pt_num_decoding_units_minus1,
                WireCodecError::InvalidData("VVC PT decoding units exceed payload"),
            ));
        }
        let mut increments = None;
        if common {
            let mut values = [None; MAX_SUBLAYERS];
            for (j, &present) in enabled.iter().enumerate() {
                if present {
                    values[j] = Some(c.scope_indexed(f.sublayer, j as u32, |c| {
                        c.u32_bits(
                            f.pt_du_common_cpb_removal_delay_increment_minus1,
                            width.into(),
                        )
                    })?);
                }
            }
            increments = Some(values);
        }
        let mut units = Vec::with_capacity(count);
        let d = VvcPtDecodingUnit::F;
        for i in 0..count {
            units.push(c.scope_indexed(f.units, i as u32, |c| {
                let num_nalus = c.try_map_ue(d.pt_num_nalus_in_du_minus1, |v| {
                    u32::try_from(v)
                        .map_err(|_| WireCodecError::InvalidData("VVC PT NAL count out of range"))
                })?;
                let mut delays = [None; MAX_SUBLAYERS];
                if !common && i + 1 < count {
                    for (j, &present) in enabled.iter().enumerate() {
                        if present {
                            delays[j] = Some(c.scope_indexed(d.sublayer, j as u32, |c| {
                                c.u32_bits(d.pt_du_cpb_removal_delay_increment_minus1, width.into())
                            })?);
                        }
                    }
                }
                Ok::<_, WireCodecError>(VvcPtDecodingUnit {
                    pt_num_nalus_in_du_minus1: num_nalus,
                    pt_du_cpb_removal_delay_increment_minus1: delays,
                })
            })?);
        }
        Ok(Self {
            pt_du_common_cpb_removal_delay_increment_minus1: increments,
            units,
        })
    }
}

/// H.266 V4 D.4.1 pic_timing() as signalled, without inferred clock times.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "pic_timing", spec = media_standards::H266_V4, syntax = "Annex D.4.1", semantics = "Annex D.4.2")]
#[wire_transient(
    pt_cpb_alt_timing_info_present_flag,
    domain = Flag,
    doc = "Alternative initial timing follows."
)]
#[wire_scope(nal, doc = "NAL HRD alternatives for this temporal sublayer.")]
#[wire_scope(vcl, doc = "VCL HRD alternatives for this temporal sublayer.")]
pub struct VvcPictureTiming {
    /// CPB removal delay for the highest sublayer minus one.
    #[wire(domain = Numeric)]
    pub pt_cpb_removal_delay_minus1: u32,
    /// Lower sublayers in ascending order from this SEI NAL's TemporalId.
    #[wire(domain = Structure, rename = "sublayer")]
    pub sublayers: Vec<Option<VvcPtSublayer>>,
    /// DPB output delay in clock ticks.
    #[wire(domain = Numeric)]
    pub pt_dpb_output_delay: u32,
    /// Alternative values starting at the BP's first signalled sublayer.
    #[wire(domain = Structure)]
    pub alternatives: Vec<VvcPtAlternative>,
    /// DPB output delay in clock sub-ticks, when carried here.
    #[wire(domain = Numeric)]
    pub pt_dpb_output_du_delay: Option<u32>,
    /// DU removal parameters when carried here instead of in a DUI.
    #[wire(domain = Structure)]
    pub du_cpb: Option<VvcPtDuCpb>,
    /// Additional concatenation signalling.
    #[wire(domain = Flag)]
    pub pt_delay_for_concatenation_ensured_flag: Option<bool>,
    /// Number of display elemental periods minus one.
    #[wire(domain = Numeric)]
    pub pt_display_elemental_periods_minus1: u8,
}

impl VvcPictureTiming {
    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + buffer_bytes(&self.sublayers)
            + buffer_bytes(&self.alternatives)
            + self
                .alternatives
                .iter()
                .map(|row| buffer_bytes(&row.schedules))
                .sum::<usize>()
            + self.du_cpb.as_ref().map_or(0, |du| buffer_bytes(&du.units))
    }

    pub(super) fn read(
        c: &mut SeiReader<'_>,
        layout: VvcPictureTimingLayout,
        temporal_id: u8,
    ) -> WireCodecResult<Self> {
        c.scope(Self::SCHEMA.root, |c| Self::decode(c, layout, temporal_id))
    }

    fn decode(
        c: &mut impl BitCursor,
        layout: VvcPictureTimingLayout,
        temporal_id: u8,
    ) -> WireCodecResult<Self> {
        if usize::from(temporal_id) >= MAX_SUBLAYERS {
            return Err(WireCodecError::InvalidData("invalid VVC PT TemporalId"));
        }
        let f = Self::F;
        let highest = c.u32_bits(f.pt_cpb_removal_delay_minus1, layout.cpb.into())?;
        // Only reserve entries supported by the remaining presence bits.
        let lower = usize::from(layout.max.saturating_sub(temporal_id));
        let mut sublayers = Vec::with_capacity(c.available_bits_up_to(lower));
        let mut enabled = [false; MAX_SUBLAYERS];
        enabled[usize::from(layout.max)] = temporal_id <= layout.max;
        for i in temporal_id..layout.max {
            let delay =
                c.scope_indexed(f.sublayers, i.into(), |c| VvcPtSublayer::decode(c, layout))?;
            enabled[usize::from(i)] = delay.is_some();
            sublayers.push(delay);
        }
        let pt_dpb_output_delay = c.u32_bits(f.pt_dpb_output_delay, layout.dpb.into())?;
        let mut alternatives = Vec::new();
        if let Some(alt) = layout.alternate
            && c.bit(f.pt_cpb_alt_timing_info_present_flag)?
        {
            alternatives = VvcPtAlternative::decode(c, layout, alt)?;
        }
        let pt_dpb_output_du_delay = layout
            .du_dpb
            .map(|w| c.u32_bits(f.pt_dpb_output_du_delay, w.into()))
            .transpose()?;
        let du_cpb = layout
            .du_cpb
            .map(|w| c.scope(f.du_cpb, |c| VvcPtDuCpb::decode(c, w, &enabled)))
            .transpose()?;
        Ok(Self {
            pt_cpb_removal_delay_minus1: highest,
            sublayers,
            pt_dpb_output_delay,
            alternatives,
            pt_dpb_output_du_delay,
            du_cpb,
            pt_delay_for_concatenation_ensured_flag: layout
                .concatenation
                .then(|| c.bit(f.pt_delay_for_concatenation_ensured_flag))
                .transpose()?,
            pt_display_elemental_periods_minus1: c
                .u8_bits(f.pt_display_elemental_periods_minus1, 8)?,
        })
    }
}
