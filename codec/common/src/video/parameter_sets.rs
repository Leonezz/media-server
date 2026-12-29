//! Check both representations before an adapter commits a decoder record.
//! Empty out-of-band records are allowed. References into a populated set must
//! resolve, and an explicit parsed parameter must match its own ID in the record.
use std::collections::HashMap;

use bytes::Bytes;
use codec_h26x::{ParameterEffect, ParameterPhase};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, errors::H264CodecError,
    nalu::NalUnit, nalu_type::NALUType, slice::AvcParameterSets,
};
use codec_hevc::{
    errors::{HevcCodecError, HevcCodecResult},
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcLayerId, HevcNalUnit, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
    slice::HevcParameterSets,
};
use codec_vp8::vpcc::VpCodec;
use wire_codec::{BitEncode, BitWrite, MsbBitWriter, WireDecode, WireEncode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{H264VideoConfig, HevcVideoConfig, VideoConfig, VideoFrameUnit};
use crate::errors::{
    CodecCommonError,
    CodecCommonError::{EncodeH264ParameterSet, HevcCodec, InvalidParameterSets},
    CodecCommonResult,
};

impl VideoConfig {
    /// A complete set produces both a decoder record and its unambiguous
    /// change key. Validate supplied NALs even when the next set is pending.
    pub fn from_inband_hevc(
        vps: &[Bytes],
        sps: &[Bytes],
        pps: &[Bytes],
    ) -> CodecCommonResult<Option<(Vec<u8>, Self)>> {
        if vps.is_empty() && sps.is_empty() && pps.is_empty() {
            return Ok(None);
        }
        let Some(parsed) = HevcVideoConfig::from_parameter_sets(vps, sps, pps)? else {
            return Ok(None);
        };
        if parsed.pps.is_none() {
            return Ok(None);
        }
        let record = parsed
            .hvcc
            .as_ref()
            .ok_or(InvalidParameterSets("missing hvcC"))?;
        let signature =
            record
                .encode_to_vec()
                .ctx(CodecCommonError::BuildHevcConfiguration, |e| {
                    frame!("codec.encode_hvcc", arrays = record.arrays.len())
                        .with_reason(e.diagnostic())
                })?;
        Ok(Some((signature, Self::from(parsed))))
    }

    pub fn validate_parameter_sets(&self) -> CodecCommonResult<()> {
        match self {
            VideoConfig::H264(c) => c.validate_parameter_sets(),
            VideoConfig::Hevc(c) => c.validate_parameter_sets(),
            // These immutable snapshots can only be obtained by resolving
            // references through the codec's assembler.
            VideoConfig::Vvc(_) | VideoConfig::Av2(_) => Ok(()),
            VideoConfig::Av1(c) => {
                let embedded = super::Av1VideoConfig::parse_header(&c.av1c)?;
                if let Some(parsed) = &c.sequence_header {
                    c.av1c.validate_sequence(parsed)?;
                }
                if let (Some(raw), Some(parsed)) = (&embedded, &c.sequence_header)
                    && raw != parsed
                {
                    return Err(InvalidParameterSets("conflicting AV1 sequence header"));
                }
                Ok(())
            }
            VideoConfig::Vp8(c) => Ok(c.vpcc.validate_for(VpCodec::Vp8)?),
            VideoConfig::Vp9(c) => Ok(c.vpcc.validate_for(VpCodec::Vp9)?),
        }
    }
}

fn avc_bits(value: &impl BitEncode<Error = H264CodecError>) -> Result<Bytes, H264CodecError> {
    let mut writer = MsbBitWriter::with_capacity(32);
    value.encode_bits(&mut writer)?;
    writer.write_rbsp_trailing_bits();
    Ok(writer.into_ebsp_bytes())
}

pub(super) fn same_avc_bits<T: BitEncode<Error = H264CodecError>>(
    a: &Option<T>,
    b: &Option<T>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => matches!((avc_bits(a), avc_bits(b)), (Ok(a), Ok(b)) if a == b),
        _ => false,
    }
}

#[track_caller]
fn checked_avc_bits(
    value: &impl BitEncode<Error = H264CodecError>,
    kind: &'static str,
    id: u64,
) -> CodecCommonResult<Bytes> {
    avc_bits(value).ctx(EncodeH264ParameterSet, |e| {
        frame!("codec.encode_avc_parameter", kind, id).with_reason(e.diagnostic())
    })
}

fn avc_sets<'a, T: BitEncode<Error = H264CodecError> + 'a>(
    sets: impl Iterator<Item = &'a T>,
    parsed: Option<&T>,
    kind: &'static str,
    id: impl Fn(&T) -> u64,
    conflict: &'static str,
) -> CodecCommonResult<HashMap<u64, Bytes>> {
    let mut seen = HashMap::new();
    for set in sets {
        let raw = checked_avc_bits(set, kind, id(set))?;
        if let Some(old) = seen.insert(id(set), raw.clone())
            && old != raw
        {
            return Err(InvalidParameterSets(conflict));
        }
    }
    if let Some(set) = parsed
        && seen.get(&id(set)) != Some(&checked_avc_bits(set, kind, id(set))?)
    {
        return Err(InvalidParameterSets(conflict));
    }
    Ok(seen)
}

