//! Bidirectional `MediaFrame <-> MPEG-2 TS` adapter with 33-bit clock unwrapping.

pub mod clock;
pub mod demux;
pub mod errors;
pub mod mux;

pub use clock::{
    HALF_MODULO_33, MODULO_33, PCR_TIMESCALE, TS_TIMESCALE, TsClockUnwrapper, ns_to_pcr,
    ns_to_ts_ticks_mod33, signed_mod33_diff, ticks_to_ns_u64,
};
pub use demux::{
    CcDiscontinuityPolicy, DemuxTraceEvent, DemuxedFrame, DemuxedTsPacket, MpegTsDemuxConfig,
    MpegTsStreamDemuxEngine, MpegTsStreamInfo, PacketSliceRef, PsiEvent, StreamCodec,
    VvcAccessUnitSource, VvcNalSource, VvcPesSource, sub_slices_in_payload,
};
pub use errors::{MpegTsAdapterError, MpegTsAdapterResult};
pub use mux::{
    DEFAULT_AUDIO_PID, DEFAULT_PMT_PID, DEFAULT_VIDEO_PID, MpegTsMuxConfig, MpegTsMuxer,
};
