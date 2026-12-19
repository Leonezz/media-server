use crate::codec::h264::paramters::{
    errors::{FmtpNumberError, H264SDPError},
    rfc6184::{RtpH264Fmtp, SpropParameterSets},
};
use base64::Engine;
use codec_h264::{
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use itertools::Itertools;
use std::str::FromStr;
use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireDecode};

use yams_diagnostics::{ResultExt, frame, reason};

fn parse_hex<const N: usize>(value: &str) -> Result<[u8; N], FmtpNumberError> {
    if !value.is_ascii() || value.len() != N * 2 {
        return Err(FmtpNumberError::HexLength {
            expected: N * 2,
            actual: value.len(),
        });
    }
    let mut result = [0; N];
    for (i, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16)?;
    }
    Ok(result)
}

fn parse_profile_level_id(value: &str) -> Result<[u8; 3], H264SDPError> {
    parse_hex(value).map_err(H264SDPError::InvalidProfileLevelId)
}

fn parse_max_recv_level(value: &str) -> Result<[u8; 2], H264SDPError> {
    parse_hex(value).map_err(H264SDPError::InvalidMaxRecvLevel)
}

struct ParsedValue<T>(T);
impl<T> InspectLabel for ParsedValue<T> {}

fn parse_u32_in_u64_str<'a, C: TextCursor<'a>, F>(
    cursor: &mut C,
    field: wire_codec::FieldSpec,
    value: &'a str,
    make_err: F,
) -> Result<u64, H264SDPError>
where
    F: Fn(FmtpNumberError) -> H264SDPError,
{
    cursor.try_map_uint_str(field, value, |s| {
        let v = s.parse::<u64>().map_err(|err| make_err(err.into()))?;
        if v > u32::MAX as u64 {
            return Err(make_err(FmtpNumberError::OutOfRange {
                value: v,
                max: u64::from(u32::MAX),
            }));
        }
        Ok((v, v))
    })
}

fn parse_u16_max_32767_str<'a, C: TextCursor<'a>, F>(
    cursor: &mut C,
    field: wire_codec::FieldSpec,
    value: &'a str,
    make_err: F,
) -> Result<u16, H264SDPError>
where
    F: Fn(FmtpNumberError) -> H264SDPError,
{
    cursor.try_map_uint_str(field, value, |s| {
        let v = s.parse::<u16>().map_err(|err| make_err(err.into()))?;
        if v > 32767 {
            return Err(make_err(FmtpNumberError::OutOfRange {
                value: u64::from(v),
                max: 32767,
            }));
        }
        Ok((u64::from(v), v))
    })
}

fn parse_u8_bool_str<'a, C: TextCursor<'a>, F>(
    cursor: &mut C,
    field: wire_codec::FieldSpec,
    value: &'a str,
    make_err: F,
) -> Result<bool, H264SDPError>
where
    F: Fn(FmtpNumberError) -> H264SDPError,
{
    cursor.try_map_uint_str(field, value, |s| {
        let v = s.parse::<u8>().map_err(|err| make_err(err.into()))?;
        Ok((u64::from(v), v != 0))
    })
}

