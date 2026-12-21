//! Slice context in decoding order. An in-band parameter set becomes visible
//! at its end, including to following NALs in the same access unit. Container
//! sequence headers replace a track's set of IDs. RTP updates only the supplied IDs.

use crate::index::BuiltinSession;
use std::sync::{Arc, LazyLock};

use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu_type::NALUType,
    slice::AvcParameterSets,
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord, nalu::HevcNaluType, slice::HevcParameterSets,
};
use wire_codec::WireDecode;

use crate::{AnalysisSession, ByteSource, ConfigurationUpdate, FrameId, SubUnit, SubUnitKind};

#[derive(Debug, Clone, Default)]
pub(crate) enum VideoParameters {
    #[default]
    Missing,
    Avc(Arc<AvcParameterSets>),
    Hevc(Arc<HevcParameterSets>),
}

impl VideoParameters {
    pub(crate) fn avc(&self) -> &AvcParameterSets {
        static EMPTY: LazyLock<AvcParameterSets> = LazyLock::new(AvcParameterSets::default);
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

pub(crate) fn is_parameter_unit(kind: &SubUnitKind) -> bool {
    match *kind {
        crate::units::AVC_DECODER_CONFIG | crate::units::HEVC_DECODER_CONFIG => true,
        SubUnitKind::Tagged {
            schema: crate::units::H264_NALU,
            code: nal_type,
        } => {
            matches!(
                NALUType::try_from(nal_type),
                Ok(NALUType::SPS | NALUType::PPS)
            )
        }
        SubUnitKind::Tagged {
            schema: crate::units::HEVC_NALU,
            code: nal_type,
        } => HevcNaluType::try_from_u8(nal_type).is_ok_and(HevcNaluType::is_parameter_set),
        _ => false,
    }
}

/// One entry per change, shared by recording, packet and HTTP inspection.
#[derive(Clone, Debug, Default)]
pub(crate) struct ParameterTimeline(imbl::OrdMap<(FrameId, usize), VideoParameters>);

impl ParameterTimeline {
    #[cfg(test)]
    fn at(&self, start: usize) -> &VideoParameters {
        self.at_frame(FrameId(0), start)
    }

    // Byte position alone cannot order a file with mdat before moov, or
    // two changes that select the same sample description again.
    pub(crate) fn at_frame(&self, frame: FrameId, start: usize) -> &VideoParameters {
        self.0
            .get_prev(&(frame, start))
            .map_or(&VideoParameters::Missing, |(_, params)| params)
    }

    #[cfg(test)]
    fn record(&mut self, offset: usize, next: &VideoParameters) {
        self.record_frame(FrameId(0), offset, next);
    }

    fn record_frame(&mut self, frame: FrameId, offset: usize, next: &VideoParameters) {
        // An in-band NAL can end at the start of a configuration record.
        // The later snapshot owns that offset. Late inserts stay in wire order.
        let previous = self.at_frame(frame, offset);
        let unchanged = match (previous, next) {
            (VideoParameters::Missing, VideoParameters::Missing) => true,
            (VideoParameters::Avc(a), VideoParameters::Avc(b)) => Arc::ptr_eq(a, b),
            (VideoParameters::Hevc(a), VideoParameters::Hevc(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !unchanged {
            self.0.insert((frame, offset), next.clone());
        }
    }

    pub(super) fn discontinuity(&mut self, frame: FrameId) {
        self.record_frame(frame, 0, &VideoParameters::Missing);
    }

    /// A packet loss may have hidden a replacement SPS or PPS. Never publish
    /// a partial snapshot from a broken access unit, or reuse its predecessor.
    pub(super) fn observe_captured_avc(
        &mut self,
        record: crate::RecordContext<'_>,
        fragments: Option<Vec<crate::ByteBacking>>,
    ) -> Result<(), crate::ReferenceError> {
        use crate::{ByteBacking, ReferenceError};
        let frame = record.frame;
        let mut trial = self.clone();
        let mut observe =
            |id, start, end, bytes: crate::AnalyzerResult<tokio_util::bytes::Bytes>| {
                let bytes = bytes.map_err(|error| {
                    ReferenceError::at(
                        frame,
                        "references.read",
                        id,
                        "Parameter set unavailable",
                        error,
                    )
                })?;
                if !matches!(
                    bytes.first().map(|&b| NALUType::from_header_byte(b)),
                    Some(NALUType::SPS | NALUType::PPS)
                ) {
                    return Ok(());
                }
                let mut sets = trial.at_frame(frame.id, start).avc().clone();
                if codec_h264::nalu::NalUnit::decode_exact(bytes)
                    .and_then(|nal| sets.try_observe(&nal))
                    .map_err(|error| {
                        ReferenceError::at(
                            frame,
                            "references.avc_parameter",
                            id,
                            "Invalid AVC parameter set",
                            error,
                        )
                    })?
                {
                    trial.record_frame(frame.id, end, &VideoParameters::Avc(Arc::new(sets)));
                }
                Ok(())
            };
        if let Some(nals) = fragments {
            for nal in nals {
                let (start, end) = crate::ingest::pcap::avc::arrival(&nal);
                let bytes = match nal {
                    ByteBacking::StreamSlice { layer_range, .. } => {
                        record.source.slice_bytes(layer_range)
                    }
                    ByteBacking::Reassembled { bytes, .. } => Ok(bytes),
                    _ => unreachable!("only contiguous or assembled NALs"),
                };
                observe(None, start, end, bytes)?;
            }
        } else {
            for unit in record.children().filter(|s| is_parameter_unit(&s.kind)) {
                let range = &unit.byte_range;
                observe(
                    Some(unit.id),
                    range.start,
                    range.end,
                    record.source.slice_bytes(range.clone()),
                )?;
            }
        }
        *self = trial;
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        update: ConfigurationUpdate,
        source: &ByteSource,
        unit: &SubUnit,
    ) {
        let Ok(bytes) = source.slice_bytes(unit.byte_range.clone()) else {
            return;
        };
        // RTSP starts with the SDP configuration. Later records are synthesized
        // from the latest RTP parameter sets and may carry only a single PPS.
        // Their packet links can arrive after the media frame, so use the track
        // snapshot at the record's offset even during a full index rebuild.
        let prior_config = || match update {
            ConfigurationUpdate::Merge => self.at_frame(unit.frame_id, unit.byte_range.start),
            ConfigurationUpdate::Replace => &VideoParameters::Missing,
        };
        let next = match unit.kind {
            crate::units::AVC_DECODER_CONFIG => AvcDecoderConfigurationRecord::decode_exact(bytes)
                .map(|cfg| {
                    let mut sets = prior_config().avc().clone();
                    sets.update_from_avcc(&cfg);
                    VideoParameters::Avc(Arc::new(sets))
                })
                .unwrap_or_default(),
            crate::units::HEVC_DECODER_CONFIG => {
                HevcDecoderConfigurationRecord::decode_exact(bytes)
                    .map(|cfg| {
                        let mut sets = prior_config().hevc().clone();
                        sets.update_from_hvcc(&cfg);
                        VideoParameters::Hevc(Arc::new(sets))
                    })
                    .unwrap_or_default()
            }
            SubUnitKind::Tagged {
                schema: crate::units::H264_NALU,
                ..
            } => {
                let mut sets = self
                    .at_frame(unit.frame_id, unit.byte_range.start)
                    .avc()
                    .clone();
                if !sets.observe_bytes(bytes) {
                    return;
                }
                VideoParameters::Avc(Arc::new(sets))
            }
            SubUnitKind::Tagged {
                schema: crate::units::HEVC_NALU,
                ..
            } => {
                let mut sets = self
                    .at_frame(unit.frame_id, unit.byte_range.start)
                    .hevc()
                    .clone();
                if !sets.observe_bytes(bytes) {
                    return;
                }
                VideoParameters::Hevc(Arc::new(sets))
            }
            _ => return,
        };
        // A nested PPS must see the SPS of its own avcC, including when a
        // previous record reused the same ID.
        // In-band parameter sets only affect subsequent NALs.
        let offset = match unit.kind {
            crate::units::AVC_DECODER_CONFIG | crate::units::HEVC_DECODER_CONFIG => {
                unit.byte_range.start
            }
            _ => unit.byte_range.end,
        };
        self.record_frame(unit.frame_id, offset, &next);
    }
}

pub(crate) trait ParameterQuery {
    fn video_parameters(&self, frame: Option<FrameId>, start: usize) -> &VideoParameters;
}

impl ParameterQuery for AnalysisSession {
    fn video_parameters(&self, frame: Option<FrameId>, start: usize) -> &VideoParameters {
        let Some(frame) = frame.and_then(|id| self.frame(id)) else {
            return &VideoParameters::Missing;
        };
        self.builtin()
            .and_then(|s| s.video(frame.codec.id()?)?.parameters(frame.track_id))
            .map_or(&VideoParameters::Missing, |changes| {
                changes.at_frame(frame.id, start)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtsp_updates_only_announced_ids_while_flv_replaces_all_sets() {
        use std::num::NonZeroU32;

        use codec_hevc::params::{HevcPps, HevcPpsId, HevcSps};
        use tokio_util::bytes::Bytes;
        use wire_codec::WireEncode;

        use crate::SubUnitId;

        let avcc = |pps: &[u8]| {
            // Baseline SPS 0 and one of two PPSs referencing it.
            let header = [
                1, 0x42, 0, 0x1e, 0xff, 0xe1, 0, 8, 0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4, 1, 0, 4,
            ];
            Bytes::from([&header[..], pps].concat())
        };
        let hvcc = |id| {
            let dim = NonZeroU32::new(192).unwrap();
            let sps = HevcSps::minimal_main(dim, dim, Default::default());
            let pps = HevcPps {
                pps_id: HevcPpsId::try_new(id).unwrap(),
                ..Default::default()
            };
            HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vec![],
                vec![sps.to_nalu().encode_to_bytes().unwrap()],
                vec![pps.to_nalu().encode_to_bytes().unwrap()],
                &sps,
            )
            .unwrap()
            .encode_to_bytes()
            .unwrap()
        };
        let active = |params: &VideoParameters| {
            [0, 1].map(|id| match params {
                VideoParameters::Avc(sets) => sets.decoder_ebsp(id).is_some(),
                VideoParameters::Hevc(sets) => sets.decoder_parameters(id).is_some(),
                VideoParameters::Missing => false,
            })
        };
        for (kind, inspect_target, records) in [
            (
                crate::units::AVC_DECODER_CONFIG,
                crate::targets::H264_AVCC_CONFIG,
                [
                    avcc(&[0x68, 0xce, 0x3c, 0x80]),
                    avcc(&[0x68, 0x53, 0x8f, 0x20]),
                ],
            ),
            (
                crate::units::HEVC_DECODER_CONFIG,
                crate::targets::HEVC_HVCC_CONFIG,
                [hvcc(0), hvcc(1)],
            ),
        ] {
            let source = ByteSource::from_bytes("configs", records.concat().into());
            let split = records[0].len();
            for format in [crate::formats::RTSP, crate::formats::FLV] {
                let mut timeline = ParameterTimeline::default();
                for (i, byte_range) in [0..split, split..source.len()].into_iter().enumerate() {
                    let unit = SubUnit {
                        id: SubUnitId(i as u32),
                        frame_id: FrameId(i as u32),
                        kind,
                        label: String::new(),
                        byte_range,
                        inspect_target,
                    };
                    timeline.observe(format.profile.configuration_update, &source, &unit);
                }
                assert_eq!(active(timeline.at(0)), [true, false]);
                assert_eq!(
                    active(timeline.at_frame(FrameId(1), split)),
                    [format == crate::formats::RTSP, true]
                );
            }
        }
    }

    #[test]
    fn same_offset_has_one_effective_snapshot() {
        let mut timeline = ParameterTimeline::default();
        let initial = VideoParameters::Avc(Arc::default());
        let update = VideoParameters::Hevc(Arc::default());
        timeline.record(7, &initial);
        timeline.record(11, &initial);
        timeline.record(11, &update);
        timeline.record(11, &initial);
        timeline.record(11, &update);
        assert_eq!(timeline.0.len(), 2);
        timeline.record(8, &VideoParameters::Missing);
        timeline.record(10, &initial);
        assert!(matches!(timeline.at(9), VideoParameters::Missing));
        assert!(matches!(timeline.at(6), VideoParameters::Missing));
        assert!(matches!(timeline.at(10), VideoParameters::Avc(_)));
        assert!(matches!(timeline.at(11), VideoParameters::Hevc(_)));
    }
}
