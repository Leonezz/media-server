//! RFC 7798 §7.1 HEVC SDP `a=fmtp` Media Type Parameters (`profile-space`, `profile-id`,
//! `tier-flag`, `level-id`, `sprop-vps`, `sprop-sps`, `sprop-pps`).

use std::{fmt, str::FromStr};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use codec_common::video::HevcVideoConfig;
use codec_hevc::{
    nalu::HevcNaluType,
    params::{HevcPps, HevcSps, HevcVps},
    ptl::{HevcLevel, HevcProfileIdc, HevcProfileSpace, HevcTier},
};
use wire_codec::{
    DelimitedFields, FieldSpec, StructSchema, TextCursor, TextFieldError, TextInspect, WireInspect,
    WireSchema,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::{codec::fmtp, errors::RtpError};

/// HEVC SDP `a=fmtp` parameter set.
#[derive(Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hevc_fmtp", spec = media_standards::RFC7798, syntax = "7.2.1", semantics = "7.1")]
#[wire_transient(
    vps_separator,
    domain = Fixed,
    doc = "Comma delimiter separating Base64-encoded VPS NAL units in sprop-vps."
)]
#[wire_transient(
    sps_separator,
    domain = Fixed,
    doc = "Comma delimiter separating Base64-encoded SPS NAL units in sprop-sps."
)]
#[wire_transient(
    pps_separator,
    domain = Fixed,
    doc = "Comma delimiter separating Base64-encoded PPS NAL units in sprop-pps."
)]
#[wire_transient(
    list_padding,
    domain = Reserved,
    doc = "Optional whitespace trimmed around Base64 entries inside sprop-vps, sprop-sps, or sprop-pps."
)]
pub struct RtpHevcFmtp {
    /// Negotiated 2-bit HEVC general_profile_space identifier (0..=3) qualifying profile-id.
    #[wire(values = HevcProfileSpace, rename = "profile-space")]
    pub profile_space: Option<HevcProfileSpace>,
    /// HEVC general_profile_idc qualified by profile-space, which defaults to zero when absent.
    #[wire(contextual_values = HevcProfileIdc, rename = "profile-id")]
    pub profile_id: Option<HevcProfileIdc>,
    /// Negotiated HEVC general_tier_flag selecting Main (0) or High (1) tier for level-id.
    #[wire(values = HevcTier, rename = "tier-flag")]
    pub tier_flag: Option<HevcTier>,
    /// Negotiated HEVC general_level_idc value equal to 30 times the level number.
    #[wire(values = HevcLevel, rename = "level-id")]
    pub level_id: Option<HevcLevel>,
    /// Indexed Base64-encoded out-of-band HEVC Video Parameter Set (VPS) NAL units.
    #[wire(domain = Structure, rename = "sprop-vps")]
    pub sprop_vps: Vec<Bytes>,
    /// Indexed Base64-encoded out-of-band HEVC Sequence Parameter Set (SPS) NAL units.
    #[wire(domain = Structure, rename = "sprop-sps")]
    pub sprop_sps: Vec<Bytes>,
    /// Indexed Base64-encoded out-of-band HEVC Picture Parameter Set (PPS) NAL units.
    #[wire(domain = Structure, rename = "sprop-pps")]
    pub sprop_pps: Vec<Bytes>,
}

impl fmt::Debug for RtpHevcFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtpHevcFmtp")
            .field("profile_space", &self.profile_space)
            .field("profile_id", &self.profile_id)
            .field("tier_flag", &self.tier_flag)
            .field("level_id", &self.level_id)
            .field("vps_count", &self.sprop_vps.len())
            .field("sps_count", &self.sprop_sps.len())
            .field("pps_count", &self.sprop_pps.len())
            .finish()
    }
}

impl RtpHevcFmtp {
    pub const fn new() -> Self {
        Self {
            profile_space: None,
            profile_id: None,
            tier_flag: None,
            level_id: None,
            sprop_vps: Vec::new(),
            sprop_sps: Vec::new(),
            sprop_pps: Vec::new(),
        }
    }

