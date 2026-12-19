use crate::codec::mpeg4_generic::{
    errors::RtpMpeg4Error,
    parameters::{mode::Mode, rfc3640::RtpMpeg4Fmtp},
};
use std::str::FromStr;
use tokio_util::bytes::Bytes;
use wire_codec::{StructSchema, TextCursor, TextInspect};

impl TextInspect for RtpMpeg4Fmtp {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut result = Self::default();
        fn number<
            'a,
            N: FromStr<Err = std::num::ParseIntError> + Copy + Into<u64> + wire_codec::InspectLabel,
        >(
            cursor: &mut impl TextCursor<'a>,
            field: wire_codec::FieldSpec,
            value: &'a str,
        ) -> Result<N, RtpMpeg4Error> {
            cursor.parse_uint_str(field, value, |source| RtpMpeg4Error::InvalidInteger {
                field: field.descriptor().name,
                source,
            })
        }
        crate::codec::fmtp::pairs(cursor, |cursor, pair| {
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
                        Ok::<_, RtpMpeg4Error>(Bytes::from_owner(
                            utils::bytes::hex_to_bytes(v).ok_or(RtpMpeg4Error::InvalidConfig)?,
                        ))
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
                    result.random_access_indication =
                        Some(cursor.try_map_str(f.random_access_indication, value, |v| {
                            v.parse().map_err(RtpMpeg4Error::InvalidRandomAccess)
                        })?);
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
            assert!(matches!(
                error,
                RtpMpeg4Error::InvalidInteger {
                    field: "size_length",
                    ..
                }
            ));
            assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&error).is_some());
            assert!(!format!("{error} {error:?}").contains("PRIVATE_"));
        }
    }
}