impl TextInspect for RtpH264Fmtp {
    type Error = H264SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut result = Self::default();
        for item in cursor.remaining_str().split(";") {
            let (key, value) = item
                .trim()
                .split_once("=")
                .ok_or(H264SDPError::InvalidFormat)?;
            match key {
                "profile-level-id" => {
                    result.profile_level_id = Some(
                        cursor
                            .try_map_str(f.profile_level_id, value, parse_profile_level_id)?
                            .into(),
                    );
                }
                "max-recv-level" => {
                    result.max_recv_level =
                        Some(cursor.try_map_str(f.max_recv_level, value, parse_max_recv_level)?);
                }
                "packetization-mode" => {
                    result.packetization_mode =
                        Some(cursor.try_map_str(f.packetization_mode, value, |v| {
                            v.parse().at(H264SDPError::InvalidPacketizationMode)
                        })?);
                }
                "sprop-deint-buf-req" => {
                    let v = parse_u32_in_u64_str(
                        cursor,
                        f.sprop_deint_buf_req,
                        value,
                        H264SDPError::InvalidSpropDeintBufReq,
                    )?;
                    result.sprop_deint_buf_req = Some(v);
                }
                "sprop-interleaving-depth" => {
                    let value = parse_u16_max_32767_str(
                        cursor,
                        f.sprop_interleaving_depth,
                        value,
                        H264SDPError::InvalidSpropInterleavingDepth,
                    )?;
                    result.sprop_interleaving_depth = Some(value);
                }
                "sprop-max-don-diff" => {
                    let value = parse_u16_max_32767_str(
                        cursor,
                        f.sprop_max_don_diff,
                        value,
                        H264SDPError::InvalidSpropMaxDonDiff,
                    )?;
                    result.sprop_max_don_diff = Some(value);
                }
                "sprop-init-buf-time" => {
                    let value = parse_u32_in_u64_str(
                        cursor,
                        f.sprop_init_buf_time,
                        value,
                        H264SDPError::InvalidSpropInitBufTime,
                    )?;
                    result.sprop_init_buf_time = Some(value);
                }
                "max-mbps" => {
                    result.max_mbps = Some(cursor.parse_uint_str(f.max_mbps, value, |err| {
                        H264SDPError::InvalidMaxMbps(FmtpNumberError::Integer(err))
                    })?);
                }
                "max-smbps" => {
                    result.max_smbps = Some(cursor.parse_uint_str(f.max_smbps, value, |err| {
                        H264SDPError::InvalidMaxSmbps(FmtpNumberError::Integer(err))
                    })?);
                }
                "max-fs" => {
                    result.max_fs = Some(cursor.parse_uint_str(f.max_fs, value, |err| {
                        H264SDPError::InvalidMaxFs(FmtpNumberError::Integer(err))
                    })?);
                }
                "max-cpb" => {
                    result.max_cpb = Some(cursor.parse_uint_str(f.max_cpb, value, |err| {
                        H264SDPError::InvalidMaxCpb(FmtpNumberError::Integer(err))
                    })?);
                }
                "max-dpb" => {
                    result.max_dpb = Some(cursor.parse_uint_str(f.max_dpb, value, |err| {
                        H264SDPError::InvalidMaxDpb(FmtpNumberError::Integer(err))
                    })?);
                }
                "max-br" => {
                    result.max_br = Some(cursor.parse_uint_str(f.max_br, value, |err| {
                        H264SDPError::InvalidMaxBr(FmtpNumberError::Integer(err))
                    })?);
                }
                "redundant-pic-cap" => {
                    result.redundant_pic_cap = Some(parse_u8_bool_str(
                        cursor,
                        f.redundant_pic_cap,
                        value,
                        H264SDPError::InvalidRedundantPicCap,
                    )?);
                }
                "deint-buf-cap" => {
                    let value = parse_u32_in_u64_str(
                        cursor,
                        f.deint_buf_cap,
                        value,
                        H264SDPError::InvalidDeintBufCap,
                    )?;
                    result.deint_buf_cap = Some(value);
                }
                "max-rcmd-nalu-size" => {
                    let value = parse_u32_in_u64_str(
                        cursor,
                        f.max_rcmd_nalu_size,
                        value,
                        H264SDPError::InvalidMaxRcmdNaluSize,
                    )?;
                    result.max_rcmd_nalu_size = Some(value);
                }
                "sar-understood" => {
                    result.sar_understood =
                        Some(cursor.parse_uint_str(f.sar_understood, value, |err| {
                            H264SDPError::InvalidSarUnderstood(FmtpNumberError::Integer(err))
                        })?);
                }
                "sar-supported" => {
                    result.sar_supported =
                        Some(cursor.parse_uint_str(f.sar_supported, value, |err| {
                            H264SDPError::InvalidSarSupported(FmtpNumberError::Integer(err))
                        })?);
                }
                "in-band-parameter-sets" => {
                    result.in_band_parameter_sets = Some(parse_u8_bool_str(
                        cursor,
                        f.in_band_parameter_sets,
                        value,
                        H264SDPError::InvalidInBandParameterSets,
                    )?);
                }
                "use-level-src-parameter-sets" => {
                    result.use_level_src_parameter_sets = Some(parse_u8_bool_str(
                        cursor,
                        f.use_level_src_parameter_sets,
                        value,
                        H264SDPError::InvalidUseLevelSrcParameterSets,
                    )?);
                }
                "level-asymmetry-allowed" => {
                    result.level_asymmetry_allowed = Some(parse_u8_bool_str(
                        cursor,
                        f.level_asymmetry_allowed,
                        value,
                        H264SDPError::InvalidLevelAsymmetryAllowed,
                    )?);
                }
                "sprop-parameter-sets" => {
                    let parsed_sprop = cursor
                        .try_map_str(f.sprop_parameter_sets, value, |v| {
                            let raw: Vec<_> = v.split(',').map(|s| s.to_owned()).collect();
                            let mut sps_opt = None;
                            let mut pps_opt = None;
                            for (index, item) in raw.iter().enumerate() {
                                let bytes = base64::prelude::BASE64_STANDARD
                                    .decode(item.as_bytes())
                                    .ctx(H264SDPError::DecodeBase64, |_| {
                                        frame!(
                                            "h264.decode_sprop",
                                            index,
                                            encoded_bytes = item.len()
                                        )
                                        .with_reason(reason!("h264.invalid_base64"))
                                    })?;
                                let nalu = NalUnit::decode_exact(&bytes[..]).ctx(
                                    H264SDPError::DecodeNalu,
                                    |_| {
                                        frame!("h264.decode_nalu", index, bytes = bytes.len())
                                            .with_reason(reason!("h264.invalid_nalu"))
                                    },
                                )?;
                                match nalu.header.nal_unit_type {
                                    NALUType::SPS => {
                                        let sps = Sps::try_from(&nalu).ctx(
                                            H264SDPError::DecodeSps,
                                            |_| {
                                                frame!("h264.decode_sps", index)
                                                    .with_reason(reason!("h264.invalid_sps"))
                                            },
                                        )?;
                                        sps_opt = Some(sps);
                                    }
                                    NALUType::PPS => {
                                        let chroma = sps_opt
                                            .as_ref()
                                            .and_then(|sps| sps.get_chroma_format_idc())
                                            .unwrap_or(ChromaFormatIdc::Chroma420);
                                        let pps = Pps::try_from((chroma, &nalu)).ctx(
                                            H264SDPError::DecodePps,
                                            |_| {
                                                frame!("h264.decode_pps", index)
                                                    .with_reason(reason!("h264.invalid_pps"))
                                            },
                                        )?;
                                        pps_opt = Some(pps);
                                    }
                                    kind => {
                                        return Err(H264SDPError::UnexpectedParameterSet {
                                            index,
                                            kind: kind.into(),
                                        });
                                    }
                                }
                            }
                            Ok::<_, H264SDPError>(ParsedValue(SpropParameterSets {
                                raw,
                                sps: sps_opt,
                                pps: pps_opt,
                            }))
                        })?
                        .0;
                    result.sprop_parameter_sets = Some(parsed_sprop);
                }
                "sprop-level-parameter-sets" => {
                    let entries = cursor
                        .try_map_str(f.sprop_level_parameter_sets, value, |v| {
                            let split = v.split(':').collect::<Vec<_>>();
                            if split.len() % 2 != 0 {
                                return Err(H264SDPError::InvalidSpropLevelParameterSets);
                            }
                            let mut parsed_entries = Vec::new();
                            for (plid, psls) in split.iter().tuples() {
                                let plid = parse_profile_level_id(plid)?;
                                let psls = psls.split(',').map(|s| s.to_owned()).collect();
                                parsed_entries.push((plid, psls));
                            }
                            Ok::<_, H264SDPError>(ParsedValue(parsed_entries))
                        })?
                        .0;
                    result.sprop_level_parameter_sets.extend(entries);
                }
                _ => {
                    let _ = cursor.record_str_indexed(
                        f.unknown,
                        result.unknown.len() as u32,
                        item.trim(),
                    );
                    result.unknown.push(item.to_owned());
                }
            }
        }

        Ok(result)
    }
}

impl FromStr for RtpH264Fmtp {
    type Err = H264SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}
