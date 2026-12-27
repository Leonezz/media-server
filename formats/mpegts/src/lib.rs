//! Pure Sans-I/O MPEG-2 Transport Stream (ISO/IEC 13818-1) wire format and `WireInspect`.

pub mod crc;
pub mod errors;
pub mod packet;
pub mod pes;
pub mod psi;

pub use crc::crc32_mpeg2;
pub use errors::{MpegTsFormatError, MpegTsFormatResult};
pub use packet::{
    AdaptationField, AdaptationFieldControl, DVB_RS_PARITY_LEN, M2TS_EXTRA_HEADER_LEN,
    M2TS_PACKET_LEN, M2tsPacket, PCR_BASE_MASK_33, PCR_EXTENSION_MOD, PCR_TICKS_27MHZ_MOD, Pcr,
    Pid, ScramblingControl, TS_204_PACKET_LEN, TS_HEADER_LEN, TS_MAX_PAYLOAD_LEN, TS_PACKET_LEN,
    TS_SYNC_BYTE, Ts204Packet, TsPacket, TsPacketStride, detect_ts_stride,
    detect_ts_stride_streaming, find_sync_offset, packetize_bytes,
};
pub use pes::{
    OPUS_CONTROL_SYNCWORD, OpusAudioHeader, PES_START_CODE_PREFIX, PesHeader, PesPacket,
    PtsDtsFlags, TIMESTAMP_33_MAX, Timestamp33, stream_id, stream_id_has_optional_pes_header,
    stream_id_is_video,
};
pub use psi::{
    DVB_EXT_OPUS_AUDIO, HierarchyDescriptor, HierarchyType, MAX_PAT_PMT_SECTION_LEN,
    MAX_PSI_SECTION_LEN, PatProgram, PatSection, PmtSection, PmtStream, TsDescriptor, VvcClock,
    VvcClockRatio, VvcHdrWcg, VvcStreamType, VvcTemporalRange, VvcTimingAndHrdDescriptor,
    VvcTimingInfo, VvcVideoDescriptor, VvcVideoProperties, descriptor_tag,
    extension_descriptor_tag, psi_section_total_len, stream_type, strip_psi_pointer,
    verify_psi_crc_raw,
};
