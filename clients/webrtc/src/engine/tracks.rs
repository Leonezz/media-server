//! Build exactly one media pipeline from the accepted SDP. The RTP mux is shared
//! by the tracks, while each decoder and simulcast packetizer has its own state.

use std::time::{Duration, Instant, SystemTime};
use yams_diagnostics::FailureCount;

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

const FLEXFEC_HEADER_OVERHEAD: usize = 32;
const RED_ULPFEC_HEADER_OVERHEAD: usize = 20;
const AUDIO_RED_OVERHEAD: usize = 12;
const FEC_NACK_HOLDOFF: Duration = Duration::from_millis(15);
const DEFAULT_VIDEO_FEC_GROUP: usize = 4;

pub(super) enum ClientMedia {
    Play(Box<Receiver>),
    Publish(Box<Publisher>),
}

pub(super) struct Receiver {
    pub(super) video: Option<RecvTrack>,
    pub(super) audio: Option<RecvTrack>,
    pub(super) fec_failures: FailureCount,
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
    pub(super) audio_red_tx: Option<AudioRedSender>,
    pub(super) fec_failures: FailureCount,
    pub(super) audio_dtmf: Option<rtp_formats::codec::telephone_event::RtpDtmfPacketizer>,
    pub(super) twcc_seq: u16,
    pub(super) frames_published: u64,
}

