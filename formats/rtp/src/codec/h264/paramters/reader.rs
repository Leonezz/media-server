use std::str::FromStr;

use base64::Engine;
use bytes::Bytes;
use codec_h264::{
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use itertools::Itertools;
use wire_codec::{
    DelimitedFields, FieldSpec, InspectLabel, StructSchema, TextCursor, TextInspect, WireDecode,
    WireInspect,
};
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame, reason};

use super::{
    errors::{FmtpRangeError, H264SDPError},
    packetization_mode::PacketizationMode,
    rfc6184::{RtpH264Fmtp, SpropParameterSets},
};
use crate::codec::fmtp;

struct ParsedValue<T>(T);
impl<T> InspectLabel for ParsedValue<T> {}

type Wrap = fn(ContextError) -> H264SDPError;

#[track_caller]
fn hex<const N: usize>(
    root: &str,
    field: FieldSpec,
    value: &str,
    wrap: Wrap,
) -> Result<[u8; N], H264SDPError> {
    let mut bytes = [0; N];
    fmtp::hex(field, root, value, &mut bytes).ctx(wrap, |e| {
        frame!(
            "h264.fmtp_hex",
            expected_bytes = N * 2,
            encoded_bytes = value.len()
        )
        .with_reason(e.diagnostic())
    })?;
    Ok(bytes)
}

#[track_caller]
fn number<'a, N>(
    cursor: &mut impl TextCursor<'a>,
    field: FieldSpec,
    token: &'a str,
    max: u64,
    wrap: Wrap,
) -> Result<N, H264SDPError>
where
    N: FromStr<Err = std::num::ParseIntError> + Copy + Into<u64> + InspectLabel,
{
    let root = cursor.root_str();
    cursor
        .try_map_checked_uint_str(
            field,
            token,
            |s| {
                fmtp::decimal::<N>(field, root, s)
                    .ctx(wrap, |e| frame!("h264.fmtp").with_reason(e.diagnostic()))
            },
            |raw| {
                let value = raw.into();
                if value > max {
                    return Err(FmtpRangeError { value, max }).ctx(wrap, |_| {
                        let mut r = reason!(
                            "h264.fmtp_range",
                            field = field.descriptor().name,
                            value,
                            max
                        );
                        if let Some(range) =
                            wire_codec::subslice_byte_range(root.as_bytes(), token.as_bytes())
                        {
                            r = r
                                .field("byte_offset", range.start)
                                .field("bytes", range.len());
                        }
                        frame!("h264.fmtp").with_reason(r)
                    });
                }
                Ok(raw)
            },
        )
        .here()
}

fn parameter_sets<'a, C: TextCursor<'a>>(
    c: &mut C,
) -> Result<Box<SpropParameterSets>, H264SDPError> {
    let f = &RtpH264Fmtp::F;
    let root = c.root_str();
    let mut entries = DelimitedFields::new(c.remaining_str(), ',', f.set_separator);
    let mut sets = Box::<SpropParameterSets>::default();
    while let Some(item) = entries.next(c) {
        let index = sets.raw.len();
        let decoded = c.try_map_str_indexed(f.parameter_set, index as u32, item, |item| {
            let bytes = base64::prelude::BASE64_STANDARD
                .decode(item)
                .map(Bytes::from)
                .ctx(H264SDPError::DecodeBase64, |_| {
                    let mut frame = frame!("h264.decode_sprop", index, encoded_bytes = item.len());
                    if let Some(range) =
                        wire_codec::subslice_byte_range(root.as_bytes(), item.as_bytes())
                    {
                        frame = frame.field("byte_offset", range.start);
                    }
                    frame.with_reason(reason!("h264.invalid_base64"))
                })?;
            let nalu = NalUnit::decode_exact(bytes.clone()).ctx(H264SDPError::DecodeNalu, |e| {
                frame!("h264.decode_nalu", index, bytes = bytes.len())
                    .with_reason(e.diagnostic_or("h264.invalid_nalu"))
            })?;
            match nalu.header.nal_unit_type {
                NALUType::SPS => {
                    sets.sps
                        .push(Sps::try_from(&nalu).ctx(H264SDPError::DecodeSps, |e| {
                            frame!("h264.decode_sps", index)
                                .with_reason(e.diagnostic_or("h264.invalid_sps"))
                        })?);
                }
                NALUType::PPS => {
                    let id = codec_h264::slice::pps_sps_id(&nalu.body)
                        .ctx(H264SDPError::DecodePps, |e| {
                            frame!("h264.decode_pps", index).with_reason(e.diagnostic())
                        })?;
                    let chroma = sets
                        .sps
                        .iter()
                        .rev()
                        .find(|s| s.seq_parameter_set_id == id)
                        .and_then(Sps::get_chroma_format_idc)
                        .unwrap_or(ChromaFormatIdc::Chroma420);
                    sets.pps.push(Pps::try_from((chroma, &nalu)).ctx(
                        H264SDPError::DecodePps,
                        |e| {
                            frame!("h264.decode_pps", index)
                                .with_reason(e.diagnostic_or("h264.invalid_pps"))
                        },
                    )?);
                }
                kind => {
                    return Err(H264SDPError::UnexpectedParameterSet {
                        index,
                        kind: kind.into(),
                    });
                }
            }
            Ok(bytes)
        })?;
        if C::TRACING {
            let tree = NalUnit::inspect_bytes(decoded.clone()).tree;
            c.attach_decoded_to_last("base64_h264_nalu", decoded, tree);
        }
        sets.raw.push(item.to_owned());
    }
    Ok(sets)
}