    /// Synthesize an [`HevcVideoConfig`] (with parsed `VPS`/`SPS`/`PPS` and `hvcC`) when `sprop-sps` is present.
    pub fn to_video_config(&self) -> Result<Option<HevcVideoConfig>, RtpError> {
        HevcVideoConfig::from_parameter_sets(&self.sprop_vps, &self.sprop_sps, &self.sprop_pps).ctx(
            RtpError::HevcFmtpError,
            |e| {
                frame!(
                    "rtp.hevc_config",
                    vps_count = self.sprop_vps.len(),
                    sps_count = self.sprop_sps.len(),
                    pps_count = self.sprop_pps.len()
                )
                .with_reason(e.diagnostic())
            },
        )
    }
}

impl TryFrom<&HevcVideoConfig> for RtpHevcFmtp {
    type Error = RtpError;

    fn try_from(cfg: &HevcVideoConfig) -> Result<Self, Self::Error> {
        let record = cfg.to_or_get_hvcc().ctx(RtpError::HevcFmtpError, |e| {
            frame!("rtp.hevc_sprop", has_record = cfg.hvcc.is_some()).with_reason(e.diagnostic())
        })?;
        Ok(if let Some(hvcc) = record {
            let ptl = &hvcc.profile_tier_level;
            let collect_type = |t: HevcNaluType| -> Vec<Bytes> {
                hvcc.arrays
                    .iter()
                    .filter(|a| a.nal_unit_type == t)
                    .flat_map(|a| a.nalus.iter().cloned())
                    .collect()
            };
            Self {
                profile_space: (ptl.general_profile_space != HevcProfileSpace::General)
                    .then_some(ptl.general_profile_space),
                profile_id: Some(ptl.general_profile_idc),
                tier_flag: Some(ptl.general_tier_flag),
                level_id: Some(ptl.general_level_idc),
                sprop_vps: collect_type(HevcNaluType::VpsNut),
                sprop_sps: collect_type(HevcNaluType::SpsNut),
                sprop_pps: collect_type(HevcNaluType::PpsNut),
            }
        } else {
            Self::new()
        })
    }
}

fn parameter_list<
    'a,
    C: TextCursor<'a>,
    T: WireInspect<Error = codec_hevc::errors::HevcCodecError>,
>(
    c: &mut C,
    value: &'a str,
    field: wire_codec::FieldSpec,
    separator: wire_codec::FieldSpec,
    attachment: &'static str,
) -> Result<Vec<Bytes>, RtpError> {
    let mut entries = DelimitedFields::new(value, ',', separator);
    let mut out = Vec::new();
    let root = c.root_str();
    while let Some(entry) = entries.next(c) {
        let index = out.len();
        let body = entry.trim_start();
        if entry.len() != body.len() {
            c.record_str(
                RtpHevcFmtp::F.list_padding,
                &entry[..entry.len() - body.len()],
            );
        }
        let token = body.trim_end();
        let raw = c.try_map_str_indexed(field, index as u32, token, |s| {
            let context = || {
                let mut frame = frame!(
                    "rtp.hevc_parameter",
                    field = field.descriptor().name,
                    index,
                    encoded_bytes = s.len()
                );
                if let Some(range) = wire_codec::subslice_byte_range(root.as_bytes(), s.as_bytes())
                {
                    frame = frame.field("byte_offset", range.start);
                }
                frame
            };
            super::check_nalu_count(index + 1).ctx(RtpError::HevcFmtpError, |e| {
                context().with_reason(e.diagnostic())
            })?;
            if s.is_empty() {
                return Err(TextFieldError::invalid(field, root, s))
                    .ctx(RtpError::HevcFmtpError, |e| {
                        context().with_reason(e.diagnostic())
                    });
            }
            BASE64
                .decode(s)
                .map(Bytes::from)
                .ctx(RtpError::HevcFmtpError, |_| {
                    context().with_reason(reason!("rtp.invalid_base64"))
                })
        })?;
        // The SDP envelope owns the base64 syntax. The decoded RBSP remains
        // available for inspection even when decoder setup would reject it.
        if C::TRACING {
            c.attach_decoded_to_last(attachment, raw.clone(), T::inspect_bytes(raw.clone()).tree);
        }
        out.push(raw);
        if token.len() != body.len() {
            c.record_str(RtpHevcFmtp::F.list_padding, &body[token.len()..]);
        }
    }
    Ok(out)
}

