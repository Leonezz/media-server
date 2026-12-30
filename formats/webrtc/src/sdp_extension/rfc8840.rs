//! RFC 8840 §§4.4, 9.2 / RFC 9725 §4.3 `application/trickle-ice-sdpfrag` parser and serializer.

use std::{fmt, str::FromStr};

use iana_formats::media_types::MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;
use sdp_formats::{attributes::extension::SdpAttributeExtension, errors::SDPError};
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use super::rfc8445::{
    Candidate, IceCredentialAttributes, IceLite, IceOptions, IcePacing, IcePwd, IceUfrag,
    ScopedIceCredentials,
};

impl wire_codec::InspectLabel for Candidate {}

/// IANA MIME type for Trickle ICE SDP fragments (`application/trickle-ice-sdpfrag`, RFC 8840 §9).
pub const TRICKLE_ICE_SDPFRAG_MIME: &str = MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;

/// ICE attributes repeated from the original offer or answer on a WHIP restart.
/// A missing attribute remains absent, even when its effective default is known.
#[derive(Debug, Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(
    name = "ice_restart_attributes",
    spec = media_standards::RFC8840,
    syntax = "9.2",
    reference(spec = media_standards::RFC9725, role = semantics, clause = "4.3.3")
)]
pub struct IceRestartAttributes {
    /// ICE extension tags advertised by the sender, in their original order.
    #[wire(domain = Structure, reference(spec = media_standards::RFC8839, role = syntax, clause = "5.6"))]
    pub ice_options: Option<IceOptions>,
    /// The session-level ice-lite property signals a Lite agent when present.
    #[wire(domain = Flag, reference(spec = media_standards::RFC8839, role = syntax, clause = "5.3"))]
    pub ice_lite: bool,
    /// Explicitly advertised connectivity-check interval.
    #[wire(domain = Structure, reference(spec = media_standards::RFC8839, role = syntax, clause = "5.5"))]
    pub ice_pacing: Option<IcePacing>,
}

wire_codec::value_table! {
    IceAttribute, "ice.sdpfrag.attribute", media_standards::RFC8840, "9.2",
    [
        (Text("candidate"), Assigned, "candidate", "Additional transport candidate."),
        (Text("end-of-candidates"), Assigned, "end-of-candidates", "Marks completion of candidate gathering."),
        (Text("ice-lite"), Assigned, "ice-lite", "Identifies an ICE Lite agent."),
        (Text("ice-options"), Assigned, "ice-options", "ICE extension tags."),
        (Text("ice-pacing"), Assigned, "ice-pacing", "Minimum connectivity check interval."),
        (Text("ice-pwd"), Assigned, "ice-pwd", "ICE generation password."),
        (Text("ice-ufrag"), Assigned, "ice-ufrag", "ICE generation username fragment."),
        (Text("mid"), Assigned, "mid", "Media section identification tag."),
    ]
}

/// One BUNDLE transport as used by WHIP and WHEP. RFC 8840 also defines
/// multi-section fragments, which cannot be flattened into this profile.
#[derive(Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(
    name = "trickle_ice_sdpfrag",
    spec = media_standards::RFC8840,
    syntax = "9.2",
    reference(spec = media_standards::RFC9725, role = semantics, clause = "4.3.2")
)]
#[wire_scope(
    line,
    doc = "Single non-empty line within the trickle ICE SDP fragment."
)]
#[wire_transient(
    whitespace,
    domain = Reserved,
    doc = "Leading or trailing linear whitespace surrounding a line or attribute value."
)]
#[wire_opaque(
    media_line,
    doc = "Pseudo m-line delimiting the single transport. Its placeholder formats do not renegotiate media."
)]
#[wire_opaque(
    connection_line,
    doc = "Connection placeholder ignored for ICE candidate selection."
)]
#[wire_transient(
    attr_prefix,
    domain = Fixed,
    doc = "Literal a= introducing an SDP attribute."
)]
#[wire_transient(attr_name, values = IceAttribute, doc = "Name token of a colon-delimited SDP attribute.")]
#[wire_transient(
    attr_sep,
    domain = Fixed,
    doc = "Colon delimiter separating an attribute name from its value."
)]
#[wire_scope(
    candidate,
    doc = "Incremental ICE candidate attribute value carried in the fragment."
)]
#[wire_transient(
    end_of_candidates,
    domain = Flag,
    doc = "Presence of end-of-candidates signals that candidate gathering has completed."
)]
#[wire_opaque(
    unknown_attr,
    doc = "Unrecognized extension outside the single-transport ICE profile."
)]
pub struct TrickleIceSdpFrag {
    /// The three attributes have independent, potentially non-contiguous lines.
    #[wire(skip)]
    pub ice: IceRestartAttributes,
    /// The selected BUNDLE transport may override the session defaults.
    #[wire(skip)]
    pub credentials: ScopedIceCredentials,
    /// Media identification token associating fragment candidates with an offer or answer media section.
    #[wire(domain = Identifier)]
    pub mid: Option<String>,
    #[wire(skip)]
    pub candidates: Vec<Candidate>,
    #[wire(skip)]
    pub end_of_candidates: bool,
}

