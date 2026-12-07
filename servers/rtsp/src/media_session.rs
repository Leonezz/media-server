use crate::{
    SERVER_AGENT,
    errors::{RtspServerError, RtspServerResult},
    obs::RtspTrackObs,
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::audio::{AudioConfig, AudioFormat, OpusConfig, SampleFormat};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use rtp_formats::{
    codec::{
        av1::{RtpAv1Fmtp, RtpAv1Packetizer, RtpAv1Sequencer},
        h264::{
            packet::{packetizer::RtpH264PacketPacketizer, sequencer::RtpH264Sequencer},
            paramters::rfc6184::RtpH264Fmtp,
        },
        hevc::{RtpHevcFmtp, RtpHevcPacketizer, RtpHevcSequencer},
        mpeg4_generic::{
            packet::{
                packetizer::RtpMpeg4GenericPacketPacketizer, sequencer::RtpMpeg4GenericSequencer,
            },
            parameters::rfc3640::RtpMpeg4Fmtp,
        },
        opus::{RtpOpusFmtp, RtpOpusPacketizer, RtpOpusSequencer},
        vp8::{RtpVp8Fmtp, RtpVp8Packetizer, RtpVp8Sequencer},
        vp9::{RtpVp9Fmtp, RtpVp9Packetizer, RtpVp9Sequencer},
    },
    packet::{
        RtpTrivialPacket,
        packetizer::RtpTrivialPacketPacketizer,
        sequencer::{RtpBufferedSequencer, RtpTrivialSequencer},
    },
    payload_types::rtp_payload_type::get_rtp_clockrate,
    rtcp::RtcpPacket,
};
use rtp_session::{
    session::{RtpSession, RtpSessionCommand},
    simple_statistics::RtpSessionSimpleStatistics,
};
use rtsp_formats::{header::transport::TransportHeader, sdp_extension::control::RtspSDPControl};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    session::{SDPAttrManager, SDPBandwidthType, SDPMediaDescription, SDPMediaType},
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use stream_center::gop::MediaFrame;
use tokio::sync::broadcast::error::TryRecvError;
use tracing::{Instrument, Span};
use unified_io::{UnifiedIO, udp::UdpIO};
use url::Url;
use utils::{
    random::{random_u16, random_u32},
    traits::buffer::GenericSequencer,
};

#[derive(Debug)]
struct StreamProperties {
    #[allow(dead_code)]
    pub(crate) stream_name: String,
    #[allow(dead_code)]
    pub(crate) sub_stream_name: String,
    pub(crate) uri: Url,
}

#[derive(Debug, Clone)]
pub enum RtspSessionCommand {
    Stop,
    Start,
    Rtp(RtpTrivialPacket),
    Rtcp(RtcpPacket),
}

enum RuntimeHandler {
    Play {
        media_frame_receiver: tokio::sync::mpsc::Receiver<MediaFrame>,
        rtp_packetizer: Box<dyn RtpTrivialPacketPacketizer + Send>,
    },
    Publish {
        media_frame_sender: tokio::sync::mpsc::Sender<MediaFrame>,
        rtp_receiver: tokio::sync::mpsc::Receiver<RtpTrivialPacket>,
        rtp_sequencer: Box<RtpTrivialSequencer>,
        rtp_unpacker: Box<dyn RtpBufferedSequencer + Send>,

        #[allow(dead_code)]
        control: Box<RtspSDPControl>,
        #[allow(dead_code)]
        bandwidth: Option<u64>,
        rtpmap: RtpMap,
        fmtp: Option<FormatParameters>,
        #[allow(dead_code)]
        media_description: Box<SDPMediaDescription>,
    },
}

pub enum MediaTransportIo {
    Udp,
    TcpInterleaved {
        rtp_io: Pin<Box<dyn UnifiedIO>>,
        rtcp_io: Pin<Box<dyn UnifiedIO>>,
    },
}

pub struct RtspMediaSession {
    #[allow(dead_code)]
    peer_addr: SocketAddr,
    session_id: String,
    stream_properities: StreamProperties,

    pub(crate) local_rtp_port: u16,
    pub(crate) local_rtcp_port: u16,

    pub(crate) transport: TransportHeader,

    rtp_session_command_tx: tokio::sync::mpsc::Sender<RtpSessionCommand>,
    rtsp_session_command_rx: tokio::sync::broadcast::Receiver<RtspSessionCommand>,

    media_type: SDPMediaType,
    session_handler: RuntimeHandler,

    first_rtp_packet_timestamp: Option<u32>,
    last_inband_config_sig: Option<Vec<u8>>,
    rtp_clockrate: u64,
    #[allow(dead_code)]
    ssrc: u32,
    track_obs: Arc<RtspTrackObs>,
}

impl RtspMediaSession {
    #[allow(clippy::too_many_arguments)]
    pub async fn new_play_session(
        peer_addr: SocketAddr,
        uri: Url,
        control: &RtspSDPControl,
        media_sdp: &SDPMediaDescription,
        rtpmap: &RtpMap,
        session_id: String,
        transport: TransportHeader,
        media_transport_io: MediaTransportIo,
        rtsp_command_rx: tokio::sync::broadcast::Receiver<RtspSessionCommand>,
        media_frame_receiver: tokio::sync::mpsc::Receiver<MediaFrame>,
    ) -> RtspServerResult<Self> {
        let fmtp = media_sdp.get_fmtp();
        let ssrc = random_u32();
        let rtp_packetizer = Self::create_rtp_packetizer(
            ssrc,
            rtpmap.payload_type,
            fmtp.as_ref(),
            rtpmap.encoding_name.clone(),
        )?;
        let (rtp_command_tx, rtp_command_rx) =
            tokio::sync::mpsc::channel::<RtpSessionCommand>(1000);

        let ((rtp_io, rtp_port), (rtcp_io, rtcp_port)) =
            Self::resolve_rtp_io_pair(peer_addr, &transport, media_transport_io).await?;
        tracing::debug!(
            "new rtsp play session with transport: {}, local rtp port: {}, local rtcp port: {}",
            transport,
            rtp_port,
            rtcp_port
        );
        let rtp_clockrate = get_rtp_clockrate(&rtpmap.encoding_name).unwrap();
        let rtp_session = RtpSession::new(
            ssrc,
            Some(SERVER_AGENT.to_owned()),
            10000,
            rtp_clockrate,
            rtp_command_rx,
            None,
        );
        let track_obs = Arc::new(RtspTrackObs::new(
            control.to_string(),
            format!("{:?}", media_sdp.media_line.media_type),
            rtpmap.encoding_name.clone(),
            rtpmap.payload_type,
            false,
            &transport,
            rtp_session.inspect_handle().with_codec(
                Some(rtpmap.payload_type),
                Some(rtpmap.encoding_name.clone()),
            ),
        ));
        tracing::info!("new rtsp media play session is created");

        let stream_name = uri.path();
        let rtp_session_span = tracing::debug_span!("rtp play session",
            rtsp_session_id = %session_id,
            rtsp_uri = %uri,
            rtsp_control = %control,
        );
        Self::start_rtp_session(true, rtp_session, rtp_io, rtcp_io, rtp_session_span).await?;
        Ok(Self {
            peer_addr,
            stream_properities: StreamProperties {
                stream_name: stream_name.to_owned(),
                sub_stream_name: "".to_owned(),
                uri,
            },
            session_id,
            transport,
            rtp_session_command_tx: rtp_command_tx,

            local_rtp_port: rtp_port,
            local_rtcp_port: rtcp_port,

            rtsp_session_command_rx: rtsp_command_rx,
            media_type: media_sdp.media_line.media_type.clone(),
            session_handler: RuntimeHandler::Play {
                media_frame_receiver,
                rtp_packetizer,
            },

            first_rtp_packet_timestamp: None,
            last_inband_config_sig: None,
            rtp_clockrate,
            ssrc,
            track_obs,
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn new_publish_session(
        peer_addr: SocketAddr,
        uri: Url,
        session_id: String,
        media_description: SDPMediaDescription,
        transport: TransportHeader,
        media_transport_io: MediaTransportIo,
        rtsp_command_rx: tokio::sync::broadcast::Receiver<RtspSessionCommand>,
        media_frame_sender: tokio::sync::mpsc::Sender<MediaFrame>,
    ) -> RtspServerResult<Self> {
        let control = Self::extract_control_attribute(&media_description)?;
        let rtpmap: RtpMap =
            media_description
                .get_rtp_map()
                .ok_or(RtspServerError::InvalidMediaDescription(format!(
                    "no rtpmap found in media description: {}",
                    media_description
                )))?;
        let fmtp = media_description.get_fmtp();
        let bandwidth = Self::extract_bandwidth(&media_description).ok();

        let unpacker = Self::create_rtp_unpacker(
            media_description.media_line.media_type.clone(),
            &rtpmap,
            &fmtp,
        )?;

        let (rtp_command_tx, rtp_command_rx) =
            tokio::sync::mpsc::channel::<RtpSessionCommand>(1000);
        let (rtp_tx, rtp_rx) = tokio::sync::mpsc::channel::<RtpTrivialPacket>(1000);

        let ((rtp_io, rtp_port), (rtcp_io, rtcp_port)) =
            Self::resolve_rtp_io_pair(peer_addr, &transport, media_transport_io).await?;
        tracing::debug!(
            "new rtsp publish session with transport: {}, local rtp port: {}, local rtcp port: {}",
            transport,
            rtp_port,
            rtcp_port
        );
        let ssrc = random_u32();
        let rtp_session = RtpSession::new(
            ssrc,
            Some(SERVER_AGENT.to_owned()),
            bandwidth.unwrap_or(500),
            rtpmap.clock_rate,
            rtp_command_rx,
            Some(rtp_tx),
        );
        let track_obs = Arc::new(RtspTrackObs::new(
            control.to_string(),
            format!("{:?}", media_description.media_line.media_type),
            rtpmap.encoding_name.clone(),
            rtpmap.payload_type,
            true,
            &transport,
            rtp_session.inspect_handle().with_codec(
                Some(rtpmap.payload_type),
                Some(rtpmap.encoding_name.clone()),
            ),
        ));

        tracing::info!("new rtsp media publish session is created");

        let stream_name = uri.path();
        let rtp_session_span = tracing::debug_span!("rtp publish session",
            rtsp_session_id = %session_id,
            rtsp_uri = %uri,
            rtsp_control = %control,
        );
        Self::start_rtp_session(false, rtp_session, rtp_io, rtcp_io, rtp_session_span).await?;

        Ok(Self {
            peer_addr,
            stream_properities: StreamProperties {
                stream_name: stream_name.to_owned(),
                sub_stream_name: control.to_string(),
                uri,
            },
            session_id,
            transport,
            rtp_session_command_tx: rtp_command_tx,

            local_rtp_port: rtp_port,
            local_rtcp_port: rtcp_port,

            rtsp_session_command_rx: rtsp_command_rx,
            media_type: media_description.media_line.media_type.clone(),
            rtp_clockrate: rtpmap.clock_rate,
            session_handler: RuntimeHandler::Publish {
                media_frame_sender,
                rtp_receiver: rtp_rx,
                rtp_sequencer: Box::new(RtpTrivialSequencer::new(200, 10)),
                rtp_unpacker: unpacker,
                control: Box::new(control),
                bandwidth,
                rtpmap,
                fmtp,
                media_description: Box::new(media_description),
            },

            first_rtp_packet_timestamp: None,
            last_inband_config_sig: None,
            ssrc,
            track_obs,
        })
    }

    async fn start_rtp_session(
        send: bool,
        rtp_session: RtpSession,
        rtp_io: Pin<Box<dyn UnifiedIO>>,
        rtcp_io: Pin<Box<dyn UnifiedIO>>,
        span: Span,
    ) -> RtspServerResult<tokio::task::JoinHandle<()>> {
        span.in_scope(|| {
            tracing::info!("rtp session is about to run, is sending session: {}", send);
        });
        let res = tokio::task::spawn(
            async move {
                match rtp_session
                    .with_observer(Box::new(RtpSessionSimpleStatistics::new()))
                    .await
                    .run(send, rtp_io, rtcp_io)
                    .await
                {
                    Ok(()) => {
                        tracing::info!("rtp session successfully closed");
                    }
                    Err(err) => {
                        tracing::error!("rtp session error: {:?}", err);
                    }
                };
            }
            .instrument(span),
        );
        Ok(res)
    }

    fn create_rtp_packetizer(
        ssrc: u32,
        payload_type: u8,
        fmtp: Option<&FormatParameters>,
        encoding_name: String,
    ) -> RtspServerResult<Box<dyn RtpTrivialPacketPacketizer + Send>> {
        tracing::info!(
            "got {} encoding, creating packetizer with fmtp: {:?}",
            encoding_name,
            fmtp
        );
        match encoding_name.to_lowercase().as_str() {
            "h264" => {
                let fmtp = fmtp.ok_or_else(|| {
                    RtspServerError::InvalidMediaDescription(
                        "fmtp not found in H264 media description".to_owned(),
                    )
                })?;
                let h264_fmtp: RtpH264Fmtp = fmtp.try_into()?;
                let mut packetizer = RtpH264PacketPacketizer::new(
                    1400,
                    h264_fmtp.packetization_mode.unwrap_or_default(),
                    ssrc,
                );
                let mut hdr = packetizer.rtp_header().clone();
                hdr.payload_type = payload_type;
                packetizer.set_rtp_header(hdr);
                Ok(Box::new(packetizer))
            }
            "h265" | "hevc" => {
                if let Some(f) = fmtp {
                    let _hevc_fmtp: RtpHevcFmtp = f.params.parse()?;
                }
                Ok(Box::new(RtpHevcPacketizer::new(1400, ssrc, payload_type)))
            }
            "av1" => {
                if let Some(f) = fmtp {
                    let _av1_fmtp: RtpAv1Fmtp = f.params.parse()?;
                }
                Ok(Box::new(RtpAv1Packetizer::new(1400, ssrc, payload_type)))
            }
            "vp8" => {
                if let Some(f) = fmtp {
                    let _vp8_fmtp: RtpVp8Fmtp = f.params.parse()?;
                }
                Ok(Box::new(RtpVp8Packetizer::new(1400, ssrc, payload_type)))
            }
            "vp9" => {
                if let Some(f) = fmtp {
                    let _vp9_fmtp: RtpVp9Fmtp = f.params.parse()?;
                }
                Ok(Box::new(RtpVp9Packetizer::new(1400, ssrc, payload_type)))
            }
            "mpeg4-generic" => {
                let fmtp = fmtp.ok_or_else(|| {
                    RtspServerError::InvalidMediaDescription(
                        "fmtp not found in mpeg4-generic media description".to_owned(),
                    )
                })?;
                let aac_fmtp: RtpMpeg4Fmtp = fmtp.params.parse()?;
                let packetizer = RtpMpeg4GenericPacketPacketizer::new(1400, aac_fmtp, ssrc);
                Ok(Box::new(packetizer))
            }
            "opus" => {
                if let Some(f) = fmtp {
                    let _opus_fmtp: RtpOpusFmtp = f.params.parse()?;
                }
                let packetizer = RtpOpusPacketizer::with_ssrc_and_payload_type(ssrc, payload_type);
                Ok(Box::new(packetizer))
            }
            _ => {
                tracing::warn!("unknown encoding_name: {}", encoding_name);
                Err(RtspServerError::InvalidEncodingName(encoding_name))
            }
        }
    }

    fn create_rtp_unpacker(
        media_type: SDPMediaType,
        rtpmap: &RtpMap,
        fmtp: &Option<FormatParameters>,
    ) -> RtspServerResult<Box<dyn RtpBufferedSequencer + Send>> {
        match rtpmap.encoding_name.to_lowercase().as_str() {
            "h264" => {
                tracing::info!(
                    "got H264 encoding, creating h264 sequencer, rtpmap: {}, fmtp: {:?}",
                    rtpmap,
                    fmtp
                );
                if fmtp.is_none() {
                    return Err(RtspServerError::InvalidParamForRtpUnpacker(
                        "unable to create h264 rtp unpacker with fmtp being None".to_owned(),
                    ));
                }
                let h264_fmtp: RtpH264Fmtp = fmtp.as_ref().unwrap().try_into()?;
                tracing::info!("fmtp params for h264 parsed from sdp: {:?}", h264_fmtp);
                if h264_fmtp.packetization_mode.is_none() {
                    return Err(RtspServerError::InvalidParamForRtpUnpacker(
                        "unable to create h264 rtp unpacker with packetization mode being None"
                            .to_owned(),
                    ));
                }
                let unpacker = RtpH264Sequencer::new(
                    h264_fmtp.packetization_mode.unwrap(),
                    (&h264_fmtp).into(),
                    h264_fmtp
                        .sprop_parameter_sets
                        .as_ref()
                        .and_then(|v| v.sps.clone()),
                    h264_fmtp
                        .sprop_parameter_sets
                        .as_ref()
                        .and_then(|v| v.pps.clone()),
                );
                Ok(Box::new(unpacker))
            }
            "h265" | "hevc" => {
                if matches!(media_type, SDPMediaType::Video) {
                    if let Some(fmtp) = fmtp {
                        let _parsed: RtpHevcFmtp = fmtp.params.parse()?;
                    }
                    let unpacker = RtpHevcSequencer::new(1024, 1);
                    Ok(Box::new(unpacker))
                } else {
                    Err(RtspServerError::InvalidParamForRtpUnpacker(format!(
                        "got hevc format for non-video media: {}",
                        media_type
                    )))
                }
            }
            "mpeg4-generic" => {
                if matches!(media_type, SDPMediaType::Audio) {
                    let params = if let Some(fmtp) = fmtp {
                        let params = fmtp.params.parse()?;
                        tracing::info!(
                            "fmtp params for mpeg4-generic parsed from sdp: {:?}",
                            params
                        );
                        params
                    } else {
                        let params = RtpMpeg4Fmtp::default();
                        tracing::warn!(
                            "no fmtp params found in sdp, set default for mpeg4-generic: {:?}",
                            params
                        );
                        params
                    };
                    let unpacker = RtpMpeg4GenericSequencer::new(params, 10000, 10);
                    Ok(Box::new(unpacker))
                } else {
                    Err(RtspServerError::InvalidParamForRtpUnpacker(format!(
                        "get mpeg4-generic format but not for audio: {}",
                        media_type
                    )))
                }
            }
            "opus" => {
                if matches!(media_type, SDPMediaType::Audio) {
                    if let Some(fmtp) = fmtp {
                        let _parsed: RtpOpusFmtp = fmtp.params.parse()?;
                    }
                    let unpacker = RtpOpusSequencer::new(1024, 1);
                    Ok(Box::new(unpacker))
                } else {
                    Err(RtspServerError::InvalidParamForRtpUnpacker(format!(
                        "got opus format for non-audio media: {}",
                        media_type
                    )))
                }
            }
            "vp8" => {
                if matches!(media_type, SDPMediaType::Video) {
                    if let Some(fmtp) = fmtp {
                        let _parsed: RtpVp8Fmtp = fmtp.params.parse()?;
                    }
                    let unpacker = RtpVp8Sequencer::new(1024, 1);
                    Ok(Box::new(unpacker))
                } else {
                    Err(RtspServerError::InvalidParamForRtpUnpacker(format!(
                        "got vp8 format for non-video media: {}",
                        media_type
                    )))
                }
            }
            "vp9" => {
                if matches!(media_type, SDPMediaType::Video) {
                    if let Some(fmtp) = fmtp {
                        let _parsed: RtpVp9Fmtp = fmtp.params.parse()?;
                    }
                    let unpacker = RtpVp9Sequencer::new(1024, 1);
                    Ok(Box::new(unpacker))
                } else {
                    Err(RtspServerError::InvalidParamForRtpUnpacker(format!(
                        "got vp9 format for non-video media: {}",
                        media_type
                    )))
                }
            }
            "av1" => {
                if matches!(media_type, SDPMediaType::Video) {
                    if let Some(fmtp) = fmtp {
                        let _parsed: RtpAv1Fmtp = fmtp.params.parse()?;
                    }
                    let unpacker = RtpAv1Sequencer::new(1024, 1);
                    Ok(Box::new(unpacker))
                } else {
                    Err(RtspServerError::InvalidParamForRtpUnpacker(format!(
                        "got av1 format for non-video media: {}",
                        media_type
                    )))
                }
            }
            _ => {
                tracing::warn!("unknown encoding_name: {}", rtpmap.encoding_name);
                Err(RtspServerError::InvalidEncodingName(
                    rtpmap.encoding_name.clone(),
                ))
            }
        }
    }

    async fn resolve_rtp_io_pair(
        peer_addr: SocketAddr,
        transport: &TransportHeader,
        media_transport_io: MediaTransportIo,
    ) -> RtspServerResult<(
        (Pin<Box<dyn UnifiedIO>>, u16),
        (Pin<Box<dyn UnifiedIO>>, u16),
    )> {
        let Some(protocol) = transport.profile else {
            return Err(RtspServerError::InvalidTransport(format!(
                "transport profile is none, {:?}",
                transport
            )));
        };

        match media_transport_io {
            MediaTransportIo::Udp => {
                if !protocol.is_udp() {
                    return Err(RtspServerError::InvalidTransport(format!(
                        "expected UDP transport profile, got {:?}",
                        protocol
                    )));
                }
                let Some((peer_rtp_port, peer_rtcp_port)) = transport.client_port else {
                    return Err(RtspServerError::InvalidTransport(format!(
                        "UDP transport missing client_port, {:?}",
                        transport
                    )));
                };
                let ((rtp_io, rtp_port), (rtcp_io, rtcp_port)) =
                    Self::create_udp_io_pair(peer_addr.ip(), peer_rtp_port, peer_rtcp_port).await?;
                tracing::info!(
                    "created udp io, rtp port: {}, rtcp port: {}",
                    rtp_port,
                    rtcp_port
                );
                Ok(((Box::pin(rtp_io), rtp_port), (Box::pin(rtcp_io), rtcp_port)))
            }
            MediaTransportIo::TcpInterleaved { rtp_io, rtcp_io } => {
                if !protocol.is_tcp() {
                    return Err(RtspServerError::InvalidTransport(format!(
                        "expected TCP transport profile, got {:?}",
                        protocol
                    )));
                }
                tracing::info!(
                    "using tcp interleaved channel io, interleaved={:?}",
                    transport.interleaved
                );
                Ok(((rtp_io, 0), (rtcp_io, 0)))
            }
        }
    }

    async fn create_udp_io_pair(
        peer_ip: IpAddr,
        peer_rtp_port: u16,
        peer_rtcp_port: u16,
    ) -> RtspServerResult<((UdpIO, u16), (UdpIO, u16))> {
        let (rtp_port, rtp_io) =
            UdpIO::new_with_remote_addr(random_u16(), SocketAddr::new(peer_ip, peer_rtp_port))
                .await
                .map_err(|err| {
                    tracing::error!("failed to create udp io: {}", err);
                    RtspServerError::IoError(io::Error::other(format!(
                        "failed to create udp io: {}",
                        err
                    )))
                })?;
        let (rtcp_port, rtcp_io) =
            UdpIO::new_with_remote_addr(rtp_port + 1, SocketAddr::new(peer_ip, peer_rtcp_port))
                .await
                .map_err(|err| {
                    tracing::error!("failed to create udp io: {}", err);
                    RtspServerError::IoError(io::Error::other(format!(
                        "failed to create udp io: {}",
                        err
                    )))
                })?;
        Ok(((rtp_io, rtp_port), (rtcp_io, rtcp_port)))
    }

    pub fn track_obs(&self) -> Arc<RtspTrackObs> {
        Arc::clone(&self.track_obs)
    }

    pub async fn run(&mut self) -> RtspServerResult<()> {
        let span = tracing::debug_span!("rtsp media session",
            session_id = %self.session_id,
            uri = %self.stream_properities.uri,
            transport = %self.transport,
        );
        span.in_scope(async || {
            match &mut self
                .rtp_session_command_tx
                .send(RtpSessionCommand::Start {})
                .await
            {
                Ok(()) => {
                    tracing::info!("rtp session is started");
                    Ok(())
                }
                Err(err) => {
                    tracing::error!("failed to start rtp session: {:?}", err);
                    Err(RtspServerError::IoError(io::Error::other(format!(
                        "failed to start rtp session: {:?}",
                        err
                    ))))
                }
            }
        })
        .await?;
        loop {
            self.process_commands(&span).await?;
            match &mut self.session_handler {
                RuntimeHandler::Play {
                    media_frame_receiver,
                    rtp_packetizer,
                } => {
                    match tokio::time::timeout(
                        Duration::from_secs(2),
                        Self::process_play(
                            &span,
                            media_frame_receiver,
                            rtp_packetizer,
                            &mut self.rtp_session_command_tx,
                            &self.track_obs,
                        ),
                    )
                    .await
                    {
                        Err(_) => {}
                        Ok(res) => res?,
                    }
                }
                RuntimeHandler::Publish {
                    media_frame_sender,
                    rtp_receiver,
                    rtp_sequencer,
                    rtp_unpacker,
                    control: _,
                    bandwidth: _,
                    rtpmap,
                    fmtp,
                    media_description: _,
                } => {
                    match tokio::time::timeout(
                        Duration::from_secs(2),
                        Self::process_publish(
                            &span,
                            rtp_receiver,
                            rtp_sequencer,
                            rtp_unpacker,
                            media_frame_sender,
                            &mut self.first_rtp_packet_timestamp,
                            &mut self.last_inband_config_sig,
                            fmtp,
                            rtpmap,
                            self.rtp_clockrate,
                            &self.track_obs,
                        ),
                    )
                    .await
                    {
                        Err(_) => {}
                        Ok(res) => res?,
                    }
                }
            }
        }
    }

    async fn process_play(
        span: &Span,
        media_frame_receiver: &mut tokio::sync::mpsc::Receiver<MediaFrame>,
        rtp_packetizer: &mut Box<dyn RtpTrivialPacketPacketizer + Send>,
        rtp_sender: &mut tokio::sync::mpsc::Sender<RtpSessionCommand>,
        track_obs: &RtspTrackObs,
    ) -> RtspServerResult<()> {
        match media_frame_receiver.recv().await {
            None => Err(RtspServerError::IoError(io::Error::other(
                "media frame channel from stream center to rtsp media session is closed unexpected",
            ))),
            Some(frame) => {
                span.in_scope(async || {
                    let ingested_at = frame.ingested_at();
                    let is_coded_video = matches!(&frame, MediaFrame::Video { .. });
                    rtp_packetizer.set_frame_timestamp(frame.get_presentation_timestamp_ms());
                    if let Some(item) = rtp_adapter::media_frame_to_rtp_packetizer_item(frame) {
                        rtp_packetizer.packetize(item).inspect_err(|err| {
                            tracing::error!("error while packetizing media frame to rtp: {}", err);
                        })?;
                        let packets = rtp_packetizer.build().inspect_err(|err| {
                            tracing::error!(
                                "error while building rtp packets from packetizer: {}",
                                err
                            );
                        })?;
                        for packet in packets {
                            match rtp_sender.send(RtpSessionCommand::Rtp(packet)).await {
                                Ok(()) => {}
                                Err(err) => {
                                    tracing::error!(
                                        "send rtp packet to rtp session failed: {}",
                                        err
                                    );
                                    return Err(RtspServerError::IoError(io::Error::other(
                                        format!("send rtp packet to rtp session failed: {}", err),
                                    )));
                                }
                            }
                        }
                        track_obs.on_egress_frame_sent(ingested_at, is_coded_video);
                    }
                    Ok(())
                })
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_publish(
        span: &Span,
        rtp_rx: &mut tokio::sync::mpsc::Receiver<RtpTrivialPacket>,
        rtp_sequencer: &mut RtpTrivialSequencer,
        rtp_unpacker: &mut Box<dyn RtpBufferedSequencer + Send>,
        media_frame_sender: &mut tokio::sync::mpsc::Sender<MediaFrame>,
        first_rtp_timestamp: &mut Option<u32>,
        last_inband_config_sig: &mut Option<Vec<u8>>,
        fmtp: &Option<FormatParameters>,
        rtpmap: &RtpMap,
        rtp_clockrate: u64,
        track_obs: &RtspTrackObs,
    ) -> RtspServerResult<()> {
        match rtp_rx.recv().await {
            None => Err(RtspServerError::IoError(io::Error::other(
                "rtp data channel from rtp session to rtsp media session is closed unexpected",
            ))),
            Some(data) => span.in_scope(async || {
                rtp_sequencer.enqueue(data).unwrap();
                let packets =  rtp_sequencer.try_dump();

                for packet in packets {
                    if let Err(err) = rtp_unpacker.enqueue(packet) {
                        tracing::error!(
                            "push new rtp packet to rtp sequencer failed with error: {}",
                            err
                        );
                    }
                }
                let ready_packets = rtp_unpacker.try_dump();
                if first_rtp_timestamp.is_none() && !ready_packets.is_empty() {
                    *first_rtp_timestamp = Some(ready_packets[0].get_presentation_timestamp_ms());
                    // time to send audio/video configs
                    if rtpmap.encoding_name.eq_ignore_ascii_case("opus") {
                        let opus_cfg = match fmtp {
                            Some(f) => f.params.parse::<RtpOpusFmtp>()?.to_opus_config(),
                            None => OpusConfig::default(),
                        };
                        let opus_sequence_header = MediaFrame::AudioConfig {
                            timestamp_nano: 0,
                            audio_format: AudioFormat {
                                sample_rate: opus_cfg.sample_rate,
                                sample_format: SampleFormat::S16,
                                channels: opus_cfg.channels,
                            },
                            config: Box::new(AudioConfig::Opus(opus_cfg)),
                        };
                        media_frame_sender
                            .send(opus_sequence_header)
                            .await
                            .map_err(|err| {
                                RtspServerError::IoError(io::Error::other(format!(
                                    "channel send opus sequence header to stream center failed: {}",
                                    err
                                )))
                            })?;
                    } else if let Some(fmtp) = fmtp {
                        match rtpmap.encoding_name.to_lowercase().as_str() {
                            "h264" => {
                                let h264_fmtp: RtpH264Fmtp = fmtp.try_into()?;
                                let config: AvcDecoderConfigurationRecord =
                                    (&h264_fmtp).try_into()?;
                                tracing::debug!("make avc decoder configuration record from fmtp: {:#?}", config);
                                let h264_sequence_header = MediaFrame::VideoConfig {
                                    timestamp_nano: 0,
                                        config: Box::new(config.into()),
                                        layer_id: None,
                                    };

                                    media_frame_sender.send(h264_sequence_header).await.map_err(|err| {
                                        tracing::error!("send h264 sequence header to stream center failed: {}", err);
                                        RtspServerError::IoError(io::Error::other(format!("channel send h264 sequence header to stream center failed: {}", err)))
                                    })?;
                                    tracing::info!("publish h264 video sequence header to stream center succeed");
                                }
                                "h265" | "hevc" => {
                                    let hevc_fmtp: RtpHevcFmtp = fmtp.params.parse()?;
                                    if let Some(hevc_cfg) = hevc_fmtp.to_video_config()? {
                                        let hevc_sequence_header = MediaFrame::VideoConfig {
                                            timestamp_nano: 0,
                                            config: Box::new(hevc_cfg.into()),
                                            layer_id: None,
                                        };
                                        media_frame_sender
                                            .send(hevc_sequence_header)
                                            .await
                                            .map_err(|err| {
                                                RtspServerError::IoError(io::Error::other(format!(
                                                    "channel send hevc sequence header to stream center failed: {}",
                                                    err
                                                )))
                                            })?;
                                        tracing::info!("publish hevc video sequence header from sprop fmtp succeed");
                                    }
                                }
                                "mpeg4-generic" => {
                                    let aac_fmtp: RtpMpeg4Fmtp = fmtp.params.parse()?;
                                    let config: AudioSpecificConfig = (&aac_fmtp).try_into()?;
                                    tracing::debug!("make aac specific config from fmtp: {:#?}", config);
                                    let aac_sequence_header = MediaFrame::AudioConfig {
                                        timestamp_nano: 0,
                                        audio_format: (&config).try_into().map_err(|e| {
                                            RtspServerError::CodecParametersError(format!("convert aac specific config to audio format failed: {}", e))
                                        })?,
                                        config: Box::new(config.into())
                                    };
                                    media_frame_sender.send(aac_sequence_header).await.map_err(|err| {
                                        tracing::error!("send aac sequence header to stream center failed: {}", err);
                                        RtspServerError::IoError(io::Error::other(format!("channel send aac sequence header to stream center failed: {}", err)))
                                    })?;
                                    tracing::info!("publish aac audio sequence header to stream center succeed");
                                }
                                _ => {}
                            }
                        }
                    }
                    for packet in ready_packets {
                        if let Some((sig, config_frame)) =
                            rtp_adapter::extract_inband_video_config(&packet)
                        {
                            let changed = last_inband_config_sig
                                .as_ref()
                                .is_none_or(|prev| prev.as_slice() != sig.as_slice());
                            if changed {
                                *last_inband_config_sig = Some(sig);
                                track_obs.on_inband_config_updated();
                                let _ = media_frame_sender.send(config_frame).await;
                            }
                        }
                        match media_frame_sender.send(
                            rtp_adapter::rtp_buffer_item_to_media_frame(packet, first_rtp_timestamp.unwrap(), rtp_clockrate)
                        ).await {
                            Ok(()) => {}
                            Err(err) => {
                                tracing::error!(
                                    "send unpacked rtp media packets to rtsp session failed: {}",
                                    err
                                );
                                return Err(RtspServerError::IoError(io::Error::other(format!(
                                    "send unpacked rtp media packets to rtsp session failed: {}",
                                    err
                                ))));
                            }
                        }
                    }
                Ok(())
            }).await,
        }
    }

    async fn process_commands(&mut self, span: &Span) -> RtspServerResult<()> {
        let command = self.rtsp_session_command_rx.try_recv();
        span.in_scope(async || match command {
            Err(TryRecvError::Closed) => {
                tracing::warn!("rtsp session command channel closed");
                Err(RtspServerError::IoError(io::Error::other(
                    "rtsp session command channel closed",
                )))
            }
            Err(TryRecvError::Lagged(skipped)) => {
                tracing::warn!(
                    "rtsp session command channel lagged, skipped {} messages",
                    skipped
                );
                Ok(())
            }
            Err(_) => Ok(()),
            Ok(command) => match command {
                RtspSessionCommand::Start => Ok(()),
                RtspSessionCommand::Stop => {
                    tracing::info!("rtsp session is stopping");
                    self.rtp_session_command_tx
                        .send(RtpSessionCommand::Stop)
                        .await
                        .map_err(|err| {
                            tracing::error!("failed to stop rtp session: {:?}", err);
                            RtspServerError::IoError(io::Error::other(format!(
                                "failed to stop rtp session: {:?}",
                                err
                            )))
                        })?;
                    Err(RtspServerError::GracefulExit)
                }
                RtspSessionCommand::Rtp(packet) => self
                    .rtp_session_command_tx
                    .send(RtpSessionCommand::Rtp(packet))
                    .await
                    .map_err(|err| {
                        tracing::error!("failed to send rtp packet: {:?}", err);
                        RtspServerError::IoError(io::Error::other(format!(
                            "failed to send rtp packet: {:?}",
                            err
                        )))
                    }),
                RtspSessionCommand::Rtcp(packet) => self
                    .rtp_session_command_tx
                    .send(RtpSessionCommand::Rtcp(packet))
                    .await
                    .map_err(|err| {
                        tracing::error!("failed to send rtcp packet: {:?}", err);
                        RtspServerError::IoError(io::Error::other(format!(
                            "failed to send rtcp packet: {:?}",
                            err
                        )))
                    }),
            },
        })
        .await
    }

    fn extract_control_attribute(
        media_description: &SDPMediaDescription,
    ) -> RtspServerResult<RtspSDPControl> {
        let control = media_description.get_extension_attr::<RtspSDPControl>();
        if control.is_none() {
            tracing::warn!("media control attribute not found");
            return Err(RtspServerError::InvalidMediaDescription(
                "media control attribute not found".to_owned(),
            ));
        }

        Ok(control.unwrap())
    }

    fn extract_bandwidth(media_description: &SDPMediaDescription) -> RtspServerResult<u64> {
        let bandwidth = if media_description.bandwidth.is_empty() {
            tracing::warn!("no bandwidth attribute found");
            None
        } else {
            let bandwidth = &media_description.bandwidth[0];
            if !matches!(bandwidth.bw_type, SDPBandwidthType::AS) {
                tracing::warn!("unsupported bandwidth type: {}", bandwidth.bw_type);
                None
            } else {
                Some(bandwidth.bandwidth)
            }
        };

        if bandwidth.is_none() {
            tracing::warn!("no bandwidth attribute found");
            return Err(RtspServerError::InvalidMediaDescription(
                "no bandwidth attribute found".to_owned(),
            ));
        }
        Ok(bandwidth.unwrap())
    }

    pub fn session_id(&self) -> &str {
        self.session_id.as_str()
    }

    pub fn media_type(&self) -> &SDPMediaType {
        &self.media_type
    }
}