fn encode_b64_nalus(nalus: &[Bytes]) -> String {
    nalus
        .iter()
        .map(|b| BASE64.encode(b))
        .collect::<Vec<_>>()
        .join(",")
}

impl TextInspect for RtpHevcFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        const GENERAL: &[(FieldSpec, FieldSpec)] = &[RtpHevcFmtp::F.profile_id.binding()];
        c.select_fields(Self::read_parameters, |(_, all_spaces_general)| {
            if *all_spaces_general { GENERAL } else { &[] }
        })
        .map(|(params, _)| params)
    }
}

impl RtpHevcFmtp {
    fn read_parameters<'a, C: TextCursor<'a>>(c: &mut C) -> Result<(Self, bool), RtpError> {
        let f = &Self::F;
        let mut out = Self::new();
        // RFC 7798 §7.1 defaults an absent space to zero. Keep the last parsed
        // value, but a conflicting declaration precludes a space-zero label.
        let mut all_spaces_general = true;
        fmtp::decode(c, RtpError::HevcFmtpError, |c, p| {
            if p.is("profile-space") {
                let space = p.number(c, f.profile_space, HevcProfileSpace::try_from_u8)?;
                all_spaces_general &= space.defines_profile_idc();
                out.profile_space = Some(space);
            } else if p.is("profile-id") {
                out.profile_id =
                    Some(p.number(c, f.profile_id.unresolved(), HevcProfileIdc::try_from_u8)?);
            } else if p.is("tier-flag") {
                out.tier_flag = Some(p.flag(c, f.tier_flag, |b| {
                    Ok::<_, RtpError>(HevcTier::from_bool(b))
                })?);
            } else if p.is("level-id") {
                out.level_id =
                    Some(p.number(c, f.level_id, |n| Ok::<_, RtpError>(HevcLevel::new(n)))?);
            } else if p.is("sprop-vps") {
                out.sprop_vps = parameter_list::<_, HevcVps>(
                    c,
                    p.value(),
                    f.sprop_vps,
                    f.vps_separator,
                    "base64_hevc_vps",
                )?;
            } else if p.is("sprop-sps") {
                out.sprop_sps = parameter_list::<_, HevcSps>(
                    c,
                    p.value(),
                    f.sprop_sps,
                    f.sps_separator,
                    "base64_hevc_sps",
                )?;
            } else if p.is("sprop-pps") {
                out.sprop_pps = parameter_list::<_, HevcPps>(
                    c,
                    p.value(),
                    f.sprop_pps,
                    f.pps_separator,
                    "base64_hevc_pps",
                )?;
            } else {
                p.unknown(c);
            }
            Ok(())
        })?;
        Ok((out, all_spaces_general))
    }
}

