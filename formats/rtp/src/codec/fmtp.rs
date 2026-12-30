//! Codec parameter validation and media-local SDP inspection.
use std::{
    error::Error,
    num::{NonZeroU32, ParseIntError},
    str::FromStr,
};

use wire_codec::{FieldSpec, InspectLabel, TextCursor, TextFieldError};
use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame};

use crate::errors::{RtpError, RtpResult};

use super::fmtp_syntax::Pair;
pub(super) use super::fmtp_syntax::{decimal, hex, pairs};

/// Expand media-local SDP format parameters through the same readers used
/// for negotiation. Unknown encodings stay opaque. A codec error annotates
/// the original field without changing the enclosing SDP parse result.
#[derive(Debug, Default, Clone, Copy)]
pub struct RtpFmtpSdpInspector;

impl sdp_formats::attributes::extension::SdpExtensionInspector for RtpFmtpSdpInspector {
    fn inspect_fmtp_params<'a>(
        &self,
        fmt: u8,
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
        // RTX, RED, and FlexFEC are auxiliary/redundancy payloads.
        if encoding_name
            .is_some_and(|name| name.eq_ignore_ascii_case(crate::payload_types::RTP_ENCODING_RTX))
        {
            expand::<super::rtx::RtxFmtp>(c, params);
            return true;
        }
        if encoding_name
            .is_some_and(|name| name.eq_ignore_ascii_case(crate::payload_types::RTP_ENCODING_RED))
        {
            expand::<super::red::RedFmtp>(c, params);
            return true;
        }
        if encoding_name.is_some_and(|name| {
            name.eq_ignore_ascii_case(crate::payload_types::RTP_ENCODING_FLEXFEC)
        }) {
            expand::<super::flexfec::FlexFecFmtp>(c, params);
            return true;
        }
        if encoding_name.is_some_and(|name| {
            name.eq_ignore_ascii_case(iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT)
        }) {
            expand::<super::telephone_event::TelephoneEventFmtp>(c, params);
            return true;
        }
        // Static MPA also carries fmtp when the sender omits a=rtpmap:14.
        let encoding_name = encoding_name.or_else(|| {
            iana_formats::rtp_parameters::from_static_payload_type(fmt)
                .map(|entry| entry.encoding_name)
        });
        let Some(Ok(codec)) = encoding_name.map(str::parse::<RtpCodec>) else {
            return false;
        };
        match codec {
            RtpCodec::Video(RtpVideoCodec::H264) => expand::<RtpH264Fmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::H265) => expand::<RtpHevcFmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::H266) => expand::<super::vvc::RtpVvcFmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::Vp8) => expand::<RtpVp8Fmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::Vp9) => expand::<RtpVp9Fmtp>(c, params),
            RtpCodec::Video(RtpVideoCodec::Av1) => expand::<RtpAv1Fmtp>(c, params),
            RtpCodec::Audio(RtpAudioCodec::Mpeg4Generic) => expand::<RtpMpeg4Fmtp>(c, params),
            RtpCodec::Audio(RtpAudioCodec::Opus) => expand::<RtpOpusFmtp>(c, params),
            RtpCodec::Audio(RtpAudioCodec::Mpa) => {
                expand::<super::framed_audio::MpaFmtp>(c, params)
            }
            RtpCodec::Audio(
                RtpAudioCodec::Ac3
                | RtpAudioCodec::Pcmu
                | RtpAudioCodec::Pcma
                | RtpAudioCodec::G722,
            ) => return false,
        }
        true
    }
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
        let token = self.value();
        c.try_map_checked_uint_str(
            field,
            token,
            |s| {
                decimal(field, root, s).ctx(self.wrap, |e| {
                    frame!("rtp.fmtp", parameter = self.pair.index).with_reason(e.diagnostic())
                })
            },
            |raw| {
                convert(raw).ctx(self.wrap, |e| {
                    let mut frame = frame!(
                        "rtp.fmtp",
                        parameter = self.pair.index,
                        field = field.descriptor().name,
                        bytes = token.len()
                    );
                    if let Some(range) =
                        wire_codec::subslice_byte_range(root.as_bytes(), token.as_bytes())
                    {
                        frame = frame.field("byte_offset", range.start);
                    }
                    frame.with_reason(e.diagnostic())
                })
            },
        )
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
        let prefix = format!("\u{2603}\u{2606} = PRIVATE_NUMBER ; {key} = ");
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
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=\u{2603}\u{2606} PRIVATE_BAD\r\nt=0 0\r\n"
                .to_owned();
        let cases = [
            ("video", "H264/90000", "max-fs", "rtp_h264_fmtp.max_fs"),
            ("video", "HEVC/90000", "profile-id", "hevc_fmtp.profile-id"),
            ("video", "h266/90000", "profile-id", "vvc_fmtp.profile-id"),
            ("video", "VP8/90000", "max-fr", "rtp_vp8_fmtp.max_fr"),
            ("video", "rTx/90000", "apt", "rtx_fmtp.apt"),
            (
                "video",
                "vp9/90000",
                "profile-id",
                "rtp_vp9_fmtp.profile_id",
            ),
            ("video", "AV1/90000", "profile", "rtp_av1_fmtp.profile"),
            (
                "audio",
                "MPA/90000",
                "samplerate",
                "rtp_mpa_fmtp.samplerate",
            ),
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
            .find_by_path(&format!(
                "media_description[{}].attributes[0].fmtp.params",
                cases.len()
            ))
            .unwrap();
        assert_eq!(&sdp[raw.span.byte_range()], "x=PRIVATE_BAD");
        assert!(!format!("{:?}", tree.diagnostics).contains("PRIVATE_"));
    }

    #[test]
    fn media_local_bindings_select_the_profile_table_before_resolving_the_code() {
        use codec_hevc::ptl::HevcProfileSpace;
        use sdp_formats::session::Sdp;
        use wire_codec::{TextInspectWith, ValueDomain};

        let text = concat!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n",
            "m=video 5000 RTP/AVP 97 98\r\na=fmtp:97 profile-space=0;profile-id=1\r\na=rtpmap:97 H265/90000\r\n",
            "a=fmtp:98 apt=97\r\na=rtpmap:98 rtx/90000\r\n",
            "m=video 5002 RTP/AVP 97\r\na=fmtp:97 profile-id=1\r\na=rtpmap:97 VP9/90000\r\n",
        );
        let report = Sdp::inspect_text_with(text, &RtpFmtpSdpInspector);
        assert_eq!(
            report.parsed.unwrap().to_string(),
            Sdp::parse(text).unwrap().to_string()
        );
        assert!(report.tree.diagnostics.is_empty());
        for (index, path, label) in [
            (0, "hevc_fmtp.profile-id", "Main"),
            (1, "rtp_vp9_fmtp.profile_id", "Profile1"),
        ] {
            let fmtp = format!("media_description[{index}].attributes[0].fmtp");
            let pt = report.tree.find_by_path(&format!("{fmtp}.fmt")).unwrap();
            assert_eq!(pt.desc.semantics.domain, Some(ValueDomain::Negotiated));
            let profile = report.tree.find_by_path(&format!("{fmtp}.{path}")).unwrap();
            assert_eq!(profile.value, SyntaxValue::UInt(1));
            assert_eq!(profile.value_info().unwrap().label, label);
            assert_eq!(&text[profile.span.byte_range()], "1");
        }
        let space = report
            .tree
            .find_by_path("media_description[0].attributes[0].fmtp.hevc_fmtp.profile-space")
            .unwrap();
        let start = text.find("profile-space=").unwrap() + "profile-space=".len();
        assert_eq!(space.span.byte_range(), start..start + 1);
        assert_eq!(space.value, SyntaxValue::UInt(0));
        assert_eq!(
            space.value_info().unwrap(),
            HevcProfileSpace::General.value_info().unwrap()
        );
        let apt = report
            .tree
            .find_by_path("media_description[0].attributes[2].fmtp.rtx_fmtp.apt")
            .unwrap();
        assert_eq!(apt.desc.semantics.domain, Some(ValueDomain::Negotiated));
        assert_eq!(apt.value, SyntaxValue::UInt(97));
        assert!(apt.value_info().is_none());
    }

    #[test]
    fn implicit_mpa_mapping_preserves_the_fmtp_value_position() {
        use sdp_formats::session::Sdp;
        use wire_codec::TextInspectWith;
        let text = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n\
            m=audio 0 RTP/AVP 14\r\na=fmtp:14 layer=3;samplerate=44100\r\n";
        let report = Sdp::inspect_text_with(text, &RtpFmtpSdpInspector);
        assert_eq!(
            report.parsed.unwrap().to_string(),
            Sdp::parse(text).unwrap().to_string()
        );
        let node = report
            .tree
            .find_by_path("media_description[0].attributes[0].fmtp.rtp_mpa_fmtp.samplerate")
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(44_100));
        assert_eq!(&text[node.span.byte_range()], "44100");
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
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
        let raw = " \u{2602} = \u{2603}\u{2606} ; MAX-FR = 30 ;; bare ;max-fs=12; ";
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
    fn checked_numbers_keep_only_complete_tokens_on_rejection() {
        use crate::codec::{
            framed_audio::MpaFmtp, h264::paramters::rfc6184::RtpH264Fmtp, red::RedFmtp,
        };

        fn rejected<T: TextInspect>(input: &str, path: &str, token: &str, raw: Option<u64>) {
            let report = T::inspect_text(input);
            let plain = T::parse_text(input).err().expect("plain rejection");
            let traced = report.parsed.err().expect("traced rejection");
            assert_eq!(plain.to_string(), traced.to_string());
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(&input[node.span.byte_range()], token);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert_eq!(report.tree.diagnostics[0].span, node.span);
            assert!(!report.tree.diagnostics[0].message.contains("PRIVATE"));
            match raw {
                Some(n) => assert_eq!(node.value, SyntaxValue::UInt(n)),
                None => assert!(matches!(&node.value, SyntaxValue::Text(s) if s == token)),
            }
        }
        rejected::<RtpVp9Fmtp>("profile-id=04", "profile_id", "04", Some(4));
        for token in ["", "+4", "256", "PRIVATE"] {
            rejected::<RtpVp9Fmtp>(&format!("profile-id={token}"), "profile_id", token, None);
        }
        rejected::<RtpH264Fmtp>("redundant-pic-cap=2", "redundant_pic_cap", "2", Some(2));
        rejected::<MpaFmtp>("samplerate=8000", "samplerate", "8000", Some(8000));
        rejected::<RedFmtp>("128", "encodings", "128", Some(128));
        rejected::<RtpOpusFmtp>("stereo=01", "stereo", "01", None);
    }

    #[test]
    fn semantic_errors_mark_the_field_that_completes_an_invalid_combination() {
        use codec_av1::errors::Av1CodecError;
        for (text, field, raw) in [
            ("level-idx=7;tier=1", "tier", 1),
            ("tier=1;level-idx=7", "level_idx", 7),
        ] {
            let inspected = RtpAv1Fmtp::inspect_text(text);
            let node = inspected.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, SyntaxValue::UInt(raw));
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
