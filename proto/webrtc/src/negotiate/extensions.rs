//! BUNDLE only inherits capabilities from accepted media sections.

use sdp_formats::{
    attributes::{SDPAttribute, extension::SdpAttributeExtension, media_direction::MediaDirection},
    session::{SDPMediaDescription, Sdp},
};
use webrtc_formats::sdp_extension::{
    rfc4585::RtcpFb,
    rfc8285::{
        EXTMAP_URI_ABS_SEND_TIME, EXTMAP_URI_MID, EXTMAP_URI_REPAIRED_RTP_STREAM_ID,
        EXTMAP_URI_RTP_STREAM_ID, EXTMAP_URI_TRANSPORT_WIDE_CC, ExtMap,
    },
};

use super::NegotiatedExtMap;

impl NegotiatedExtMap {
    pub(super) fn offer() -> Self {
        Self {
            mid: Some(1),
            abs_send_time: Some(3),
            transport_wide_cc: Some(5),
            ..Self::default()
        }
    }

    pub(super) fn for_media(
        sdp: &Sdp,
        media: &SDPMediaDescription,
        pt: u8,
        remote_direction: MediaDirection,
    ) -> Self {
        let mut extmap = extract_extmap(&sdp.attributes, &media.attributes, remote_direction);
        // Both RTP engines emit the sequence extension based on the ID itself.
        // Only retain it when feedback was negotiated for this selected payload.
        if extmap.transport_wide_cc.is_some() && !supports_transport_cc(media, pt) {
            extmap.transport_wide_cc = None;
        }
        extmap
    }

    pub(super) fn merge(&mut self, media: &Self) {
        self.mid = self.mid.or(media.mid);
        self.abs_send_time = self.abs_send_time.or(media.abs_send_time);
        self.transport_wide_cc = self.transport_wide_cc.or(media.transport_wide_cc);
        self.rtp_stream_id = self.rtp_stream_id.or(media.rtp_stream_id);
        self.repaired_rtp_stream_id = self.repaired_rtp_stream_id.or(media.repaired_rtp_stream_id);
    }

    pub(super) fn append_to(&self, attrs: &mut Vec<SDPAttribute>, include_rids: bool) {
        let mut add = |id: Option<u8>, uri| {
            if let Some(id) = id {
                attrs.push(ExtMap::new(u16::from(id), uri).into_attr());
            }
        };
        add(self.mid, EXTMAP_URI_MID);
        add(self.abs_send_time, EXTMAP_URI_ABS_SEND_TIME);
        add(self.transport_wide_cc, EXTMAP_URI_TRANSPORT_WIDE_CC);
        if include_rids {
            add(self.rtp_stream_id, EXTMAP_URI_RTP_STREAM_ID);
            add(
                self.repaired_rtp_stream_id,
                EXTMAP_URI_REPAIRED_RTP_STREAM_ID,
            );
        }
    }
}

fn extract_extmap(
    session_attrs: &[SDPAttribute],
    media_attrs: &[SDPAttribute],
    remote_direction: MediaDirection,
) -> NegotiatedExtMap {
    let mut out = NegotiatedExtMap::default();
    for attr in session_attrs.iter().chain(media_attrs.iter()) {
        if let Ok(ext) = ExtMap::try_from_attr(attr) {
            if ext
                .direction
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case("inactive"))
            {
                continue;
            }
            let Ok(id) = u8::try_from(ext.id) else {
                continue;
            };
            if id == 0 {
                continue;
            }
            // A peer may only use an RFC 8852 stream ID in a direction that
            // both the accepted media section and its extmap allow.
            if matches!(
                ext.uri.as_str(),
                EXTMAP_URI_RTP_STREAM_ID | EXTMAP_URI_REPAIRED_RTP_STREAM_ID
            ) && ext.direction.as_deref().is_some_and(|d| {
                !d.eq_ignore_ascii_case(MediaDirection::SendRecv.to_str())
                    && !d.eq_ignore_ascii_case(remote_direction.to_str())
            }) {
                continue;
            }
            match ext.uri.as_str() {
                EXTMAP_URI_MID => out.mid = Some(id),
                EXTMAP_URI_ABS_SEND_TIME => out.abs_send_time = Some(id),
                EXTMAP_URI_TRANSPORT_WIDE_CC => out.transport_wide_cc = Some(id),
                EXTMAP_URI_RTP_STREAM_ID => out.rtp_stream_id = Some(id),
                EXTMAP_URI_REPAIRED_RTP_STREAM_ID => out.repaired_rtp_stream_id = Some(id),
                _ => {}
            }
        }
    }
    out
}

fn supports_transport_cc(media: &SDPMediaDescription, pt: u8) -> bool {
    let pt_str = pt.to_string();
    media.attributes.iter().any(|attr| {
        RtcpFb::try_from_attr(attr).is_ok_and(|fb| {
            fb.fb_type.eq_ignore_ascii_case("transport-cc")
                && (fb.payload_type == "*" || fb.payload_type == pt_str)
        })
    })
}
