use num::ToPrimitive;
use tokio_util::{
    bytes::{Buf, BytesMut},
    either::Either,
};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

use crate::codec::mpeg4_generic::{
    au_header::AuHeader, errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp,
};

use super::{AccessUnit, AccessUnitFragment, AccessUnitSection};

#[derive(WireSchema)]
#[wire(name = "access_unit")]
#[wire_transient(body)]
struct AccessUnitSchema;

impl WireInspectWith<(&AuHeader, u32, &RtpMpeg4Fmtp)> for AccessUnit {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &AccessUnitSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (au_header, timestamp, param): (&AuHeader, u32, &RtpMpeg4Fmtp),
    ) -> Result<Self, Self::Error> {
        let bytes_cnt: usize = au_header
            .au_size
            .unwrap_or(param.constant_size.unwrap_or(0))
            .to_usize()
            .expect("integer overflow usize");
        if bytes_cnt == 0 {
            return Err(RtpMpeg4Error::AccessUnitEmpty);
        }

        let body = cursor.bytes(AccessUnitSchema::F.body, bytes_cnt)?;
        Ok(Self {
            header: au_header.clone(),
            body,
            presentation_timestamp_ms: timestamp
                .checked_add(
                    au_header
                        .cts_delta
                        .unwrap_or(0)
                        .to_u32()
                        .expect("integer overflow u32"),
                )
                .and_then(|v| {
                    v.checked_add(
                        au_header
                            .au_index_delta
                            .unwrap_or(0)
                            .to_u32()
                            .unwrap()
                            .checked_mul(
                                param
                                    .constant_duration
                                    .unwrap_or(0)
                                    .to_u32()
                                    .expect("integer overflow u32"),
                            )
                            .unwrap(),
                    )
                })
                .expect("timestamp overflow"),
        })
    }
}

impl WireDecodeWith<(&AuHeader, u32, &RtpMpeg4Fmtp)> for AccessUnit {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: (&AuHeader, u32, &RtpMpeg4Fmtp),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

#[derive(WireSchema)]
#[wire(name = "access_unit_fragment")]
#[wire_transient(body)]
struct AccessUnitFragmentSchema;

impl WireInspectWith<(u32, &AuHeader)> for AccessUnitFragment {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &AccessUnitFragmentSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (timestamp, au_header): (u32, &AuHeader),
    ) -> Result<Self, Self::Error> {
        let rem = cursor.remaining_bytes(AccessUnitFragmentSchema::F.body);
        let mut body = BytesMut::with_capacity(rem.len());
        body.extend_from_slice(&rem);
        Ok(Self {
            header: au_header.clone(),
            body,
            timestamp: timestamp
                .checked_add(
                    au_header
                        .cts_delta
                        .unwrap_or(0)
                        .to_u32()
                        .expect("cts_delta overflow u32"),
                )
                .expect("timestamp overflow"),
        })
    }
}

impl WireDecodeWith<(u32, &AuHeader)> for AccessUnitFragment {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: (u32, &AuHeader),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

#[derive(WireSchema)]
#[wire(name = "access_unit_section")]
#[wire_scope(fragment)]
#[wire_scope(access_unit)]
struct AccessUnitSectionSchema;

impl WireInspectWith<(&[AuHeader], u32, bool, &RtpMpeg4Fmtp)> for AccessUnitSection {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &AccessUnitSectionSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (au_headers, mut timestamp, is_fragment, params): (&[AuHeader], u32, bool, &RtpMpeg4Fmtp),
    ) -> Result<Self, Self::Error> {
        if au_headers.is_empty() {
            return Err(RtpMpeg4Error::AccessUnitEmpty);
        }

        let f = &AccessUnitSectionSchema::F;
        let first_au_size = au_headers[0]
            .au_size
            .unwrap_or(0)
            .to_usize()
            .expect("au_size overflow usize");
        let truncated = !is_fragment && first_au_size > 0 && cursor.remaining() < first_au_size;

        if is_fragment || truncated {
            return Ok(AccessUnitSection {
                access_units_or_fragment: Either::Right(cursor.scope(f.fragment, |c| {
                    AccessUnitFragment::decode_wire_with(c, (timestamp, &au_headers[0]))
                })?),
            });
        }

        let mut aus = Vec::with_capacity(au_headers.len());
        for (idx, au_header) in au_headers.iter().enumerate() {
            let au = cursor.scope_indexed(f.access_unit, idx as u32, |c| {
                AccessUnit::decode_wire_with(c, (au_header, timestamp, params))
            })?;
            timestamp = au.presentation_timestamp_ms;
            aus.push(au);
        }
        Ok(Self {
            access_units_or_fragment: Either::Left(aus),
        })
    }
}

impl WireDecodeWith<(&[AuHeader], u32, bool, &RtpMpeg4Fmtp)> for AccessUnitSection {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: (&[AuHeader], u32, bool, &RtpMpeg4Fmtp),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::WireDecodeWith;

    #[test]
    fn huge_au_size_on_small_buffer_does_not_oom() {
        let au_header = AuHeader {
            au_size: Some(1 << 28),
            ..Default::default()
        };
        let params = RtpMpeg4Fmtp::default();
        let mut reader = ByteReader::from_slice(&[0x11, 0x22, 0x33]);
        let section =
            AccessUnitSection::decode_with(&mut reader, (&[au_header], 1000, false, &params))
                .unwrap();
        assert!(matches!(section.access_units_or_fragment, Either::Right(_)));

        let max_au_header = AuHeader {
            au_size: Some(u64::MAX),
            ..Default::default()
        };
        let mut tiny = ByteReader::from_slice(&[0x42]);
        let max_section =
            AccessUnitSection::decode_with(&mut tiny, (&[max_au_header], 1000, false, &params))
                .unwrap();
        assert!(matches!(
            max_section.access_units_or_fragment,
            Either::Right(_)
        ));
    }
}
