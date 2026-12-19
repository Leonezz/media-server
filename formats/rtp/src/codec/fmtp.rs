//! Shared syntax of semicolon-separated SDP media type parameters.
use std::{
    error::Error,
    num::{NonZeroU32, ParseIntError},
    str::FromStr,
};

use wire_codec::{
    DelimitedFields, FieldSpec, InspectLabel, TextCursor, TextFieldError, WireSchema,
};
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame};

use crate::errors::{RtpError, RtpResult};

/// Expand media-local SDP format parameters through the same readers used
/// for negotiation. Unknown encodings stay opaque. A codec error annotates
/// the original field without changing the enclosing SDP parse result.
#[derive(Debug, Default, Clone, Copy)]
pub struct RtpFmtpSdpInspector;

impl sdp_formats::attributes::extension::SdpExtensionInspector for RtpFmtpSdpInspector {
    fn inspect_fmtp_params<'a>(
        &self,
        _fmt: u8,
        encoding_name: Option<&str>,
        params: &'a str,
        c: &mut wire_codec::InspectTextReader<'a>,
    ) -> bool {
        use super::{
            av1::RtpAv1Fmtp, h264::paramters::rfc6184::RtpH264Fmtp, hevc::RtpHevcFmtp,
            mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp, opus::RtpOpusFmtp, vp8::RtpVp8Fmtp,
            vp9::RtpVp9Fmtp,
        };
        use crate::payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec};

        fn expand<'a, T: wire_codec::TextInspect>(
            c: &mut wire_codec::InspectTextReader<'a>,
            params: &'a str,
        ) {
            // scope_str retains failed nodes and diagnostics on the cursor.
            let _ = c.scope_str(T::SCHEMA.root, params, T::decode_text);
        }
        let Some(Ok(codec)) = encoding_name.map(str::parse::<RtpCodec>) else {
            return false;
        };
        match codec {
            RtpCodec::Video(RtpVideoCodec::H264) => expand::<RtpH264Fmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::H265) => expand::<RtpHevcFmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::Vp8) => expand::<RtpVp8Fmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::Vp9) => expand::<RtpVp9Fmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::Av1) => expand::<RtpAv1Fmtp>(c, params),
            RtpCodec::Audio(RtpAudioCodec::Mpeg4Generic) => expand::<RtpMpeg4Fmtp>(c, params),
            RtpCodec::Audio(RtpAudioCodec::Opus) => expand::<RtpOpusFmtp>(c, params),
        }
        true
    }
}

#[derive(WireSchema)]
#[wire(name = "fmtp_syntax")]
#[wire_transient(name)]
#[wire_transient(equals)]
#[wire_transient(separator)]
#[wire_transient(padding)]
#[wire_transient(unknown)]
struct Syntax;

pub(super) struct Pair<'a> {
    pub raw: &'a str,
    pub key: &'a str,
    pub value: &'a str,
    pub has_equals: bool,
    index: u32,
}

impl<'a> Pair<'a> {
    pub fn unknown(&self, c: &mut impl TextCursor<'a>) {
        if !self.value.is_empty() {
            c.record_str_indexed(Syntax::F.unknown, self.index, self.value);
        }
    }
}

fn padding<'a>(c: &mut impl TextCursor<'a>, text: &'a str, index: &mut u32) {
    if !text.is_empty() {
        c.record_str_indexed(Syntax::F.padding, *index, text);
        *index = index.saturating_add(1);
    }
}

/// Give codecs borrowed slices in the original coordinate space. Each codec
/// decides whether an empty entry, a bare key or an extension is acceptable.
pub(super) fn pairs<'a, C: TextCursor<'a>, E>(
    c: &mut C,
    mut parse: impl FnMut(&mut C, Pair<'a>) -> Result<(), E>,
) -> Result<(), E> {
    let f = &Syntax::F;
    let mut fields = DelimitedFields::new(c.remaining_str(), ';', f.separator);
    let mut index = 0u32;
    let mut spaces = 0u32;
    while let Some(raw) = fields.next(c) {
        let (left, right) = raw.split_at(raw.find('=').unwrap_or(raw.len()));
        let name = left.trim_start();
        padding(c, &left[..left.len() - name.len()], &mut spaces);
        let key = name.trim_end();
        if !key.is_empty() {
            c.record_str_indexed(f.name, index, key);
        }
        padding(c, &name[key.len()..], &mut spaces);
        let has_equals = !right.is_empty();
        let (equals, rest) = right.split_at(usize::from(has_equals));
        if has_equals {
            c.record_str_indexed(f.equals, index, equals);
        }
        let body = rest.trim_start();
        padding(c, &rest[..rest.len() - body.len()], &mut spaces);
        let value = body.trim_end();
        parse(
            c,
            Pair {
                raw,
                key,
                value,
                has_equals,
                index,
            },
        )?;
        padding(c, &body[value.len()..], &mut spaces);
        index = index.saturating_add(1);
    }
    Ok(())
}

type Wrap = fn(ContextError) -> RtpError;

pub(super) struct Parameter<'a> {
    pair: Pair<'a>,
    wrap: Wrap,
}

