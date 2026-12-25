use std::str::FromStr;

use tokio_util::bytes::Bytes;
use wire_codec::{StructSchema, TextCursor, TextFieldError, TextInspect};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::codec::{
    fmtp,
    mpeg4_generic::{
        errors::RtpMpeg4Error,
        parameters::{mode::Mode, rfc3640::RtpMpeg4Fmtp},
    },
};

impl TextInspect for RtpMpeg4Fmtp {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut result = Self::default();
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
        fmtp::pairs(cursor, |cursor, pair| {
            if !pair.has_equals {
                return Err(RtpMpeg4Error::InvalidFmtp);
            }
            let value = pair.value;
            match pair.key.to_ascii_lowercase().as_str() {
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
    use wire_codec::NodeStatus;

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