impl fmt::Debug for TrickleIceSdpFrag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrickleIceSdpFrag")
            .field("candidate_count", &self.candidates.len())
            .field("end_of_candidates", &self.end_of_candidates)
            .finish_non_exhaustive()
    }
}

impl TextInspect for TrickleIceSdpFrag {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let ice = IceRestartAttributes::F;
        let credentials = IceCredentialAttributes::F;
        let mut frag = Self::default();
        let mut line_idx = 0u32;
        let mut media_idx = 0u32;
        let mut options_section = None;
        let mut conn_idx = 0u32;
        let mut ufrag_idx = 0u32;
        let mut pwd_idx = 0u32;
        let mut mid_idx = 0u32;
        let mut cand_idx = 0u32;
        let mut eoc_idx = 0u32;
        let mut unknown_idx = 0u32;

        while let Some(raw_line) = c.next_line() {
            let trimmed_start = raw_line.trim_start();
            let lead_len = raw_line.len() - trimmed_start.len();
            let line = trimmed_start.trim_end();
            let trail_start = lead_len + line.len();
            if line.is_empty() {
                if !raw_line.is_empty() {
                    c.record_str_indexed(f.whitespace, line_idx, raw_line);
                    line_idx = line_idx.saturating_add(1);
                }
                continue;
            }

            c.scope_str_indexed(f.line, line_idx, raw_line, |lc| {
                if lead_len > 0 {
                    lc.record_str(f.whitespace, &raw_line[..lead_len]);
                }
                if line.starts_with("m=") {
                    lc.try_map_str_indexed(f.media_line, media_idx, line, |s| {
                        if media_idx != 0 || frag.mid.is_some() {
                            return Err(SDPError::InvalidPayload(
                                "expected one BUNDLE transport in ICE fragment",
                            ));
                        }
                        Ok(s)
                    })?;
                    media_idx += 1;
                } else if line.starts_with("c=") {
                    lc.record_str_indexed(f.connection_line, conn_idx, line);
                    conn_idx = conn_idx.saturating_add(1);
                } else if let Some(attr) = line.strip_prefix("a=") {
                    lc.record_str(f.attr_prefix, &line[..2]);
                    if attr == "end-of-candidates" {
                        lc.record_str_indexed(f.end_of_candidates, eoc_idx, attr);
                        eoc_idx = eoc_idx.saturating_add(1);
                        frag.end_of_candidates = true;
                    } else if attr == IceLite::attr_name() {
                        frag.ice.ice_lite = lc.try_map_str(ice.ice_lite, attr, |_| {
                            if media_idx != 0 || frag.ice.ice_lite {
                                return Err(SDPError::InvalidAttributeExtension(
                                    IceLite::attr_name(),
                                ));
                            }
                            Ok(true)
                        })?;
                    } else if let Some(colon) = attr.find(':') {
                        let name = &attr[..colon];
                        let sep = &attr[colon..colon + 1];
                        let val = &attr[colon + 1..];
                        lc.record_str(f.attr_name, name);
                        lc.record_str(f.attr_sep, sep);
                        match name {
                            "end-of-candidates" => {
                                return lc.try_map_str(f.end_of_candidates, val, |_| {
                                    Err(SDPError::InvalidAttributeExtension("end-of-candidates"))
                                });
                            }
                            "ice-lite" => {
                                return lc.try_map_str(ice.ice_lite, val, |_| {
                                    Err(SDPError::InvalidAttributeExtension(IceLite::attr_name()))
                                });
                            }
                            "ice-pacing" => {
                                frag.ice.ice_pacing =
                                    Some(lc.scope_str(ice.ice_pacing, val, |c| {
                                        if media_idx != 0 || frag.ice.ice_pacing.is_some() {
                                            return Err(SDPError::InvalidAttributeExtension(
                                                IcePacing::attr_name(),
                                            ));
                                        }
                                        IcePacing::decode_text(c)
                                    })?);
                            }
                            "ice-options" => {
                                // RFC 8839 §5.6 also permits a media-level advertisement.
                                // A single bundled transport has only one set of options.
                                let options = lc.scope_str(ice.ice_options, val, |c| {
                                    let options = IceOptions::decode_text(c)?;
                                    if options_section == Some(media_idx)
                                        || frag
                                            .ice
                                            .ice_options
                                            .as_ref()
                                            .is_some_and(|old| old != &options)
                                    {
                                        return Err(SDPError::InvalidAttributeExtension(
                                            IceOptions::attr_name(),
                                        ));
                                    }
                                    Ok(options)
                                })?;
                                options_section = Some(media_idx);
                                frag.ice.ice_options = Some(options);
                            }
                            "ice-ufrag" | "ice-pwd" => {
                                let level = if media_idx == 0 {
                                    &mut frag.credentials.session
                                } else {
                                    &mut frag.credentials.media
                                };
                                let (field, index, slot, attr_name) =
                                    if name == IceUfrag::attr_name() {
                                        (
                                            credentials.ice_ufrag,
                                            &mut ufrag_idx,
                                            &mut level.ice_ufrag,
                                            IceUfrag::attr_name(),
                                        )
                                    } else {
                                        (
                                            credentials.ice_pwd,
                                            &mut pwd_idx,
                                            &mut level.ice_pwd,
                                            IcePwd::attr_name(),
                                        )
                                    };
                                let v_start = val.len() - val.trim_start().len();
                                let v = val[v_start..].trim_end();
                                let v_end = v_start + v.len();
                                if v_start > 0 {
                                    lc.record_str(f.whitespace, &val[..v_start]);
                                }
                                let value =
                                    lc.try_map_redacted_str_indexed(field, *index, v, |s| {
                                        if s.is_empty() {
                                            Err(SDPError::MissingAttributeValue(attr_name))
                                        } else if slot.is_some() {
                                            Err(SDPError::InvalidAttributeExtension(attr_name))
                                        } else {
                                            Ok(s.to_owned())
                                        }
                                    })?;
                                if v_end < val.len() {
                                    lc.record_str(f.whitespace, &val[v_end..]);
                                }
                                *index = index.saturating_add(1);
                                *slot = Some(value);
                            }
                            "mid" => {
                                let v_start = val.len() - val.trim_start().len();
                                let v = val[v_start..].trim_end();
                                let v_end = v_start + v.len();
                                if v_start > 0 {
                                    lc.record_str(f.whitespace, &val[..v_start]);
                                }
                                lc.try_map_str_indexed(f.mid, mid_idx, v, |s| {
                                    if s.is_empty() {
                                        Err(SDPError::MissingAttributeValue("mid"))
                                    } else if frag.mid.is_some() {
                                        Err(SDPError::InvalidAttributeExtension("mid"))
                                    } else {
                                        Ok(s)
                                    }
                                })?;
                                if v_end < val.len() {
                                    lc.record_str(f.whitespace, &val[v_end..]);
                                }
                                mid_idx = mid_idx.saturating_add(1);
                                frag.mid = Some(v.to_owned());
                            }
                            "candidate" => {
                                let cand = lc.scope_str_indexed(
                                    f.candidate,
                                    cand_idx,
                                    val,
                                    Candidate::decode_text,
                                )?;
                                cand_idx = cand_idx.saturating_add(1);
                                frag.candidates.push(cand);
                            }
                            _ => {
                                lc.record_str_indexed(f.unknown_attr, unknown_idx, val);
                                unknown_idx = unknown_idx.saturating_add(1);
                            }
                        }
                    } else if attr == Candidate::attr_name() {
                        lc.record_str(f.attr_name, attr);
                        return lc.scope_str_indexed(
                            f.candidate,
                            cand_idx,
                            &attr[attr.len()..],
                            |_| Err(SDPError::MissingAttributeValue(Candidate::attr_name())),
                        );
                    } else if let Some((field, name)) = [
                        (f.mid, "mid"),
                        (credentials.ice_ufrag, IceUfrag::attr_name()),
                        (credentials.ice_pwd, IcePwd::attr_name()),
                        (ice.ice_options, IceOptions::attr_name()),
                        (ice.ice_pacing, IcePacing::attr_name()),
                    ]
                    .into_iter()
                    .find(|(_, name)| *name == attr)
                    {
                        lc.record_str(f.attr_name, attr);
                        return lc.try_map_str(field, &attr[attr.len()..], |_| {
                            Err(SDPError::MissingAttributeValue(name))
                        });
                    } else {
                        lc.record_str_indexed(f.unknown_attr, unknown_idx, attr);
                        unknown_idx = unknown_idx.saturating_add(1);
                    }
                } else {
                    lc.record_str_indexed(f.unknown_attr, unknown_idx, line);
                    unknown_idx = unknown_idx.saturating_add(1);
                }
                if trail_start < raw_line.len() {
                    lc.record_str(f.whitespace, &raw_line[trail_start..]);
                }
                Ok::<_, SDPError>(())
            })?;
            line_idx = line_idx.saturating_add(1);
        }
        Ok(frag)
    }
}

