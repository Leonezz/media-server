//! ICE credentials, candidates, fingerprint and DTLS role of the remote description.

use sdp_formats::{
    attributes::{SDPAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
    session::{SDPMediaDescription, Sdp},
};
use webrtc_formats::sdp_extension::{
    rfc8122::{Fingerprint, Setup, SetupRole},
    rfc8445::{
        Candidate, IceCredentialAttributes, IceLite, IceOptions, IcePwd, IceUfrag,
        ScopedIceCredentials,
    },
    rfc8843::Group,
};

use crate::{
    errors::{WebRtcProtoError, WebRtcProtoResult},
    ice::IceCredentials,
};

#[derive(Clone, Copy)]
pub(super) enum RemoteKind {
    ServerOffer,
    ClientOffer(super::SessionRole),
    ServerAnswer,
    ClientAnswer,
}

/// Everything the endpoint will use for the single negotiated transport.
pub(super) struct SelectedTransport {
    pub bundle_tag: String,
    pub credentials: IceCredentials,
    pub candidates: Vec<Candidate>,
    pub fingerprint: Option<String>,
    pub ice_lite: bool,
    pub trickle: bool,
    pub local_setup: SetupRole,
}

/// Only peer-wide properties are known before media selection.
pub(super) struct RemoteTransport {
    pub ice_lite: bool,
    kind: RemoteKind,
    bundle_mids: Option<Vec<String>>,
}

impl RemoteTransport {
    pub fn read(sdp: &Sdp, kind: RemoteKind) -> WebRtcProtoResult<Self> {
        let mut bundle_mids = None;
        for attr in &sdp.attributes {
            if attr.name().eq_ignore_ascii_case(Group::attr_name()) {
                let group = Group::try_from_attr(attr)?;
                if group.is_bundle() && bundle_mids.replace(group.mids).is_some() {
                    // WHIP and WHEP use one ICE/DTLS transport. A second
                    // group cannot share the first group's credentials.
                    return Err(WebRtcProtoError::Negotiation(
                        "multiple BUNDLE groups require separate transports".into(),
                    ));
                }
            }
        }
        // ICE Lite is a peer property needed at preflight. Keep accepting
        // peers that repeat the session marker on a media section.
        let ice_lite = sdp
            .attributes
            .iter()
            .chain(sdp.media_description.iter().flat_map(|m| &m.attributes))
            .any(|a| IceLite::try_from_attr(a).is_ok());
        Ok(Self {
            kind,
            ice_lite,
            bundle_mids,
        })
    }

    pub fn bundle_contains_mid(&self, mid: &str) -> bool {
        self.bundle_mids.is_none() || self.groups_mid(mid)
    }

    pub fn groups_mid(&self, mid: &str) -> bool {
        self.bundle_mids
            .as_ref()
            .is_some_and(|mids| mids.iter().any(|m| m == mid))
    }

    pub fn is_bundle_tag(&self, mid: &str) -> bool {
        self.bundle_mids
            .as_ref()
            .and_then(|mids| mids.first())
            .is_some_and(|tag| tag == mid)
    }

    /// RFC 9143 §§7.3.1, 7.4 and 10. An initial offer may describe different
    /// transports. Resolve ICE and DTLS together after media selection.
    pub fn select_transport<'a>(
        &self,
        sdp: &Sdp,
        accepted: impl Iterator<Item = (&'a str, &'a SDPMediaDescription)> + Clone,
    ) -> WebRtcProtoResult<SelectedTransport> {
        // Zero-port bundle-only sections can carry media but cannot be the tag.
        let sections = accepted.filter(|(_, media)| media.media_line.port.port != 0);
        let (tag, selected) = match &self.bundle_mids {
            Some(mids) => sections
                .clone()
                .filter_map(|(mid, media)| {
                    mids.iter()
                        .position(|m| m == mid)
                        .map(|rank| (rank, mid, media))
                })
                .min_by_key(|(rank, ..)| *rank)
                .map(|(_, mid, media)| (mid, media)),
            None => sections.clone().next(),
        }
        .ok_or_else(|| {
            WebRtcProtoError::Negotiation("no accepted nonzero-port BUNDLE tag".into())
        })?;

        let defaults = credential_attributes(&sdp.attributes)?;
        let effective = |media: &SDPMediaDescription| -> WebRtcProtoResult<_> {
            Ok(ScopedIceCredentials {
                session: defaults.clone(),
                media: credential_attributes(&media.attributes)?,
            }
            .into_effective())
        };
        let selected_credentials = effective(selected)?;
        let mut candidates: Vec<_> = candidates_from(selected).collect();
        for (mid, media) in sections {
            if mid == tag {
                continue;
            }
            // A single ICE agent cannot serve distinct unbundled transports.
            // Within BUNDLE prefer the tag. Some peers put the only candidates
            // on another accepted member with the very same ICE generation.
            if !self.groups_mid(mid) {
                if effective(media)? != selected_credentials {
                    return Err(WebRtcProtoError::Negotiation(
                        "independent ICE transports require separate sessions".into(),
                    ));
                }
            } else if candidates.is_empty() && effective(media)? == selected_credentials {
                candidates.extend(candidates_from(media));
            }
        }
        let (Some(ufrag), Some(pwd)) =
            (selected_credentials.ice_ufrag, selected_credentials.ice_pwd)
        else {
            return Err(WebRtcProtoError::Negotiation(
                "selected ICE transport missing credentials".into(),
            ));
        };
        let (fingerprint, local_setup) = dtls_parameters(sdp, selected, self.kind)?;
        let trickle = effective_attributes::<IceOptions>(sdp, selected)
            .next()
            .transpose()?
            .is_some_and(|o| o.has_trickle());
        Ok(SelectedTransport {
            bundle_tag: tag.to_owned(),
            credentials: IceCredentials { ufrag, pwd },
            candidates,
            fingerprint,
            local_setup,
            ice_lite: self.ice_lite,
            trickle,
        })
    }
}

