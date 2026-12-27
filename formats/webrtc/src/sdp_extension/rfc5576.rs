//! WebRTC MediaStream attributes attached to RFC 5576 synchronization sources.

pub use sdp_formats::attributes::rfc5576::{Ssrc, SsrcGroup, SsrcGroupSemantics};

use super::rfc8830::Msid;

/// RFC 8830 bindings for a source identified by an RFC 5576 SSRC.
pub trait WebRtcSsrcExt: Sized {
    fn msid(id: u32, stream_id: &str, track_id: &str) -> Self;
    fn msid_id_only(id: u32, stream_id: &str) -> Self;
    fn parse_msid(&self) -> Option<Msid>;
}

impl WebRtcSsrcExt for Ssrc {
    fn msid(id: u32, stream_id: &str, track_id: &str) -> Self {
        Self {
            id,
            attribute: "msid".to_owned(),
            value: Some(format!("{} {}", stream_id, track_id)),
        }
    }

    fn msid_id_only(id: u32, stream_id: &str) -> Self {
        Self {
            id,
            attribute: "msid".to_owned(),
            value: Some(stream_id.to_owned()),
        }
    }

    /// Parse `a=ssrc:<id> msid:<stream_id>[ <track_id>]` into an RFC 8830 [`Msid`].
    fn parse_msid(&self) -> Option<Msid> {
        if !self.attribute.eq_ignore_ascii_case("msid") {
            return None;
        }
        self.value.as_deref()?.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdp_formats::attributes::extension::SdpAttributeExtension;

    #[test]
    fn msid_uses_the_shared_source_attribute_and_rfc8830_grammar() {
        for (ssrc, want) in [
            (
                Ssrc::msid(7, "stream", "video"),
                Msid::with_track("stream", "video"),
            ),
            (Ssrc::msid_id_only(8, "stream"), Msid::new("stream", None)),
        ] {
            let parsed = Ssrc::try_from_attr(&ssrc.clone().into_attr()).unwrap();
            assert_eq!(parsed, ssrc);
            assert_eq!(parsed.parse_msid(), Some(want));
        }
        assert!(Ssrc::cname(7, "stream").parse_msid().is_none());
        assert!(
            "7 msid:invalid/id"
                .parse::<Ssrc>()
                .unwrap()
                .parse_msid()
                .is_none()
        );
    }
}
