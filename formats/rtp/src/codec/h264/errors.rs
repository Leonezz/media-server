use std::io;

use codec_h264::errors::H264CodecError;
use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use crate::errors::RtpError;

use super::paramters::packetization_mode::PacketizationMode;
#[with_context]
#[derive(Debug, Error)]
pub enum RtpH264Error {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("H.264 codec error")]
    H264CodecError(#[from] H264CodecError),
    #[error("RTP framing error")]
    RtpError(#[from] RtpError),
    #[context]
    #[error("invalid H.264 parameter update")]
    ParameterUpdate,
    #[error("invalid mtu: {0}")]
    InvalidMTU(usize),
    #[error("unknown H.264 packetization mode")]
    UnknownPacketizationMode,
    #[error("H.264 parameter set ({bytes} bytes) exceeds single-NALU MTU {mtu}")]
    ParameterSetTooLarge { bytes: usize, mtu: usize },
    #[error("invalid packet type for h264: {0}")]
    InvalidH264PacketType(u8),
    #[error("missing or discontinuous H.264 fragment")]
    FragmentGap,
    #[error("H.264 fragments exceed reassembly capacity {limit}")]
    FragmentCapacity { limit: usize },
    #[error("unexpected H.264 {kind} packet in packetization mode {mode}")]
    UnexpectedPacketType {
        kind: &'static str,
        mode: PacketizationMode,
    },
    #[error("unsupported packetization mode: {0}")]
    UnsupportedPacketizationMode(PacketizationMode),
}

impl Diagnostic for RtpH264Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::RtpError(ref e) => return e.diagnostic(),
            Self::H264CodecError(ref e) => return e.diagnostic(),
            Self::ParameterUpdate(ref e) => return e.diagnostic(),
            Self::InvalidMTU(mtu) => reason!("rtp.mtu", mtu),
            Self::UnknownPacketizationMode => reason!("rtp.h264_unknown_mode"),
            Self::ParameterSetTooLarge { bytes, mtu } => {
                reason!("rtp.h264_parameter_limit", bytes, mtu)
            }
            Self::InvalidH264PacketType(kind) => reason!("rtp.h264_packet_type", kind),
            Self::FragmentGap => reason!("rtp.h264_fragment_gap"),
            Self::FragmentCapacity { limit } => reason!("rtp.h264_fragment_limit", limit),
            Self::UnexpectedPacketType { kind, mode } => {
                reason!("rtp.h264_unexpected_packet", kind, mode = mode as u8)
            }
            Self::UnsupportedPacketizationMode(mode) => {
                reason!("rtp.h264_unsupported_mode", mode = mode as u8)
            }
        })
    }
}

pub type RtpH264Result<T> = Result<T, RtpH264Error>;