impl H264VideoConfig {
    pub fn validate_parameter_sets(&self) -> CodecCommonResult<()> {
        if let Some(s) = &self.sps
            && (self
                .pps
                .as_ref()
                .is_some_and(|p| p.seq_parameter_set_id != s.seq_parameter_set_id)
                || self
                    .sps_ext
                    .as_ref()
                    .is_some_and(|e| e.seq_parameter_set_id != u64::from(s.seq_parameter_set_id)))
        {
            return Err(InvalidParameterSets(
                "inconsistent parsed AVC parameter references",
            ));
        }
        let Some(record) = &self.avc_decoder_configuration_record else {
            if let Some(sps) = &self.sps {
                checked_avc_bits(sps, "sps", u64::from(sps.seq_parameter_set_id))?;
            }
            if let Some(pps) = &self.pps {
                checked_avc_bits(pps, "pps", u64::from(pps.pic_parameter_set_id))?;
            }
            if let Some(ext) = &self.sps_ext {
                checked_avc_bits(ext, "sps_ext", ext.seq_parameter_set_id)?;
            }
            return Ok(());
        };
        if !matches!(record.length_size_minus_one, 0 | 1 | 3) {
            return Err(
                H264CodecError::InvalidLengthSizeMinusOne(record.length_size_minus_one).into(),
            );
        }
        let sps = avc_sets(
            record
                .sequence_parameter_sets
                .iter()
                .map(|entry| &entry.parameter_set),
            self.sps.as_ref(),
            "sps",
            |s| u64::from(s.seq_parameter_set_id),
            "conflicting AVC SPS",
        )?;
        avc_sets(
            record
                .picture_parameter_sets
                .iter()
                .map(|entry| &entry.parameter_set),
            self.pps.as_ref(),
            "pps",
            |p| u64::from(p.pic_parameter_set_id),
            "conflicting AVC PPS",
        )?;
        let extensions = record
            .sps_ext_related
            .as_ref()
            .map_or(&[][..], |r| r.extensions());
        avc_sets(
            extensions.iter(),
            self.sps_ext.as_ref(),
            "sps_ext",
            |e| e.seq_parameter_set_id,
            "conflicting AVC SPS extension",
        )?;
        if !sps.is_empty()
            && (record
                .picture_parameter_sets
                .iter()
                .any(|p| !sps.contains_key(&u64::from(p.parameter_set.seq_parameter_set_id)))
                || extensions
                    .iter()
                    .any(|e| !sps.contains_key(&e.seq_parameter_set_id)))
        {
            return Err(InvalidParameterSets("unknown AVC SPS reference"));
        }
        Ok(())
    }
}

impl TryFrom<HevcDecoderConfigurationRecord> for VideoConfig {
    type Error = CodecCommonError;

    fn try_from(record: HevcDecoderConfigurationRecord) -> CodecCommonResult<Self> {
        // Raw hvcC inspection can continue past a broken inner NAL. Installing
        // that record as decoder state requires every supplied entry to pass.
        let mut parsed = read_hvcc(&record, None)?;
        parsed.hvcc = Some(record);
        Ok(Self::from(parsed))
    }
}

fn read_hvcc(
    record: &HevcDecoderConfigurationRecord,
    expected: Option<&HevcVideoConfig>,
) -> CodecCommonResult<HevcVideoConfig> {
    record.validate_layout().ctx(HevcCodec, |e| {
        frame!("codec.check_hvcc", arrays = record.arrays.len()).with_reason(e.diagnostic())
    })?;
    read_hevc_parameters(
        record
            .arrays
            .iter()
            .map(|a| (a.nal_unit_type, a.nalus.as_slice())),
        expected,
    )
    .ctx(CodecCommonError::ReadHevcConfiguration, |e| {
        frame!(
            "codec.read_hvcc",
            arrays = record.arrays.len(),
            length_size = record.length_size.byte_len()
        )
        .with_reason(e.diagnostic())
    })
}

fn build_hvcc(
    vps: Vec<Bytes>,
    sps: Vec<Bytes>,
    pps: Vec<Bytes>,
    selected: &HevcSps,
) -> CodecCommonResult<HevcDecoderConfigurationRecord> {
    HevcDecoderConfigurationRecord::try_from_parameter_sets(vps, sps, pps, selected).ctx(
        CodecCommonError::BuildHevcConfiguration,
        |e| {
            frame!(
                "codec.build_hvcc",
                sps_id = selected.sps_id.get(),
                width = selected.cropped_width(),
                height = selected.cropped_height()
            )
            .with_reason(e.diagnostic())
        },
    )
}

impl HevcVideoConfig {
    /// Keep the original record including extensions and its length width,
    /// or synthesize a record from the known sets. Without an SPS, wait for
    /// in-band discovery. A failed encode must never omit a supplied set.
    pub fn to_or_get_hvcc(&self) -> CodecCommonResult<Option<HevcDecoderConfigurationRecord>> {
        self.validate_parameter_sets()?;
        if let Some(record) = &self.hvcc {
            return Ok(Some(record.clone()));
        }
        let Some(sps) = &self.sps else {
            return Ok(None);
        };
        fn encode(kind: &'static str, unit: HevcNalUnit) -> CodecCommonResult<Bytes> {
            unit.encode_to_bytes()
                .ctx(CodecCommonError::EncodeHevcParameterSet, |e| {
                    frame!("codec.encode_hevc_parameter", kind).with_reason(e.diagnostic())
                })
        }
        let vps = self
            .vps
            .as_ref()
            .map(|v| encode("vps", v.to_nalu()))
            .transpose()?;
        let pps = self
            .pps
            .as_ref()
            .map(|p| encode("pps", p.to_nalu()))
            .transpose()?;
        let sps_nal = encode("sps", sps.to_nalu())?;
        build_hvcc(
            vps.into_iter().collect(),
            vec![sps_nal],
            pps.into_iter().collect(),
            sps,
        )
        .map(Some)
    }