impl FromStr for RtpHevcFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RtpHevcFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::with_capacity(7);
        if let Some(ps) = self.profile_space {
            parts.push(format!("profile-space={}", ps.as_u8()));
        }
        if let Some(pid) = self.profile_id {
            parts.push(format!("profile-id={}", pid.as_u8()));
        }
        if let Some(tier) = self.tier_flag {
            parts.push(format!("tier-flag={}", u8::from(tier.is_high())));
        }
        if let Some(lid) = self.level_id {
            parts.push(format!("level-id={}", lid.get()));
        }
        if !self.sprop_vps.is_empty() {
            parts.push(format!("sprop-vps={}", encode_b64_nalus(&self.sprop_vps)));
        }
        if !self.sprop_sps.is_empty() {
            parts.push(format!("sprop-sps={}", encode_b64_nalus(&self.sprop_sps)));
        }
        if !self.sprop_pps.is_empty() {
            parts.push(format!("sprop-pps={}", encode_b64_nalus(&self.sprop_pps)));
        }
        f.write_str(&parts.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, InspectValues, SyntaxValue};

    #[test]
    fn profile_id_uses_the_explicit_or_default_space_in_either_order() {
        for (text, space) in [
            ("profile-id=14;profile-space=1", Some(HevcProfileSpace::A)),
            ("profile-space=1;profile-id=14", Some(HevcProfileSpace::A)),
            ("profile-id=14;profile-space=2", Some(HevcProfileSpace::B)),
            ("profile-space=3;profile-id=14", Some(HevcProfileSpace::C)),
            (
                "profile-id=14;profile-space=0",
                Some(HevcProfileSpace::General),
            ),
            (
                "profile-space=0;profile-id=14",
                Some(HevcProfileSpace::General),
            ),
            ("profile-id=14", None),
        ] {
            let report = RtpHevcFmtp::inspect_text(text);
            let parsed = report.parsed.unwrap();
            assert_eq!(parsed, text.parse().unwrap());
            assert_eq!(parsed.profile_space, space);
            assert_eq!(
                report.tree.find_by_path("profile-space").is_some(),
                space.is_some()
            );
            let node = report.tree.find_by_path("profile-id").unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(14));
            assert_eq!(&text[node.span.byte_range()], "14");
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            let expected = (space.unwrap_or_default() == HevcProfileSpace::General)
                .then(|| HevcProfileIdc::TABLE.lookup(14).unwrap());
            assert_eq!(node.value_info(), expected);
            assert_eq!(node.meaning.as_deref(), expected.map(|entry| entry.label));
        }
    }

    #[test]
    fn conflicting_spaces_preserve_the_last_parsed_value_without_resolving_the_profile() {
        use HevcProfileSpace::{A, General};

        for (text, last, label) in [
            (
                "profile-space=1;profile-id=1;profile-space=0",
                General,
                None,
            ),
            ("profile-space=0;profile-id=1;profile-space=1", A, None),
            (
                "profile-id=1;PROFILE-SPACE=1;profile-space=0;profile-space=0",
                General,
                None,
            ),
            (
                "profile-space=0;profile-id=1;profile-space=0",
                General,
                Some("Main"),
            ),
        ] {
            let report = RtpHevcFmtp::inspect_text(text);
            let parsed = report.parsed.unwrap();
            assert_eq!(parsed, text.parse().unwrap());
            assert_eq!(parsed.profile_space, Some(last));
            assert_eq!(parsed.profile_id, Some(HevcProfileIdc::Main));
            let node = report.tree.find_by_path("profile-id").unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(1));
            assert_eq!(node.value_info().map(|entry| entry.label), label, "{text}");
            assert_eq!(node.meaning.as_deref(), label);
        }
    }

    #[test]
    fn profile_space_is_local_to_each_sdp_media_description() {
        use sdp_formats::session::Sdp;
        use wire_codec::TextInspectWith;

        let text = concat!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n",
            "m=video 5000 RTP/AVP 97\r\na=fmtp:97 profile-id=14;profile-space=1\r\na=rtpmap:97 H265/90000\r\n",
            "m=video 5002 RTP/AVP 97\r\na=fmtp:97 profile-id=14\r\na=rtpmap:97 H265/90000\r\n",
        );
        let report = Sdp::inspect_text_with(text, &fmtp::RtpFmtpSdpInspector);
        assert_eq!(
            report.parsed.unwrap().to_string(),
            Sdp::parse(text).unwrap().to_string()
        );
        assert!(report.tree.diagnostics.is_empty());
        for (index, expected) in [None, HevcProfileIdc::TABLE.lookup(14)]
            .into_iter()
            .enumerate()
        {
            let path =
                format!("media_description[{index}].attributes[0].fmtp.hevc_fmtp.profile-id");
            let node = report.tree.find_by_path(&path).unwrap();
            assert_eq!(&text[node.span.byte_range()], "14");
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert_eq!(node.value_info(), expected);
            assert_eq!(node.meaning.as_deref(), expected.map(|entry| entry.label));
        }
    }

    #[test]
    fn invalid_late_space_does_not_trigger_the_default_profile_table() {
        let text = "profile-id=14;profile-space=4";
        let report = RtpHevcFmtp::inspect_text(text);
        assert!(report.parsed.is_err());
        assert!(text.parse::<RtpHevcFmtp>().is_err());
        let node = report.tree.find_by_path("profile-id").unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(14));
        assert!(node.value_info().is_none());
        assert!(node.meaning.is_none());
    }
}