impl TrickleIceSdpFrag {
    pub fn parse(input: &str) -> Result<Self, SDPError> {
        Self::parse_text(input)
    }

    pub fn to_sdpfrag_string(&self) -> String {
        fn append_attr(out: &mut String, name: &str, value: Option<&str>) {
            out.push_str("a=");
            out.push_str(name);
            if let Some(value) = value {
                out.push(':');
                out.push_str(value);
            }
            out.push_str("\r\n");
        }
        fn append<T: SdpAttributeExtension>(out: &mut String, attr: &T) {
            append_attr(out, T::attr_name(), attr.value().as_deref());
        }
        fn append_credentials(out: &mut String, level: &IceCredentialAttributes) {
            if let Some(ufrag) = &level.ice_ufrag {
                append_attr(out, IceUfrag::attr_name(), Some(ufrag));
            }
            if let Some(pwd) = &level.ice_pwd {
                append_attr(out, IcePwd::attr_name(), Some(pwd));
            }
        }
        let mut out = String::new();
        append_credentials(&mut out, &self.credentials.session);
        if self.ice.ice_lite {
            append(&mut out, &IceLite);
        }
        if let Some(options) = &self.ice.ice_options {
            append(&mut out, options);
        }
        if let Some(pacing) = &self.ice.ice_pacing {
            append(&mut out, pacing);
        }
        // RFC 8840 §4.4: the MID identifies the source section. A pseudo
        // m-line can use these defaults independently of the negotiated codecs.
        let mid = self.mid.as_deref().unwrap_or("0");
        out.push_str(&format!("m=audio 9 RTP/AVP 0\r\na=mid:{}\r\n", mid));
        append_credentials(&mut out, &self.credentials.media);
        for cand in &self.candidates {
            append(&mut out, cand);
        }
        if self.end_of_candidates {
            out.push_str("a=end-of-candidates\r\n");
        }
        out
    }
}

