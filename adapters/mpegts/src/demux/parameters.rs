//! Trace the parameter table at the same point as each accepted write.
//! Parameter-only PES packets need not yield a configuration or a picture.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use bytes::Bytes;
use codec_common::video::{HevcVideoConfig, VideoConfig};
use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind, ParameterNal, ParameterOmissions};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit, pps::Pps,
    sps::Sps,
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

    pub(super) fn ignore(&mut self, ordinal: usize, range: Range<usize>, kind: ParameterKind) {
        self.record(ordinal, range, ParameterEffect::Ignored(kind));
    }

    pub(super) fn install<T: PartialEq>(
        &mut self,
        table: &mut BTreeMap<u8, T>,
        key: ParameterKey,
        value: T,
        ordinal: usize,
        range: Range<usize>,
    ) {
        let effect = if table.get(&key.id) == Some(&value) {
            if self.update == TableUpdate::None {
                self.update = TableUpdate::Repeated;
            }
            ParameterEffect::Unchanged(key)
        } else {
            table.insert(key.id, value);
            self.update = TableUpdate::Changed;
            ParameterEffect::Installed(key)
        };
        self.record(ordinal, range, effect);
    }
}

/// Keep the reference decoded at installation even while its parent is
/// absent. Publishing a decoder record never evicts a declaration.
#[derive(Debug, PartialEq)]
pub(super) struct StoredNal<Reference> {
    bytes: Bytes,
    reference: Reference,
}

impl<Reference> StoredNal<Reference> {
    pub(super) fn new(bytes: Bytes, reference: Reference) -> Self {
        Self { bytes, reference }
    }
}

fn resolved_parameters<Parent: Copy>(
    table: &BTreeMap<u8, StoredNal<Parent>>,
    resolved: impl Fn(Parent) -> bool,
) -> impl Iterator<Item = (u8, Bytes)> {
    table
        .iter()
        .filter(move |(_, entry)| resolved(entry.reference))
        .map(|(&id, entry)| (id, entry.bytes.clone()))
}

/// Both decoder records name their primary sequence through the first PPS.
/// Keep the other eligible entries in deterministic table order.
fn select_picture<T>(
    pictures: &mut [T],
    preferred: Option<u8>,
    id: impl Fn(&T) -> u8,
) -> Option<u8> {
    let index = pictures
        .iter()
        .position(|p| preferred.is_none_or(|i| id(p) == i))?;
    pictures[..=index].rotate_right(1);
    Some(id(&pictures[0]))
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
        let mut sequences = BTreeMap::new();
        for (&id, bytes) in &self.h264_sps {
            sequences.insert(id, Sps::try_from(&NalUnit::decode_exact(bytes.clone())?)?);
        }
        let mut pictures = Vec::with_capacity(self.h264_pps.len());
        for entry in self.h264_pps.values() {
            let Some(sps) = sequences.get(&entry.reference) else {
                continue;
            };
            let nal = NalUnit::decode_exact(entry.bytes.clone())?;
            if let Ok(pps) = Pps::try_from((sps.effective_chroma_format(), &nal)) {
                pictures.push(pps);
            }
        }
        let Some(pps) = select_picture(&mut pictures, preferred, |p| p.pic_parameter_set_id) else {
            return Ok(None);
        };
        // The ID spaces each have one more slot than the avcC counts.
        // Admit whole chains in priority order without shrinking the TS table.
        let mut selected = BTreeSet::new();
        pictures = pictures
            .into_iter()
            .filter(|p| {
                let id = p.seq_parameter_set_id;
                if selected.len() >= AvcDecoderConfigurationRecord::MAX_SEQUENCE_PARAMETER_SETS {
                    return selected.contains(&id);
                }
                selected.insert(id);
                true
            })
            .take(AvcDecoderConfigurationRecord::MAX_PICTURE_PARAMETER_SETS)
            .collect();
        let sequences: Vec<_> = sequences
            .into_iter()
            .filter_map(|(id, sps)| selected.contains(&id).then_some(sps))
            .collect();
        let avcc =
            AvcDecoderConfigurationRecord::try_from_inband_parameter_sets(&sequences, &pictures)?;
        Ok(Some((
            pps,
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
        // A PPS awaiting its SPS (or an SPS awaiting its VPS) must not
        // invalidate a different picture's complete decoding chain.
        let sequences: BTreeMap<_, _> =
            resolved_parameters(&self.hevc_sps, |vps| self.hevc_vps.contains_key(&vps.get()))
                .collect();
        let mut pictures: Vec<_> =
            resolved_parameters(&self.hevc_pps, |sps| sequences.contains_key(&sps.get())).collect();
        let Some(pps) = select_picture(&mut pictures, preferred, |p| p.0) else {
            return Ok(None);
        };
        let Some(config) = HevcVideoConfig::from_parameter_sets(
            &self.hevc_vps.values().cloned().collect::<Vec<_>>(),
            &sequences.into_values().collect::<Vec<_>>(),
            &pictures
                .into_iter()
                .map(|(_, bytes)| bytes)
                .collect::<Vec<_>>(),
        )?
        else {
            return Ok(None);
        };
        let Some(hvcc) = &config.hvcc else {
            return Ok(None);
        };
        if config.pps.as_ref().is_none_or(|p| p.pps_id.get() != pps) {
            return Ok(None);
        }
        Ok(Some((
            pps,
            hvcc.encode_to_bytes()?,
            VideoConfig::from(config),
        )))
    }
}
