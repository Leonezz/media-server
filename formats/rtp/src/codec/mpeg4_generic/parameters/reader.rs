use crate::codec::mpeg4_generic::{
    errors::RtpMpeg4Error,
    parameters::{mode::Mode, rfc3640::RtpMpeg4Fmtp},
};
use std::{fmt::Display, str::FromStr};
use tokio_util::bytes::Bytes;
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

#[derive(WireSchema)]
#[wire(name = "rtp_mpeg4_fmtp")]
#[wire_transient(profile_level_id)]
#[wire_transient(config, hex)]
#[wire_transient(mode)]
#[wire_transient(object_type)]
#[wire_transient(constant_size)]
#[wire_transient(constant_duration)]
#[wire_transient(max_displacement)]
#[wire_transient(de_interleave_buffer_size)]
#[wire_transient(size_length)]
#[wire_transient(index_length)]
#[wire_transient(index_delta_length)]
#[wire_transient(cts_delta_length)]
#[wire_transient(dts_delta_length)]
#[wire_transient(random_access_indication)]
#[wire_transient(stream_state_indication)]
#[wire_transient(auxiliary_data_size_length)]
struct RtpMpeg4FmtpSchema;

impl TextInspect for RtpMpeg4Fmtp {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &RtpMpeg4FmtpSchema::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtpMpeg4FmtpSchema::F;
        let mut result = Self::default();
        fn parse_from_str<E: Display, T: FromStr<Err = E>>(
            key: &str,
            value: &str,
        ) -> Result<T, RtpMpeg4Error> {
            value.parse().map_err(|err| {
                RtpMpeg4Error::ParseFromFmtpFailed(format!(
                    "parse {} from {} failed: {}",
                    key, value, err
                ))
            })
        }
        let s = cursor.remaining_str();
        for key_value in s.split(';') {
            let (key, value) = key_value
                .trim()
                .split_once('=')
                .ok_or_else(|| RtpMpeg4Error::ParseFromFmtpFailed(s.to_owned()))?;
            match key.to_lowercase().as_str() {
                "profile-level-id" => {
                    result.profile_level_id =
                        cursor
                            .try_map_str(f.profile_level_id, value, |v| parse_from_str(key, v))?;
                }
                "config" => {
                    result.config = cursor.try_map_str(f.config, value, |v| {
                        Ok::<_, RtpMpeg4Error>(Bytes::from_owner(
                            utils::bytes::hex_to_bytes(v).ok_or(
                                RtpMpeg4Error::ParseFromFmtpFailed(format!(
                                    "parse fmtp.config from hex string failed: {}",
                                    v
                                )),
                            )?,
                        ))
                    })?;
                }
                "mode" => {
                    result.mode = cursor.try_map_str(f.mode, value, |v| v.parse())?;
                }
                "objecttype" => {
                    result.object_type =
                        Some(cursor.try_map_str(f.object_type, value, |v| parse_from_str(key, v))?);
                }
                "constantsize" => {
                    result.constant_size = Some(cursor.try_map_str(
                        f.constant_size,
                        value,
                        |v| parse_from_str(key, v),
                    )?);
                }
                "constantduration" => {
                    result.constant_duration = Some(cursor.try_map_str(
                        f.constant_duration,
                        value,
                        |v| parse_from_str(key, v),
                    )?);
                }
                "maxdisplacement" => {
                    result.max_displacement = Some(cursor.try_map_str(
                        f.max_displacement,
                        value,
                        |v| parse_from_str(key, v),
                    )?);
                }
                "de-interleavebuffersize" => {
                    result.de_interleave_buffer_size =
                        Some(cursor.try_map_str(f.de_interleave_buffer_size, value, |v| {
                            parse_from_str(key, v)
                        })?);
                }
                "sizelength" => {
                    result.size_length =
                        Some(cursor.try_map_str(f.size_length, value, |v| parse_from_str(key, v))?);
                }
                "indexlength" => {
                    result.index_length = Some(
                        cursor.try_map_str(f.index_length, value, |v| parse_from_str(key, v))?,
                    );
                }
                "indexdeltalength" => {
                    result.index_delta_length =
                        Some(cursor.try_map_str(f.index_delta_length, value, |v| {
                            parse_from_str(key, v)
                        })?);
                }
                "ctsdeltalength" => {
                    result.cts_delta_length = Some(cursor.try_map_str(
                        f.cts_delta_length,
                        value,
                        |v| parse_from_str(key, v),
                    )?);
                }
                "dtsdeltalength" => {
                    result.dts_delta_length = Some(cursor.try_map_str(
                        f.dts_delta_length,
                        value,
                        |v| parse_from_str(key, v),
                    )?);
                }
                "randomaccessindication" => {
                    result.random_access_indication =
                        Some(cursor.try_map_str(f.random_access_indication, value, |v| {
                            parse_from_str(key, v)
                        })?);
                }
                "streamstateindication" => {
                    result.stream_state_indication =
                        Some(cursor.try_map_str(f.stream_state_indication, value, |v| {
                            parse_from_str(key, v)
                        })?);
                }
                "auxiliarydatasizelength" => {
                    result.auxiliary_data_size_length = Some(cursor.try_map_str(
                        f.auxiliary_data_size_length,
                        value,
                        |v| parse_from_str(key, v),
                    )?);
                }
                _ => {}
            }
        }
        result.validate()?;
        if result.mode == Mode::Generic {
            return Err(RtpMpeg4Error::InvalidMode(
                "generic mode is not supported".to_owned(),
            ));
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
