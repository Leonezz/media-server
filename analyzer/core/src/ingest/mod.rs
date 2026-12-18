use std::ops::Range;

use crate::{
    detect::InputFormat,
    errors::{AnalyzerError, AnalyzerResult},
    model::{MediaFrame, MediaTrack, PacketRecord, SignalingEvent, SubUnit, TransportEvent},
    source::ByteSource,
};

pub mod adts;
pub mod annexb;
pub mod av1;
pub mod flv;
pub mod ivf;
pub mod pcap;
pub mod signaling;

/// Opaque container state shared by an ingest draft and its published snapshots.
/// Each format owns its accessors and the meaning of configuration offsets.
#[derive(Debug, Clone, Default)]
pub struct ContainerConfigs {
    flv: flv::FlvConfigs,
}

#[derive(Debug, Clone, Default)]
pub struct IngestDraft {
    pub container_configs: ContainerConfigs,
    pub frame_times: imbl::HashMap<crate::FrameId, crate::FrameTime>,
    pub container_header_range: Option<Range<usize>>,
    pub tracks: Vec<MediaTrack>,
    pub frames: crate::SnapshotVec<MediaFrame>,
    pub sub_units: crate::SnapshotVec<SubUnit>,
    pub packets: crate::SnapshotVec<PacketRecord>,
    pub transport: crate::SnapshotVec<TransportEvent>,
    pub signaling: crate::SnapshotVec<SignalingEvent>,
}

pub fn ingest_source(source: &ByteSource, format: InputFormat) -> AnalyzerResult<IngestDraft> {
    match format {
        InputFormat::Flv => flv::ingest_flv(source),
        InputFormat::AnnexBH264 => annexb::ingest_annexb(source, false),
        InputFormat::AnnexBHevc => annexb::ingest_annexb(source, true),
        InputFormat::Ivf => ivf::ingest_ivf(source),
        InputFormat::Av1Obu => av1::ingest_av1_obu(source),
        InputFormat::AacAdts => adts::ingest_aac_adts(source),
        InputFormat::Pcap => pcap::ingest_pcap(source),
        InputFormat::PcapNg => pcap::ingest_pcapng(source),
        InputFormat::Rtsp => signaling::ingest_rtsp(source),
        InputFormat::Sdp => signaling::ingest_sdp(source),
        InputFormat::Unknown => Err(AnalyzerError::UnsupportedFormat(
            "unrecognized input format".to_owned(),
        )),
    }
}
