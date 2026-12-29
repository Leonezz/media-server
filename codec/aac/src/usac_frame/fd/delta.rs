//! Differential scalefactors and complex stereo prediction both use
//! hcod_sf. Their predictor directions and validity rules are different.
use wire_codec::{FieldSpec, MsbBitCursor, SyntaxValue, WireSchema};

use super::{AACCodecError, AACCodecResult, IcsInfo};
use crate::codebook::SCALE_FACTOR;

/// Zeroes in an incomplete prefix only select the tentative code width.
/// The field read must consume that width inside the current AU.
fn symbol(b: &impl MsbBitCursor) -> AACCodecResult<(i16, u32)> {
    let available = b.available_bits_up_to(u32::BITS as usize) as u32;
    let word = b.peek_bits(available)? << (u32::BITS - available);
    Ok(SCALE_FACTOR.centered(word as u32))
}

pub(super) fn prediction_delta(b: &mut impl MsbBitCursor, field: FieldSpec) -> AACCodecResult<i16> {
    let (value, width) = symbol(b)?;
    b.bits(field, width)?;
    Ok(-value)
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 32", semantics = "6.2.9.2.3")]
pub struct ScaleFactors {
    /// One set of scalefactor deltas per window group.
    #[wire(rename = "group")]
    pub groups: Vec<ScaleFactorGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 32", semantics = "6.2.9.2.3")]
#[wire_scope(sfb, doc = "Scalefactor band in this group.")]
#[wire_computed(scale_factor, doc = "Accumulated scalefactor for this band.")]
pub struct ScaleFactorGroup {
    /// Signed differences in band order. Group zero starts at band one
    /// because its first scalefactor is global_gain.
    #[wire(binary, reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.4.2.4", role = constraint))]
    pub hcod_sf: Vec<i16>,
}

impl ScaleFactors {
    pub(super) fn read(b: &mut impl MsbBitCursor, info: IcsInfo, gain: u8) -> AACCodecResult<Self> {
        let mut groups = Vec::with_capacity(info.groups().into());
        let mut current = gain;
        for group in 0..info.groups() {
            let first = u8::from(group == 0);
            groups.push(b.scope_indexed(Self::F.groups, group.into(), |b| {
                ScaleFactorGroup::read(b, first, info.max_sfb, &mut current)
            })?);
        }
        Ok(Self { groups })
    }
}

impl ScaleFactorGroup {
    fn read(
        b: &mut impl MsbBitCursor,
        first: u8,
        end: u8,
        current: &mut u8,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let mut deltas = Vec::with_capacity(end.saturating_sub(first).into());
        for band in first..end {
            let delta = b.scope_indexed(f.sfb, band.into(), |b| {
                let (delta, width) = symbol(b)?;
                *current = b.try_map_bits(f.hcod_sf, width, |_| {
                    u8::try_from(i16::from(*current) + delta).map_err(|_| {
                        AACCodecError::InvalidSyntax("USAC scalefactor outside 0..=255")
                    })
                })?;
                b.computed(f.scale_factor, || {
                    (SyntaxValue::UInt((*current).into()), None)
                });
                Ok::<_, AACCodecError>(delta)
            })?;
            deltas.push(delta);
        }
        Ok(Self { hcod_sf: deltas })
    }
}