    pub fn validate_parameter_sets(&self) -> CodecCommonResult<()> {
        if let Some(s) = &self.sps
            && (self.pps.as_ref().is_some_and(|p| p.sps_id != s.sps_id)
                || self.vps.as_ref().is_some_and(|v| v.vps_id != s.vps_id))
        {
            return Err(InvalidParameterSets(
                "inconsistent parsed HEVC parameter references",
            ));
        }
        let Some(record) = &self.hvcc else {
            return Ok(());
        };
        read_hvcc(record, Some(self))?;
        Ok(())
    }

    /// Build an out-of-band decoder configuration. A missing SPS permits
    /// in-band discovery. Check all headers and parse layer-zero parameters.
    pub fn from_parameter_sets(
        vps: &[Bytes],
        sps: &[Bytes],
        pps: &[Bytes],
    ) -> CodecCommonResult<Option<Self>> {
        let mut parsed = read_hevc_parameters(
            [
                (HevcNaluType::VpsNut, vps),
                (HevcNaluType::SpsNut, sps),
                (HevcNaluType::PpsNut, pps),
            ],
            None,
        )?;
        let Some(selected) = &parsed.sps else {
            return Ok(None);
        };
        parsed.hvcc = Some(build_hvcc(
            vps.to_vec(),
            sps.to_vec(),
            pps.to_vec(),
            selected,
        )?);
        Ok(Some(parsed))
    }
}

/// Check all entries, including parameter sets other than the selected chain.
/// Preserve wire order when picking the first PPS and follow its references.
fn read_hevc_parameters<'a>(
    arrays: impl IntoIterator<Item = (HevcNaluType, &'a [Bytes])>,
    expected: Option<&HevcVideoConfig>,
) -> CodecCommonResult<HevcVideoConfig> {
    fn kind_name(kind: HevcNaluType) -> &'static str {
        match kind {
            HevcNaluType::VpsNut => "vps",
            HevcNaluType::SpsNut => "sps",
            HevcNaluType::PpsNut => "pps",
            _ => "other",
        }
    }
    let mut vps = HashMap::new();
    let mut sps = HashMap::new();
    let mut pps = HashMap::new();
    let mut first_vps = None;
    let mut first_sps = None;
    let mut first_pps = None;
    let mut seen = HashMap::new();
    for (array, (kind, nalus)) in arrays.into_iter().enumerate() {
        for (index, raw) in nalus.iter().enumerate() {
            let mut decode = || -> HevcCodecResult<Option<u8>> {
                let unit = HevcNalUnit::decode_exact(raw.clone())?;
                if unit.header.nal_unit_type != kind {
                    return Err(HevcCodecError::UnexpectedNaluType {
                        expected: kind,
                        actual: unit.header.nal_unit_type,
                    });
                }
                // Other layers have their own syntax and ID namespace. Keep
                // their NALs in hvcC without installing them in layer zero.
                if unit.header.layer_id != HevcLayerId::BASE {
                    return Ok(None);
                }
                Ok(Some(match kind {
                    HevcNaluType::VpsNut => {
                        let v = HevcVps::from_nalu(&unit)?;
                        let id = v.vps_id;
                        first_vps.get_or_insert(id);
                        vps.insert(id, v);
                        id.get()
                    }
                    HevcNaluType::SpsNut => {
                        let s = HevcSps::from_nalu(&unit)?;
                        let id = s.sps_id;
                        first_sps.get_or_insert(id);
                        sps.insert(id, s);
                        id.get()
                    }
                    HevcNaluType::PpsNut => {
                        let p = HevcPps::from_nalu(&unit)?;
                        let id = p.pps_id;
                        first_pps.get_or_insert(id);
                        pps.insert(id, p);
                        id.get()
                    }
                    _ => return Ok(None),
                }))
            };
            let Some(id) = decode().ctx(HevcCodec, |error| {
                let kind = kind_name(kind);
                frame!(
                    "codec.hevc_parameter",
                    kind,
                    array,
                    index,
                    bytes = raw.len()
                )
                .with_reason(error.diagnostic())
            })?
            else {
                continue;
            };
            // The parsed struct may cover only part of the RBSP.
            if let Some(old) = seen.insert((kind, id), raw)
                && old != raw
            {
                return Err(CodecCommonError::ConflictingHevcParameter {
                    kind: kind_name(kind),
                    id,
                    array,
                    index,
                });
            }
        }
    }
    if let Some(parsed) = expected
        && (parsed
            .vps
            .as_ref()
            .is_some_and(|v| vps.get(&v.vps_id) != Some(v))
            || parsed
                .sps
                .as_ref()
                .is_some_and(|s| sps.get(&s.sps_id) != Some(s))
            || parsed
                .pps
                .as_ref()
                .is_some_and(|p| pps.get(&p.pps_id) != Some(p)))
    {
        return Err(InvalidParameterSets(
            "parsed HEVC parameters disagree with hvcC",
        ));
    }
    // Pick a stable failing ID even if more than one reference is bad.
    if !vps.is_empty()
        && let Some(s) = sps
            .values()
            .filter(|s| !vps.contains_key(&s.vps_id))
            .min_by_key(|s| s.sps_id.get())
    {
        return Err(CodecCommonError::MissingHevcReference {
            kind: "sps",
            id: s.sps_id.get(),
            target: "vps",
            target_id: s.vps_id.get(),
        });
    }
    if !sps.is_empty()
        && let Some(p) = pps
            .values()
            .filter(|p| !sps.contains_key(&p.sps_id))
            .min_by_key(|p| p.pps_id.get())
    {
        return Err(CodecCommonError::MissingHevcReference {
            kind: "pps",
            id: p.pps_id.get(),
            target: "sps",
            target_id: p.sps_id.get(),
        });
    }
    // Move the selected chain out of the checked tables. Its sub-layer
    // profiles may own storage, so no additional copies are needed.
    let pps = first_pps.and_then(|id| pps.remove(&id));
    let sps = pps
        .as_ref()
        .map(|p| p.sps_id)
        .or(first_sps)
        .and_then(|id| sps.remove(&id));
    let vps = sps
        .as_ref()
        .map(|s| s.vps_id)
        .or(first_vps)
        .and_then(|id| vps.remove(&id));
    Ok(HevcVideoConfig {
        vps,
        sps,
        pps,
        hvcc: None,
    })
}

