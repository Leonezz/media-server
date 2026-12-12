//! Build exactly one media pipeline from the accepted SDP. The RTP mux is shared
//! by the tracks, while each decoder and simulcast packetizer has its own state.

use std::time::{Duration, Instant};

use rtp_adapter::engine::{RtpEgressTrackEngine, RtpIngestTrackEngine};
use rtp_formats::payload_types::RtpCodec;
use rtp_session::{mux::RtpMuxedEngine, twcc::TwccReceiver};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    session::SDPMediaType,
};
use webrtc_proto::negotiate::{ClientNegotiatedSession, NegotiatedTrack, SessionRole};

use super::lineage::TrackLineageRing;
use crate::errors::WebRtcClientResult;

pub(super) enum ClientMedia {
    Play(Box<Receiver>),
    Publish(Publisher),
}

pub(super) struct Receiver {
    pub(super) video: Option<RecvTrack>,
    pub(super) audio: Option<RecvTrack>,
    pub(super) twcc: TwccReceiver,
    pub(super) initial_pli_sent: bool,
}

pub(super) struct RecvTrack {
    pub(super) remote_ssrc: Option<u32>,
    pub(super) ingest: RtpIngestTrackEngine,
    pub(super) lineage: TrackLineageRing,
}

pub(super) struct Publisher {
    pub(super) layers: Vec<VideoLayer>,
    pub(super) audio: Option<RtpEgressTrackEngine>,
    pub(super) twcc_seq: u16,
}

pub(super) struct VideoLayer {
    pub(super) rid: Option<String>,
    pub(super) rtx_ssrc: Option<u32>,
    pub(super) egress: RtpEgressTrackEngine,
    pub(super) last_ts_ms: Option<u64>,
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
                    .map(|track| setup.receiver(track))
                    .transpose()?,
                audio: negotiated
                    .audio
                    .as_ref()
                    .map(|track| setup.receiver(track))
                    .transpose()?,
                twcc: TwccReceiver::with_epoch(now),
                initial_pli_sent: false,
            }))),
            SessionRole::WhipPublish => Ok(Self::Publish(setup.publisher(negotiated, mtu)?)),
        }
    }
}

struct RtpParameters {
    map: RtpMap,
    fmtp: Option<FormatParameters>,
}

impl RtpParameters {
    fn new<C: Copy + Into<RtpCodec>>(track: &NegotiatedTrack<C>) -> Self {
        let codec = track.codec.into();
        Self {
            map: RtpMap {
                payload_type: track.payload_type,
                encoding_name: codec.as_sdp_name().to_owned(),
                clock_rate: u64::from(track.clock_rate),
                encoding_params: match codec {
                    RtpCodec::Audio(a) => a.rtp_channels().map(u64::from),
                    RtpCodec::Video(_) => None,
                },
            },
            fmtp: track.fmtp.as_ref().map(|params| FormatParameters {
                fmt: track.payload_type,
                params: params.clone(),
            }),
        }
    }

    fn packetizer(&self, ssrc: u32, mtu: usize) -> WebRtcClientResult<RtpEgressTrackEngine> {
        Ok(RtpEgressTrackEngine::from_sdp(
            ssrc,
            &self.map,
            self.fmtp.as_ref(),
            mtu,
        )?)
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
    ) -> WebRtcClientResult<RecvTrack> {
        let params = RtpParameters::new(track);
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
            }
        }
        Ok(RecvTrack {
            remote_ssrc: track.remote_ssrc,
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
            let params = RtpParameters::new(v);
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
                    layers.push(VideoLayer {
                        rid,
                        rtx_ssrc,
                        egress: params.packetizer(ssrc, mtu)?,
                        last_ts_ms: None,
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
        let audio = if let Some(track) = &negotiated.audio {
            let params = RtpParameters::new(track);
            self.register(track.ssrc, &params.map, 128_000, 128);
            Some(params.packetizer(track.ssrc, mtu)?)
        } else {
            None
        };
        Ok(Publisher {
            layers,
            audio,
            twcc_seq: 1,
        })
    }
}
