//! ITU-T H.266 (01/2026), D.7. Only explicit rows and fractions occupy
//! storage. Inferring a fraction also needs the active SPS geometry.

use super::{MAX_SUBLAYERS, MAX_SUBPICTURES, buffer_bytes};
use wire_codec::{
    BitCursor, InspectLabel, InspectValues, WireCodecError, WireCodecResult, WireSchema,
};

macro_rules! levels {
    ($($name:ident = $id:literal;)+) => {
        /// Levels specified in H.266 Table A.2, including unbounded level 15.5.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(u8)]
        pub enum VvcLevelIdc {
            $($name = $id,)+
        }

        impl TryFrom<u8> for VvcLevelIdc {
            type Error = WireCodecError;

            fn try_from(value: u8) -> WireCodecResult<Self> {
                match value {
                    $($id => Ok(Self::$name),)+
                    _ => Err(WireCodecError::InvalidData("reserved VVC level")),
                }
            }
        }

        impl From<VvcLevelIdc> for u8 {
            fn from(level: VvcLevelIdc) -> Self {
                level as u8
            }
        }
    }
}

levels! {
    L1 = 16;
    L2 = 32;
    L2_1 = 35;
    L3 = 48;
    L3_1 = 51;
    L4 = 64;
    L4_1 = 67;
    L5 = 80;
    L5_1 = 83;
    L5_2 = 86;
    L6 = 96;
    L6_1 = 99;
    L6_2 = 102;
    L6_3 = 105;
    L15_5 = 255;
}

// Use the same Annex A code space for SLI, PTL and transport
// descriptors. SLI additionally requires an assigned code.
impl InspectValues for VvcLevelIdc {
    const TABLE: &'static wire_codec::ValueTable = media_standards::VvcLevelIdc::TABLE;
}

impl InspectLabel for VvcLevelIdc {
    fn value_info(&self) -> Option<&'static wire_codec::ValueInfo> {
        Self::TABLE.lookup(u64::from(u8::from(*self)))
    }

    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.value_info()
            .map(|entry| std::borrow::Cow::Borrowed(entry.label))
    }
}

/// One reference level for one sublayer representation.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "level", spec = media_standards::H266_V4, syntax = "Annex D.7.1", semantics = "Annex D.7.2")]
#[wire_scope(subpicture, doc = "One subpicture sequence in index order.")]
pub struct VvcSubpictureLevel {
    /// Fraction associated with single-subpicture layers.
    #[wire(domain = Numeric)]
    pub sli_non_subpic_layers_fraction: u8,
    /// Reference level of the extracted subpicture sequence.
    #[wire(values = VvcLevelIdc)]
    pub sli_ref_level_idc: VvcLevelIdc,
    /// Explicit fractions minus one. Empty when inferred from the SPS.
    #[wire(domain = Numeric)]
    pub sli_ref_level_fraction_minus1: Vec<u8>,
}

impl VvcSubpictureLevel {
    fn row(
        c: &mut impl BitCursor,
        count: usize,
        fractions: usize,
        general: &mut Option<VvcLevelIdc>,
    ) -> WireCodecResult<Vec<Self>> {
        let mut row = Vec::with_capacity(count);
        // D.7.2 orders only indices above zero. The general level may
        // exceed the first alternative and must agree across all rows.
        let mut alternative = None;
        for i in 0..count {
            row.push(c.scope_indexed(
                Self::SCHEMA.root,
                i as u32,
                |c| -> WireCodecResult<Self> {
                    let l = Self::F;
                    let fraction = c.u8_bits(l.sli_non_subpic_layers_fraction, 8)?;
                    let level = c.try_map_bits(l.sli_ref_level_idc, 8, |v| {
                        let level = VvcLevelIdc::try_from(v as u8)?;
                        if i == 0 {
                            if *general.get_or_insert(level) != level {
                                return Err(WireCodecError::InvalidData(
                                    "inconsistent VVC SLI general level",
                                ));
                            }
                        } else if alternative.replace(level).is_some_and(|prev| prev > level) {
                            return Err(WireCodecError::InvalidData(
                                "decreasing VVC SLI alternative levels",
                            ));
                        }
                        Ok(level)
                    })?;
                    let mut values = Vec::with_capacity(fractions);
                    for j in 0..fractions {
                        values.push(c.scope_indexed(l.subpicture, j as u32, |c| {
                            c.u8_bits(l.sli_ref_level_fraction_minus1, 8)
                        })?);
                    }
                    Ok(Self {
                        sli_non_subpic_layers_fraction: fraction,
                        sli_ref_level_idc: level,
                        sli_ref_level_fraction_minus1: values,
                    })
                },
            )?);
        }
        Ok(row)
    }
}

