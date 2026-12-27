//! One bounded metadata_unit() for both OBU envelopes (§5.17.1).

use std::ops::Range;

use wire_codec::{BitCursor, ByteCursor, WireSchema};

use super::{
    Av2BandingHints, Av2DecodedFrameHash, Av2HdrCll, Av2HdrMdcv, Av2IccProfile, Av2ItutT35,
    Av2MetadataType, Av2MetadataUnit, Av2ScanType, Av2TemporalPointInfo, Av2Timecode,
    Av2UserDataUnregistered,
};
use crate::errors::{Av2CodecError, Av2CodecResult};

/// Type-specific contents. A cancellation has no payload. Reserved types
/// keep their original code and extent on the enclosing unit.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(variant_scopes, name = "av2_metadata_payload", spec = media_standards::AV2, syntax = "5.17.1", semantics = "6.16.1")]
pub enum Av2MetadataPayload {
    /// Content light levels.
    #[wire(rename = "metadata_hdr_cll", syntax = "5.17.5", semantics = "6.16.5")]
    HdrCll(Av2HdrCll),
    /// Mastering display colour volume.
    #[wire(rename = "metadata_hdr_mdcv", syntax = "5.17.6", semantics = "6.16.6")]
    HdrMdcv(Av2HdrMdcv),
    /// Registered provider data.
    #[wire(rename = "metadata_itut_t35", syntax = "5.17.4", semantics = "6.16.4")]
    ItutT35(Av2ItutT35),
    /// Full or partially inherited timecode.
    #[wire(rename = "metadata_timecode", syntax = "5.17.7", semantics = "6.16.7")]
    Timecode(Av2Timecode),
    /// Whole-frame or per-plane output hashes.
    #[wire(
        rename = "metadata_decoded_frame_hash",
        syntax = "5.17.12",
        semantics = "6.16.13"
    )]
    DecodedFrameHash(Av2DecodedFrameHash),
    /// Banding hints and optional spatial grid.
    #[wire(
        rename = "metadata_banding_hints",
        syntax = "5.17.8",
        semantics = "6.16.8"
    )]
    BandingHints(Av2BandingHints),
    /// ICC profile version and external data.
    #[wire(
        rename = "metadata_icc_profile",
        syntax = "5.17.9",
        semantics = "6.16.9"
    )]
    IccProfile(Av2IccProfile),
    /// Picture output structure and duplicate indication.
    #[wire(
        rename = "metadata_scan_type",
        syntax = "5.17.10",
        semantics = "6.16.10"
    )]
    ScanType(Av2ScanType),
    /// Presentation time relative to a random access point.
    #[wire(
        rename = "metadata_temporal_point_info",
        syntax = "5.17.11",
        semantics = "6.16.11"
    )]
    TemporalPointInfo(Av2TemporalPointInfo),
    /// UUID and associated private data.
    #[wire(
        rename = "metadata_user_data_unregistered",
        syntax = "5.17.13",
        semantics = "6.16.12"
    )]
    UserDataUnregistered(Av2UserDataUnregistered),
    #[wire(skip)]
    Reserved,
}

// A byte cursor commits a whole byte for the last partial symbol. Record
// the residual bits of that byte here, then retain long byte-aligned tails
// directly on the parent cursor. Neither part has a required bit pattern.
fn partial_tail(b: &mut impl BitCursor, max_bytes: usize) -> Av2CodecResult<u64> {
    let bits = (b.available_bits_up_to(max_bytes * 8) % 8) as u32;
    if bits != 0 {
        b.bits(Av2MetadataUnit::F.metadata_unit_remaining_bit, bits)?;
    }
    Ok(u64::from(bits))
}

impl Av2MetadataPayload {
    pub(super) fn parse(
        c: &mut impl ByteCursor,
        kind: Av2MetadataType,
        range: Range<u32>,
    ) -> Av2CodecResult<(Self, Option<Range<u64>>)> {
        use Av2MetadataType as Type;
        let f = Self::F;
        let end = u64::from(range.end) * 8;
        let mut partial = 0;
        let syntax = match kind {
            Type::HdrCll => Self::HdrCll(c.scope(f.hdr_cll, Av2HdrCll::parse)?),
            Type::HdrMdcv => Self::HdrMdcv(c.scope(f.hdr_mdcv, Av2HdrMdcv::parse)?),
            Type::ItutT35 => Self::ItutT35(c.scope(f.itut_t35, |c| Av2ItutT35::parse(c, range))?),
            Type::Timecode => Self::Timecode(
                c.msb_prefix::<{ Av2Timecode::MAX_BYTES }, _, _, Av2CodecError, _>(
                    f.timecode,
                    |b| {
                        let value = Av2Timecode::parse(b)?;
                        partial = partial_tail(b, Av2Timecode::MAX_BYTES)?;
                        Ok(value)
                    },
                )?,
            ),
            Type::DecodedFrameHash => {
                Self::DecodedFrameHash(c.scope(f.decoded_frame_hash, Av2DecodedFrameHash::parse)?)
            }
            Type::BandingHints => Self::BandingHints(
                c.msb_prefix::<{ Av2BandingHints::MAX_BYTES }, _, _, Av2CodecError, _>(
                    f.banding_hints,
                    |b| {
                        let value = Av2BandingHints::parse(b)?;
                        partial = partial_tail(b, Av2BandingHints::MAX_BYTES)?;
                        Ok(value)
                    },
                )?,
            ),
            Type::IccProfile => {
                Self::IccProfile(c.scope(f.icc_profile, |c| Av2IccProfile::parse(c, range))?)
            }
            Type::ScanType => {
                Self::ScanType(c.msb_fields::<1, _, _, _, _>(f.scan_type, Av2ScanType::parse)?)
            }
            Type::TemporalPointInfo => Self::TemporalPointInfo(
                c.scope(f.temporal_point_info, Av2TemporalPointInfo::parse)?,
            ),
            Type::UserDataUnregistered => {
                Self::UserDataUnregistered(c.scope(f.user_data_unregistered, |c| {
                    Av2UserDataUnregistered::parse(c, range)
                })?)
            }
            Type::Reserved(_) => Self::Reserved,
        };
        let start = end - c.remaining() as u64 * 8 - partial;
        if c.has_remaining() {
            c.remaining_bytes(Av2MetadataUnit::F.metadata_unit_remaining_bit);
        }
        Ok((syntax, (start < end).then_some(start..end)))
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        match self {
            Self::ItutT35(value) => value.retained_heap_bytes(),
            Self::BandingHints(value) => value.retained_heap_bytes(),
            _ => 0,
        }
    }
}
