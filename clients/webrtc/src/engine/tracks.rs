//! Build exactly one media pipeline from the accepted SDP. The RTP mux is shared
//! by the tracks, while each decoder and simulcast packetizer has its own state.

use std::time::{Duration, Instant};

use rtp_adapter::{
    engine::{RtpEgressTrackEngine, RtpIngestTrackEngine},
    sdp::RtpTrackSpec,
};
use rtp_formats::{header::PayloadType, payload_types::RtpCodec};
use rtp_session::{
    fec::{AudioRedSender, FecReceiver, VideoFecMode, VideoFecSender},
    mux::RtpMuxedEngine,
    twcc::TwccReceiver,
};
use sdp_formats::{attributes::rtpmap::RtpMap, session::SDPMediaType};
use webrtc_proto::negotiate::{
    ClientNegotiatedSession, NegotiatedTrack, NegotiatedVideoFec, SessionRole,
};

use super::lineage::TrackLineageRing;
use crate::errors::WebRtcClientResult;

const RED_HEADER_OVERHEAD: usize = 12;
const FEC_NACK_HOLDOFF: Duration = Duration::from_millis(15);
const DEFAULT_VIDEO_FEC_GROUP: usize = 4;

pub(super) enum ClientMedia {
    Play(Box<Receiver>),
    Publish(Box<Publisher>),
}

pub(super) struct Receiver {
    pub(super) video: Option<RecvTrack>,
    pub(super) audio: Option<RecvTrack>,
    pub(super) twcc: TwccReceiver,
    pub(super) initial_pli_sent: bool,
}

pub(super) struct RecvTrack {
    pub(super) remote_ssrc: Option<u32>,
    pub(super) fec_rx: Option<FecReceiver>,
    pub(super) ingest: RtpIngestTrackEngine,
    pub(super) lineage: TrackLineageRing,
}

pub(super) struct Publisher {
    pub(super) pending: Option<super::whip::PendingFrame>,
    pub(super) layers: Vec<VideoLayer>,
    pub(super) audio: Option<RtpEgressTrackEngine>,
    pub(super) video_fec_tx: Option<VideoFecSender>,
    pub(super) audio_red_tx: Option<AudioRedSender>,
    pub(super) twcc_seq: u16,
    pub(super) frames_published: u64,
}

pub(super) struct VideoLayer {
    pub(super) rid: Option<String>,
    pub(super) rtx_ssrc: Option<u32>,
    pub(super) egress: RtpEgressTrackEngine,
}

impl ClientMedia {
    pub(super) fn receive_track(&mut self, video: bool) -> Option<&mut RecvTrack> {
        let Self::Play(rx) = self else { return None };
        if video {
            rx.video.as_mut()
        } else {
            rx.audio.as_mut()
        }
    }

    pub(super) fn new(
        now: Instant,
        negotiated: &ClientNegotiatedSession,
        mux: &mut RtpMuxedEngine,
        cname: &str,
        mtu: usize,
    ) -> WebRtcClientResult<Self> {
        let mut setup = TrackSetup { mux, cname };
        match negotiated.role {
            SessionRole::WhepPlay => Ok(Self::Play(Box::new(Receiver {
                video: negotiated
                    .video
                    .as_ref()
                    .map(|track| setup.receiver(track, negotiated.video_fec.is_some()))
                    .transpose()?,
                audio: negotiated
                    .audio
                    .as_ref()
                    .map(|track| setup.receiver(track, negotiated.audio_fec.is_some()))
                    .transpose()?,
                twcc: TwccReceiver::with_epoch(now),
                initial_pli_sent: false,
            }))),
            SessionRole::WhipPublish => {
                Ok(Self::Publish(Box::new(setup.publisher(negotiated, mtu)?)))
            }
        }
    }
}

struct TrackSetup<'a> {
    mux: &'a mut RtpMuxedEngine,
    cname: &'a str,
}