pub(super) fn decode<'a, C: TextCursor<'a>>(
    c: &mut C,
    wrap: Wrap,
    mut parse: impl FnMut(&mut C, Parameter<'a>) -> RtpResult<()>,
) -> RtpResult<()> {
    pairs(c, |c, pair| {
        if pair.key.is_empty() && !pair.has_equals {
            return Ok(());
        }
        parse(c, Parameter { pair, wrap })
    })
}

impl<'a> Parameter<'a> {
    pub fn is(&self, name: &str) -> bool {
        self.pair.key.eq_ignore_ascii_case(name)
    }

    pub fn value(&self) -> &'a str {
        self.pair.value
    }

    pub fn unknown(&self, c: &mut impl TextCursor<'a>) {
        self.pair.unknown(c);
    }

    #[track_caller]
    pub fn number<N, T, E>(
        &self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
        convert: impl FnOnce(N) -> Result<T, E>,
    ) -> RtpResult<T>
    where
        N: FromStr<Err = ParseIntError> + Copy + Into<u64>,
        T: InspectLabel,
        E: Diagnostic + Error + Send + Sync + 'static,
    {
        let root = c.root_str();
        c.try_map_uint_str(field, self.value(), |s| {
            let raw = decimal(field, root, s).ctx(self.wrap, |e| {
                frame!("rtp.fmtp", parameter = self.pair.index).with_reason(e.diagnostic())
            })?;
            let value = convert(raw).ctx(self.wrap, |e| {
                let mut frame = frame!(
                    "rtp.fmtp",
                    parameter = self.pair.index,
                    field = field.descriptor().name,
                    bytes = s.len()
                );
                if let Some(range) = wire_codec::subslice_byte_range(root.as_bytes(), s.as_bytes())
                {
                    frame = frame.field("byte_offset", range.start);
                }
                frame.with_reason(e.diagnostic())
            })?;
            Ok((raw.into(), value))
        })
        .here()
    }

    #[track_caller]
    pub fn positive(&self, c: &mut impl TextCursor<'a>, field: FieldSpec) -> RtpResult<NonZeroU32> {
        self.number(c, field, |n: u32| {
            NonZeroU32::new(n).ok_or_else(|| {
                RtpError::payload_field(field.descriptor().name, 0usize, 1, u32::MAX as usize)
            })
        })
    }

    #[track_caller]
    pub fn flag<T: InspectLabel, E: Diagnostic + Error + Send + Sync + 'static>(
        &self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
        convert: impl FnOnce(bool) -> Result<T, E>,
    ) -> RtpResult<T> {
        if !matches!(self.value(), "0" | "1") {
            let root = c.root_str();
            return c
                .try_map_uint_str(field, self.value(), |s| {
                    Err(TextFieldError::invalid(field, root, s)).ctx(self.wrap, |e| {
                        frame!("rtp.fmtp", parameter = self.pair.index).with_reason(e.diagnostic())
                    })
                })
                .here();
        }
        self.number(c, field, |n: u8| convert(n != 0))
    }

    #[track_caller]
    pub fn boolean(&self, c: &mut impl TextCursor<'a>, field: FieldSpec) -> RtpResult<bool> {
        self.flag(c, field, Ok::<_, RtpError>)
    }
}

/// Decode an exact-length hexadecimal field and retain the offending pair's
/// position. Only ASCII digits can be split into two-byte tokens.
#[track_caller]
pub(super) fn hex(
    field: FieldSpec,
    root: &str,
    value: &str,
    out: &mut [u8],
) -> Result<(), TextFieldError> {
    if !value.is_ascii() || value.is_empty() || value.len() != out.len() * 2 {
        return Err(TextFieldError::invalid(field, root, value));
    }
    for (i, byte) in out.iter_mut().enumerate() {
        let pair = &value[2 * i..2 * i + 2];
        if pair.starts_with('+') {
            return Err(TextFieldError::invalid(field, root, pair));
        }
        *byte = u8::from_str_radix(pair, 16)
            .map_err(|e| TextFieldError::invalid(field, root, pair).with_integer(e))?;
    }
    Ok(())
}

