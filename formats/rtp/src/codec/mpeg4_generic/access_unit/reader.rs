use num::ToPrimitive;
use tokio_util::{
    bytes::{Buf, BytesMut},
    either::Either,
};
use wire_codec::{ByteReader, WireDecodeWith};

use crate::codec::mpeg4_generic::{
    au_header::AuHeader, errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp,
};

use super::{AccessUnit, AccessUnitFragment, AccessUnitSection};

impl WireDecodeWith<(&AuHeader, u32, &RtpMpeg4Fmtp)> for AccessUnit {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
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

        let body = reader.read_bytes(bytes_cnt)?;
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

impl WireDecodeWith<(u32, &AuHeader)> for AccessUnitFragment {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        (timestamp, au_header): (u32, &AuHeader),
    ) -> Result<Self, Self::Error> {
        let rem = reader.read_remaining_bytes();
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

impl WireDecodeWith<(&[AuHeader], u32, bool, &RtpMpeg4Fmtp)> for AccessUnitSection {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        (au_headers, mut timestamp, is_fragment, params): (&[AuHeader], u32, bool, &RtpMpeg4Fmtp),
    ) -> Result<Self, Self::Error> {
        if au_headers.is_empty() {
            return Err(RtpMpeg4Error::AccessUnitEmpty);
        }

        if is_fragment
            || reader.remaining()
                < au_headers[0]
                    .au_size
                    .unwrap_or(0)
                    .to_usize()
                    .expect("au_size overflow usize")
        {
            return Ok(AccessUnitSection {
                access_units_or_fragment: Either::Right(AccessUnitFragment::decode_with(
                    reader,
                    (timestamp, &au_headers[0]),
                )?),
            });
        }

        let mut aus = Vec::with_capacity(au_headers.len());
        for au_header in au_headers {
            let au = AccessUnit::decode_with(reader, (au_header, timestamp, params))?;
            timestamp = au.presentation_timestamp_ms;
            aus.push(au);
        }
        Ok(Self {
            access_units_or_fragment: Either::Left(aus),
        })
    }
}