impl FromStr for TrickleIceSdpFrag {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for TrickleIceSdpFrag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sdpfrag_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdp_extension::rfc8445::IceOption;
    use std::net::{IpAddr, Ipv4Addr};
    use wire_codec::{BitHit, FieldRole, NodeStatus, SyntaxValue};

    #[test]
    fn fragment_known_attributes_require_their_declared_form() {
        let media = "m=audio 9 RTP/AVP 0\r\n";
        for attr in [
            "mid:",
            "mid",
            "ice-ufrag",
            "ice-pwd",
            "candidate",
            "end-of-candidates:",
            "end-of-candidates:1",
        ] {
            let raw = format!("{media}a={attr}\r\na=mid:later\r\n");
            let report = TrickleIceSdpFrag::inspect_text(&raw);
            let err = TrickleIceSdpFrag::parse(&raw).unwrap_err();
            assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
            let [diagnostic] = report.tree.diagnostics.as_slice() else {
                panic!("expected a single diagnostic for {attr}");
            };
            let node = report.tree.get(diagnostic.node_id).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            let end = media.len() + "a=".len() + attr.len();
            let value = attr.split_once(':').map_or("", |(_, v)| v);
            assert_eq!(node.span.byte_range(), end - value.len()..end);
        }
        let raw = format!("{media}a=x-future:one:two\r\na=mid:audio\r\na=end-of-candidates\r\n");
        let frag = TrickleIceSdpFrag::parse(&raw).unwrap();
        assert_eq!(frag.mid.as_deref(), Some("audio"));
        assert!(frag.end_of_candidates);
    }

