use codec_common::errors::CodecCommonError;
use rtp_formats::{
    codec::{h264::paramters::errors::H264SDPError, mpeg4_generic::errors::RtpMpeg4Error},
    errors::RtpError,
};
use sdp_formats::errors::SDPError;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum RtpAdapterError {
    #[error("rtp format error: {0}")]
    Rtp(#[from] RtpError),
    #[error("h264 sdp fmtp error: {0}")]
    H264Sdp(#[from] H264SDPError),
    #[error("mpeg4-generic sdp fmtp error: {0}")]
    Mpeg4Sdp(#[source] RtpMpeg4Error),
    #[error("sdp format error: {0}")]
    Sdp(#[from] SDPError),
    #[error("codec common error: {0}")]
    CodecCommon(#[from] CodecCommonError),
    #[error("invalid RTP {field} for PT {payload_type} at {clock_rate} Hz")]
    InvalidMapping {
        field: &'static str,
        payload_type: u8,
        clock_rate: u64,
    },
    #[error("interleaved H.264 packetization is unsupported")]
    InterleavedH264,
    #[context]
    #[error("unusable RTP payload")]
    InvalidPayload,
    #[context]
    #[error("invalid RTP track configuration")]
    ConfigureTrack,
    #[context]
    #[error("cannot packetize RTP sample")]
    PacketizeSample,
    #[context]
    #[error("cannot assemble RTP packets")]
    BuildPackets,
    #[error("a previous RTP sample is still pending")]
    PendingSample,
    #[error("RTP sample exceeds packetization limits")]
    SampleTooLarge,
    #[error("RTP batch budget cannot hold the next packet ({0} bytes)")]
    BatchTooSmall(usize),
    #[error("AAC sampling frequency must be positive")]
    InvalidAacRate,
    #[error("expected codec configuration")]
    ExpectedConfiguration,
    #[error("unsupported telephone-event code {event}")]
    UnsupportedDtmfEvent { event: u8 },
}

impl From<RtpMpeg4Error> for RtpAdapterError {
    fn from(error: RtpMpeg4Error) -> Self {
        match error {
            RtpMpeg4Error::CodecCommon(error) => Self::CodecCommon(error),
            RtpMpeg4Error::ExpectedConfiguration => Self::ExpectedConfiguration,
            RtpMpeg4Error::InvalidMapping {
                field,
                payload_type,
                clock_rate,
            } => Self::InvalidMapping {
                field,
                payload_type,
                clock_rate,
            },
            error => Self::Mpeg4Sdp(error),
        }
    }
}

impl Diagnostic for RtpAdapterError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Rtp(e) => return e.diagnostic(),
            Self::H264Sdp(e) => return e.diagnostic(),
            Self::Mpeg4Sdp(e) => return e.diagnostic(),
            Self::Sdp(e) => return e.diagnostic(),
            Self::CodecCommon(e) => return e.diagnostic(),
            Self::InvalidMapping {
                field,
                payload_type,
                clock_rate,
            } => reason!(
                "rtp.mapping",
                field = *field,
                pt = *payload_type,
                clock_rate = *clock_rate
            ),
            Self::InterleavedH264 => reason!("rtp.h264_unsupported_mode", mode = 2u8),
            Self::InvalidPayload(error) => error.diagnostic_or("rtp.invalid_payload"),
            Self::ConfigureTrack(error) => error.diagnostic_or("rtp.configuration"),
            Self::PacketizeSample(error) => error.diagnostic_or("rtp.packetize"),
            Self::BuildPackets(error) => error.diagnostic_or("rtp.build_packets"),
            Self::PendingSample => reason!("rtp.sample_pending"),
            Self::SampleTooLarge => reason!("rtp.sample_limit"),
            Self::BatchTooSmall(bytes) => reason!("rtp.batch_capacity", required = *bytes),
            Self::InvalidAacRate => reason!("rtp.aac_rate"),
            Self::ExpectedConfiguration => reason!("rtp.expected_configuration"),
            Self::UnsupportedDtmfEvent { event } => {
                reason!("rtp.unsupported_dtmf_event", event = *event)
            }
        })
    }
}

pub type RtpAdapterResult<T> = Result<T, RtpAdapterError>;
