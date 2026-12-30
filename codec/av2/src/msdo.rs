//! AV2 §§5.6 and 6.6 multistream decoder operation.

use wire_codec::{BitCursor, WireSchema};

use crate::{
    codes::Av2Tier,
    errors::{Av2CodecError, Av2CodecResult},
    obu::GLOBAL_XLAYER_ID,
    seq::{Av2Level, Av2Profile},
};

const MIN_STREAMS: u8 = 2;
const MAX_STREAMS: u8 = 4;

/// Limits for one independent sub-bitstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sub_stream", spec = media_standards::AV2, syntax = "5.6", semantics = "6.6")]
pub struct Av2SubStream {
    /// Extended layer of this independent sub-bitstream. The global layer ID is excluded.
    #[wire(domain = Identifier)]
    pub sub_xlayer_id: u8,
    /// Maximum profile of the associated sequences.
    #[wire(values = Av2Profile)]
    pub sub_stream_max_profile: Av2Profile,
    /// Maximum level of the associated sequences.
    #[wire(values = Av2Level)]
    pub sub_stream_max_level: Av2Level,
    /// Maximum tier that an activated sequence may use in this sub-bitstream.
    #[wire(values = Av2Tier)]
    pub sub_stream_max_tier: bool,
}

impl Av2SubStream {
    fn parse<B: BitCursor>(b: &mut B, profile: Av2Profile) -> Av2CodecResult<Self> {
        let f = Self::F;
        let sub_xlayer_id = b.try_map_bits(f.sub_xlayer_id, 5, |v| {
            if v == u64::from(GLOBAL_XLAYER_ID) {
                Err(Av2CodecError::invalid("sub_xlayer_id", v))
            } else {
                Ok(v as u8)
            }
        })?;
        let sub_stream_max_profile = b.try_map_bits(f.sub_stream_max_profile, 5, |v| {
            if v > u64::from(profile.as_u8()) {
                Err(Av2CodecError::invalid("sub_stream_max_profile", v))
            } else {
                Av2Profile::try_from(v as u8)
            }
        })?;
        Ok(Self {
            sub_xlayer_id,
            sub_stream_max_profile,
            sub_stream_max_level: b
                .try_map_bits(f.sub_stream_max_level, 5, |v| Av2Level::try_from(v as u8))?,
            sub_stream_max_tier: b.bit(f.sub_stream_max_tier)?,
        })
    }
}

/// Resource allocation for two to four independent streams.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "multistream_decoder_operation_obu", spec = media_standards::AV2, syntax = "5.6", semantics = "6.6")]
#[wire_transient(num_streams_minus_2, domain = Numeric, doc = "Number of sub-bitstreams minus two.")]
#[wire_transient(
    multistream_even_allocation_flag,
    domain = Flag,
    doc = "No stream receives a larger picture allocation when set."
)]
pub struct Av2Msdo {
    /// Profile of the multistream sequence.
    #[wire(values = Av2Profile)]
    pub multistream_profile_idc: Av2Profile,
    /// Aggregate level.
    #[wire(values = Av2Level)]
    pub multistream_level_idx: Av2Level,
    /// Tier for the combined multistream sequence.
    #[wire(values = Av2Tier)]
    pub multistream_tier: bool,
    /// Index in the sub-stream list receiving extra resources, absent for even allocation.
    #[wire(domain = Numeric)]
    pub multistream_large_picture_idc: Option<u8>,
    /// Independent sub-bitstreams in signalling order.
    #[wire(rename = "sub_stream", domain = Structure)]
    pub sub_streams: Vec<Av2SubStream>,
    /// Whether additional display order hint constraints apply.
    #[wire(domain = Flag)]
    pub multistream_doh_constraint_flag: bool,
}

impl Av2Msdo {
    /// §7.6 assigns each decoder context by signalling order, not X label.
    pub(crate) fn stream_index(&self, x: u8) -> Option<u8> {
        self.sub_streams
            .iter()
            .position(|s| s.sub_xlayer_id == x)
            .map(|i| i as u8)
    }

    pub(crate) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let count = b.try_map_bits(f.num_streams_minus_2, 3, |v| {
            if v > u64::from(MAX_STREAMS - MIN_STREAMS) {
                Err(Av2CodecError::invalid("num_streams_minus_2", v))
            } else {
                Ok(v as u8 + MIN_STREAMS)
            }
        })?;
        let multistream_profile_idc = b.try_map_bits(f.multistream_profile_idc, 5, |v| {
            Av2Profile::try_from(v as u8)
        })?;
        let multistream_level_idx =
            b.try_map_bits(f.multistream_level_idx, 5, |v| Av2Level::try_from(v as u8))?;
        let multistream_tier = b.bit(f.multistream_tier)?;
        let multistream_large_picture_idc = if b.bit(f.multistream_even_allocation_flag)? {
            None
        } else {
            Some(b.try_map_bits(f.multistream_large_picture_idc, 3, |v| {
                if v >= u64::from(count) {
                    Err(Av2CodecError::invalid("multistream_large_picture_idc", v))
                } else {
                    Ok(v as u8)
                }
            })?)
        };
        let mut sub_streams = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            sub_streams.push(b.scope_indexed(f.sub_streams, u32::from(i), |b| {
                Av2SubStream::parse(b, multistream_profile_idc)
            })?);
        }
        let multistream_doh_constraint_flag = b.bit(f.multistream_doh_constraint_flag)?;
        Ok(Self {
            multistream_profile_idc,
            multistream_level_idx,
            multistream_tier,
            multistream_large_picture_idc,
            sub_streams,
            multistream_doh_constraint_flag,
        })
    }
}
