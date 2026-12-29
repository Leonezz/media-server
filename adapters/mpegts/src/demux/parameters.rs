//! Trace the parameter table at the same point as each accepted write.
//! Parameter-only PES packets need not yield a configuration or a picture.

use std::{collections::BTreeMap, ops::Range};

use bytes::Bytes;
use codec_common::{
    errors::CodecCommonError,
    video::{HevcVideoConfig, VideoConfig},
};
use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind, ParameterNal, ParameterOmissions};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit, pps::Pps,
    slice::pps_sps_id, sps::Sps,
};
use wire_codec::{WireDecode, WireEncode};

use super::{MpegTsAdapterResult, PacketSliceRef, Pid, StreamCodec, VideoParamState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoPesOutput {
    ParametersOnly,
    Configuration,
    Sample,
    ConfigurationAndSample,
}

/// Emitted before the indicated frame(s). A configuration is synthesized,
/// so a PES that also yields a sample owns just one list of NALs.
#[derive(Debug)]
pub struct VideoPes<'a> {
    pub pid: Pid,
    pub codec: StreamCodec,
    /// First PES with a parameter decision or output in this PID's table.
    /// Unrelated AUD/SEI before it do not pin a capture packet identity.
    pub first_packet: u64,
    /// First packet of the preceding PES with parameter decisions, if any.
    pub previous_update: Option<u64>,
    pub packet_seqs: &'a [u64],
    pub payload_slices: &'a [PacketSliceRef],
    pub after_discontinuity: bool,
    pub output: VideoPesOutput,
    pub changes: Vec<ParameterNal>,
    /// Decisions beyond the recording limit still take effect.
    pub omitted: ParameterOmissions,
}

// Bound auxiliary storage independently of the size of the PES.
const MAX_DECISIONS: usize = 4096;

/// A repeat advances the input cursor without replacing a decoder record.
/// These decisions are independent of the optional, bounded trace.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TableUpdate {
    None,
    Repeated,
    Changed,
}

pub(super) struct VideoChanges {
    enabled: bool,
    pub(super) update: TableUpdate,
    pub(super) entries: Vec<ParameterNal>,
    pub(super) omitted: ParameterOmissions,
}

impl VideoChanges {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            update: TableUpdate::None,
            entries: Vec::new(),
            omitted: ParameterOmissions::default(),
        }
    }

    pub(super) fn observed(&self) -> bool {
        self.omitted.count() > 0 || !self.entries.is_empty()
    }

    fn record(&mut self, ordinal: usize, range: Range<usize>, effect: ParameterEffect) {
        if self.enabled && self.entries.len() < MAX_DECISIONS {
            self.entries.push(ParameterNal {
                ordinal,
                range,
                effect,
            });
        } else {
            self.omitted.record(ordinal);
        }
    }

    pub(super) fn reject(&mut self, ordinal: usize, range: Range<usize>, kind: ParameterKind) {
        self.record(ordinal, range, ParameterEffect::Rejected { kind, id: None });
    }

    pub(super) fn install(
        &mut self,
        table: &mut BTreeMap<u8, Bytes>,
        key: ParameterKey,
        bytes: Bytes,
        ordinal: usize,
        range: Range<usize>,
    ) {
        let effect = if table.get(&key.id) == Some(&bytes) {
            if self.update == TableUpdate::None {
                self.update = TableUpdate::Repeated;
            }
            ParameterEffect::Unchanged(key)
        } else {
            table.insert(key.id, bytes);
            self.update = TableUpdate::Changed;
            ParameterEffect::Installed(key)
        };
        self.record(ordinal, range, effect);
    }
}

/// The PPS selecting a decoder record and the PES publishing it form one
/// snapshot. Never update a convenience SPS independently of the record.
#[derive(Debug)]
pub(super) struct PublishedConfig {
    pub(super) packet: u64,
    pps: u8,
    record: Bytes,
}