/// Borrowed decoder tables. Clone the copy-on-write snapshot only if retained.
#[derive(Clone, Copy)]
pub enum ParameterSetsRef<'a> {
    Avc(&'a AvcParameterSets),
    Hevc(&'a HevcParameterSets),
}

impl std::fmt::Debug for ParameterSetsRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Avc(_) => "Avc(..)",
            Self::Hevc(_) => "Hevc(..)",
        })
    }
}

/// Decisions in application order, followed by a snapshot at initialization or
/// when a group's changes take effect. A pending tail can produce a prefix
/// snapshot without another change. Discard events if the enclosing sample fails.
#[derive(Clone, Copy, Debug)]
pub enum ParameterEvent<'a> {
    Change {
        phase: ParameterPhase,
        /// Zero-based NAL index in the original sample or flattened record.
        ordinal: usize,
        effect: ParameterEffect,
    },
    Snapshot {
        phase: ParameterPhase,
        sets: ParameterSetsRef<'a>,
    },
}

/// A parameter set following the first slice belongs to a later picture.
/// Prepare changes on a shared snapshot, committing only on full success.
#[derive(Clone, Debug, Default)]
pub struct InbandAvcParameterSets {
    sets: AvcParameterSets,
    pending: bool,
}

impl InbandAvcParameterSets {
    pub fn from_avcc(record: &AvcDecoderConfigurationRecord) -> Self {
        Self {
            sets: AvcParameterSets::from_avcc(record),
            pending: false,
        }
    }

    /// A packetizer can skip staging for ordinary pictures with no delayed changes.
    pub fn needs_update(&self, nal_units: &[NalUnit]) -> bool {
        self.pending
            || nal_units
                .iter()
                .any(|n| n.header.nal_unit_type.parameter_kind().is_some())
    }

    pub fn observe(
        &mut self,
        base: Option<&AvcDecoderConfigurationRecord>,
        nal_units: &[NalUnit],
    ) -> CodecCommonResult<Option<AvcDecoderConfigurationRecord>> {
        self.observe_with(base, nal_units, |_| {}, Ok)
    }

