//! Check both representations before an adapter commits a decoder record.
//! Empty out-of-band records are allowed. References into a populated set must
//! resolve, and an explicit parsed parameter must match its own ID in the record.
use std::collections::HashMap;

use codec_h264::{errors::H264CodecError, slice::AvcParameterSets};
use codec_hevc::{
    nalu::{HevcNalUnit, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
    slice::HevcParameterSets,
};
use tokio_util::bytes::Bytes;
use wire_codec::{BitEncode, BitWrite, MsbBitWriter, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{H264VideoConfig, HevcVideoConfig, VideoConfig, VideoFrameUnit};
use crate::errors::{
    CodecCommonError::{EncodeH264ParameterSet, InvalidParameterSets},
    CodecCommonResult,
};

impl VideoConfig {
    pub fn validate_parameter_sets(&self) -> CodecCommonResult<()> {
        match self {
            VideoConfig::H264(c) => c.validate_parameter_sets(),
            VideoConfig::Hevc(c) => c.validate_parameter_sets(),
            VideoConfig::Av1(c) => {
                let embedded = super::Av1VideoConfig::parse_header(&c.av1c)?;
                if let (Some(raw), Some(parsed)) = (&embedded, &c.sequence_header)
                    && raw != parsed
                {
                    return Err(InvalidParameterSets("conflicting AV1 sequence header"));
                }
                Ok(())
            }
            _ => Ok(()),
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

impl HevcVideoConfig {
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
        let mut vps = HashMap::new();
        let mut sps = HashMap::new();
        let mut pps = HashMap::new();
        let mut seen = HashMap::new();
        for array in &record.arrays {
            for raw in &array.nalus {
                let unit = HevcNalUnit::decode_exact(raw.clone())?;
                let kind = unit.header.nal_unit_type;
                if kind != array.nal_unit_type {
                    return Err(InvalidParameterSets(
                        "HEVC array type does not match its NAL",
                    ));
                }
                let id = match kind {
                    HevcNaluType::VpsNut => {
                        let v = HevcVps::from_nalu(&unit)?;
                        let id = v.vps_id;
                        vps.insert(id, v);
                        id.get()
                    }
                    HevcNaluType::SpsNut => {
                        let s = HevcSps::from_nalu(&unit)?;
                        let id = s.sps_id;
                        sps.insert(id, s);
                        id.get()
                    }
                    HevcNaluType::PpsNut => {
                        let p = HevcPps::from_nalu(&unit)?;
                        let id = p.pps_id;
                        pps.insert(id, p);
                        id.get()
                    }
                    _ => continue,
                };
                // Parsed HEVC structs intentionally model only part of the RBSP.
                // Keep raw bytes authoritative for duplicate-ID comparisons.
                if let Some(old) = seen.insert((kind, id), raw)
                    && old != raw
                {
                    return Err(InvalidParameterSets(
                        "conflicting HEVC parameter sets with the same ID",
                    ));
                }
            }
        }
        if self
            .vps
            .as_ref()
            .is_some_and(|v| vps.get(&v.vps_id) != Some(v))
            || self
                .sps
                .as_ref()
                .is_some_and(|s| sps.get(&s.sps_id) != Some(s))
            || self
                .pps
                .as_ref()
                .is_some_and(|p| pps.get(&p.pps_id) != Some(p))
        {
            return Err(InvalidParameterSets(
                "parsed HEVC parameters disagree with hvcC",
            ));
        }
        if (!vps.is_empty() && sps.values().any(|s| !vps.contains_key(&s.vps_id)))
            || (!sps.is_empty() && pps.values().any(|p| !sps.contains_key(&p.sps_id)))
        {
            return Err(InvalidParameterSets("unknown HEVC parameter set reference"));
        }
        Ok(())
    }
}

/// Per-description decoder state for streams that permit parameter NALs in
/// samples. A later parameter set cannot retroactively change the first slice.
#[derive(Clone)]
pub struct InbandParameterSets {
    sets: Sets,
    pending: bool,
}

#[derive(Clone)]
enum Sets {
    Avc(AvcParameterSets),
    Hevc(HevcParameterSets),
}

impl InbandParameterSets {
    pub fn from_config(config: &VideoConfig) -> Option<Self> {
        let sets = match config {
            VideoConfig::H264(c) => Sets::Avc(AvcParameterSets::from_avcc(
                c.avc_decoder_configuration_record.as_ref()?,
            )),
            VideoConfig::Hevc(c) => Sets::Hevc(HevcParameterSets::from_hvcc(c.hvcc.as_ref()?)),
            _ => return None,
        };
        Some(Self {
            sets,
            pending: false,
        })
    }

    /// Only complete dependency chains become decoder records. A new SPS
    /// can arrive in an earlier access unit than its matching PPS.
    pub fn observe(
        &mut self,
        base: &VideoConfig,
        unit: &VideoFrameUnit,
    ) -> CodecCommonResult<Option<VideoConfig>> {
        let mut changed = std::mem::take(&mut self.pending);
        let next = match (&mut self.sets, base, unit) {
            (Sets::Avc(sets), VideoConfig::H264(c), VideoFrameUnit::H264 { nal_units }) => {
                let (prefix, tail) = nal_units.split_at(
                    nal_units
                        .iter()
                        .position(|n| n.header.nal_unit_type.is_vcl())
                        .unwrap_or(nal_units.len()),
                );
                for n in prefix {
                    changed |= sets.observe(n);
                }
                let next = if changed {
                    let record = c
                        .avc_decoder_configuration_record
                        .as_ref()
                        .ok_or(InvalidParameterSets("missing avcC"))?;
                    sets.decoder_record(record)?.map(VideoConfig::from)
                } else {
                    None
                };
                for n in tail {
                    if matches!(
                        n.header.nal_unit_type,
                        codec_h264::nalu_type::NALUType::SPS | codec_h264::nalu_type::NALUType::PPS
                    ) {
                        self.pending |= sets.observe(n);
                    }
                }
                next
            }
            (Sets::Hevc(sets), VideoConfig::Hevc(c), VideoFrameUnit::Hevc { nal_units }) => {
                let (prefix, tail) = nal_units.split_at(
                    nal_units
                        .iter()
                        .position(|n| n.header.nal_unit_type.is_vcl())
                        .unwrap_or(nal_units.len()),
                );
                for n in prefix {
                    changed |= sets.observe(n);
                }
                let next = if changed {
                    let record = c
                        .hvcc
                        .as_ref()
                        .ok_or(InvalidParameterSets("missing hvcC"))?;
                    sets.decoder_record(record)?.map(VideoConfig::from)
                } else {
                    None
                };
                for n in tail {
                    self.pending |= sets.observe(n);
                }
                next
            }
            _ => return Err(InvalidParameterSets("parameter set codec mismatch")),
        };
        if let Some(config) = &next {
            config.validate_parameter_sets()?;
        }
        Ok(next)
    }
}