    const SESSION_PAIR: &str = "a=ice-ufrag:sess\r\na=ice-pwd:sessionPassword1234567890\r\n";
    const MEDIA_PAIR: &str = "a=ice-ufrag:media\r\na=ice-pwd:mediaPassword1234567890\r\n";

    #[test]
    fn credential_scope_never_combines_different_sections_or_repeated_attributes() {
        let media = "m=audio 9 RTP/AVP 0\r\na=mid:aud\r\na=ice-ufrag:override\r\n";
        let next = "m=video 9 RTP/AVP 96";
        for (before, bad, after, field) in [
            (
                media,
                next,
                "a=mid:vid\r\na=ice-pwd:otherSecret\r\n",
                "media_line",
            ),
            (media, "a=mid:vid", "", "mid"),
            (media, "a=mid:aud", "", "mid"),
            (media, "a=ice-ufrag:override", "", "ice_ufrag"),
            ("", "a=ice-ufrag:second", "", "ice_ufrag"),
            ("", "a=ice-pwd:otherSecret", "", "ice_pwd"),
        ] {
            let raw = format!("{SESSION_PAIR}{before}{bad}\r\n{after}");
            let error = TrickleIceSdpFrag::parse(&raw).unwrap_err();
            let report = TrickleIceSdpFrag::inspect_text(&raw);
            assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
            let [diagnostic] = report.tree.diagnostics.as_slice() else {
                panic!("expected one failure at {field}");
            };
            let node = report.tree.get(diagnostic.node_id).unwrap();
            let end = SESSION_PAIR.len() + before.len() + bad.len();
            let width = bad.split_once(':').map_or(bad, |(_, v)| v).len();
            assert_eq!(node.name(), field);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), end - width..end);
            assert_eq!(diagnostic.span, node.span);
            assert!(report.tree.find_by_path("line[1].ice_pwd[0]").is_some());
            assert!(!format!("{error:?} {diagnostic:?}").contains("otherSecret"));
        }
    }

    fn check_credential_scope(session: &str, media: &str, ufrag: Option<&str>, pwd: Option<&str>) {
        let raw = format!(
            "{session}a=ice-options:trickle\r\nm=audio 9 RTP/AVP 0\r\na=mid:aud\r\n{media}a=end-of-candidates\r\n"
        );
        let frag = TrickleIceSdpFrag::parse(&raw).unwrap();
        let report = TrickleIceSdpFrag::inspect_text(&raw);
        assert_eq!(report.parsed.unwrap(), frag);
        assert!(report.tree.diagnostics.is_empty());
        let effective = frag.credentials.clone().into_effective();
        assert!(
            effective.ice_ufrag.as_deref() == ufrag,
            "wrong effective ufrag"
        );
        assert!(
            effective.ice_pwd.as_deref() == pwd,
            "wrong effective password"
        );
        // A parser round trip alone cannot detect a change of credential level.
        let encoded = frag.to_sdpfrag_string();
        let (before, after) = encoded.split_once("m=").unwrap();
        assert!(
            before == format!("{session}a=ice-options:trickle\r\n"),
            "session credentials changed"
        );
        assert!(
            after == format!("audio 9 RTP/AVP 0\r\na=mid:aud\r\n{media}a=end-of-candidates\r\n"),
            "media credentials changed"
        );
        assert_eq!(TrickleIceSdpFrag::parse(&encoded).unwrap(), frag);
    }

    #[test]
    fn credential_scope_session_defaults_precede_the_pseudo_media_line() {
        check_credential_scope(
            SESSION_PAIR,
            "",
            Some("sess"),
            Some("sessionPassword1234567890"),
        );
    }

    #[test]
    fn credential_scope_media_pair_follows_the_pseudo_media_line() {
        check_credential_scope(
            "",
            MEDIA_PAIR,
            Some("media"),
            Some("mediaPassword1234567890"),
        );
    }

    #[test]
    fn credential_scope_mixed_preserves_defaults_and_applies_the_media_override() {
        check_credential_scope(
            SESSION_PAIR,
            MEDIA_PAIR,
            Some("media"),
            Some("mediaPassword1234567890"),
        );
    }

    #[test]
    fn credential_scope_inspects_each_occurrence_in_its_original_line() {
        let raw = concat!(
            "a=ice-pwd:sessionPassword1234567890\r\n",
            "a=ice-ufrag:sess\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 96\r\n",
            "a=mid:tag\r\n",
            "a=ice-pwd:mediaPassword1234567890\r\n",
            "a=ice-ufrag:media\r\n",
        );
        let report = TrickleIceSdpFrag::inspect_text(raw);
        let frag = report.parsed.unwrap();
        assert_eq!(frag, TrickleIceSdpFrag::parse(raw).unwrap());
        assert!(report.tree.diagnostics.is_empty());
        for (path, expected) in [
            ("line[0].ice_pwd[0]", "sessionPassword1234567890"),
            ("line[1].ice_ufrag[0]", "sess"),
            ("line[4].ice_pwd[1]", "mediaPassword1234567890"),
            ("line[5].ice_ufrag[1]", "media"),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.role(), FieldRole::Stored);
            assert!(&raw[node.span.byte_range()] == expected);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        let debug = format!("{:?} {:?} {:?}", frag, frag.credentials, report.tree);
        assert!(!debug.contains("sessionPassword") && !debug.contains("mediaPassword"));
        assert_eq!(
            frag,
            TrickleIceSdpFrag::parse(&frag.to_sdpfrag_string()).unwrap()
        );
    }

    #[test]
    fn credential_scope_partial_fields_inherit_independently_and_allow_absence() {
        check_credential_scope("", "", None, None);
        check_credential_scope("a=ice-ufrag:sess\r\n", "", Some("sess"), None);
        check_credential_scope(
            "a=ice-pwd:sessionPassword1234567890\r\n",
            "a=ice-ufrag:media\r\n",
            Some("media"),
            Some("sessionPassword1234567890"),
        );
        check_credential_scope(
            "a=ice-ufrag:sess\r\n",
            "a=ice-pwd:mediaPassword1234567890\r\n",
            Some("sess"),
            Some("mediaPassword1234567890"),
        );
    }

    #[test]
    fn restart_attributes_keep_absence_and_roundtrip_with_the_tagged_mid() {
        let media = "m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:video-main\r\na=end-of-candidates\r\n";
        for (session, expected) in [
            ("", IceRestartAttributes::default()),
            (
                "a=ice-lite\r\na=ice-options:trickle ice2\r\n",
                IceRestartAttributes {
                    ice_lite: true,
                    ice_options: Some(IceOptions(vec![IceOption::Trickle, IceOption::Ice2])),
                    ice_pacing: None,
                },
            ),
            (
                "a=ice-options:trickle rtp+ecn X/Y\r\na=ice-pacing:50\r\n",
                IceRestartAttributes {
                    ice_lite: false,
                    ice_options: Some(IceOptions(vec![
                        IceOption::Trickle,
                        IceOption::RtpEcn,
                        IceOption::Unknown("X/Y".into()),
                    ])),
                    ice_pacing: Some(IcePacing::try_from(50).unwrap()),
                },
            ),
        ] {
            let raw = format!("{session}{media}");
            let frag: TrickleIceSdpFrag = raw.parse().unwrap();
            let report = TrickleIceSdpFrag::inspect_text(&raw);
            assert_eq!(report.parsed.unwrap(), frag);
            assert!(report.tree.diagnostics.is_empty());
            assert_eq!(frag.ice, expected);
            let encoded = frag.to_sdpfrag_string();
            assert_eq!(
                encoded,
                format!(
                    "{session}m=audio 9 RTP/AVP 0\r\na=mid:video-main\r\na=end-of-candidates\r\n"
                )
            );
            assert_eq!(TrickleIceSdpFrag::parse(&encoded).unwrap(), frag);
        }
    }

    #[test]
    fn restart_attributes_inspect_the_original_tokens_and_numeric_value() {
        let raw = concat!(
            "a=ice-options:trickle ice2\r\n",
            "a=ice-pacing: 0000000050 \r\n",
            "m=audio 9 RTP/AVP 0\r\na=mid:aud\r\n",
            "a=ice-options:trickle ice2\r\n",
        );
        let report = TrickleIceSdpFrag::inspect_text(raw);
        let frag = report.parsed.unwrap();
        assert_eq!(TrickleIceSdpFrag::parse(raw).unwrap(), frag);
        assert_eq!(frag.ice.ice_pacing.unwrap().millis(), 50);
        assert_eq!(
            frag.to_sdpfrag_string().matches("a=ice-options:").count(),
            1
        );
        for (path, token) in [
            ("line[0].ice_options.option[0]", "trickle"),
            ("line[0].ice_options.option[1]", "ice2"),
            ("line[1].ice_pacing.millis", "0000000050"),
            ("line[4].ice_options.option[0]", "trickle"),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.role(), FieldRole::Stored);
            assert_eq!(&raw[node.span.byte_range()], token);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        let pacing = report
            .tree
            .find_by_path("line[1].ice_pacing.millis")
            .unwrap();
        assert!(matches!(pacing.value, SyntaxValue::UInt(50)));
        let last = report
            .tree
            .find_by_path("line[4].ice_options.option[0]")
            .unwrap();
        assert_eq!(last.span.byte_range().start, raw.rfind("trickle").unwrap());
        for path in [
            "line[0]",
            "line[0].ice_options",
            "line[1]",
            "line[1].ice_pacing",
        ] {
            let scope = report.tree.find_by_path(path).unwrap();
            let mut offset = scope.span.byte_range().start;
            for child in report
                .tree
                .nodes
                .iter()
                .filter(|node| node.parent == Some(scope.id))
            {
                assert_eq!(child.span.byte_range().start, offset);
                offset = child.span.byte_range().end;
            }
            assert_eq!(offset, scope.span.byte_range().end);
        }

        let lite = TrickleIceSdpFrag::inspect_text("a=ice-lite\r\n");
        assert!(lite.parsed.unwrap().ice.ice_lite);
        let flag = lite.tree.find_by_path("line[0].ice_lite").unwrap();
        assert_eq!(flag.role(), FieldRole::Stored);
        assert_eq!(flag.span.byte_range(), 2..10);
        assert_eq!(
            lite.tree.node_at_bit(flag.span.start),
            BitHit::Node(flag.id)
        );
    }

    #[test]
    fn restart_attribute_errors_pin_the_bad_value_and_keep_the_prefix() {
        let prefix = "a=ice-ufrag:seed\r\n";
        for (tail, field, token) in [
            ("a=ice-options", "ice_options", ""),
            ("a=ice-options:", "option", ""),
            ("a=ice-options:trickle bad:tag", "option", "bad:tag"),
            ("a=ice-lite:yes", "ice_lite", "yes"),
            ("a=ice-lite\r\na=ice-lite", "ice_lite", "ice-lite"),
            ("a=ice-pacing", "ice_pacing", ""),
            ("a=ice-pacing:", "millis", ""),
            ("a=ice-pacing:0x32", "millis", "0x32"),
            ("a=ice-pacing:+50", "millis", "+50"),
            ("a=ice-pacing:00000000050", "millis", "00000000050"),
            ("a=ice-pacing:50\r\na=ice-pacing:60", "ice_pacing", "60"),
            ("m=audio 9 RTP/AVP 0\r\na=ice-pacing:50", "ice_pacing", "50"),
            ("m=audio 9 RTP/AVP 0\r\na=ice-lite", "ice_lite", "ice-lite"),
            (
                "a=ice-options:ice2\r\nm=audio 9 RTP/AVP 0\r\na=ice-options:trickle",
                "ice_options",
                "trickle",
            ),
        ] {
            let raw = format!("{prefix}{tail}\r\n");
            let error = TrickleIceSdpFrag::parse(&raw).unwrap_err();
            let report = TrickleIceSdpFrag::inspect_text(&raw);
            let traced = report.parsed.unwrap_err();
            assert_eq!(error.to_string(), traced.to_string());
            assert!(report.tree.find_by_path("line[0].ice_ufrag[0]").is_some());
            let [diagnostic] = report.tree.diagnostics.as_slice() else {
                panic!("expected one diagnostic for {field}");
            };
            let node = report.tree.get(diagnostic.node_id).unwrap();
            let end = prefix.len() + tail.len();
            assert_eq!(node.name(), field);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), end - token.len()..end);
            assert_eq!(diagnostic.span, node.span);
            assert_eq!(diagnostic.message, error.to_string());
            if token == "0x32" {
                for failure in [error, traced] {
                    assert!(matches!(failure, SDPError::InvalidInteger {
                        field: "ice-pacing", range: Some(range), ..
                    } if range == node.span.byte_range()));
                }
            }
        }
    }

    #[test]
    fn test_trickle_sdpfrag_parse_and_roundtrip() {
        let raw = "\
a=ice-ufrag:newUfrag\r\n\
a=ice-pwd:newPassword12345678901234\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:0\r\n\
a=candidate:1 1 udp 2130706431 192.168.1.50 51234 typ host\r\n\
a=end-of-candidates\r\n";

        let parsed = TrickleIceSdpFrag::parse(raw).unwrap();
        assert_eq!(
            parsed.credentials.session.ice_ufrag.as_deref(),
            Some("newUfrag")
        );
        assert_eq!(
            parsed.credentials.session.ice_pwd.as_deref(),
            Some("newPassword12345678901234")
        );
        assert_eq!(parsed.mid.as_deref(), Some("0"));
        assert_eq!(parsed.candidates.len(), 1);
        assert!(parsed.end_of_candidates);
        let debug = format!("{parsed:?}");
        assert!(
            !debug.contains("newPassword")
                && !debug.contains("newUfrag")
                && !debug.contains("192.168.")
        );

        let built = TrickleIceSdpFrag {
            ice: IceRestartAttributes::default(),
            credentials: ScopedIceCredentials::for_media(
                "srvUfrag".into(),
                "srvPwd123456789012345678".into(),
            ),
            mid: Some("0".into()),
            candidates: vec![Candidate::udp_host_indexed(
                0,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                8000,
            )],
            end_of_candidates: true,
        };
        let encoded = built.to_sdpfrag_string();
        let reparsed = TrickleIceSdpFrag::parse(&encoded).unwrap();
        assert_eq!(
            reparsed.credentials.media.ice_ufrag.as_deref(),
            Some("srvUfrag")
        );
        assert_eq!(reparsed.candidates.len(), 1);
        assert!(reparsed.end_of_candidates);
    }

    #[test]
    fn trickle_sdpfrag_inspect_delegates_candidate_with_zero_holes_and_diagnostics() {
        let raw = concat!(
            "a=ice-ufrag:u1\r\n",
            "a=ice-pwd:pwd123456789012345678901\r\n",
            "a=mid:0\r\n",
            "a=candidate:1 1 udp 2130706431 192.0.2.10 51234 typ host\r\n",
            "a=candidate:2 1 udp 2130706430 192.0.2.11 51235 typ host\r\n",
            "a=end-of-candidates\r\n",
        );
        let report = TrickleIceSdpFrag::inspect_text(raw);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.candidates.len(), 2);

        // Zero byte holes inside every line scope (prefix, attr_name, attr_sep, value).
        for line_idx in 0..6 {
            let line_node = report
                .tree
                .find_by_path(&format!("line[{line_idx}]"))
                .expect("line scope");
            let children: Vec<_> = report
                .tree
                .nodes
                .iter()
                .filter(|n| n.parent == Some(line_node.id))
                .collect();
            let mut cursor = line_node.span.byte_range().start;
            for child in children {
                assert_eq!(
                    child.span.byte_range().start,
                    cursor,
                    "hole in line[{line_idx}] before {}",
                    child.name()
                );
                cursor = child.span.byte_range().end;
            }
            assert_eq!(cursor, line_node.span.byte_range().end);
        }

        // Candidate delegated via Candidate::decode_text with indexed scopes and exact bit lookup.
        let port = report
            .tree
            .find_by_path("line[3].candidate[0].port")
            .expect("candidate port");
        assert_eq!(&raw[port.span.byte_range()], "51234");
        assert_eq!(
            report.tree.node_at_bit(port.span.start),
            BitHit::Node(port.id)
        );
        let addr1 = report
            .tree
            .find_by_path("line[4].candidate[1].connection_address")
            .expect("second candidate addr");
        assert_eq!(&raw[addr1.span.byte_range()], "192.0.2.11");

        // Invalid candidate port & empty ice-ufrag pin diagnostics to the exact node.
        let bad_cand = "a=candidate:1 1 udp 2130706431 192.0.2.10 BADPORT typ host\r\n";
        let bad_report = TrickleIceSdpFrag::inspect_text(bad_cand);
        assert!(bad_report.parsed.is_err());
        let bad_port = bad_report
            .tree
            .find_by_path("line[0].candidate[0].port")
            .expect("invalid candidate port node");
        assert_eq!(bad_port.status, NodeStatus::Invalid);
        assert_eq!(&bad_cand[bad_port.span.byte_range()], "BADPORT");

        let empty_ufrag = "a=ice-ufrag:\r\n";
        let empty_report = TrickleIceSdpFrag::inspect_text(empty_ufrag);
        assert!(matches!(
            empty_report.parsed,
            Err(SDPError::MissingAttributeValue("ice-ufrag"))
        ));
        let ufrag_node = empty_report
            .tree
            .find_by_path("line[0].ice_ufrag[0]")
            .expect("empty ufrag node");
        assert_eq!(ufrag_node.status, NodeStatus::Invalid);
    }
}
