use std::ops::Range;

use codec_h264::nalu_type::NALUType;
use codec_hevc::nalu::HevcNaluType;

use crate::{
    detect::InputFormat,
    errors::{AnalyzerError, AnalyzerResult},
    model::{
        FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketRecord, SignalingEvent,
        SubUnit, SubUnitId, SubUnitKind, TransportEvent,
    },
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
    ingest_observed(source, format, &mut ())
}

pub(crate) fn ingest_observed(
    source: &ByteSource,
    format: InputFormat,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    match format {
        InputFormat::Flv => flv::ingest_flv(source),
        InputFormat::AnnexBH264 => annexb::ingest_annexb_observed(source, false, observer),
        InputFormat::AnnexBHevc => annexb::ingest_annexb_observed(source, true, observer),
        InputFormat::Ivf => ivf::ingest_ivf_observed(source, observer),
        InputFormat::Av1Obu => av1::ingest_av1_obu_observed(source, observer),
        InputFormat::AacAdts => adts::ingest_aac_adts_observed(source, observer),
        InputFormat::Pcap => pcap::ingest_pcap_observed(source, observer),
        InputFormat::PcapNg => pcap::ingest_pcapng_observed(source, observer),
        InputFormat::Rtsp => signaling::ingest_rtsp_observed(source, observer),
        InputFormat::Sdp => signaling::ingest_sdp(source),
        InputFormat::Unknown => Err(AnalyzerError::UnsupportedFormat(
            "unrecognized input format".to_owned(),
        )),
    }
}

/// Keep the NAL selectors consistent across files and live captures.
pub fn hevc_nalu_label(ty: HevcNaluType, len: usize) -> String {
    let name = match ty {
        HevcNaluType::PrefixSeiNut => "Prefix SEI",
        HevcNaluType::SuffixSeiNut => "Suffix SEI",
        HevcNaluType::VpsNut => "VPS",
        HevcNaluType::SpsNut => "SPS",
        HevcNaluType::PpsNut => "PPS",
        HevcNaluType::AudNut => "AUD",
        HevcNaluType::EosNut => "End of sequence",
        HevcNaluType::EobNut => "End of bitstream",
        HevcNaluType::FdNut => "Filler data",
        HevcNaluType::BlaWLp | HevcNaluType::BlaWRadl | HevcNaluType::BlaNLp => "BLA",
        HevcNaluType::IdrWRadl | HevcNaluType::IdrNLp => "IDR",
        HevcNaluType::CraNut => "CRA",
        _ => return format!("HEVC NALU type {} ({len}B)", ty.as_u8()),
    };
    format!("HEVC {name} (type {}, {len}B)", ty.as_u8())
}

pub fn avc_nalu_label(ty: NALUType, len: usize) -> String {
    let name = match ty {
        NALUType::SPS => "SPS",
        NALUType::PPS => "PPS",
        NALUType::IDRSlice => "IDR Slice",
        NALUType::NonIDRSlice => "Non-IDR Slice",
        NALUType::SEI => "SEI",
        NALUType::AccessUnitDelimiter => "AUD",
        _ => "NALU",
    };
    format!("H.264 {name} (type {}, {len}B)", u8::from(ty))
}

/// Project a codec NAL onto the shared Annex B / length-prefixed media index.
fn index_nalu(
    id: SubUnitId,
    frame_id: FrameId,
    start: usize,
    bytes: &[u8],
    is_hevc: bool,
) -> (SubUnit, FrameKind) {
    let len = bytes.len();
    let first = bytes[0];
    let (kind, inspect_target, label, frame_kind) = if is_hevc {
        let ty = HevcNaluType::from_header_byte(first);
        let nal_type = ty.as_u8();
        let frame_kind = if ty.is_parameter_set() {
            FrameKind::Config
        } else if matches!(nal_type, 16..=21) {
            FrameKind::VideoKey
        } else if ty.is_vcl() {
            FrameKind::VideoDelta
        } else {
            FrameKind::Script
        };
        (
            SubUnitKind::HevcNalu { nal_type },
            InspectTarget::HevcNalu,
            hevc_nalu_label(ty, len),
            frame_kind,
        )
    } else {
        let ty = NALUType::from_header_byte(first);
        let nal_type = u8::from(ty);
        let target = match ty {
            NALUType::SPS => InspectTarget::H264Sps,
            NALUType::PPS => InspectTarget::H264Pps,
            _ => InspectTarget::H264Nalu,
        };
        let frame_kind = match ty {
            NALUType::SPS | NALUType::PPS | NALUType::SPSExtension => FrameKind::Config,
            NALUType::IDRSlice => FrameKind::VideoKey,
            _ if ty.is_vcl() => FrameKind::VideoDelta,
            _ => FrameKind::Script,
        };
        (
            SubUnitKind::H264Nalu { nal_type },
            target,
            avc_nalu_label(ty, len),
            frame_kind,
        )
    };
    (
        SubUnit {
            id,
            frame_id,
            kind,
            label,
            byte_range: start..start + len,
            inspect_target,
        },
        frame_kind,
    )
}
