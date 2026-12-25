//! ICE credentials, candidates, fingerprint and DTLS role of the remote description.

use sdp_formats::{attributes::extension::SdpAttributeExtension, session::Sdp};
use webrtc_formats::sdp_extension::{
    rfc8122::{Fingerprint, Setup, SetupRole},
    rfc8445::{Candidate, IceLite, IceOptions, IcePwd, IceUfrag},
};

use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

#[derive(Clone, Copy)]
pub(super) enum RemoteKind {
    ServerOffer,
    ClientOffer(super::SessionRole),
    ServerAnswer,
    ClientAnswer,
}

pub(super) struct RemoteTransport {
    pub ufrag: String,
    pub pwd: String,
    pub fingerprint: Option<String>,
    pub candidates: Vec<Candidate>,
    pub ice_lite: bool,
    pub trickle: bool,
    pub local_setup: SetupRole,
}

impl RemoteTransport {
    pub fn read(sdp: &Sdp, kind: RemoteKind) -> WebRtcProtoResult<Self> {
        let name = match kind {
            RemoteKind::ClientOffer(_) => "offer",
            RemoteKind::ServerOffer => "server offer",
            RemoteKind::ClientAnswer => "client answer",
            RemoteKind::ServerAnswer => "server answer",
        };
        let missing =
            |attribute| WebRtcProtoError::Negotiation(format!("{name} missing a={attribute}"));
        let ufrag = find_attr::<IceUfrag>(sdp)
            .ok_or_else(|| missing("ice-ufrag"))?
            .0;
        let pwd = find_attr::<IcePwd>(sdp)
            .ok_or_else(|| missing("ice-pwd"))?
            .0;
        let fingerprint = find_sha256_fingerprint(sdp);
        if fingerprint.is_none() && !matches!(kind, RemoteKind::ClientOffer(_)) {
            return Err(missing("fingerprint"));
        }
        let local_setup = match find_attr::<Setup>(sdp).map(|s| s.0) {
            Some(SetupRole::Passive) => SetupRole::Active,
            Some(SetupRole::Active) => SetupRole::Passive,
            None => match kind {
                RemoteKind::ClientOffer(_) | RemoteKind::ClientAnswer => SetupRole::Passive,
                RemoteKind::ServerOffer | RemoteKind::ServerAnswer => SetupRole::Active,
            },
            Some(SetupRole::Actpass) if matches!(kind, RemoteKind::ClientOffer(_)) => {
                SetupRole::Passive
            }
            Some(SetupRole::Actpass) if matches!(kind, RemoteKind::ServerOffer) => {
                SetupRole::Active
            }
            Some(other) => {
                return Err(WebRtcProtoError::Negotiation(format!(
                    "invalid {name} a=setup:{other:?}"
                )));
            }
        };
        Ok(Self {
            ufrag,
            pwd,
            fingerprint,
            candidates: extract_candidates(sdp),
            ice_lite: find_attr::<IceLite>(sdp).is_some(),
            trickle: find_attr::<IceOptions>(sdp).is_some_and(|o| o.has_trickle()),
            local_setup,
        })
    }
}

fn extract_candidates(sdp: &Sdp) -> Vec<Candidate> {
    sdp.attributes
        .iter()
        .chain(
            sdp.media_description
                .iter()
                .flat_map(|m| m.attributes.iter()),
        )
        .filter_map(|a| Candidate::try_from_attr(a).ok())
        .collect()
}

fn find_sha256_fingerprint(sdp: &Sdp) -> Option<String> {
    let all_fps = sdp
        .attributes
        .iter()
        .chain(
            sdp.media_description
                .iter()
                .flat_map(|m| m.attributes.iter()),
        )
        .filter_map(|a| Fingerprint::try_from_attr(a).ok());

    let mut fallback = None;
    for fp in all_fps {
        if fp.hash_func.eq_ignore_ascii_case("sha-256") {
            return Some(fp.value);
        }
        if fallback.is_none() {
            fallback = Some(fp.value);
        }
    }
    fallback
}

fn find_attr<T: SdpAttributeExtension>(sdp: &Sdp) -> Option<T> {
    if let Some(v) = sdp.attributes.iter().find_map(|a| T::try_from_attr(a).ok()) {
        return Some(v);
    }
    sdp.media_description
        .iter()
        .flat_map(|m| m.attributes.iter())
        .find_map(|a| T::try_from_attr(a).ok())
}
