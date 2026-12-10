use crate::codec::h264::paramters::{
    errors::H264SDPError,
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
use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireDecode, WireSchema};

fn parse_profile_level_id(value: &str) -> Result<[u8; 3], H264SDPError> {
    if !value.is_ascii() || value.len() != 6 {
        return Err(H264SDPError::InvalidProfileLevelId(format!(
            "profile level id is not of 6 bytes: {}",
            value
        )));
    }
    let mut result = [0u8; 3];
    for i in 0..3 {
        result[i] = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).map_err(|_| {
            H264SDPError::InvalidProfileLevelId(format!("invalid hex value: {}", value))
        })?;
    }
    Ok(result)
}

fn parse_max_recv_level(value: &str) -> Result<[u8; 2], H264SDPError> {
    if !value.is_ascii() || value.len() != 4 {
        return Err(H264SDPError::InvalidMaxRecvLevel(format!(
            "max recv level is not of 4 bytes: {}",
            value
        )));
    }
    let mut result = [0u8; 2];
    for i in 0..2 {
        result[i] = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).map_err(|_| {
            H264SDPError::InvalidMaxRecvLevel(format!("invalid hex value: {}", value))
        })?;
    }
    Ok(result)
}

#[derive(WireSchema)]
#[wire(name = "rtp_h264_fmtp")]
#[wire_transient(profile_level_id)]
#[wire_transient(max_recv_level)]
#[wire_transient(packetization_mode)]
#[wire_transient(sprop_deint_buf_req)]
#[wire_transient(sprop_interleaving_depth)]
#[wire_transient(sprop_max_don_diff)]
#[wire_transient(sprop_init_buf_time)]
#[wire_transient(max_mbps)]
#[wire_transient(max_smbps)]
#[wire_transient(max_fs)]
#[wire_transient(max_cpb)]
#[wire_transient(max_dpb)]
#[wire_transient(max_br)]
#[wire_transient(redundant_pic_cap)]
#[wire_transient(deint_buf_cap)]
#[wire_transient(max_rcmd_nalu_size)]
#[wire_transient(sar_understood)]
#[wire_transient(sar_supported)]
#[wire_transient(in_band_parameter_sets)]
#[wire_transient(use_level_src_parameter_sets)]
#[wire_transient(level_asymmetry_allowed)]
#[wire_transient(sprop_parameter_sets)]
#[wire_transient(sprop_level_parameter_sets)]
#[wire_transient(unknown)]
struct RtpH264FmtpSchema;

struct ParsedValue<T>(T);
impl<T> InspectLabel for ParsedValue<T> {}

