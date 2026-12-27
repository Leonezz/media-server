//! Bidirectional MPEG-2 Program Stream (`PS`) adapter, GB/T 28181 PS-RTP packetizer/depacketizer,
//! and RFC 4571 TCP length-prefix framer.

pub mod clock;
pub mod demux;
pub mod errors;
pub mod mux;
pub mod rtp;

pub use clock::{
    PS_TIMESCALE, PsClockUnwrapper, ns_to_ps_ticks, signed_mod33_diff, ticks_to_ns_u64,
};
pub use demux::{
    MAX_DEMUX_BUFFER_BYTES, MAX_RESYNC_BYTES, MpegPsDemuxer, MpegPsRecordDemuxer, PsRecordOutput,
    PsVideoAccessUnit, PsVideoKind,
};
pub use errors::{MpegPsAdapterError, MpegPsAdapterResult};
pub use mux::{MAX_PES_PAYLOAD_BYTES, MpegPsMuxer};
pub use rtp::{DEFAULT_MAX_RTP_PAYLOAD_LEN, PsRtpDepacketizer, PsRtpPacketizer, Rfc4571Framer};
