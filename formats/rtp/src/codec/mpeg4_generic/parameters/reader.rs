use std::str::FromStr;

use bytes::Bytes;
use wire_codec::{StructSchema, TextCursor, TextFieldError, TextInspect};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::codec::{
    fmtp_syntax as fmtp,
    mpeg4_generic::{
        errors::RtpMpeg4Error,
        parameters::{mode::Mode, rfc3640::RtpMpeg4Fmtp, stream_type::StreamType},
    },
};

impl TextInspect for RtpMpeg4Fmtp {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::read_parameters(cursor, Self::default())
    }
}

/// Explicit RFC 3640 §3.3.6 declarations used for capability negotiation.
/// Unlike a preconfigured legacy receiver, an offer cannot infer AU widths.
#[derive(Debug)]
pub struct ExplicitAacHbr(pub RtpMpeg4Fmtp);

impl TextInspect for ExplicitAacHbr {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &RtpMpeg4Fmtp::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let params = RtpMpeg4Fmtp::read_parameters(
            cursor,
            RtpMpeg4Fmtp {
                mode: Mode::Generic,
                size_length: None,
                index_length: None,
                index_delta_length: None,
                ..Default::default()
            },
        )?;
        if params.stream_type != Some(StreamType::AudioStream)
            || params.profile_level_id == 0
            || params.config.is_empty()
            || params.mode != Mode::AAChbr
            || params.size_length != params.default_au_size_length()
            || params.index_length != params.default_au_index_size_length()
            || params.index_delta_length != params.default_au_index_size_length()
        {
            return Err(RtpMpeg4Error::IncompatibleFmtp {
                mode: params.mode,
                reason: "expected explicit AAC-hbr stream, profile, config and AU header lengths",
            });
        }
        Ok(Self(params))
    }
}

impl RtpMpeg4Fmtp {
    fn read_parameters<'a, C: TextCursor<'a>>(
        cursor: &mut C,
        mut result: Self,
    ) -> Result<Self, RtpMpeg4Error> {
        let f = &Self::F;
        let root = cursor.root_str();
        #[track_caller]
        fn number<
            'a,
            N: FromStr<Err = std::num::ParseIntError> + Copy + Into<u64> + wire_codec::InspectLabel,
        >(
            cursor: &mut impl TextCursor<'a>,
            field: wire_codec::FieldSpec,
            value: &'a str,
        ) -> Result<N, RtpMpeg4Error> {
            let root = cursor.root_str();
            cursor
                .try_map_uint_str(field, value, |s| {
                    let raw: N = fmtp::decimal(field, root, s)
                        .ctx(RtpMpeg4Error::InvalidInteger, |e| {
                            frame!("rtp.mpeg4_fmtp").with_reason(e.diagnostic())
                        })?;
                    Ok((raw.into(), raw))
                })
                .here()
        }
        let mut seen = std::collections::HashSet::new();
        fmtp::pairs(cursor, |cursor, pair| {
            if !pair.has_equals {
                return Err(RtpMpeg4Error::InvalidFmtp);
            }
            let value = pair.value;
            let key = pair.key.to_ascii_lowercase();
            if !seen.insert(key.clone()) {
                return Err(RtpMpeg4Error::IncompatibleFmtp {
                    mode: result.mode,
                    reason: "duplicate parameter",
                });
            }
            match key.as_str() {
                "streamtype" => {
                    result.stream_type = Some(cursor.try_map_checked_uint_str(
                        f.stream_type,
                        value,
                        |s| {
                            fmtp::decimal::<u8>(f.stream_type, root, s)
                                .ctx(RtpMpeg4Error::InvalidInteger, |e| {
                                    frame!("rtp.mpeg4_fmtp").with_reason(e.diagnostic())
                                })
                        },
                        |raw| {
                            let ty = StreamType::try_from(raw)?;
                            if ty == StreamType::Forbidden {
                                return Err(RtpMpeg4Error::InvalidStreamType(raw));
                            }
                            Ok(ty)
                        },
                    )?);
                }
                "profile-level-id" => {
                    result.profile_level_id = number(cursor, f.profile_level_id, value)?;
                }
                "config" => {
                    result.config = cursor.try_map_str(f.config, value, |v| {
                        let mut bytes = vec![0; v.len() / 2];
                        fmtp::hex(f.config, root, v, &mut bytes).ctx(
                            RtpMpeg4Error::InvalidConfig,
                            |e| {
                                frame!("rtp.mpeg4_config", encoded_bytes = v.len())
                                    .with_reason(e.diagnostic())
                            },
                        )?;
                        Ok::<_, RtpMpeg4Error>(Bytes::from(bytes))
                    })?;
                }
                "mode" => {
                    result.mode = cursor.try_map_str(f.mode, value, |v| v.parse())?;
                }
                "objecttype" => {
                    result.object_type = Some(number(cursor, f.object_type, value)?);
                }
                "constantsize" => {
                    result.constant_size = Some(number(cursor, f.constant_size, value)?);
                }
                "constantduration" => {
                    result.constant_duration = Some(number(cursor, f.constant_duration, value)?);
                }
                "maxdisplacement" => {
                    result.max_displacement = Some(number(cursor, f.max_displacement, value)?);
                }
                "de-interleavebuffersize" => {
                    result.de_interleave_buffer_size =
                        Some(number(cursor, f.de_interleave_buffer_size, value)?);
                }
                "sizelength" => {
                    result.size_length = Some(number(cursor, f.size_length, value)?);
                }
                "indexlength" => {
                    result.index_length = Some(number(cursor, f.index_length, value)?);
                }
                "indexdeltalength" => {
                    result.index_delta_length = Some(number(cursor, f.index_delta_length, value)?);
                }
                "ctsdeltalength" => {
                    result.cts_delta_length = Some(number(cursor, f.cts_delta_length, value)?);
                }
                "dtsdeltalength" => {
                    result.dts_delta_length = Some(number(cursor, f.dts_delta_length, value)?);
                }
                "randomaccessindication" => {
                    result.random_access_indication = Some(cursor.try_map_uint_str(
                        f.random_access_indication,
                        value,
                        |v| {
                            match v {
                                "0" => Ok((0, false)),
                                "1" => Ok((1, true)),
                                _ => Err(TextFieldError::invalid(
                                    f.random_access_indication,
                                    root,
                                    v,
                                ))
                                .ctx(RtpMpeg4Error::InvalidRandomAccess, |e| {
                                    frame!("rtp.mpeg4_fmtp").with_reason(e.diagnostic())
                                }),
                            }
                        },
                    )?);
                }
                "streamstateindication" => {
                    result.stream_state_indication =
                        Some(number(cursor, f.stream_state_indication, value)?);
                }
                "auxiliarydatasizelength" => {
                    result.auxiliary_data_size_length =
                        Some(number(cursor, f.auxiliary_data_size_length, value)?);
                }
                _ => pair.unknown(cursor),
            }
            Ok(())
        })?;
        result.validate()?;
        if result.mode == Mode::Generic {
            return Err(RtpMpeg4Error::UnsupportedGenericMode);
        }
        Ok(result)
    }
}

