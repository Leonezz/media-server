//! SDP and SETUP negotiation. Routing tables only change after a track and
//! response have both been constructed successfully.
use std::{collections::HashMap, sync::Arc, time::Instant};

use rtp_adapter::sdp::RtpMediaParameters;
use rtsp_formats::{
    consts::status::RtspStatus,
    header::{
        RtspHeader,
        transport::{TransportCast, TransportHeader, TransportMode},
    },
    request::RtspRequest,
    response::RtspResponse,
    sdp_extension::control::RtspSDPControl,
};
use sdp_formats::{
    attributes::{SDPAttribute, rtpmap::RtpMap},
    builder::SdpBuilder,
    session::{SDPAddrType, SDPAttrManager, SDPMediaDescription, SDPMediaType, SDPNetType, Sdp},
};
use stream_center::events::StreamDescription;
use url::Url;

use super::{RtspEngineMode, RtspServerEngine, RtspTrackState};
use crate::{
    errors::{RtspServerError, RtspServerResult},
    obs::RtspTrackObs,
    rtsp_server_simple_response,
};

#[derive(Debug, Clone)]
pub struct RtspSetupPlan {
    pub is_record: bool,
    pub is_tcp: bool,
    pub client_ports: Option<(u16, u16)>,
    pub requested_interleaved: Option<(u8, u8)>,
    pub control_uri: String,
    pub media_sdp: SDPMediaDescription,
    pub rtpmap: RtpMap,
    pub transport: TransportHeader,
}

pub struct RtspSetupCommit {
    pub track_index: usize,
    pub is_tcp: bool,
    pub server_transport: TransportHeader,
    pub track_obs: Arc<RtspTrackObs>,
    pub response: RtspResponse,
}

#[derive(Default)]
pub(super) struct InterleavedChannels {
    routes: HashMap<u8, (usize, bool)>,
    next: u8,
}

impl InterleavedChannels {
    pub(super) fn lookup(&self, channel: u8) -> Option<(usize, bool)> {
        self.routes.get(&channel).copied()
    }

    fn available(&self, (rtp, rtcp): (u8, u8)) -> bool {
        !self.routes.contains_key(&rtp) && !self.routes.contains_key(&rtcp)
    }

    fn select(&self, requested: Option<(u8, u8)>) -> RtspServerResult<(u8, u8)> {
        if let Some(pair) = requested.filter(|&pair| self.available(pair)) {
            return Ok(pair);
        }
        // Search the finite channel space once, wrapping to reuse gaps left by
        // explicit assignments. An implicit pair always needs two channels.
        (self.next..u8::MAX)
            .chain(0..self.next)
            .map(|ch| (ch, ch + 1))
            .find(|&pair| self.available(pair))
            .ok_or_else(|| {
                RtspServerError::InvalidTransport("no available interleaved channel pair".into())
            })
    }

    fn register(&mut self, (rtp, rtcp): (u8, u8), track: usize) {
        self.routes.insert(rtp, (track, false));
        if rtp != rtcp {
            self.routes.insert(rtcp, (track, true));
        }
        if rtp.max(rtcp) >= self.next {
            self.next = rtp.max(rtcp).wrapping_add(1);
        }
    }
}

