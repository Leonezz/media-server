//! Slice context in decoding order. An in-band parameter set becomes visible
//! at its end, including to following NALs in the same access unit. Sequence
//! headers replace a track's set of IDs. Presentation timestamps can reorder.

use std::sync::{Arc, LazyLock};

use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu_type::NALUType,
    slice::ParameterSets,
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord, nalu::HevcNaluType, slice::HevcParameterSets,
};
use wire_codec::WireDecode;

use crate::{
    AnalysisSession, ByteSource, EntityAnchor, FrameId, SnapshotVec, SubUnit, SubUnitKind,
};

#[derive(Debug, Clone, Default)]
pub(crate) enum VideoParameters {
    #[default]
    Missing,
    Avc(Arc<ParameterSets>),
    Hevc(Arc<HevcParameterSets>),
}

impl VideoParameters {
    pub(crate) fn avc(&self) -> &ParameterSets {
        static EMPTY: LazyLock<ParameterSets> = LazyLock::new(ParameterSets::default);
        match self {
            Self::Avc(sets) => sets,
            _ => &EMPTY,
        }
    }

    pub(crate) fn hevc(&self) -> &HevcParameterSets {
        static EMPTY: LazyLock<HevcParameterSets> = LazyLock::new(HevcParameterSets::default);
        match self {
            Self::Hevc(sets) => sets,
            _ => &EMPTY,
        }
    }
}

pub(super) fn is_parameter_unit(kind: &SubUnitKind) -> bool {
    match *kind {
        SubUnitKind::AvcDecoderConfig | SubUnitKind::HevcDecoderConfig => true,
        SubUnitKind::H264Nalu { nal_type } => {
            matches!(
                NALUType::try_from(nal_type),
                Ok(NALUType::SPS | NALUType::PPS)
            )
        }
        SubUnitKind::HevcNalu { nal_type } => {
            HevcNaluType::try_from_u8(nal_type).is_ok_and(HevcNaluType::is_parameter_set)
        }
        _ => false,
    }
}

/// One entry per change, shared across snapshots and projected onto the local
/// offsets of an HTTP chunk when its packet list becomes available.
#[derive(Clone, Debug, Default)]
pub(crate) struct ParameterTimeline(SnapshotVec<(usize, VideoParameters)>);

impl ParameterTimeline {
    pub(crate) fn at(&self, start: usize) -> &VideoParameters {
        let end = self.0.partition_point(|(offset, _)| *offset <= start);
        match end.checked_sub(1) {
            Some(i) => &self.0[i].1,
            None => &VideoParameters::Missing,
        }
    }

    pub(crate) fn record(&mut self, offset: usize, next: &VideoParameters) {
        let previous = self
            .0
            .last()
            .map_or(&VideoParameters::Missing, |(_, old)| old);
        let unchanged = match (previous, next) {
            (VideoParameters::Missing, VideoParameters::Missing) => true,
            (VideoParameters::Avc(a), VideoParameters::Avc(b)) => Arc::ptr_eq(a, b),
            (VideoParameters::Hevc(a), VideoParameters::Hevc(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !unchanged {
            self.0.push((offset, next.clone()));
        }
    }

    pub(super) fn observe(&mut self, source: &ByteSource, unit: &SubUnit) {
        let Ok(bytes) = source.slice_bytes(unit.byte_range.clone()) else {
            return;
        };
        let next = match unit.kind {
            SubUnitKind::AvcDecoderConfig => {
                AvcDecoderConfigurationRecord::decode_from_bytes(bytes)
                    .map(|cfg| VideoParameters::Avc(Arc::new(ParameterSets::from_avcc(&cfg))))
                    .unwrap_or_default()
            }
            SubUnitKind::HevcDecoderConfig => {
                HevcDecoderConfigurationRecord::decode_from_bytes(bytes)
                    .map(|cfg| VideoParameters::Hevc(Arc::new(HevcParameterSets::from_hvcc(&cfg))))
                    .unwrap_or_default()
            }
            SubUnitKind::H264Nalu { .. } => {
                let mut sets = self.at(unit.byte_range.start).avc().clone();
                if !sets.observe_bytes(bytes) {
                    return;
                }
                VideoParameters::Avc(Arc::new(sets))
            }
            SubUnitKind::HevcNalu { .. } => {
                let mut sets = self.at(unit.byte_range.start).hevc().clone();
                if !sets.observe_bytes(bytes) {
                    return;
                }
                VideoParameters::Hevc(Arc::new(sets))
            }
            _ => return,
        };
        // A configuration record is self-contained. A nested PPS must see the
        // SPS of its own avcC even when a previous record reused the same ID.
        // In-band parameter sets only affect subsequent NALs.
        let offset = match unit.kind {
            SubUnitKind::AvcDecoderConfig | SubUnitKind::HevcDecoderConfig => unit.byte_range.start,
            _ => unit.byte_range.end,
        };
        self.record(offset, &next);
    }
}

impl AnalysisSession {
    pub(crate) fn video_parameters(
        &self,
        frame: Option<FrameId>,
        start: usize,
    ) -> &VideoParameters {
        // Compatibility LineageLayer values only carry their original source range.
        let frame = frame.or_else(|| match self.anchor_at_offset(start)? {
            EntityAnchor::Frame(id) => Some(id),
            EntityAnchor::Packet(id) => self.packet(id)?.frame_id,
            EntityAnchor::SubUnit(id) => Some(self.sub_unit(id)?.frame_id),
            _ => None,
        });
        frame
            .and_then(|id| self.frame(id))
            .and_then(|frame| self.index.parameters.get(&frame.track_id))
            .map_or(&VideoParameters::Missing, |changes| changes.at(start))
    }
}