impl TextInspect for RtpH264Fmtp {
    type Error = H264SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut result = Self::default();
        let root = cursor.root_str();
        fmtp::pairs(cursor, |cursor, pair| {
            if !pair.has_equals {
                return Err(H264SDPError::InvalidFormat);
            }
            let value = pair.value;
            // Keep the typed destination, inspection field and error variant together.
            macro_rules! read {
                ($field:ident, $variant:ident, flag) => {
                    result.$field =
                        Some(number::<u8>(cursor, f.$field, value, 1, H264SDPError::$variant)? != 0)
                };
                ($field:ident, $variant:ident, $max:expr) => {
                    result.$field = Some(number(
                        cursor,
                        f.$field,
                        value,
                        $max,
                        H264SDPError::$variant,
                    )?)
                };
                ($field:ident, $variant:ident) => {
                    read!($field, $variant, u64::MAX)
                };
            }
            match pair.key {
                "profile-level-id" => {
                    result.profile_level_id = Some(
                        cursor
                            .try_map_str(f.profile_level_id, value, |v| {
                                hex::<3>(
                                    root,
                                    f.profile_level_id,
                                    v,
                                    H264SDPError::InvalidProfileLevelId,
                                )
                            })?
                            .into(),
                    );
                }
                "max-recv-level" => {
                    result.max_recv_level =
                        Some(cursor.try_map_str(f.max_recv_level, value, |v| {
                            hex::<2>(root, f.max_recv_level, v, H264SDPError::InvalidMaxRecvLevel)
                        })?);
                }
                "packetization-mode" => {
                    result.packetization_mode =
                        Some(cursor.try_map_str(f.packetization_mode, value, |v| {
                            v.parse::<PacketizationMode>().ctx(
                                H264SDPError::InvalidPacketizationMode,
                                |e| {
                                    let mut frame = frame!(
                                        "h264.fmtp",
                                        field = "packetization_mode",
                                        bytes = v.len()
                                    );
                                    if let Some(range) = wire_codec::subslice_byte_range(
                                        root.as_bytes(),
                                        v.as_bytes(),
                                    ) {
                                        frame = frame.field("byte_offset", range.start);
                                    }
                                    frame.with_reason(e.diagnostic())
                                },
                            )
                        })?);
                }
                "sprop-deint-buf-req" => read!(
                    sprop_deint_buf_req,
                    InvalidSpropDeintBufReq,
                    u64::from(u32::MAX)
                ),
                "sprop-interleaving-depth" => read!(
                    sprop_interleaving_depth,
                    InvalidSpropInterleavingDepth,
                    32767
                ),
                "sprop-max-don-diff" => read!(sprop_max_don_diff, InvalidSpropMaxDonDiff, 32767),
                "sprop-init-buf-time" => read!(
                    sprop_init_buf_time,
                    InvalidSpropInitBufTime,
                    u64::from(u32::MAX)
                ),
                "max-mbps" => read!(max_mbps, InvalidMaxMbps),
                "max-smbps" => read!(max_smbps, InvalidMaxSmbps),
                "max-fs" => read!(max_fs, InvalidMaxFs),
                "max-cpb" => read!(max_cpb, InvalidMaxCpb),
                "max-dpb" => read!(max_dpb, InvalidMaxDpb),
                "max-br" => read!(max_br, InvalidMaxBr),
                "redundant-pic-cap" => read!(redundant_pic_cap, InvalidRedundantPicCap, flag),
                "deint-buf-cap" => read!(deint_buf_cap, InvalidDeintBufCap, u64::from(u32::MAX)),
                "max-rcmd-nalu-size" => read!(
                    max_rcmd_nalu_size,
                    InvalidMaxRcmdNaluSize,
                    u64::from(u32::MAX)
                ),
                "sar-understood" => read!(sar_understood, InvalidSarUnderstood),
                "sar-supported" => read!(sar_supported, InvalidSarSupported),
                "in-band-parameter-sets" => {
                    read!(in_band_parameter_sets, InvalidInBandParameterSets, flag)
                }
                "use-level-src-parameter-sets" => read!(
                    use_level_src_parameter_sets,
                    InvalidUseLevelSrcParameterSets,
                    flag
                ),
                "level-asymmetry-allowed" => {
                    read!(level_asymmetry_allowed, InvalidLevelAsymmetryAllowed, flag)
                }
                "sprop-parameter-sets" => {
                    result.sprop_parameter_sets =
                        Some(cursor.scope_str(f.sprop_parameter_sets, value, parameter_sets)?);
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
                                let plid = hex::<3>(
                                    root,
                                    f.sprop_level_parameter_sets,
                                    plid,
                                    H264SDPError::InvalidProfileLevelId,
                                )?;
                                let psls = psls.split(',').map(|s| s.to_owned()).collect();
                                parsed_entries.push((plid, psls));
                            }
                            Ok::<_, H264SDPError>(ParsedValue(parsed_entries))
                        })?
                        .0;
                    result.sprop_level_parameter_sets.extend(entries);
                }
                _ => {
                    let _ =
                        cursor.record_str_indexed(f.unknown, result.unknown.len() as u32, value);
                    result.unknown.push(pair.raw.to_owned());
                }
            }
            Ok(())
        })?;

        Ok(result)
    }
}

impl FromStr for RtpH264Fmtp {
    type Err = H264SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}