pub(super) struct VideoLayer {
    pub(super) rid: Option<String>,
    pub(super) rtx_ssrc: Option<u32>,
    pub(super) fec_ssrc: Option<u32>,
    pub(super) egress: RtpEgressTrackEngine,
    pub(super) video_fec_tx: Option<VideoFecSender>,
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
                fec_failures: FailureCount::default(),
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
        let mut ingest = RtpIngestTrackEngine::from_sdp(
            kind.clone(),
            &params.map,
            params.fmtp.as_ref(),
            capacity,
            Duration::from_millis(wait_ms),
        )?;
        if matches!(kind, SDPMediaType::Audio)
            && let Some(te) = track.telephone_event
            && te.payload_type != track.payload_type
        {
            ingest = ingest.with_telephone_event_pt(te.payload_type, te.clock_rate);
        }
        Ok(RecvTrack {
            remote_ssrc: track.remote_ssrc,
            fec_rx: has_fec
                .then(|| FecReceiver::new(track.remote_ssrc).with_media_pt(track.payload_type)),
            ingest,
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
            let make_layer_fec =
                |layer_idx: usize,
                 preferred_fec_ssrc: Option<u32>,
                 used_ssrcs: &[u32]|
                 -> WebRtcClientResult<(Option<VideoFecSender>, Option<u32>)> {
                    match negotiated.video_fec {
                        Some(NegotiatedVideoFec::FlexFec {
                            payload_type, ssrc, ..
                        }) => {
                            let pt = PayloadType::try_from(payload_type)
                                .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
                            let mut fec_ssrc = preferred_fec_ssrc
                                .unwrap_or_else(|| ssrc.wrapping_add(layer_idx as u32));
                            while fec_ssrc == 0 || used_ssrcs.contains(&fec_ssrc) {
                                fec_ssrc = fec_ssrc.wrapping_add(1);
                            }
                            Ok((
                                Some(VideoFecSender::new(
                                    VideoFecMode::FlexFec {
                                        payload_type: pt,
                                        fec_ssrc,
                                        next_seq: 1,
                                    },
                                    DEFAULT_VIDEO_FEC_GROUP,
                                )),
                                Some(fec_ssrc),
                            ))
                        }
                        Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) => {
                            let red_pt = PayloadType::try_from(red_pt)
                                .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
                            let ulpfec_pt = PayloadType::try_from(ulpfec_pt)
                                .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
                            Ok((
                                Some(VideoFecSender::new(
                                    VideoFecMode::RedUlpFec { red_pt, ulpfec_pt },
                                    DEFAULT_VIDEO_FEC_GROUP,
                                )),
                                None,
                            ))
                        }
                        None => Ok((None, None)),
                    }
                };
            let mut used_ssrcs = vec![v.ssrc];
            if let Some(rtx) = v.rtx {
                used_ssrcs.push(rtx.ssrc);
            }
            for l in &v.simulcast_layers {
                if let Some(s) = l.ssrc {
                    used_ssrcs.push(s);
                }
                if let Some(rs) = l.rtx_ssrc {
                    used_ssrcs.push(rs);
                }
            }
            if let Some(a) = &negotiated.audio {
                used_ssrcs.push(a.ssrc);
            }
            let mut add_layer = |rid: Option<String>,
                                 ssrc: u32,
                                 rtx_ssrc: Option<u32>,
                                 preferred_fec_ssrc: Option<u32>|
             -> WebRtcClientResult<()> {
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
                let ext_overhead = negotiated
                    .extmap
                    .outbound_extension(
                        Some(&v.mid),
                        rid.as_deref(),
                        false,
                        SystemTime::UNIX_EPOCH,
                        0,
                    )?
                    .map_or(0, |ext| ext.encoded_len());
                let fec_overhead = match negotiated.video_fec {
                    Some(NegotiatedVideoFec::FlexFec { .. }) => {
                        FLEXFEC_HEADER_OVERHEAD.saturating_add(ext_overhead)
                    }
                    Some(NegotiatedVideoFec::RedUlpFec { .. }) => {
                        RED_ULPFEC_HEADER_OVERHEAD.saturating_add(ext_overhead)
                    }
                    None => 0,
                };
                let layer_mtu = negotiated.extmap.packetizer_mtu(
                    mtu.saturating_sub(fec_overhead),
                    &v.mid,
                    rid.as_deref(),
                    rtx_ssrc.is_some(),
                )?;
                let layer_idx = layers.len();
                let (video_fec_tx, fec_ssrc) =
                    make_layer_fec(layer_idx, preferred_fec_ssrc, &used_ssrcs)?;
                if let Some(reserved) = fec_ssrc {
                    used_ssrcs.push(reserved);
                }
                layers.push(VideoLayer {
                    rid,
                    rtx_ssrc,
                    fec_ssrc,
                    egress: params.packetizer(ssrc, layer_mtu)?,
                    video_fec_tx,
                });
                Ok(())
            };
            if !v.simulcast_layers.is_empty() {
                for layer in &v.simulcast_layers {
                    if !layer.paused
                        && let Some(ssrc) = layer.ssrc
                    {
                        add_layer(
                            Some(layer.rid.clone()),
                            ssrc,
                            layer.rtx_ssrc,
                            layer.fec_ssrc,
                        )?;
                    }
                }
            } else {
                add_layer(None, v.ssrc, v.rtx.map(|r| r.ssrc), None)?;
            }
        }
        let (audio, audio_dtmf) = if let Some(track) = &negotiated.audio {
            let params = RtpTrackSpec::negotiated(
                track.codec,
                track.payload_type,
                track.clock_rate,
                track.fmtp.as_deref(),
            )?;
            self.register(track.ssrc, &params.map, 128_000, 128);
            let red_overhead = if negotiated.audio_fec.is_some() {
                AUDIO_RED_OVERHEAD
            } else {
                0
            };
            let dtmf = track.telephone_event.and_then(|te| {
                Some(rtp_formats::codec::telephone_event::RtpDtmfPacketizer::new(
                    track.ssrc,
                    te.payload_type.try_into().ok()?,
                    (track.ssrc >> 16) as u16,
                ))
            });
            (
                Some(params.packetizer(
                    track.ssrc,
                    negotiated.extmap.packetizer_mtu(
                        mtu.saturating_sub(red_overhead),
                        &track.mid,
                        None,
                        false,
                    )?,
                )?),
                dtmf,
            )
        } else {
            (None, None)
        };
        let audio_red_tx =
            if let (Some(af), Some(track)) = (negotiated.audio_fec, &negotiated.audio) {
                let pt = PayloadType::try_from(af.red_pt)
                    .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
                let red_mtu = negotiated
                    .extmap
                    .packetizer_mtu(mtu, &track.mid, None, false)?;
                Some(AudioRedSender::new(pt, red_mtu, 1))
            } else {
                None
            };
        Ok(Publisher {
            pending: None,
            layers,
            audio,
            audio_red_tx,
            fec_failures: FailureCount::default(),
            audio_dtmf,
            twcc_seq: 1,
            frames_published: 0,
        })
    }
}
