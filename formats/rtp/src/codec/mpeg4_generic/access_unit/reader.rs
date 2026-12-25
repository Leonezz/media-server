use tokio_util::{
    bytes::{Buf, BytesMut},
    either::Either,
};
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith};

use crate::codec::mpeg4_generic::{
    au_header::AuHeader, errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp,
};

use super::{AccessUnit, AccessUnitFragment, AccessUnitSection};

impl WireInspectWith<(&AuHeader, u32, &RtpMpeg4Fmtp)> for AccessUnit {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (au_header, timestamp, param): (&AuHeader, u32, &RtpMpeg4Fmtp),
    ) -> Result<Self, Self::Error> {
        let bytes_cnt = match au_header.au_size.or(param.constant_size) {
            Some(size) => usize::try_from(size)
                .map_err(|_| RtpMpeg4Error::SyntaxError("AU size overflow".into()))?,
            None => cursor.remaining(),
        };
        if bytes_cnt == 0 {
            return Err(RtpMpeg4Error::AccessUnitEmpty);
        }

        let body = cursor.bytes(Self::F.body, bytes_cnt)?;
        // RTP timestamps are modulo 2^32, including negative CTS offsets.
        let delta = au_header.cts_delta.unwrap_or(0) as u32;
        Ok(Self {
            header: au_header.clone(),
            body,
            rtp_timestamp: timestamp.wrapping_add(delta),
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

impl WireInspectWith<(u32, &AuHeader)> for AccessUnitFragment {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (timestamp, au_header): (u32, &AuHeader),
    ) -> Result<Self, Self::Error> {
        let rem = cursor.remaining_bytes(Self::F.body);
        let mut body = BytesMut::with_capacity(rem.len());
        body.extend_from_slice(&rem);
        Ok(Self {
            header: au_header.clone(),
            body,
            timestamp: timestamp.wrapping_add(au_header.cts_delta.unwrap_or(0) as u32),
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

impl WireInspectWith<(&[AuHeader], u32, bool, &RtpMpeg4Fmtp)> for AccessUnitSection {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        (au_headers, timestamp, is_fragment, params): (&[AuHeader], u32, bool, &RtpMpeg4Fmtp),
    ) -> Result<Self, Self::Error> {
        if au_headers.is_empty() {
            return Err(RtpMpeg4Error::AccessUnitEmpty);
        }

        let f = &Self::F;
        let first_au_size = au_headers[0].au_size.or(params.constant_size).unwrap_or(0);
        let truncated = (cursor.remaining() as u64) < first_au_size;

        if is_fragment || truncated {
            return Ok(AccessUnitSection {
                access_units_or_fragment: Either::Right(cursor.scope(f.fragment, |c| {
                    AccessUnitFragment::decode_wire_with(c, (timestamp, &au_headers[0]))
                })?),
            });
        }

        let mut aus = Vec::with_capacity(au_headers.len());
        let mut previous = timestamp;
        let mut duration = None;
        for (idx, au_header) in au_headers.iter().enumerate() {
            // RFC 3640 §3.2.3.2. An explicit CTS delta is relative to the
            // packet. Otherwise zero index delta means the next AU, not the
            // same presentation time. Keep the clock in wrapping RTP ticks.
            let base = if idx == 0 || au_header.cts_delta.is_some() {
                timestamp
            } else {
                let ticks = match duration {
                    Some(ticks) => ticks,
                    None => *duration.insert(params.au_duration()?),
                };
                let step = au_header
                    .au_index_delta
                    .unwrap_or(0)
                    .checked_add(1)
                    .and_then(|n| n.checked_mul(u64::from(ticks)))
                    .and_then(|ticks| u32::try_from(ticks).ok())
                    .filter(|&ticks| ticks != 0)
                    .ok_or_else(|| RtpMpeg4Error::IncompatibleFmtp {
                        mode: params.mode,
                        reason: "access unit clock displacement overflow",
                    })?;
                previous.wrapping_add(step)
            };
            let au = cursor.scope_indexed(f.access_unit, idx as u32, |c| {
                AccessUnit::decode_wire_with(c, (au_header, base, params))
            })?;
            previous = au.rtp_timestamp;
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
    use crate::codec::mpeg4_generic::au_header::{AuHeaderLayout, AuPosition};
    use wire_codec::WireDecodeWith;

    #[test]
    fn aggregated_aac_advances_by_duration_and_honors_packet_relative_cts() {
        for (config, duration, step) in [
            (&[0x11, 0x94][..], None, 960u32),
            (&[0x11, 0x90][..], None, 1024),
            (&[0x2b, 0x11, 0x88, 0][..], None, 2048),
            (&[0x11, 0x90][..], Some(1440), 1440),
        ] {
            let params = RtpMpeg4Fmtp {
                config: tokio_util::bytes::Bytes::copy_from_slice(config),
                constant_duration: duration,
                size_length: Some(13),
                index_length: Some(3),
                index_delta_length: Some(3),
                cts_delta_length: Some(12),
                ..Default::default()
            };
            let layout = AuHeaderLayout::try_from(&params).unwrap();
            let skip = u64::from(duration.is_some());
            let headers = [
                layout.builder(AuPosition::First, 1, 5).unwrap().build(),
                layout.builder(AuPosition::Following, 1, 0).unwrap().build(),
                layout
                    .builder(AuPosition::Following, 1, skip)
                    .unwrap()
                    .build(),
                layout
                    .builder(AuPosition::Following, 1, 0)
                    .unwrap()
                    .cts_delta(-96)
                    .unwrap()
                    .build(),
            ];
            let start = u32::MAX - 500;
            let mut input = ByteReader::from_slice(&[1, 2, 3, 4]);
            let section =
                AccessUnitSection::decode_with(&mut input, (&headers, start, false, &params))
                    .unwrap();
            let Either::Left(units) = section.access_units_or_fragment else {
                panic!("expected whole AUs")
            };
            assert_eq!(
                units
                    .iter()
                    .map(|u| u.rtp_timestamp.wrapping_sub(start))
                    .collect::<Vec<_>>(),
                [0, step, (2 + skip as u32) * step, (-96i32) as u32]
            );
        }
    }

    #[test]
    fn huge_au_size_on_small_buffer_does_not_oom() {
        let params = RtpMpeg4Fmtp {
            size_length: Some(64),
            ..Default::default()
        };
        let layout = AuHeaderLayout::try_from(&params).unwrap();
        let au_header = layout
            .builder(AuPosition::First, 1 << 28, 0)
            .unwrap()
            .build();
        let mut reader = ByteReader::from_slice(&[0x11, 0x22, 0x33]);
        let section =
            AccessUnitSection::decode_with(&mut reader, (&[au_header], 1000, false, &params))
                .unwrap();
        assert!(matches!(section.access_units_or_fragment, Either::Right(_)));

        let max_au_header = layout
            .builder(AuPosition::First, u64::MAX, 0)
            .unwrap()
            .build();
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