impl RtspServerEngine {
    /// Validate a `SETUP` request against the current session SDP and transport profile.
    pub fn prepare_setup(&self, request: &RtspRequest) -> Result<RtspSetupPlan, RtspResponse> {
        let Some(transport) = request.headers().transport() else {
            return Err(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        };
        let Some(profile) = transport.profile else {
            return Err(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        };
        if !profile.is_tcp() && !profile.is_udp() {
            return Err(rtsp_server_simple_response(
                RtspStatus::UnsupportedTransport,
            ));
        }

        let is_record = match transport.mode.first() {
            None | Some(TransportMode::Play) => false,
            Some(TransportMode::Record) => true,
            Some(TransportMode::Other(_)) => {
                return Err(rtsp_server_simple_response(
                    RtspStatus::UnsupportedTransport,
                ));
            }
        };

        match (is_record, self.mode) {
            (true, RtspEngineMode::PlaySetup | RtspEngineMode::Playing)
            | (false, RtspEngineMode::PublishSetup | RtspEngineMode::Recording) => {
                return Err(rtsp_server_simple_response(
                    RtspStatus::MethodNotValidInThisState,
                ));
            }
            _ => {}
        }

        let Some(ref sdp) = self.sdp else {
            return Err(rtsp_server_simple_response(RtspStatus::NotAcceptable));
        };

        let is_tcp = profile.is_tcp();
        let client_ports = if !is_tcp {
            let Some(ports) = transport.client_port else {
                return Err(rtsp_server_simple_response(
                    RtspStatus::UnsupportedTransport,
                ));
            };
            Some(ports)
        } else {
            None
        };

        let mut matched: Option<(String, SDPMediaDescription, RtpMap)> = None;
        for media in &sdp.media_description {
            let Some(control) = extract_media_control(media) else {
                continue;
            };
            if !control_matches_uri(&control, request.uri()) {
                continue;
            }
            let Some(rtpmap) = media.get_rtp_map() else {
                continue;
            };
            matched = Some((control.to_string(), media.clone(), rtpmap));
            break;
        }

        let Some((control_uri, media_sdp, rtpmap)) = matched else {
            return Err(rtsp_server_simple_response(RtspStatus::NotFound));
        };

        if !matches!(
            media_sdp.media_line.media_type,
            SDPMediaType::Audio | SDPMediaType::Video
        ) {
            return Err(rtsp_server_simple_response(RtspStatus::BadRequest));
        }

        Ok(RtspSetupPlan {
            is_record,
            is_tcp,
            client_ports,
            requested_interleaved: transport.interleaved,
            control_uri,
            media_sdp,
            rtpmap,
            transport,
        })
    }

    /// Commit a validated [`RtspSetupPlan`], instantiating its Sans-I/O [`RtpTrackEngine`](rtp_session::track_engine::RtpTrackEngine) and
    /// codec depacketizer/packetizer, registering interleaved channels (or UDP server ports),
    /// and building the `200 OK` `SETUP` response.
    pub fn commit_setup(
        &mut self,
        now: Instant,
        plan: RtspSetupPlan,
        local_ssrc: u32,
        new_session_id: String,
        udp_server_ports: Option<(u16, u16)>,
        initial_rtcp_jitter: f64,
    ) -> RtspServerResult<RtspSetupCommit> {
        let mut server_transport = plan.transport.clone();
        server_transport.cast.get_or_insert(TransportCast::Unicast);

        let interleaved = if plan.is_tcp {
            let (rtp_ch, rtcp_ch) = self
                .interleaved_channels
                .select(plan.requested_interleaved)?;
            server_transport.interleaved = Some((rtp_ch, rtcp_ch));
            server_transport.server_port = None;
            Some((rtp_ch, rtcp_ch))
        } else {
            let Some(ports) = udp_server_ports else {
                return Err(RtspServerError::InvalidTransport(
                    "UDP SETUP commit requires bound server_port pair".to_owned(),
                ));
            };
            server_transport.server_port = Some(ports);
            None
        };

        let track = RtspTrackState::new(
            &plan,
            &server_transport,
            self.anchor.reanchor_at(now),
            local_ssrc,
            initial_rtcp_jitter,
        )?;
        let sid = self.session_id.as_deref().unwrap_or(&new_session_id);
        let timeout_secs = self.timeout_ms / 1000;
        let response = RtspResponse::builder()
            .header(RtspHeader::Transport, format!("{}", server_transport))
            .header(RtspHeader::Session, format!("{};timeout={}", sid, timeout_secs))
            .header(RtspHeader::AcceptRanges, "npt")
            .header(
                RtspHeader::MediaProperties,
                "Random Access: No-Seeking, Content Modifications: TimeProgressing, Retention: Time-Duration=0.0",
            )
            .ok()
            .build()?;

        let track_obs = Arc::clone(track.observer());
        let track_index = self.tracks.len();
        if let Some(pair) = interleaved {
            self.interleaved_channels.register(pair, track_index);
        }
        self.tracks.push(track);
        self.session_id.get_or_insert(new_session_id);
        if self.mode == RtspEngineMode::Idle {
            self.mode = if plan.is_record {
                RtspEngineMode::PublishSetup
            } else {
                RtspEngineMode::PlaySetup
            };
        }
        Ok(RtspSetupCommit {
            track_index,
            is_tcp: plan.is_tcp,
            server_transport,
            track_obs,
            response,
        })
    }
}

/// Pure function building an RFC 8866 / RFC 2326 `DESCRIBE` SDP across all 7 supported codecs
/// (`H.264`, `HEVC`, `VP8`, `VP9`, `AV1`, `AAC`, `Opus`).
pub fn build_describe_sdp(media_description: &StreamDescription) -> RtspServerResult<Sdp> {
    let mut sdp_builder = SdpBuilder::new()
        .version(0)
        .origin_user_name("-".to_owned())
        .origin_session_id(0)
        .origin_session_version(0)
        .origin_net_type(SDPNetType::IN)
        .origin_addr_type(SDPAddrType::IP4)
        .origin_unicast_address("0.0.0.0".to_owned())
        .session_name(format!("{}", media_description.stream_id))
        .attribute_extension(RtspSDPControl::Asterisk)
        .time_info(0, 0, vec![]);

    if media_description.has_audio
        && let Some(ref audio_config) = media_description.audio_config
    {
        let audio = RtpMediaParameters::from_audio_config(audio_config)?
            .into_rtp_avp_media()
            .attribute_extension(RtspSDPControl::Relative("control=audio".to_owned()))
            .build();
        sdp_builder = sdp_builder.media_description(audio);
    }

    if media_description.has_video
        && let Some(ref video_config) = media_description.video_config
    {
        let video = RtpMediaParameters::from_video_config(video_config)?
            .into_rtp_avp_media()
            .attribute_extension(RtspSDPControl::Relative("control=video".to_owned()))
            .build();
        sdp_builder = sdp_builder.media_description(video);
    }

    Ok(sdp_builder.build())
}

fn extract_media_control(media: &SDPMediaDescription) -> Option<RtspSDPControl> {
    if let Some(ctrl) = media.get_extension_attr::<RtspSDPControl>() {
        return Some(ctrl);
    }
    media.attributes.iter().find_map(|attr| {
        if let SDPAttribute::Trivial(trivial) = attr
            && trivial.name == "control"
        {
            RtspSDPControl::try_from(trivial).ok()
        } else {
            None
        }
    })
}

fn control_matches_uri(control: &RtspSDPControl, uri: &Url) -> bool {
    match control {
        RtspSDPControl::Absolute(ctrl_url) => {
            ctrl_url.path() == uri.path() || ctrl_url.as_str() == uri.as_str()
        }
        RtspSDPControl::Relative(rel) => {
            uri.path().contains(rel.as_str()) || uri.as_str().ends_with(rel.as_str())
        }
        RtspSDPControl::Asterisk => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_selection_wraps_and_reports_exhaustion_without_replacing_tracks() {
        let mut channels = InterleavedChannels::default();
        channels.register((254, 255), 127);
        assert_eq!(channels.select(Some((254, 255))).unwrap(), (0, 1));
        for track in 0..127 {
            let pair = channels.select(None).unwrap();
            assert_eq!(pair, (track * 2, track * 2 + 1));
            channels.register(pair, track.into());
        }
        assert!(matches!(
            channels.select(None),
            Err(RtspServerError::InvalidTransport(_))
        ));
        assert_eq!(channels.lookup(255), Some((127, true)));
        assert_eq!(channels.lookup(0), Some((0, false)));
    }
}