impl TrackSetup<'_> {
    fn register(&mut self, ssrc: u32, map: &RtpMap, bandwidth: u64, history: usize) {
        self.mux.add_track(
            ssrc,
            map.clock_rate,
            bandwidth,
            Some(self.cname.to_owned()),
            history,
        );
        self.mux
            .set_track_codec(ssrc, map.payload_type, &map.encoding_name);
    }

    fn receiver<C: Copy + Into<RtpCodec>>(
        &mut self,
        track: &NegotiatedTrack<C>,
        has_fec: bool,
    ) -> WebRtcClientResult<RecvTrack> {
        let params = RtpTrackSpec::negotiated(
            track.codec,
            track.payload_type,
            track.clock_rate,
            track.fmtp.as_deref(),
        )?;
        let (kind, bandwidth, capacity, wait_ms) = match track.codec.into() {
            RtpCodec::Video(_) => (SDPMediaType::Video, 2_000_000, 256, 200),
            RtpCodec::Audio(_) => (SDPMediaType::Audio, 128_000, 64, 120),
        };
        self.register(track.ssrc, &params.map, bandwidth, 16);
        if matches!(kind, SDPMediaType::Video) {
            if let Some(rtx) = track.rtx {
                self.mux
                    .configure_inbound_rtx(track.ssrc, rtx.payload_type, rtx.remote_ssrc);
            }
            if let Some(ssrc) = track.remote_ssrc {
                self.mux
                    .add_track(ssrc, params.map.clock_rate, bandwidth, None, 1);
                if has_fec {
                    self.mux.set_nack_holdoff(ssrc, FEC_NACK_HOLDOFF);
                }
            }
        }
        Ok(RecvTrack {
            remote_ssrc: track.remote_ssrc,
            fec_rx: has_fec.then(|| FecReceiver::new(track.remote_ssrc)),
            ingest: RtpIngestTrackEngine::from_sdp(
                kind,
                &params.map,
                params.fmtp.as_ref(),
                capacity,
                Duration::from_millis(wait_ms),
            )?,
            lineage: TrackLineageRing::default(),
        })
    }

    fn publisher(
        &mut self,
        negotiated: &ClientNegotiatedSession,
        mtu: usize,
    ) -> WebRtcClientResult<Publisher> {
        let mut layers = Vec::new();
        if let Some(v) = &negotiated.video {
            let params =
                RtpTrackSpec::negotiated(v.codec, v.payload_type, v.clock_rate, v.fmtp.as_deref())?;
            let mut add_layer =
                |rid: Option<String>, ssrc: u32, rtx_ssrc: Option<u32>| -> WebRtcClientResult<()> {
                    self.register(ssrc, &params.map, 2_500_000, 512);
                    let rtx_ssrc = if let Some((rtx, id)) = v.rtx.zip(rtx_ssrc) {
                        self.mux.configure_outbound_rtx(
                            ssrc,
                            id,
                            rtx.payload_type.try_into()?,
                            params.map.clock_rate,
                            Some(self.cname.to_owned()),
                        );
                        Some(id)
                    } else {
                        None
                    };
                    let mtu = negotiated.extmap.packetizer_mtu(
                        mtu,
                        &v.mid,
                        rid.as_deref(),
                        rtx_ssrc.is_some(),
                    )?;
                    layers.push(VideoLayer {
                        rid,
                        rtx_ssrc,
                        egress: params.packetizer(ssrc, mtu)?,
                    });
                    Ok(())
                };
            if v.simulcast_layers.len() >= 2 {
                for layer in &v.simulcast_layers {
                    if let Some(ssrc) = layer.ssrc {
                        add_layer(Some(layer.rid.clone()), ssrc, layer.rtx_ssrc)?;
                    }
                }
            } else {
                add_layer(None, v.ssrc, v.rtx.map(|r| r.ssrc))?;
            }
        }
        let video_fec_tx = match negotiated.video_fec {
            Some(NegotiatedVideoFec::FlexFec {
                payload_type, ssrc, ..
            }) => PayloadType::try_from(payload_type).ok().map(|pt| {
                VideoFecSender::new(
                    VideoFecMode::FlexFec {
                        payload_type: pt,
                        fec_ssrc: ssrc,
                        next_seq: 1,
                    },
                    DEFAULT_VIDEO_FEC_GROUP,
                )
            }),
            Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) => {
                match (
                    PayloadType::try_from(red_pt),
                    PayloadType::try_from(ulpfec_pt),
                ) {
                    (Ok(red_pt), Ok(ulpfec_pt)) => Some(VideoFecSender::new(
                        VideoFecMode::RedUlpFec { red_pt, ulpfec_pt },
                        DEFAULT_VIDEO_FEC_GROUP,
                    )),
                    _ => None,
                }
            }
            None => None,
        };
        let audio = if let Some(track) = &negotiated.audio {
            let params = RtpTrackSpec::negotiated(
                track.codec,
                track.payload_type,
                track.clock_rate,
                track.fmtp.as_deref(),
            )?;
            self.register(track.ssrc, &params.map, 128_000, 128);
            let red_overhead = if negotiated.audio_fec.is_some() {
                RED_HEADER_OVERHEAD
            } else {
                0
            };
            Some(params.packetizer(
                track.ssrc,
                negotiated.extmap.packetizer_mtu(
                    mtu.saturating_sub(red_overhead),
                    &track.mid,
                    None,
                    false,
                )?,
            )?)
        } else {
            None
        };
        let audio_red_tx = negotiated.audio_fec.and_then(|af| {
            PayloadType::try_from(af.red_pt)
                .ok()
                .map(|pt| AudioRedSender::new(pt, mtu, 1))
        });
        Ok(Publisher {
            pending: None,
            layers,
            audio,
            video_fec_tx,
            audio_red_tx,
            twcc_seq: 1,
            frames_published: 0,
        })
    }
}
