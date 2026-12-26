//! Stream and track identity from MSID, SSRC groups and simulcast declarations.

use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use sdp_formats::{
    attributes::extension::SdpAttributeExtension,
    session::{SDPMediaDescription, Sdp},
};
use webrtc_formats::sdp_extension::{
    rfc5576::{Ssrc, SsrcGroup, SsrcGroupSemantics},
    rfc8830::{Msid, MsidSemantic, sanitize_msid_token},
    rfc8851::{Rid, RidDirection},
    rfc8853::Simulcast,
};

use super::{MAX_SIMULCAST_LAYERS, NegotiatedSimulcastLayer, NegotiatedTrack};

pub(super) fn remote_msid_semantic(
    sdp: &Sdp,
    video: Option<&NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<&NegotiatedTrack<RtpAudioCodec>>,
) -> MsidSemantic {
    sdp.attributes
        .iter()
        .find_map(|a| MsidSemantic::try_from_attr(a).ok())
        .unwrap_or_else(|| collect_tracks_msid_semantic(video, audio))
}

pub(super) fn extract_media_msids(
    media: &SDPMediaDescription,
    primary_ssrc: Option<u32>,
) -> Vec<Msid> {
    let mut out = Vec::new();
    for attr in &media.attributes {
        if let Ok(msid) = Msid::try_from_attr(attr)
            && !out.contains(&msid)
        {
            out.push(msid);
        }
    }
    if !out.is_empty() {
        return out;
    }

    for attr in &media.attributes {
        if let Ok(ssrc_attr) = Ssrc::try_from_attr(attr)
            && primary_ssrc.is_none_or(|primary| ssrc_attr.id == primary)
            && let Some(msid) = ssrc_attr.parse_msid()
            && !out.contains(&msid)
        {
            out.push(msid);
        }
    }
    out
}

pub(super) fn resolve_outbound_msids(
    upstream_msids: &[Msid],
    default_stream_id: Option<&str>,
    cname: &str,
    default_track_id: &str,
) -> Vec<Msid> {
    if !upstream_msids.is_empty() {
        let sanitized_track = sanitize_msid_token(default_track_id, "track0");
        let mut resolved = Vec::with_capacity(upstream_msids.len());
        for m in upstream_msids {
            let id = if m.is_no_stream() {
                "-".to_owned()
            } else {
                sanitize_msid_token(&m.id, "yams-stream")
            };
            let appdata = Some(
                m.appdata
                    .as_deref()
                    .map(|t| sanitize_msid_token(t, &sanitized_track))
                    .unwrap_or_else(|| sanitized_track.clone()),
            );
            let candidate = Msid::new(id, appdata);
            if !resolved.contains(&candidate) {
                resolved.push(candidate);
            }
        }
        return resolved;
    }

    let stream_id = default_stream_id
        .map(|s| sanitize_msid_token(s, "yams-stream"))
        .unwrap_or_else(|| sanitize_msid_token(cname, "yams-stream"));
    let track_id = sanitize_msid_token(default_track_id, "track0");
    vec![Msid::with_track(stream_id, track_id)]
}

pub(super) fn collect_tracks_msid_semantic(
    video: Option<&NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<&NegotiatedTrack<RtpAudioCodec>>,
) -> MsidSemantic {
    let iter = video
        .into_iter()
        .flat_map(|t| t.msids.iter())
        .chain(audio.into_iter().flat_map(|t| t.msids.iter()));
    MsidSemantic::wms_from_msids(iter)
}