fn parse_u32_in_u64_str<'a, C: TextCursor<'a>, F>(
    cursor: &mut C,
    field: wire_codec::FieldSpec,
    value: &'a str,
    make_err: F,
) -> Result<u64, H264SDPError>
where
    F: Fn(String) -> H264SDPError,
{
    cursor.try_map_uint_str(field, value, |s| {
        let v = s
            .parse::<u64>()
            .map_err(|_| make_err(format!("invalid value: {s}")))?;
        if v > u32::MAX as u64 {
            return Err(make_err(format!("value out of range: {v}")));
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
    F: Fn(String) -> H264SDPError,
{
    cursor.try_map_uint_str(field, value, |s| {
        let v = s
            .parse::<u16>()
            .map_err(|_| make_err(format!("invalid value: {s}")))?;
        if v > 32767 {
            return Err(make_err(format!("value out of range: {v}")));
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
    F: Fn(String) -> H264SDPError,
{
    cursor.try_map_uint_str(field, value, |s| {
        let v = s
            .parse::<u8>()
            .map_err(|_| make_err(format!("invalid value: {s}")))?;
        Ok((u64::from(v), v != 0))
    })
}

impl TextInspect for RtpH264Fmtp {
    type Error = H264SDPError;
    const SCHEMA: &'static StructSchema = &RtpH264FmtpSchema::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtpH264FmtpSchema::F;
        let mut result = Self::default();
        for item in cursor.remaining_str().split(";") {
            let (key, value) = item
                .trim()
                .split_once("=")
                .ok_or(H264SDPError::InvalidFormat(format!(
                    "no key value pair found: {}",
                    item
                )))?;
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
                            if v != "0" && v != "1" && v != "2" {
                                return Err(H264SDPError::InvalidPacketizationMode(format!(
                                    "invalid packetization mode: {}",
                                    v
                                )));
                            }
                            Ok(v.parse().unwrap())
                        })?);
                }
                "sprop-deint-buf-req" => {
                    let v = parse_u32_in_u64_str(cursor, f.sprop_deint_buf_req, value, |msg| {
                        H264SDPError::InvalidSpropDeintBufReq(format!("sprop-deint-buf-req {msg}"))
                    })?;
                    result.sprop_deint_buf_req = Some(v);
                }
                "sprop-interleaving-depth" => {
                    let value = parse_u16_max_32767_str(
                        cursor,
                        f.sprop_interleaving_depth,
                        value,
                        |msg| {
                            H264SDPError::InvalidSpropInterleavingDepth(format!(
                                "sprop-interleaving-depth {msg}"
                            ))
                        },
                    )?;
                    result.sprop_interleaving_depth = Some(value);
                }
                "sprop-max-don-diff" => {
                    let value =
                        parse_u16_max_32767_str(cursor, f.sprop_max_don_diff, value, |msg| {
                            H264SDPError::InvalidSpropMaxDonDiff(format!(
                                "sprop-max-don-diff {msg}"
                            ))
                        })?;
                    result.sprop_max_don_diff = Some(value);
                }
                "sprop-init-buf-time" => {
                    let value =
                        parse_u32_in_u64_str(cursor, f.sprop_init_buf_time, value, |msg| {
                            H264SDPError::InvalidSpropInitBufTime(format!(
                                "sprop-init-buf-time {msg}"
                            ))
                        })?;
                    result.sprop_init_buf_time = Some(value);
                }
                "max-mbps" => {
                    result.max_mbps = Some(cursor.parse_uint_str(f.max_mbps, value, |_| {
                        H264SDPError::InvalidMaxMbps(format!("invalid max-mbps: {}", value))
                    })?);
                }
                "max-smbps" => {
                    result.max_smbps = Some(cursor.parse_uint_str(f.max_smbps, value, |_| {
                        H264SDPError::InvalidMaxSmbps(format!("invalid max-smbps: {}", value))
                    })?);
                }
                "max-fs" => {
                    result.max_fs = Some(cursor.parse_uint_str(f.max_fs, value, |_| {
                        H264SDPError::InvalidMaxFs(format!("invalid max-fs: {}", value))
                    })?);
                }
                "max-cpb" => {
                    result.max_cpb = Some(cursor.parse_uint_str(f.max_cpb, value, |_| {
                        H264SDPError::InvalidMaxCpb(format!("invalid max-cpb: {}", value))
                    })?);
                }
                "max-dpb" => {
                    result.max_dpb = Some(cursor.parse_uint_str(f.max_dpb, value, |_| {
                        H264SDPError::InvalidMaxDpb(format!("invalid max-dpb: {}", value))
                    })?);
                }
                "max-br" => {
                    result.max_br = Some(cursor.parse_uint_str(f.max_br, value, |_| {
                        H264SDPError::InvalidMaxBr(format!("invalid max-br: {}", value))
                    })?);
                }
                "redundant-pic-cap" => {
                    result.redundant_pic_cap = Some(parse_u8_bool_str(
                        cursor,
                        f.redundant_pic_cap,
                        value,
                        |msg| {
                            H264SDPError::InvalidRedundantPicCap(format!("redundant-pic-cap {msg}"))
                        },
                    )?);
                }
                "deint-buf-cap" => {
                    let value = parse_u32_in_u64_str(cursor, f.deint_buf_cap, value, |msg| {
                        H264SDPError::InvalidDeintBufCap(format!("deint-buf-cap {msg}"))
                    })?;
                    result.deint_buf_cap = Some(value);
                }
                "max-rcmd-nalu-size" => {
                    let value = parse_u32_in_u64_str(cursor, f.max_rcmd_nalu_size, value, |msg| {
                        H264SDPError::InvalidMaxRcmdNaluSize(format!("max-rcmd-nalu-size {msg}"))
                    })?;
                    result.max_rcmd_nalu_size = Some(value);
                }
                "sar-understood" => {
                    result.sar_understood =
                        Some(cursor.parse_uint_str(f.sar_understood, value, |_| {
                            H264SDPError::InvalidSarUnderstood(format!(
                                "invalid sar-understood: {}",
                                value
                            ))
                        })?);
                }
                "sar-supported" => {
                    result.sar_supported =
                        Some(cursor.parse_uint_str(f.sar_supported, value, |_| {
                            H264SDPError::InvalidSarSupported(format!(
                                "invalid sar-supported: {}",
                                value
                            ))
                        })?);
                }
                "in-band-parameter-sets" => {
                    result.in_band_parameter_sets = Some(parse_u8_bool_str(
                        cursor,
                        f.in_band_parameter_sets,
                        value,
                        |msg| {
                            H264SDPError::InvalidInBandParameterSets(format!(
                                "in-band-parameter-sets {msg}"
                            ))
                        },
                    )?);
                }
                "use-level-src-parameter-sets" => {
                    result.use_level_src_parameter_sets = Some(parse_u8_bool_str(
                        cursor,
                        f.use_level_src_parameter_sets,
                        value,
                        |msg| {
                            H264SDPError::InvalidUseLevelSrcParameterSets(format!(
                                "use-level-src-parameter-sets {msg}"
                            ))
                        },
                    )?);
                }
                "level-asymmetry-allowed" => {
                    result.level_asymmetry_allowed = Some(parse_u8_bool_str(
                        cursor,
                        f.level_asymmetry_allowed,
                        value,
                        |msg| {
                            H264SDPError::InvalidLevelAsymmetryAllowed(format!(
                                "level-asymmetry-allowed {msg}"
                            ))
                        },
                    )?);
                }
                "sprop-parameter-sets" => {
                    let parsed_sprop = cursor
                        .try_map_str(f.sprop_parameter_sets, value, |v| {
                            let raw: Vec<_> = v.split(',').map(|s| s.to_owned()).collect();
                            let mut sps_opt = None;
                            let mut pps_opt = None;
                            for item in &raw {
                                let bytes = base64::prelude::BASE64_STANDARD
                                    .decode(item.as_bytes())
                                    .map_err(|err| {
                                        H264SDPError::InvalidSpropParameterSets(format!(
                                            "sprop-parameter-sets value decode as base64 failed: {}, err={}",
                                            item, err
                                        ))
                                    })?;

                                tracing::debug!("sprop-parameter-sets bytes: {:x?}", &bytes);

                                let nalu =
                                    NalUnit::decode_from_slice(&bytes).map_err(|err| {
                                        H264SDPError::InvalidSpropLevelParameterSets(format!(
                                            "sprop-parameter-sets value parse as nalu failed: {}, err={}",
                                            item, err
                                        ))
                                    })?;
                                match nalu.header.nal_unit_type {
                                    NALUType::SPS => {
                                        let sps = Sps::try_from(&nalu).map_err(|err| {
                                            H264SDPError::InvalidSpropParameterSets(format!(
                                                "sprop-parameter-sets value parse as sps failed: {}, err={}",
                                                item, err
                                            ))
                                        })?;
                                        sps_opt = Some(sps);
                                    }
                                    NALUType::PPS => {
                                        let chroma = sps_opt
                                            .as_ref()
                                            .and_then(|sps| sps.get_chroma_format_idc())
                                            .unwrap_or(ChromaFormatIdc::Chroma420);
                                        let pps =
                                            Pps::try_from((chroma, &nalu)).map_err(|err| {
                                                H264SDPError::InvalidSpropParameterSets(format!(
                                                    "sprop-parameter-sets value parse as pps failed: {}, err={}",
                                                    item, err
                                                ))
                                            })?;
                                        pps_opt = Some(pps);
                                    }
                                    t => {
                                        return Err(H264SDPError::InvalidSpropParameterSets(
                                            format!(
                                                "sprop-parameter-sets value is not SPS or PPS: {}, nalu type: {:?}",
                                                item, t
                                            ),
                                        ));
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
                                return Err(H264SDPError::InvalidSpropLevelParameterSets(format!(
                                    "invalid sprop-level-parameter-sets: {}",
                                    v
                                )));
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
                    tracing::warn!("unknown h264 sdp parameter: {}", item);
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
