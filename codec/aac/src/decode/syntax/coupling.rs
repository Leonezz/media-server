//! ISO/IEC 14496-3 Table 4.8 and §4.6.8.3. A CCE carries one extra
//! individual channel stream and up to sixteen gain lists.

use std::ops::Range;

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{ChannelEvidence, DecodeError, Element, Input, Kind, RawDataBlock, channel};
use crate::decode::huffman;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CouplingPoint {
    BeforeTns,
    AfterTns,
    TimeDomain,
}

#[derive(Debug, PartialEq)]
pub struct CouplingEvidence {
    /// ID_CCE, its control data, the embedded ICS and all gain lists.
    pub bits: Range<usize>,
    pub point: CouplingPoint,
    /// The auxiliary stream. Its channel number is the CCE instance tag,
    /// not an extra output speaker. Only independent CCEs use the filterbank.
    pub source: ChannelEvidence,
    pub targets: Vec<CouplingTarget>,
}

#[derive(Debug, PartialEq)]
pub struct CouplingTarget {
    /// Actual output indices sharing this list, resolved by element and tag.
    pub channels: Vec<u8>,
    /// One common multiplier, or one per entry in `source.bands`.
    pub gains: Vec<f32>,
    /// Gain-list syntax. Empty for the implicit first (unity) list.
    pub bits: Range<usize>,
    /// The reference including any left and right selection flags.
    pub selection_bits: Range<usize>,
    pub element: &'static str,
    pub tag: u8,
    side: Side,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Side {
    First,
    Second,
    Both,
}

#[derive(WireSchema)]
#[wire(id = "coupling_channel")]
#[wire_transient(ind_sw_cce_flag)]
#[wire_transient(num_coupled_elements)]
#[wire_scope(target)]
#[wire_transient(cc_target_is_cpe)]
#[wire_transient(cc_target_tag_select)]
#[wire_transient(cc_l)]
#[wire_transient(cc_r)]
#[wire_transient(cc_domain)]
#[wire_transient(gain_element_sign)]
#[wire_transient(gain_element_scale)]
#[wire_scope(gain_list)]
#[wire_transient(common_gain_element_present)]
#[wire_transient(common_gain_element, binary)]
#[wire_scope(group)]
#[wire_scope(sfb)]
#[wire_transient(dpcm_gain_element, binary)]
#[wire_computed(gain_element)]
#[wire_computed(cc_gain)]
struct Fields;

impl CouplingEvidence {
    pub(super) fn resolve(&mut self, channels: &[ChannelEvidence]) -> Result<(), DecodeError> {
        for target in &mut self.targets {
            let matching = channels
                .iter()
                .filter(|ch| ch.tag == target.tag && ch.element == target.element);
            let invalid = || DecodeError::Invalid {
                field: "cc_target_tag_select",
                bit: target.selection_bits.start + 1,
                value: target.tag.into(),
            };
            for (i, ch) in matching.enumerate() {
                if !matches!(
                    (target.side, i),
                    (Side::Both, _) | (Side::First, 0) | (Side::Second, 1)
                ) {
                    continue;
                }
                if self.point != CouplingPoint::TimeDomain
                    && (self.source.window_shape != ch.window_shape
                        || self.source.window_sequence != ch.window_sequence)
                {
                    return Err(invalid());
                }
                target.channels.push(ch.channel);
            }
            if target.channels.len() != 1 + usize::from(target.side == Side::Both) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

pub(super) fn read(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    start: usize,
    previous: &[CouplingEvidence],
) -> Result<CouplingEvidence, DecodeError> {
    let f = &Fields::F;
    let tag_field = RawDataBlock::F.element_instance_tag;
    let tag = input.read(b, tag_field, 4)?;
    if previous.iter().any(|c| c.source.tag == tag) {
        return Err(input.invalid(b, tag_field, start + 3, tag));
    }
    let independent = input.flag(b, f.ind_sw_cce_flag)?;
    if !input.config.accepts_coupling(tag, independent) {
        return Err(input.invalid(b, tag_field, start + 3, tag));
    }
    let count = input.read(b, f.num_coupled_elements, 3)? + 1;
    let mut targets = Vec::with_capacity(usize::from(count));
    for i in 0..count {
        b.scope_indexed(f.target, u32::from(i), |b| {
            let first = input.pos;
            let pair = input.flag(b, f.cc_target_is_cpe)?;
            let selected = input.read(b, f.cc_target_tag_select, 4)?;
            let left = pair && input.flag(b, f.cc_l)?;
            let right = pair && input.flag(b, f.cc_r)?;
            let mut push = |side| {
                targets.push(CouplingTarget {
                    channels: Vec::new(),
                    gains: Vec::new(),
                    bits: 0..0,
                    selection_bits: first..input.pos,
                    element: if pair { "CPE" } else { "SCE" },
                    tag: selected,
                    side,
                })
            };
            if pair && !left && !right {
                push(Side::Both);
            } else {
                if !pair || left {
                    push(Side::First);
                }
                if right {
                    push(Side::Second);
                }
            }
            Ok::<_, DecodeError>(())
        })?;
    }
    let after = input.flag(b, f.cc_domain)?;
    let point = if independent {
        CouplingPoint::TimeDomain
    } else if after {
        CouplingPoint::AfterTns
    } else {
        CouplingPoint::BeforeTns
    };
    let signed = input.flag(b, f.gain_element_sign)?;
    let scale = input.read(b, f.gain_element_scale, 2)?;
    let element = Element {
        kind: Kind::Coupling,
        tag,
        header: start..input.pos,
        shared: None,
    };
    let source = b.scope_indexed(RawDataBlock::F.individual_channel_stream, 0, |b| {
        channel::decode(b, input, input.config, &element, tag, false)
    })?;
    for (idx, target) in targets.iter_mut().enumerate() {
        let offset = input.pos;
        if idx == 0 {
            target.gains.push(1.);
        } else {
            b.scope_indexed(f.gain_list, idx as u32, |b| {
                if independent || input.flag(b, f.common_gain_element_present)? {
                    let bit = input.pos;
                    let value = huffman::delta(b, input, f.common_gain_element)?;
                    target.gains.push(gain(b, value, scale, false, bit)?);
                } else {
                    target.gains = band_gains(b, input, &source, scale, signed)?;
                }
                Ok::<_, DecodeError>(())
            })?;
        }
        target.bits = offset..input.pos;
    }
    Ok(CouplingEvidence {
        bits: start..input.pos,
        point,
        source,
        targets,
    })
}

fn band_gains(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    source: &ChannelEvidence,
    scale: u8,
    signed: bool,
) -> Result<Vec<f32>, DecodeError> {
    let f = &Fields::F;
    let mut gains = Vec::with_capacity(source.bands.len());
    let mut value = 0;
    for (group, &windows) in source.window_groups.iter().enumerate() {
        b.scope_indexed(f.group, group as u32, |b| {
            for band in 0..source.max_sfb {
                let multiplier = if source.bands[gains.len()].codebook == 0 {
                    0.
                } else {
                    b.scope_indexed(f.sfb, u32::from(band), |b| {
                        let bit = input.pos;
                        value += huffman::delta(b, input, f.dpcm_gain_element)?;
                        gain(b, value, scale, signed, bit)
                    })?
                };
                gains.extend(std::iter::repeat_n(multiplier, windows as usize));
            }
            Ok::<_, DecodeError>(())
        })?;
    }
    Ok(gains)
}

fn gain(
    b: &mut impl BitCursor,
    value: i16,
    scale: u8,
    signed: bool,
    bit: usize,
) -> Result<f32, DecodeError> {
    // Table 4.154. The Huffman value specifies attenuation, in steps of
    // 1/8, 1/4, 1/2 or 1 octave. The low bit optionally carries polarity.
    let attenuation = if signed { value >> 1 } else { value };
    let step = f32::from(1u8 << scale) / 8.;
    let mut multiplier = (-step * f32::from(attenuation)).exp2();
    if !multiplier.is_finite() {
        return Err(b.field_error(
            Fields::F.dpcm_gain_element,
            DecodeError::Invalid {
                field: "dpcm_gain_element",
                bit,
                value: value.into(),
            },
        ));
    }
    if signed && value & 1 != 0 {
        multiplier = -multiplier;
    }
    b.computed(Fields::F.gain_element, || {
        (SyntaxValue::Int(value.into()), None)
    });
    b.computed(Fields::F.cc_gain, || {
        (SyntaxValue::Float(multiplier.into()), None)
    });
    Ok(multiplier)
}