impl VideoParamState {
    /// A picture selects the PPS. Parameter-only PES packets keep the
    /// current selection, or prepare the first complete chain on startup.
    pub(super) fn publish(
        &mut self,
        codec: StreamCodec,
        packet: u64,
        picture_pps: Option<u8>,
        update: TableUpdate,
    ) -> MpegTsAdapterResult<Option<VideoConfig>> {
        let current = self.configuration.as_ref().map(|c| c.pps);
        if update != TableUpdate::Changed && (picture_pps.is_none() || picture_pps == current) {
            return Ok(None);
        }
        let preferred = picture_pps.or(current);
        let candidate = match codec {
            StreamCodec::H264 => self.avc_configuration(preferred)?,
            StreamCodec::Hevc => self.hevc_configuration(preferred)?,
            _ => unreachable!("only AVC and HEVC own a parameter table"),
        };
        let Some((pps, record, config)) = candidate else {
            // Missing dependencies cannot be satisfied by a stale publication.
            self.configuration = None;
            return Ok(None);
        };
        if self
            .configuration
            .as_ref()
            .is_some_and(|old| old.record == record)
        {
            return Ok(None);
        }
        config.validate_parameter_sets()?;
        self.configuration = Some(PublishedConfig {
            packet,
            pps,
            record,
        });
        Ok(Some(config))
    }

    fn avc_configuration(
        &self,
        preferred: Option<u8>,
    ) -> MpegTsAdapterResult<Option<(u8, Bytes, VideoConfig)>> {
        if self.h264_sps.is_empty() || self.h264_pps.is_empty() {
            return Ok(None);
        }
        let mut sequences = Vec::with_capacity(self.h264_sps.len());
        for bytes in self.h264_sps.values() {
            sequences.push(Sps::try_from(&NalUnit::decode_exact(bytes.clone())?)?);
        }
        let mut pictures = Vec::with_capacity(self.h264_pps.len());
        for bytes in self.h264_pps.values() {
            let nal = NalUnit::decode_exact(bytes.clone())?;
            if let Ok(id) = pps_sps_id(&nal.body)
                && let Some(sps) = sequences.iter().find(|s| s.seq_parameter_set_id == id)
                && let Ok(pps) = Pps::try_from((sps.effective_chroma_format(), &nal))
            {
                pictures.push(pps);
            }
        }
        // avcC and VideoConfig both derive their primary SPS from PPS[0].
        let Some(index) = pictures
            .iter()
            .position(|p| preferred.is_none_or(|id| p.pic_parameter_set_id == id))
        else {
            return Ok(None);
        };
        pictures.swap(0, index);
        let pps = &pictures[0];
        let avcc =
            AvcDecoderConfigurationRecord::try_from_inband_parameter_sets(&sequences, &pictures)?;
        Ok(Some((
            pps.pic_parameter_set_id,
            avcc.encode_to_bytes()?,
            VideoConfig::from(avcc),
        )))
    }

    fn hevc_configuration(
        &self,
        preferred: Option<u8>,
    ) -> MpegTsAdapterResult<Option<(u8, Bytes, VideoConfig)>> {
        if self.hevc_sps.is_empty() || self.hevc_vps.is_empty() {
            return Ok(None);
        }
        let Some(index) = self
            .hevc_pps
            .keys()
            .position(|&id| preferred.is_none_or(|p| id == p))
        else {
            return Ok(None);
        };
        let mut pictures: Vec<_> = self.hevc_pps.values().cloned().collect();
        pictures.swap(0, index);
        let config = match HevcVideoConfig::from_parameter_sets(
            &self.hevc_vps.values().cloned().collect::<Vec<_>>(),
            &self.hevc_sps.values().cloned().collect::<Vec<_>>(),
            &pictures,
        ) {
            Ok(None) | Err(CodecCommonError::MissingHevcReference { .. }) => return Ok(None),
            Ok(Some(config)) => config,
            Err(error) => return Err(error.into()),
        };
        let (Some(pps), Some(hvcc)) = (&config.pps, &config.hvcc) else {
            return Ok(None);
        };
        Ok(Some((
            pps.pps_id.get(),
            hvcc.encode_to_bytes()?,
            VideoConfig::from(config),
        )))
    }
}