    /// Report candidate changes in application order, retaining the original
    /// NAL ordinal across prefix and tail. A pending tail can publish a prefix
    /// without a new change. Commit the observations only after this call and
    /// the caller's enclosing transaction succeed, even when no record is
    /// produced. A failed `finish_record` also rolls back both parameter groups.
    pub fn observe_with<T>(
        &mut self,
        base: Option<&AvcDecoderConfigurationRecord>,
        nal_units: &[NalUnit],
        mut emit: impl FnMut(ParameterEvent<'_>),
        finish_record: impl FnOnce(AvcDecoderConfigurationRecord) -> CodecCommonResult<T>,
    ) -> CodecCommonResult<Option<T>> {
        if !self.needs_update(nal_units) {
            return Ok(None);
        }
        let first_slice = nal_units
            .iter()
            .position(|n| n.header.nal_unit_type.is_vcl())
            .unwrap_or(nal_units.len());
        let (prefix, tail) = nal_units.split_at(first_slice);
        let mut staged = self.sets.clone();
        let changed =
            Self::apply(&mut staged, prefix, 0, ParameterPhase::Prefix, &mut emit)? || self.pending;
        let next = if changed {
            let record = staged.decoder_record(base)?;
            emit(ParameterEvent::Snapshot {
                phase: ParameterPhase::Prefix,
                sets: ParameterSetsRef::Avc(&staged),
            });
            record
        } else {
            None
        };
        let pending = Self::apply(
            &mut staged,
            tail,
            first_slice,
            ParameterPhase::Tail,
            &mut emit,
        )?;
        if pending {
            emit(ParameterEvent::Snapshot {
                phase: ParameterPhase::Tail,
                sets: ParameterSetsRef::Avc(&staged),
            });
        }
        // The VideoConfig caller must also validate the assembled record
        // before either the current picture or its delayed updates commit.
        let next = next.map(finish_record).transpose()?;
        self.sets = staged;
        self.pending = pending;
        Ok(next)
    }

    fn apply(
        sets: &mut AvcParameterSets,
        units: &[NalUnit],
        start: usize,
        phase: ParameterPhase,
        mut emit: impl FnMut(ParameterEvent<'_>),
    ) -> CodecCommonResult<bool> {
        let mut changed = false;
        // Resolve PPS chroma from its own SPS in this group, even when the
        // two were supplied in reverse order. Keep the original NAL index.
        for (ty, kind) in [(NALUType::SPS, "sps"), (NALUType::PPS, "pps")] {
            for (index, unit) in units
                .iter()
                .enumerate()
                .filter(|(_, n)| n.header.nal_unit_type == ty)
            {
                changed |= sets
                    .try_observe_with(unit, |effect| {
                        emit(ParameterEvent::Change {
                            phase,
                            ordinal: start + index,
                            effect,
                        })
                    })
                    .ctx(CodecCommonError::ParseH264NaluFailed, |e| {
                        frame!(
                            "codec.avc_parameter",
                            kind,
                            index = start + index,
                            bytes = unit.body.len() + 1
                        )
                        .with_reason(e.diagnostic())
                    })?;
            }
        }
        Ok(changed)
    }
}

/// Per-description decoder state for streams with in-band parameter sets.
#[derive(Clone)]
pub struct InbandParameterSets(Sets);

#[derive(Clone)]
enum Sets {
    Avc(InbandAvcParameterSets),
    Hevc {
        sets: HevcParameterSets,
        pending: bool,
    },
}

impl InbandParameterSets {
    pub fn from_config(config: &VideoConfig) -> Option<Self> {
        Self::from_config_with(config, |_| {})
    }

    /// Emit decisions from the actual decoder record, including skipped NAL
    /// positions, then exactly one initial snapshot for a supported record.
    pub fn from_config_with(
        config: &VideoConfig,
        mut emit: impl FnMut(ParameterEvent<'_>),
    ) -> Option<Self> {
        let phase = ParameterPhase::Description;
        let entry = |ordinal, effect| {
            emit(ParameterEvent::Change {
                phase,
                ordinal,
                effect,
            })
        };
        let sets = match config {
            VideoConfig::H264(c) => {
                let mut state = InbandAvcParameterSets::default();
                state
                    .sets
                    .update_from_avcc_with(c.avc_decoder_configuration_record.as_ref()?, entry);
                emit(ParameterEvent::Snapshot {
                    phase,
                    sets: ParameterSetsRef::Avc(&state.sets),
                });
                Sets::Avc(state)
            }
            VideoConfig::Hevc(c) => {
                let mut sets = HevcParameterSets::default();
                sets.update_from_hvcc_with(c.hvcc.as_ref()?, entry);
                emit(ParameterEvent::Snapshot {
                    phase,
                    sets: ParameterSetsRef::Hevc(&sets),
                });
                Sets::Hevc {
                    sets,
                    pending: false,
                }
            }
            _ => return None,
        };
        Some(Self(sets))
    }

    /// Only complete dependency chains become decoder records. A new SPS
    /// can arrive in an earlier access unit than its matching PPS.
    pub fn observe(
        &mut self,
        base: &VideoConfig,
        unit: &VideoFrameUnit,
    ) -> CodecCommonResult<Option<VideoConfig>> {
        self.observe_with(base, unit, |_| {})
    }

    /// Events describe candidate changes in application order. On error the
    /// tables and pending flag are unchanged and the caller must discard the
    /// events. A successful call can commit changes even if it returns `None`.
    pub fn observe_with(
        &mut self,
        base: &VideoConfig,
        unit: &VideoFrameUnit,
        mut emit: impl FnMut(ParameterEvent<'_>),
    ) -> CodecCommonResult<Option<VideoConfig>> {
        match (&mut self.0, base, unit) {
            (Sets::Avc(sets), VideoConfig::H264(c), VideoFrameUnit::H264 { nal_units }) => {
                let record = c
                    .avc_decoder_configuration_record
                    .as_ref()
                    .ok_or(InvalidParameterSets("missing avcC"))?;
                sets.observe_with(Some(record), nal_units, emit, |record| {
                    let next = VideoConfig::from(record);
                    next.validate_parameter_sets()?;
                    Ok(next)
                })
            }
            (
                Sets::Hevc { sets, pending },
                VideoConfig::Hevc(c),
                VideoFrameUnit::Hevc { nal_units },
            ) => {
                if !*pending
                    && !nal_units
                        .iter()
                        .any(|n| n.header.nal_unit_type.is_parameter_set())
                {
                    return Ok(None);
                }
                let mut staged = sets.clone();
                let mut changed = *pending;
                let (prefix, tail) = nal_units.split_at(
                    nal_units
                        .iter()
                        .position(|n| n.header.is_base_vcl())
                        .unwrap_or(nal_units.len()),
                );
                for (ordinal, n) in prefix.iter().enumerate() {
                    changed |= staged.observe_with(n, |effect| {
                        emit(ParameterEvent::Change {
                            phase: ParameterPhase::Prefix,
                            ordinal,
                            effect,
                        })
                    });
                }
                let next = if changed {
                    let record = c
                        .hvcc
                        .as_ref()
                        .ok_or(InvalidParameterSets("missing hvcC"))?;
                    let next = staged
                        .decoder_record(record)?
                        .map(VideoConfig::try_from)
                        .transpose()?;
                    emit(ParameterEvent::Snapshot {
                        phase: ParameterPhase::Prefix,
                        sets: ParameterSetsRef::Hevc(&staged),
                    });
                    next
                } else {
                    None
                };
                let mut deferred = false;
                for (index, n) in tail.iter().enumerate() {
                    deferred |= staged.observe_with(n, |effect| {
                        emit(ParameterEvent::Change {
                            phase: ParameterPhase::Tail,
                            ordinal: prefix.len() + index,
                            effect,
                        })
                    });
                }
                if deferred {
                    emit(ParameterEvent::Snapshot {
                        phase: ParameterPhase::Tail,
                        sets: ParameterSetsRef::Hevc(&staged),
                    });
                }
                *sets = staged;
                *pending = deferred;
                Ok(next)
            }
            _ => Err(InvalidParameterSets("parameter set codec mismatch")),
        }
    }
}

#[cfg(test)]
mod tests {
    use codec_h26x::{ParameterKey, ParameterKind};
    use codec_h264::{pps::Pps, sps::Sps, sps::chroma_format_idc::ChromaFormatIdc};
    use yams_diagnostics::find_source;

    use super::super::tests::{avc_pair, hevc_recovery};
    use super::*;
    use ParameterPhase::{Prefix, Tail};

    const PPS: ParameterKey = ParameterKey::new(ParameterKind::Pps, 0);

    #[derive(Debug, PartialEq, Eq)]
    enum Candidate {
        Change(ParameterPhase, usize, ParameterEffect),
        // The encoded PPS 0 visible at this boundary, before any later replacement.
        Snapshot(ParameterPhase, Bytes),
    }

    fn capture(event: ParameterEvent<'_>) -> Candidate {
        match event {
            ParameterEvent::Change {
                phase,
                ordinal,
                effect,
            } => Candidate::Change(phase, ordinal, effect),
            ParameterEvent::Snapshot { phase, sets } => Candidate::Snapshot(
                phase,
                match sets {
                    ParameterSetsRef::Avc(s) => {
                        Bytes::copy_from_slice(s.decoder_ebsp(0).unwrap().1)
                    }
                    ParameterSetsRef::Hevc(s) => {
                        s.decoder_parameters(0).unwrap().pps.payload.clone()
                    }
                },
            ),
        }
    }

    fn assert_state(actual: &InbandParameterSets, expected: &InbandParameterSets) {
        match (&actual.0, &expected.0) {
            (
                Sets::Hevc { sets, pending },
                Sets::Hevc {
                    sets: original,
                    pending: delayed,
                },
            ) => {
                assert!(sets == original, "HEVC parameter slots differ");
                assert_eq!(pending, delayed);
            }
            (Sets::Avc(a), Sets::Avc(b)) => {
                assert_eq!(a.sets.annex_b(), b.sets.annex_b());
                assert_eq!(a.pending, b.pending);
            }
            _ => panic!("changed codec"),
        }
    }

    fn check_retry(
        mut control: InbandParameterSets,
        base: &VideoConfig,
        broken: &VideoConfig,
        sample: &VideoFrameUnit,
        check_error: impl Fn(&CodecCommonError),
        candidates: &[Candidate],
    ) -> InbandParameterSets {
        let mut observed = control.clone();
        let mut plain = control.clone();
        let mut attempted = Vec::new();
        check_error(
            &observed
                .observe_with(broken, sample, |e| attempted.push(capture(e)))
                .unwrap_err(),
        );
        check_error(&plain.observe(broken, sample).unwrap_err());
        assert_eq!(attempted, candidates);
        assert_state(&observed, &control);
        assert_state(&plain, &control);

        let mut expected = Vec::new();
        let mut retried = Vec::new();
        let config = control
            .observe_with(base, sample, |e| expected.push(capture(e)))
            .unwrap()
            .unwrap();
        let actual = observed
            .observe_with(base, sample, |e| retried.push(capture(e)))
            .unwrap()
            .unwrap();
        assert_eq!(retried, expected);
        assert!(actual.same_decoder_config(&config));
        assert!(
            plain
                .observe(base, sample)
                .unwrap()
                .unwrap()
                .same_decoder_config(&config)
        );
        assert_state(&observed, &control);
        assert_state(&plain, &control);
        observed
    }

    #[test]
    fn hevc_record_matches_the_picture_snapshot_in_both_pps_orders() {
        use codec_hevc::params::HevcPpsId;

        // This sample invalidates PPS 0 before the first base picture and
        // restores it afterwards. PPS 1 must survive both operations.
        let (VideoConfig::Hevc(config), sample, picture) = hevc_recovery() else {
            unreachable!()
        };
        let other = HevcPps {
            pps_id: HevcPpsId::try_new(1).unwrap(),
            ..Default::default()
        };
        let bytes = other.to_nalu().encode_to_bytes().unwrap();
        for position in [0, 1] {
            let mut record = config.hvcc.clone().unwrap();
            let array = record
                .arrays
                .iter_mut()
                .find(|a| a.nal_unit_type == HevcNaluType::PpsNut)
                .unwrap();
            array.nalus.insert(position, bytes.clone());
            let base = VideoConfig::try_from(record).unwrap();
            let mut plain = InbandParameterSets::from_config(&base).unwrap();
            let mut observed = plain.clone();
            let mut snapshots = Vec::new();
            let updated = observed
                .observe_with(&base, &sample, |event| {
                    if let ParameterEvent::Snapshot {
                        phase,
                        sets: ParameterSetsRef::Hevc(sets),
                    } = event
                    {
                        snapshots.push((phase, sets.clone()));
                    }
                })
                .unwrap()
                .expect("PPS 1 is still active");
            assert!(updated.same_decoder_config(&plain.observe(&base, &sample).unwrap().unwrap()));
            assert_state(&observed, &plain);
            let [(Prefix, current), (Tail, deferred)] = snapshots.as_slice() else {
                panic!("expected one snapshot on each side of the picture")
            };
            assert!(current.decoder_parameters(0).is_none());
            assert!(deferred.decoder_parameters(0).is_some());
            let VideoConfig::Hevc(config) = updated else {
                unreachable!()
            };
            let rebuilt = HevcParameterSets::from_hvcc(config.hvcc.as_ref().unwrap());
            assert!(rebuilt.decoder_parameters(0).is_none());
            assert_eq!(
                rebuilt.decoder_parameters(1).unwrap().pps,
                current.decoder_parameters(1).unwrap().pps
            );
            assert_eq!(config.pps, Some(other));

            let recovered = observed
                .observe_with(&base, &picture, |_| {})
                .unwrap()
                .unwrap();
            assert!(recovered.same_decoder_config(&base));
            assert!(
                recovered.same_decoder_config(&plain.observe(&base, &picture).unwrap().unwrap())
            );
            assert_state(&observed, &plain);
        }
    }

    #[test]
    fn hevc_unmanaged_pps_defers_missing_sps_across_both_picture_boundaries() {
        use codec_hevc::params::HevcSpsId;

        let (VideoConfig::Hevc(config), _, VideoFrameUnit::Hevc { mut nal_units }) =
            hevc_recovery()
        else {
            unreachable!()
        };
        let picture = nal_units.pop().unwrap();
        let mut sequence = config.sps.unwrap();
        let original = sequence.to_nalu();
        let mut truncated = original.clone();
        truncated.payload.truncate(truncated.payload.len() - 1);
        assert_eq!(HevcSps::from_nalu(&truncated).unwrap(), sequence);
        sequence.sps_id = HevcSpsId::try_new(1).unwrap();
        let primary = HevcPps {
            sps_id: sequence.sps_id,
            ..Default::default()
        };
        let mut record = config.hvcc.unwrap();
        record.arrays[0]
            .nalus
            .push(sequence.to_nalu().encode_to_bytes().unwrap());
        record.arrays[1].nalus = vec![primary.to_nalu().encode_to_bytes().unwrap(), EXTENSION_PPS];
        let base = VideoConfig::try_from(record).unwrap();
        let mut plain = InbandParameterSets::from_config(&base).unwrap();
        let mut observed = plain.clone();
        let slot = ParameterKey::new(ParameterKind::Sps, 0);
        use ParameterEffect::{Installed, Invalidated};
        // A missing dependency must commit the invalidation. A tail becomes
        // visible at the following prefix even without a new declaration.
        for (nal_units, publish, change, boundaries) in [
            (
                vec![truncated.clone(), picture.clone()],
                false,
                Some((Prefix, 0, Invalidated(slot))),
                vec![Prefix],
            ),
            (
                vec![picture.clone(), original.clone()],
                false,
                Some((Tail, 1, Installed(slot))),
                vec![Tail],
            ),
            (
                vec![picture.clone(), truncated],
                true,
                Some((Tail, 1, Invalidated(slot))),
                vec![Prefix, Tail],
            ),
            (vec![picture.clone()], false, None, vec![Prefix]),
            (
                vec![original, picture.clone()],
                true,
                Some((Prefix, 0, Installed(slot))),
                vec![Prefix],
            ),
            (vec![picture], false, None, vec![]),
        ] {
            let sample = VideoFrameUnit::Hevc { nal_units };
            let mut changes = Vec::new();
            let mut snapshots = Vec::new();
            let actual = observed
                .observe_with(&base, &sample, |event| match event {
                    ParameterEvent::Change {
                        phase,
                        ordinal,
                        effect,
                    } => changes.push((phase, ordinal, effect)),
                    ParameterEvent::Snapshot {
                        phase,
                        sets: ParameterSetsRef::Hevc(sets),
                    } => {
                        assert_eq!(sets.decoder_parameters(0).unwrap().sequence, &sequence);
                        assert!(sets.decoder_parameters(1).is_none());
                        snapshots.push(phase);
                    }
                    _ => unreachable!(),
                })
                .unwrap();
            let unobserved = plain.observe(&base, &sample).unwrap();
            assert_state(&observed, &plain);
            assert_eq!(changes, change.as_slice());
            assert_eq!(snapshots, boundaries);
            for outcome in [actual, unobserved] {
                assert_eq!(outcome.is_some(), publish);
                if let Some(updated) = outcome {
                    assert!(updated.same_decoder_config(&base));
                }
            }
        }
    }

    // PPS 1 -> SPS 0 with a POC reset extension that the slice decoder cannot install.
    const EXTENSION_PPS: Bytes = Bytes::from_static(&[0x44, 1, 0x51, 0x7d, 0x60, 0x45, 0x40, 0xa8]);

    #[test]
    fn hevc_unmanaged_pps_cannot_hide_an_active_primary_or_select_its_own_sps() {
        use codec_hevc::{
            params::{HevcPpsId, HevcSpsId},
            ptl::HevcLevel,
        };

        let (VideoConfig::Hevc(config), sample, picture) = hevc_recovery() else {
            unreachable!()
        };
        let mut sequence = config.sps.unwrap();
        sequence.sps_id = HevcSpsId::try_new(1).unwrap();
        sequence.profile_tier_level.general.general_level_idc = HevcLevel::L5_0;
        let active = HevcPps {
            pps_id: HevcPpsId::try_new(63).unwrap(),
            sps_id: sequence.sps_id,
            ..Default::default()
        };
        let active_raw = active.to_nalu().encode_to_bytes().unwrap();
        for position in [1, 2] {
            let mut record = config.hvcc.clone().unwrap();
            record.arrays[0]
                .nalus
                .push(sequence.to_nalu().encode_to_bytes().unwrap());
            record.arrays[1].nalus.push(active_raw.clone());
            record.arrays[1].nalus.insert(position, EXTENSION_PPS);
            let base = VideoConfig::try_from(record).unwrap();
            let mut plain = InbandParameterSets::from_config(&base).unwrap();
            let mut observed = plain.clone();
            let updated = observed
                .observe_with(&base, &sample, |_| {})
                .unwrap()
                .expect("active PPS 63");
            assert!(updated.same_decoder_config(&plain.observe(&base, &sample).unwrap().unwrap()));
            assert_state(&plain, &observed);
            let VideoConfig::Hevc(next) = &updated else {
                unreachable!()
            };
            let hvcc = next.hvcc.as_ref().unwrap();
            assert_eq!(next.pps, Some(active));
            assert_eq!(next.sps.as_ref(), Some(&sequence));
            assert_eq!(hvcc.profile_tier_level, sequence.profile_tier_level.general);
            assert_eq!(hvcc.arrays[1].nalus, [active_raw.clone(), EXTENSION_PPS]);
            assert!(
                VideoConfig::try_from(hvcc.clone())
                    .unwrap()
                    .same_decoder_config(&updated)
            );
            assert!(
                observed
                    .observe(&base, &picture)
                    .unwrap()
                    .unwrap()
                    .same_decoder_config(&base)
            );
        }
    }

    #[test]
    fn missing_hvcc_preserves_the_delayed_recovery_for_retry() {
        let (base, recovery, picture) = hevc_recovery();
        let mut state = InbandParameterSets::from_config(&base).unwrap();
        assert!(state.observe(&base, &recovery).unwrap().is_none());
        assert!(matches!(state.0, Sets::Hevc { pending: true, .. }));
        let mut retried = check_retry(
            state,
            &base,
            &VideoConfig::from(HevcVideoConfig::default()),
            &picture,
            |error| assert!(matches!(error, InvalidParameterSets("missing hvcC"))),
            &[],
        );
        assert!(
            retried
                .observe_with(&base, &picture, |_| panic!("repeated recovery"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn hevc_prefix_is_retryable_after_record_merge_or_validation_fails() {
        let (base, recovery, _) = hevc_recovery();
        let mut state = InbandParameterSets::from_config(&base).unwrap();
        let replacement = HevcPps {
            output_flag_present_flag: true,
            ..Default::default()
        };
        let sample = VideoFrameUnit::Hevc {
            nal_units: vec![replacement.to_nalu()],
        };
        let candidate = [Candidate::Change(
            Prefix,
            0,
            ParameterEffect::Installed(PPS),
        )];
        let VideoConfig::Hevc(config) = &base else {
            unreachable!()
        };
        let mut broken = config.as_ref().clone();
        let record = broken.hvcc.as_mut().unwrap();
        // An SPS in the PPS array fails while merging the original slots.
        record.arrays[1].nalus[0] = record.arrays[0].nalus[0].clone();
        check_retry(
            state.clone(),
            &base,
            &broken.into(),
            &sample,
            |error| {
                assert!(matches!(error, CodecCommonError::HevcCodec(_)));
                assert!(matches!(
                    find_source::<HevcCodecError>(error),
                    Some(HevcCodecError::UnexpectedNaluType {
                        expected: HevcNaluType::PpsNut,
                        actual: HevcNaluType::SpsNut
                    })
                ));
            },
            &candidate,
        );

        // Also exercise a replacement while a previous tail is pending.
        assert!(state.observe(&base, &recovery).unwrap().is_none());
        // SEI arrays survive the merge and are checked when installing the resulting hvcC.
        let mut broken = config.as_ref().clone();
        broken.hvcc.as_mut().unwrap().arrays[0].nal_unit_type = HevcNaluType::PrefixSeiNut;
        check_retry(
            state,
            &base,
            &broken.into(),
            &sample,
            |error| {
                assert!(matches!(error, CodecCommonError::ReadHevcConfiguration(_)));
                assert!(matches!(
                    find_source::<HevcCodecError>(error),
                    Some(HevcCodecError::UnexpectedNaluType {
                        expected: HevcNaluType::PrefixSeiNut,
                        actual: HevcNaluType::SpsNut
                    })
                ));
            },
            &candidate,
        );
    }

    #[test]
    fn failed_avc_validation_keeps_both_prefix_and_tail_retryable() {
        let (sps, pps) = avc_pair();
        let sps = Sps::try_from(&sps).unwrap();
        let mut pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
        let mut record = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        let base = VideoConfig::from(record.clone());
        record.length_size_minus_one = 2;
        pps.pic_init_qp_minus26 += 1;
        let prefix = pps.try_to_nalu().unwrap();
        pps.pic_init_qp_minus26 += 1;
        let tail = pps.try_to_nalu().unwrap();
        let picture = NalUnit::decode_exact(Bytes::from_static(&[0x65, 0x88])).unwrap();
        let sample = VideoFrameUnit::H264 {
            nal_units: vec![prefix.clone(), picture.clone(), tail.clone()],
        };
        let mut retried = check_retry(
            InbandParameterSets::from_config(&base).unwrap(),
            &base,
            &record.into(),
            &sample,
            |error| {
                assert!(matches!(error, CodecCommonError::ParseH264NaluFailed(_)));
                assert!(matches!(
                    find_source::<H264CodecError>(error),
                    Some(H264CodecError::InvalidLengthSizeMinusOne(2))
                ));
            },
            &[
                Candidate::Change(Prefix, 0, ParameterEffect::Installed(PPS)),
                Candidate::Snapshot(Prefix, prefix.body),
                Candidate::Change(Tail, 2, ParameterEffect::Installed(PPS)),
                Candidate::Snapshot(Tail, tail.body),
            ],
        );
        let next = VideoFrameUnit::H264 {
            nal_units: vec![picture],
        };
        let VideoConfig::H264(config) = retried.observe(&base, &next).unwrap().unwrap() else {
            unreachable!()
        };
        assert_eq!(
            config.pps.unwrap().pic_init_qp_minus26,
            pps.pic_init_qp_minus26
        );
        assert!(retried.observe(&base, &next).unwrap().is_none());
    }
}
