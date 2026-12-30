//! Bidirectional `MediaFrame <-> MPEG-2 TS` adapter with 33-bit clock unwrapping.

pub mod clock;
pub mod demux;
pub mod errors;
pub mod mux;

pub use clock::{PCR_TIMESCALE, TsClockUnwrapper, ns_to_pcr, ticks_to_ns_u64};
pub use demux::{
    CcDiscontinuityPolicy, DemuxTraceEvent, DemuxedFrame, DemuxedTsPacket, MpegTsDemuxConfig,
    MpegTsStreamDemuxEngine, MpegTsStreamInfo, PacketSliceRef, PsiEvent, StreamCodec, VideoPes,
    VideoPesOutput, VvcAccessUnitSource, VvcNalSource, VvcPesSource, sub_slices_in_payload,
};
pub use errors::{MpegTsAdapterError, MpegTsAdapterResult};
pub use mpeg2_formats::ns_to_ticks_mod33;
pub use mux::{
    DEFAULT_AUDIO_PID, DEFAULT_PMT_PID, DEFAULT_VIDEO_PID, MpegTsMuxConfig, MpegTsMuxPlan,
    MpegTsMuxer, VideoRejection,
};
