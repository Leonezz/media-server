use std::ops::Range;

use crate::{
    detect::InputFormat,
    errors::{AnalyzerError, AnalyzerResult},
    model::{MediaFrame, MediaTrack, PacketRecord, SignalingEvent, SubUnit},
    source::ByteSource,
};

pub mod annexb;
pub mod flv;

#[derive(Debug, Default)]
pub struct IngestDraft {
    pub container_header_range: Option<Range<usize>>,
    pub tracks: Vec<MediaTrack>,
    pub frames: Vec<MediaFrame>,
    pub sub_units: Vec<SubUnit>,
    pub packets: Vec<PacketRecord>,
    pub signaling: Vec<SignalingEvent>,
}

pub fn ingest_source(source: &ByteSource, format: InputFormat) -> AnalyzerResult<IngestDraft> {
    match format {
        InputFormat::Flv => flv::ingest_flv(source),
        InputFormat::AnnexBH264 => annexb::ingest_annexb(source, false),
        InputFormat::AnnexBHevc => annexb::ingest_annexb(source, true),
        other => Err(AnalyzerError::UnsupportedFormat(format!(
            "{} is not yet supported by Phase-1 ingester (currently supports FLV and H.264/HEVC Annex-B)",
            other.short_label()
        ))),
    }
}