impl FromStr for RtpMpeg4Fmtp {
    type Err = RtpMpeg4Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, NodeStatus};

    #[test]
    fn mpeg4_codes_use_systems_assignments_and_literal_mode_tokens() {
        use media_standards::{Mpeg4ObjectTypeIndication, Mpeg4StreamType};
        use wire_codec::{InspectValues, ValueDomain, ValueKey};

        let text = "streamType=5;objectType=64;profile-level-id=41;mode=AAC-hbr;config=1190";
        let report = RtpMpeg4Fmtp::inspect_text(text);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.stream_type, Some(StreamType::AudioStream));
        assert_eq!(parsed.object_type, Some(64));
        let field = |name| report.tree.find_by_path(name).unwrap();
        for (name, table, label) in [
            ("stream_type", Mpeg4StreamType::TABLE, "AudioStream"),
            (
                "object_type",
                Mpeg4ObjectTypeIndication::TABLE,
                "Mpeg4Audio",
            ),
        ] {
            assert_eq!(field(name).desc.semantics.values, Some(table));
            assert_eq!(field(name).value_info().unwrap().label, label);
        }
        assert_eq!(
            field("mode").value_info().unwrap().key,
            ValueKey::Text("AAC-hbr")
        );
        assert_eq!(
            field("profile_level_id").desc.semantics.domain,
            Some(ValueDomain::Contextual)
        );
        assert_eq!(
            field("config").desc.semantics.domain,
            Some(ValueDomain::Contextual)
        );

        // A case-insensitive parse does not change the original token.
        let report = RtpMpeg4Fmtp::inspect_text("mode=aac-hbr");
        assert_eq!(report.parsed.unwrap().mode, Mode::AAChbr);
        assert!(
            report
                .tree
                .find_by_path("mode")
                .unwrap()
                .value_info()
                .is_none()
        );
    }

    #[test]
    fn stream_type_assignments_round_trip_without_changing_aac_admission() {
        use wire_codec::{
            SyntaxValue,
            ValueStatus::{Assigned, Private, Reserved},
        };

        for (code, ty, label, status) in [
            (9, StreamType::MPEGJStream, "MPEGJStream", Assigned),
            (
                10,
                StreamType::InteractionStream,
                "InteractionStream",
                Assigned,
            ),
            (11, StreamType::IPMPToolStream, "IPMPToolStream", Assigned),
            (12, StreamType::FontDataStream, "FontDataStream", Assigned),
            (13, StreamType::StreamingText, "StreamingText", Assigned),
            (14, StreamType::ISOReserved(14), "Reserved", Reserved),
            (31, StreamType::ISOReserved(31), "Reserved", Reserved),
            (32, StreamType::Private(32), "Private", Private),
        ] {
            assert_eq!(StreamType::try_from(code).unwrap(), ty);
            assert_eq!(u8::from(ty), code);
            let text = format!(
                "streamType={code};profile-level-id=41;config=1190;mode=AAC-hbr;sizeLength=13;indexLength=3;indexDeltaLength=3"
            );
            let params = text.parse::<RtpMpeg4Fmtp>().unwrap();
            assert_eq!(params.stream_type, Some(ty));
            assert_eq!(params.to_string(), text);
            assert!(ExplicitAacHbr::parse_text(&text).is_err());

            let report = RtpMpeg4Fmtp::inspect_text(&text);
            assert_eq!(report.parsed.unwrap(), params);
            let node = report.tree.find_by_path("stream_type").unwrap();
            assert_eq!(&text[node.span.byte_range()], code.to_string());
            assert_eq!(node.value, SyntaxValue::UInt(u64::from(code)));
            let info = node.value_info().unwrap();
            assert_eq!((info.label, info.status), (label, status));
        }
        for raw in 0..=u8::MAX {
            let converted = StreamType::try_from(raw);
            if raw <= 63 {
                assert_eq!(converted.map(u8::from).unwrap(), raw);
            } else {
                assert!(matches!(converted, Err(RtpMpeg4Error::InvalidStreamType(n)) if n == raw));
            }
        }
        for raw in [0, 64, 255] {
            let text = format!("streamType={raw};mode=AAC-hbr");
            assert!(
                matches!(text.parse::<RtpMpeg4Fmtp>(), Err(RtpMpeg4Error::InvalidStreamType(n)) if n == raw)
            );
            assert!(
                matches!(RtpMpeg4Fmtp::inspect_text(&text).parsed, Err(RtpMpeg4Error::InvalidStreamType(n)) if n == raw)
            );
        }
    }

    #[test]
    fn explicit_aac_hbr_preserves_stream_type_and_requires_all_au_fields() {
        let valid = "streamType=5;profile-level-id=41;config=1190;mode=AAC-hbr;sizeLength=13;indexLength=3;indexDeltaLength=3";
        let inspected = ExplicitAacHbr::inspect_text(valid);
        let params = inspected.parsed.unwrap().0;
        assert_eq!(params.stream_type, Some(StreamType::AudioStream));
        assert_eq!(params, ExplicitAacHbr::parse_text(valid).unwrap().0);
        assert_eq!(
            ExplicitAacHbr::parse_text(&params.to_string()).unwrap().0,
            params
        );
        let field = inspected.tree.find_by_path("stream_type").unwrap();
        assert_eq!(&valid[field.span.byte_range()], "5");
        assert_eq!(
            inspected.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
        for invalid in [
            valid.replace("streamType=5;", ""),
            valid.replace("streamType=5", "streamType=4"),
            valid.replace("profile-level-id=41;", ""),
            valid.replace("mode=AAC-hbr;", ""),
            valid.replace("sizeLength=13;", ""),
            valid.replace("indexLength=3;", ""),
            valid.replace("indexDeltaLength=3", "indexDeltaLength=2"),
            format!("{valid};CONFIG=1210"),
        ] {
            assert!(ExplicitAacHbr::parse_text(&invalid).is_err(), "{invalid}");
            assert!(ExplicitAacHbr::inspect_text(&invalid).parsed.is_err());
        }
        let invalid = valid.replace("streamType=5", "streamType=0");
        let report = ExplicitAacHbr::inspect_text(&invalid);
        assert!(matches!(
            report.parsed,
            Err(RtpMpeg4Error::InvalidStreamType(0))
        ));
        let rejected = report.tree.find_by_path("stream_type").unwrap();
        assert_eq!(rejected.status, NodeStatus::Invalid);
        assert_eq!(rejected.value, wire_codec::SyntaxValue::UInt(0));
        assert_eq!(report.tree.diagnostics[0].node_id, rejected.id);
    }

    #[test]
    fn interleaved_aac_must_signal_its_access_unit_duration() {
        let base = "mode=AAC-hbr;config=1194;maxDisplacement=5";
        for suffix in ["", ";constantDuration=0", ";constantDuration=4294967296"] {
            let text = format!("{base}{suffix}");
            assert!(matches!(
                RtpMpeg4Fmtp::parse_text(&text),
                Err(RtpMpeg4Error::IncompatibleFmtp { .. })
            ));
            assert!(RtpMpeg4Fmtp::inspect_text(&text).parsed.is_err());
        }
        let text = format!("{base};constantDuration=960");
        let report = RtpMpeg4Fmtp::inspect_text(&text);
        assert_eq!(report.parsed.unwrap().constant_duration, Some(960));
        let node = report.tree.find_by_path("constant_duration").unwrap();
        assert_eq!(&text[node.span.byte_range()], "960");
    }

    #[test]
    fn damaged_hex_config_keeps_the_original_pair_and_integer_error() {
        use yams_diagnostics::{DiagnosticReport, find_source};
        let prefix = "\u{2603}\u{2606}=12zz;mode=AAC-hbr;config=";
        let input = format!("{prefix}12zz");
        let inspected = RtpMpeg4Fmtp::inspect_text(&input);
        let node = inspected.tree.find_by_path("config").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), prefix.len()..input.len());
        for error in [
            inspected.parsed.unwrap_err(),
            RtpMpeg4Fmtp::parse_text(&input).unwrap_err(),
        ] {
            assert!(matches!(error, RtpMpeg4Error::InvalidConfig(_)));
            let source = find_source::<TextFieldError>(&error).unwrap();
            assert_eq!(
                (source.byte_offset, source.bytes),
                (Some(prefix.len() + 2), 2)
            );
            assert!(find_source::<std::num::ParseIntError>(&error).is_some());
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "wire.invalid_integer");
            assert!(!format!("{report} {error} {error:?}").contains("12zz"));
        }
        for bad in ["", "1", "12+3", "12\u{2603}", "PRIVATE_TOKEN"] {
            assert!(matches!(
                RtpMpeg4Fmtp::parse_text(&format!("{prefix}{bad}")),
                Err(RtpMpeg4Error::InvalidConfig(_))
            ));
        }
    }

    #[test]
    fn rfc3640_random_access_indication_uses_decimal_flags() {
        for (raw, enabled) in [("0", false), ("1", true)] {
            let text = format!("mode=AAC-hbr;config=1210;randomAccessIndication={raw}");
            let inspected = RtpMpeg4Fmtp::inspect_text(&text);
            assert_eq!(
                inspected
                    .tree
                    .find_by_path("random_access_indication")
                    .unwrap()
                    .value,
                wire_codec::SyntaxValue::UInt(u64::from(enabled))
            );
            let parsed = inspected.parsed.unwrap();
            assert_eq!(parsed.random_access_indication, Some(enabled));
            assert!(
                parsed
                    .to_string()
                    .contains(&format!("randomAccessIndication={raw}"))
            );
            assert_eq!(
                parsed
                    .to_string()
                    .parse::<RtpMpeg4Fmtp>()
                    .unwrap()
                    .random_access_indication,
                Some(enabled)
            );
        }
        for value in ["true", "false", "2", "PRIVATE_VALUE"] {
            let text = format!("randomAccessIndication={value}");
            let error = RtpMpeg4Fmtp::parse_text(&text).unwrap_err();
            assert!(matches!(error, RtpMpeg4Error::InvalidRandomAccess(_)));
            assert_eq!(
                yams_diagnostics::find_source::<TextFieldError>(&error)
                    .unwrap()
                    .byte_offset,
                Some("randomAccessIndication=".len())
            );
        }
    }

    #[test]
    fn invalid_numeric_parameter_preserves_the_field_and_source_without_the_value() {
        let text = "mode=AAC-hbr;sizeLength=PRIVATE_FIELD";
        let report = RtpMpeg4Fmtp::inspect_text(text);
        assert_eq!(
            report.tree.find_by_path("size_length").unwrap().status,
            NodeStatus::Invalid
        );
        for error in [
            report.parsed.unwrap_err(),
            RtpMpeg4Fmtp::parse_text(text).unwrap_err(),
        ] {
            assert!(matches!(error, RtpMpeg4Error::InvalidInteger(_)));
            let cause = yams_diagnostics::find_source::<TextFieldError>(&error).unwrap();
            assert_eq!(cause.field, "size_length");
            assert_eq!(cause.byte_offset, text.find("PRIVATE_FIELD"));
            assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&error).is_some());
            assert!(!format!("{error} {error:?}").contains("PRIVATE_"));
        }
    }
}