#[track_caller]
pub(super) fn decimal<N: FromStr<Err = ParseIntError>>(
    field: FieldSpec,
    root: &str,
    value: &str,
) -> Result<N, TextFieldError> {
    let invalid = || TextFieldError::invalid(field, root, value);
    let raw = value.parse().map_err(|e| invalid().with_integer(e))?;
    if value.starts_with('+') {
        return Err(invalid());
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{
        av1::RtpAv1Fmtp, hevc::RtpHevcFmtp, opus::RtpOpusFmtp, vp8::RtpVp8Fmtp, vp9::RtpVp9Fmtp,
    };
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, TextInspect};
    use yams_diagnostics::{DiagnosticReport, find_source};

    fn invalid_number<T: TextInspect<Error = RtpError> + std::fmt::Debug>(
        key: &str,
        field: &str,
        variant: fn(&RtpError) -> bool,
    ) {
        let prefix = format!("扩展 = PRIVATE_NUMBER ; {key} = ");
        let text = format!("{prefix}PRIVATE_NUMBER ; ignored=1");
        let inspected = T::inspect_text(&text);
        let node = inspected.tree.find_by_path(field).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(
            node.span.byte_range(),
            prefix.len()..prefix.len() + "PRIVATE_NUMBER".len()
        );
        assert_eq!(
            inspected.tree.node_at_bit(BitPos::from_byte(prefix.len())),
            BitHit::Node(node.id)
        );
        assert_eq!(inspected.tree.diagnostics[0].node_id, node.id);
        assert!(!format!("{:?}", inspected.tree.diagnostics).contains("PRIVATE_"));
        for err in [
            inspected.parsed.unwrap_err(),
            T::parse_text(&text).unwrap_err(),
        ] {
            assert!(variant(&err));
            assert!(find_source::<ParseIntError>(&err).is_some());
            let source = find_source::<TextFieldError>(&err).unwrap();
            assert_eq!(
                (source.field, source.byte_offset),
                (field, Some(prefix.len()))
            );
            let report = DiagnosticReport::capture(&err);
            assert_eq!(report.code(), "wire.invalid_integer");
            let output = format!("{err} {err:?} {report}");
            assert!(
                output.contains("parameter=1") && output.contains("parameters.rs:"),
                "{output}"
            );
            assert!(!output.contains("PRIVATE_"));
        }
    }

    #[test]
    fn sdp_expansion_uses_late_media_local_mappings_and_one_owner_per_field() {
        use sdp_formats::session::Sdp;
        use wire_codec::TextInspectWith;

        let mut sdp =
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=演示 PRIVATE_BAD\r\nt=0 0\r\n".to_owned();
        let cases = [
            ("video", "H264/90000", "max-fs", "rtp_h264_fmtp.max_fs"),
            ("video", "HEVC/90000", "profile-id", "hevc_fmtp.profile-id"),
            ("video", "VP8/90000", "max-fr", "rtp_vp8_fmtp.max_fr"),
            (
                "video",
                "vp9/90000",
                "profile-id",
                "rtp_vp9_fmtp.profile_id",
            ),
            ("video", "AV1/90000", "profile", "rtp_av1_fmtp.profile"),
            (
                "audio",
                "opus/48000/2",
                "minptime",
                "rtp_opus_fmtp.minptime",
            ),
            (
                "audio",
                "mpeg4-generic/48000/2",
                "sizeLength",
                "rtp_mpeg4_fmtp.size_length",
            ),
        ];
        let mut starts = Vec::new();
        for (kind, map, key, _) in cases {
            sdp.push_str(&format!("m={kind} 0 RTP/AVP 96\r\na=fmtp:96 {key}="));
            starts.push(sdp.len());
            sdp.push_str(&format!("PRIVATE_BAD\r\na=rtpmap:96 {map}\r\n"));
        }
        sdp.push_str(
            "m=video 0 RTP/AVP 96\r\na=fmtp:96 x=PRIVATE_BAD\r\na=rtpmap:96 vendor/90000\r\n",
        );
        let report = Sdp::inspect_text_with(&sdp, &RtpFmtpSdpInspector);
        assert_eq!(
            report.parsed.unwrap().to_string(),
            Sdp::parse(&sdp).unwrap().to_string()
        );
        let tree = report.tree;
        assert_eq!(tree.diagnostics.len(), cases.len(), "{tree}");
        for (i, (_, _, _, field)) in cases.into_iter().enumerate() {
            let parent = format!("media_description[{i}].attributes[0].fmtp");
            assert!(tree.find_by_path(&format!("{parent}.params")).is_none());
            let node = tree.find_by_path(&format!("{parent}.{field}")).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(
                node.span.byte_range(),
                starts[i]..starts[i] + "PRIVATE_BAD".len()
            );
            assert_eq!(
                tree.node_at_bit(BitPos::from_byte(starts[i])),
                BitHit::Node(node.id)
            );
            assert_eq!(tree.diagnostics[i].node_id, node.id);
        }
        let raw = tree
            .find_by_path("media_description[7].attributes[0].fmtp.params")
            .unwrap();
        assert_eq!(&sdp[raw.span.byte_range()], "x=PRIVATE_BAD");
        assert!(!format!("{:?}", tree.diagnostics).contains("PRIVATE_"));
    }

    #[test]
    fn numeric_failures_keep_their_codec_variant_and_actual_byte_position() {
        invalid_number::<RtpHevcFmtp>("profile-id", "profile-id", |e| {
            matches!(e, RtpError::HevcFmtpError(_))
        });
        invalid_number::<RtpAv1Fmtp>("PROFILE", "profile", |e| {
            matches!(e, RtpError::Av1FmtpError(_))
        });
        invalid_number::<RtpVp8Fmtp>("max-fs", "max_fs", |e| {
            matches!(e, RtpError::Vp8FmtpError(_))
        });
        invalid_number::<RtpVp9Fmtp>("profile-id", "profile_id", |e| {
            matches!(e, RtpError::Vp9FmtpError(_))
        });
        invalid_number::<RtpOpusFmtp>("minptime", "minptime", |e| {
            matches!(e, RtpError::OpusFmtpError(_))
        });
    }

    #[test]
    fn parameters_cover_original_separators_and_keep_unknown_extensions_opaque() {
        let raw = " 空 = 未知 ; MAX-FR = 30 ;; bare ;max-fs=12; ";
        let report = RtpVp8Fmtp::inspect_text(raw);
        let value = report.parsed.unwrap();
        assert_eq!(value, raw.parse::<RtpVp8Fmtp>().unwrap());
        assert_eq!(value.max_fr.unwrap().get(), 30);
        let frame_rate = report.tree.find_by_path("max_fr").unwrap();
        assert_eq!(frame_rate.value, SyntaxValue::UInt(30));
        assert_eq!(&raw[frame_rate.span.byte_range()], "30");
        let mut end = 0;
        for node in report.tree.nodes.iter().skip(1) {
            let range = node.span.byte_range();
            assert_eq!(range.start, end, "{node:?}");
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(end)),
                BitHit::Node(node.id)
            );
            end = range.end;
        }
        assert_eq!(end, raw.len());
        for raw in ["max-fr", "max-fr=", "max-fr=+5", "max-fr=0"] {
            assert!(RtpVp8Fmtp::parse_text(raw).is_err());
            assert_eq!(
                RtpVp8Fmtp::inspect_text(raw)
                    .tree
                    .find_by_path("max_fr")
                    .unwrap()
                    .status,
                NodeStatus::Invalid
            );
        }
    }

    #[test]
    fn semantic_errors_mark_the_field_that_completes_an_invalid_combination() {
        use codec_av1::errors::Av1CodecError;
        for (text, field) in [
            ("level-idx=7;tier=1", "tier"),
            ("tier=1;level-idx=7", "level_idx"),
        ] {
            let inspected = RtpAv1Fmtp::inspect_text(text);
            assert_eq!(
                inspected.tree.find_by_path(field).unwrap().status,
                NodeStatus::Invalid
            );
            for error in [
                inspected.parsed.unwrap_err(),
                RtpAv1Fmtp::parse_text(text).unwrap_err(),
            ] {
                assert!(matches!(
                    find_source::<Av1CodecError>(&error),
                    Some(Av1CodecError::InvalidHighTierForLowLevel(7))
                ));
                let report = DiagnosticReport::capture(&error);
                assert_eq!(report.code(), "av1.high_tier");
                assert!(
                    report
                        .to_string()
                        .contains(&format!("byte_offset={}", text.len() - 1))
                );
            }
        }
        let invalid = RtpOpusFmtp::parse_text("stereo=01").unwrap_err();
        assert_eq!(
            DiagnosticReport::capture(&invalid).code(),
            "wire.invalid_text"
        );
        let invalid = RtpOpusFmtp::parse_text("maxaveragebitrate=999999").unwrap_err();
        let error = DiagnosticReport::capture(&invalid).to_string();
        for expected in ["opus.bitrate_bps", "value=999999", "min=6000", "max=510000"] {
            assert!(error.contains(expected), "{error}");
        }
    }
}