fn credential_attributes(
    attributes: &[SDPAttribute],
) -> WebRtcProtoResult<IceCredentialAttributes> {
    let mut credentials = IceCredentialAttributes::default();
    for attr in attributes {
        let (slot, value) = match attr.name() {
            name if name == IceUfrag::attr_name() => {
                (&mut credentials.ice_ufrag, IceUfrag::try_from_attr(attr)?.0)
            }
            name if name == IcePwd::attr_name() => {
                (&mut credentials.ice_pwd, IcePwd::try_from_attr(attr)?.0)
            }
            _ => continue,
        };
        if value.is_empty() || slot.replace(value).is_some() {
            return Err(WebRtcProtoError::Negotiation(format!(
                "empty or repeated a={}",
                attr.name()
            )));
        }
    }
    Ok(credentials)
}

fn candidates_from(media: &SDPMediaDescription) -> impl Iterator<Item = Candidate> {
    media
        .attributes
        .iter()
        .filter_map(|a| Candidate::try_from_attr(a).ok())
}

// Resolve each attribute separately. In particular, RFC 8122 §5 makes
// the media fingerprint set replace the entire session set, before the
// existing hash preference is applied.
fn effective_attributes<'a, T: SdpAttributeExtension>(
    sdp: &'a Sdp,
    selected: &'a SDPMediaDescription,
) -> impl Iterator<Item = Result<T, SDPError>> {
    let attributes = if selected.attributes.iter().any(T::match_attribute) {
        &selected.attributes
    } else {
        &sdp.attributes
    };
    attributes
        .iter()
        .filter(|a| T::match_attribute(a))
        .map(T::try_from_attr)
}

fn dtls_parameters(
    sdp: &Sdp,
    selected: &SDPMediaDescription,
    kind: RemoteKind,
) -> WebRtcProtoResult<(Option<String>, SetupRole)> {
    let name = match kind {
        RemoteKind::ClientOffer(_) => "offer",
        RemoteKind::ServerOffer => "server offer",
        RemoteKind::ClientAnswer => "client answer",
        RemoteKind::ServerAnswer => "server answer",
    };
    let mut fingerprint = None;
    for fp in effective_attributes::<Fingerprint>(sdp, selected) {
        let fp = fp?;
        if fp.hash_func.eq_ignore_ascii_case("sha-256") {
            fingerprint = Some(fp.value);
            break;
        }
        fingerprint.get_or_insert(fp.value);
    }
    if fingerprint.is_none() && !matches!(kind, RemoteKind::ClientOffer(_)) {
        return Err(WebRtcProtoError::Negotiation(format!(
            "{name} missing a=fingerprint"
        )));
    }
    let setup = effective_attributes::<Setup>(sdp, selected)
        .next()
        .transpose()?;
    let local_setup = match setup.map(|s| s.0) {
        Some(SetupRole::Passive) => SetupRole::Active,
        Some(SetupRole::Active) => SetupRole::Passive,
        None => match kind {
            RemoteKind::ClientOffer(_) | RemoteKind::ClientAnswer => SetupRole::Passive,
            RemoteKind::ServerOffer | RemoteKind::ServerAnswer => SetupRole::Active,
        },
        Some(SetupRole::Actpass) if matches!(kind, RemoteKind::ClientOffer(_)) => {
            SetupRole::Passive
        }
        Some(SetupRole::Actpass) if matches!(kind, RemoteKind::ServerOffer) => SetupRole::Active,
        Some(other) => {
            return Err(WebRtcProtoError::Negotiation(format!(
                "invalid {name} a=setup:{other:?}"
            )));
        }
    };
    Ok((fingerprint, local_setup))
}