/// Subpicture level information for the target output layer sets.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "subpic_level_info", spec = media_standards::H266_V4, syntax = "Annex D.7.1", semantics = "Annex D.7.2")]
#[wire_transient(
    sli_num_ref_levels_minus1,
    domain = Numeric,
    doc = "Number of levels in each row minus one."
)]
#[wire_transient(
    sli_explicit_fraction_present_flag,
    domain = Flag,
    doc = "Per-subpicture fractions are signalled."
)]
#[wire_transient(
    sli_num_subpics_minus1,
    domain = Numeric,
    doc = "Number of explicit fractions per level minus one."
)]
#[wire_transient(sli_alignment_zero_bit, domain = Reserved, doc = "Zero padding before the first level.")]
#[wire_scope(alignment, doc = "One zero alignment bit.")]
pub struct VvcSubpictureLevelInfo {
    /// The hypothetical stream scheduler operates in constant bit rate mode.
    #[wire(domain = Flag)]
    pub sli_cbr_constraint_flag: bool,
    /// Highest temporal sublayer represented.
    #[wire(domain = Numeric)]
    pub sli_max_sublayers_minus1: u8,
    /// All sublayer rows are signalled, including when there is only one.
    #[wire(domain = Flag)]
    pub sli_sublayer_info_present_flag: bool,
    /// Signalled rows in temporal order, each starting with the general level.
    #[wire(domain = Structure, rename = "sublayer")]
    pub sublayers: Vec<Vec<VvcSubpictureLevel>>,
}

/// D.7.2 facts needed after optional SEI details have been discarded.
/// The rows and per-subpicture fraction vectors stay in the original message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcSubpictureLevelSummary {
    pub sli_max_sublayers_minus1: u8,
    /// Number of fractions per row, absent for an implicit layout.
    pub explicit_subpictures: Option<u16>,
    /// The first reference level is identical across all signalled rows.
    pub general_level_idc: VvcLevelIdc,
    /// At least one signalled level allocates capacity to single-subpicture layers.
    pub nonzero_single_layer_fraction: bool,
}

impl VvcSubpictureLevelInfo {
    pub(super) fn summary(&self) -> VvcSubpictureLevelSummary {
        let first = &self.sublayers[0][0];
        let count = first.sli_ref_level_fraction_minus1.len() as u16;
        VvcSubpictureLevelSummary {
            sli_max_sublayers_minus1: self.sli_max_sublayers_minus1,
            explicit_subpictures: (count != 0).then_some(count),
            general_level_idc: first.sli_ref_level_idc,
            nonzero_single_layer_fraction: self
                .sublayers
                .iter()
                .flatten()
                .any(|r| r.sli_non_subpic_layers_fraction != 0),
        }
    }

    /// D.7.2 copies a missing lower sublayer from its nearest higher row.
    pub fn levels_for(&self, tid: u8) -> Option<&[VvcSubpictureLevel]> {
        if tid > self.sli_max_sublayers_minus1 {
            return None;
        }
        let row = if self.sli_sublayer_info_present_flag {
            tid
        } else {
            0
        };
        self.sublayers.get(usize::from(row)).map(Vec::as_slice)
    }

    pub(super) fn detail_bytes(&self) -> usize {
        buffer_bytes(&self.sublayers)
            + self.sublayers.iter().map(buffer_bytes).sum::<usize>()
            + self
                .sublayers
                .iter()
                .flatten()
                .map(|level| buffer_bytes(&level.sli_ref_level_fraction_minus1))
                .sum::<usize>()
    }

    pub(super) fn decode(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let count = usize::from(c.u8_bits(f.sli_num_ref_levels_minus1, 3)?) + 1;
        let cbr = c.bit(f.sli_cbr_constraint_flag)?;
        // In D.7.1 only sli_num_subpics_minus1 is conditional here.
        let fractions = if c.bit(f.sli_explicit_fraction_present_flag)? {
            c.try_map_ue(f.sli_num_subpics_minus1, |v| {
                (v < MAX_SUBPICTURES as u64).then(|| v as usize + 1).ok_or(
                    WireCodecError::InvalidData("invalid VVC SLI subpicture count"),
                )
            })?
        } else {
            0
        };
        let max = c.try_map_bits(f.sli_max_sublayers_minus1, 3, |v| {
            (v < MAX_SUBLAYERS as u64)
                .then_some(v as u8)
                .ok_or(WireCodecError::InvalidData(
                    "invalid VVC SLI sublayer count",
                ))
        })?;
        let all = c.bit(f.sli_sublayer_info_present_flag)?;
        let mut i = 0;
        while !c.is_byte_aligned() {
            c.scope_indexed(f.alignment, i, |c| {
                c.try_map_bit(f.sli_alignment_zero_bit, |v| {
                    (!v).then_some(())
                        .ok_or(WireCodecError::InvalidData("nonzero VVC SLI alignment bit"))
                })
            })?;
            i += 1;
        }
        let start = if all { 0 } else { max };
        let mut sublayers = Vec::with_capacity(usize::from(max - start) + 1);
        let mut general = None;
        for k in start..=max {
            sublayers.push(c.scope_indexed(f.sublayers, u32::from(k), |c| {
                VvcSubpictureLevel::row(c, count, fractions, &mut general)
            })?);
        }
        Ok(Self {
            sli_cbr_constraint_flag: cbr,
            sli_max_sublayers_minus1: max,
            sli_sublayer_info_present_flag: all,
            sublayers,
        })
    }
}
