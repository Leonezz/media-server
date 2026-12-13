//! Check both representations before an adapter commits a decoder record.
//! Empty out-of-band records are allowed. References into a populated set must
//! resolve, and an explicit parsed parameter must match its own ID in the record.
use std::collections::HashMap;

use codec_h264::errors::H264CodecError;
use codec_hevc::{
    nalu::{HevcNalUnit, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
};
use tokio_util::bytes::Bytes;
use wire_codec::{BitEncode, BitWrite, MsbBitWriter, WireDecode};

use super::{H264VideoConfig, HevcVideoConfig, VideoConfig};
use crate::errors::{CodecCommonError::InvalidParameterSets, CodecCommonResult};

impl VideoConfig {
    pub fn validate_parameter_sets(&self) -> CodecCommonResult<()> {
        match self {
            VideoConfig::H264(c) => c.validate_parameter_sets(),
            VideoConfig::Hevc(c) => c.validate_parameter_sets(),
            _ => Ok(()),
        }
    }
}

fn avc_bits(value: &impl BitEncode<Error = H264CodecError>) -> CodecCommonResult<Bytes> {
    let mut writer = MsbBitWriter::with_capacity(32);
    value.encode_bits(&mut writer)?;
    writer.write_rbsp_trailing_bits();
    Ok(writer.into_ebsp_bytes())
}

fn avc_sets<'a, T: BitEncode<Error = H264CodecError> + 'a>(
    sets: impl Iterator<Item = &'a T>,
    parsed: Option<&T>,
    id: impl Fn(&T) -> u64,
    conflict: &'static str,
) -> CodecCommonResult<HashMap<u64, Bytes>> {
    let mut seen = HashMap::new();
    for set in sets {
        let raw = avc_bits(set)?;
        if let Some(old) = seen.insert(id(set), raw.clone())
            && old != raw
        {
            return Err(InvalidParameterSets(conflict));
        }
    }
    if let Some(set) = parsed
        && seen.get(&id(set)) != Some(&avc_bits(set)?)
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
            |s| u64::from(s.seq_parameter_set_id),
            "conflicting AVC SPS",
        )?;
        avc_sets(
            record
                .picture_parameter_sets
                .iter()
                .map(|entry| &entry.parameter_set),
            self.pps.as_ref(),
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