pub(super) fn extract_simulcast_info(
    media: &SDPMediaDescription,
) -> (Vec<Rid>, Option<Simulcast>, Vec<NegotiatedSimulcastLayer>) {
    let mut rids: Vec<Rid> = media
        .attributes
        .iter()
        .filter_map(|a| Rid::try_from_attr(a).ok())
        .filter(|r| r.direction == RidDirection::Send)
        .collect();
    let mut simulcast = media
        .attributes
        .iter()
        .find_map(|a| Simulcast::try_from_attr(a).ok());

    let fid_pairs: Vec<(u32, u32)> = media
        .attributes
        .iter()
        .filter_map(|a| SsrcGroup::try_from_attr(a).ok())
        .filter_map(|g| g.fid_pair())
        .collect();
    let fec_fr_pairs: Vec<(u32, u32)> = media
        .attributes
        .iter()
        .filter_map(|a| SsrcGroup::try_from_attr(a).ok())
        .filter_map(|g| {
            (g.semantics == SsrcGroupSemantics::FecFr && g.ssrcs.len() == 2)
                .then_some((g.ssrcs[0], g.ssrcs[1]))
        })
        .collect();
    let sim_ssrcs: Vec<u32> = media
        .attributes
        .iter()
        .filter_map(|a| SsrcGroup::try_from_attr(a).ok())
        .find(|g| g.semantics == SsrcGroupSemantics::Sim)
        .map(|g| g.ssrcs)
        .unwrap_or_default();

    let mut layers = Vec::new();
    if let Some(ref mut sc) = simulcast {
        // Advertise exactly the slots we registered. Preserve the original slot
        // index for SIM/FID bindings even when an undeclared RID is skipped.
        let offered = std::mem::take(&mut sc.send);
        sc.recv.clear();
        for (idx, mut slot) in offered.into_iter().take(MAX_SIMULCAST_LAYERS).enumerate() {
            slot.alternatives.truncate(1);
            let Some(alt) = slot.alternatives.first() else {
                continue;
            };
            let Some(rid_meta) = rids.iter().find(|r| r.id == alt.rid) else {
                continue;
            };
            if layers
                .iter()
                .any(|layer: &NegotiatedSimulcastLayer| layer.rid == alt.rid)
            {
                continue;
            }
            let ssrc = sim_ssrcs.get(idx).copied();
            let rtx_ssrc = ssrc.and_then(|s| {
                fid_pairs
                    .iter()
                    .find_map(|&(prim, rtx)| (prim == s).then_some(rtx))
            });
            let fec_ssrc = ssrc.and_then(|s| {
                fec_fr_pairs
                    .iter()
                    .find_map(|&(prim, fec)| (prim == s).then_some(fec))
            });
            layers.push(NegotiatedSimulcastLayer {
                rid: alt.rid.clone(),
                paused: alt.paused,
                max_width: rid_meta.max_width(),
                max_height: rid_meta.max_height(),
                max_br: rid_meta.max_br(),
                ssrc,
                rtx_ssrc,
                fec_ssrc,
            });
            sc.send.push(slot);
        }
        rids.retain(|rid| layers.iter().any(|layer| layer.rid == rid.id));
        if sc.send.is_empty() {
            simulcast = None;
        }
    } else if sim_ssrcs.len() >= 2 {
        const DEFAULT_NAMES: [&str; 3] = ["h", "m", "l"];
        for (idx, &ssrc) in sim_ssrcs.iter().take(MAX_SIMULCAST_LAYERS).enumerate() {
            let rid = DEFAULT_NAMES
                .get(idx)
                .map(|s| (*s).to_owned())
                .unwrap_or_else(|| format!("layer{}", idx));
            let rtx_ssrc = fid_pairs
                .iter()
                .find_map(|&(prim, rtx)| (prim == ssrc).then_some(rtx));
            let fec_ssrc = fec_fr_pairs
                .iter()
                .find_map(|&(prim, fec)| (prim == ssrc).then_some(fec));
            layers.push(NegotiatedSimulcastLayer {
                rid,
                paused: false,
                max_width: None,
                max_height: None,
                max_br: None,
                ssrc: Some(ssrc),
                rtx_ssrc,
                fec_ssrc,
            });
        }
    }

    if simulcast.is_none() {
        rids.clear();
    }
    (rids, simulcast, layers)
}

pub(super) fn extract_media_ssrcs(media: &SDPMediaDescription) -> (Option<u32>, Option<u32>) {
    for attr in &media.attributes {
        if let Ok(group) = SsrcGroup::try_from_attr(attr)
            && let Some((primary, rtx)) = group.fid_pair()
        {
            return (Some(primary), Some(rtx));
        }
    }
    let first_ssrc = media
        .attributes
        .iter()
        .find_map(|a| Ssrc::try_from_attr(a).ok())
        .map(|s| s.id);
    (first_ssrc, None)
}

pub(super) fn extract_fec_fr_ssrc(
    media: &SDPMediaDescription,
    primary_ssrc: Option<u32>,
) -> Option<u32> {
    media.attributes.iter().find_map(|attr| {
        let group = SsrcGroup::try_from_attr(attr).ok()?;
        if group.semantics == SsrcGroupSemantics::FecFr && group.ssrcs.len() == 2 {
            let matches_primary = primary_ssrc.is_none_or(|p| p == group.ssrcs[0]);
            matches_primary.then_some(group.ssrcs[1])
        } else {
            None
        }
    })
}
