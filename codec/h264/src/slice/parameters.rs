//! AVC parameter snapshots in decoding order. A later update of an ID must
//! leave earlier snapshots intact.

use std::{collections::BTreeMap, sync::Arc};

use tokio_util::bytes::Bytes;
use wire_codec::{
    BitEncode, BitRead, BitWrite, InspectReport, MsbBitWriter, WireDecode, WireInspectWith,
    inspect::OwnedRbspBitReader,
};

use super::invalid_escape;
use crate::{
    avc_decoder_configuration_record::{
        AvcDecoderConfigurationRecord, ParameterSetInAvcDecoderConfigurationRecord as Entry,
        SpsExtRelated,
    },
    errors::{H264CodecError, H264CodecResult},
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};

/// Each snapshot shares both maps and all unchanged sets. Keep the small EBSP
/// separately, rather than pinning a whole capture through a Bytes subslice.
#[derive(Clone, Debug, Default)]
pub struct AvcParameterSets {
    pub(super) sequences: Arc<BTreeMap<u8, (Bytes, Arc<Sps>)>>,
    pub(super) pictures: Arc<BTreeMap<u8, (Bytes, Arc<Pps>)>>,
}

pub(crate) fn pps_sps_id(body: &[u8]) -> Option<u8> {
    let mut c = OwnedRbspBitReader::new(body);
    u8::try_from(c.read_ue().ok()?).ok()?;
    u8::try_from(c.read_ue().ok()?).ok().filter(|id| *id <= 31)
}

fn encoded<T: BitEncode>(value: &T) -> Option<Bytes> {
    let mut writer = MsbBitWriter::with_capacity(32);
    value.encode_bits(&mut writer).ok()?;
    writer.write_rbsp_trailing_bits();
    Some(writer.into_ebsp_bytes())
}

pub(super) fn valid_sps(s: &Sps) -> bool {
    s.seq_parameter_set_id <= 31
        && s.log2_max_frame_num_minus4 <= 12
        && s.get_bit_depth_luma_minus8().unwrap_or(0) <= 6
        && s.get_bit_depth_chroma_minus8().unwrap_or(0) <= 6
        && s.pic_width_in_mbs_minus1 < 139264
        && s.pic_height_in_map_units_minus1 < 139264
        && s.get_video_width() != 0
        && s.get_video_height() != 0
        && match s.pic_order_cnt_type {
            0 => s.log2_max_pic_order_cnt_lsb_minus4.is_some_and(|n| n <= 12),
            1 => s.pic_order_cnt_type_1.is_some(),
            2 => true,
            _ => false,
        }
}

fn valid_pps(p: &Pps, s: &Sps) -> bool {
    let qp_offset = 6 * s.get_bit_depth_luma_minus8().unwrap_or(0) as i64;
    p.num_ref_idx_10_default_active_minus1 <= 31
        && p.num_ref_idx_11_default_active_minus1 <= 31
        && p.weighted_bipred_idc <= 2
        && p.num_slice_groups_minus1 <= 7
        && (-26 - qp_offset..=25).contains(&i64::from(p.pic_init_qp_minus26))
        && (-26..=25).contains(&p.pic_init_qs_minus26)
        && (-12..=12).contains(&p.chroma_qp_index_offset)
}

fn complete(c: &mut impl BitRead) -> bool {
    if !matches!(c.read_bit(), Ok(true)) || c.has_bits(8) {
        return false;
    }
    while c.has_bits(1) {
        if !matches!(c.read_bit(), Ok(false)) {
            return false;
        }
    }
    true
}

impl AvcParameterSets {
    /// Replay the entire active configuration in dependency order. Each map
    /// is keyed by parameter-set ID, including IDs unused by the first slice.
    pub fn annex_b(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (body, _) in self.sequences.values() {
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x67]);
            bytes.extend_from_slice(body);
        }
        for (body, _) in self.pictures.values() {
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x68]);
            bytes.extend_from_slice(body);
        }
        bytes
    }

    pub(crate) fn sequences(&self) -> impl Iterator<Item = &Sps> {
        self.sequences.values().map(|(_, sps)| sps.as_ref())
    }

    pub fn from_avcc(avcc: &AvcDecoderConfigurationRecord) -> Self {
        let mut sets = Self::default();
        sets.update_from_avcc(avcc);
        sets
    }

    /// Merge an incremental configuration, such as an SPS/PPS pair synthesized
    /// from in-band RTP units. Use `from_avcc` for a complete sequence header.
    pub fn update_from_avcc(&mut self, avcc: &AvcDecoderConfigurationRecord) {
        for entry in &avcc.sequence_parameter_sets {
            let s = &entry.parameter_set;
            if valid_sps(s)
                && let Some(body) = encoded(s)
            {
                self.store_sps(s.clone(), &body);
            }
        }
        for entry in &avcc.picture_parameter_sets {
            let p = &entry.parameter_set;
            if let Some((_, s)) = self.sequences.get(&p.seq_parameter_set_id)
                && valid_pps(p, s)
                && let Some(body) = encoded(p)
                && self
                    .pictures
                    .get(&p.pic_parameter_set_id)
                    .is_none_or(|(old, _)| *old != body)
            {
                Arc::make_mut(&mut self.pictures)
                    .insert(p.pic_parameter_set_id, (body, Arc::new(p.clone())));
            }
        }
    }

    fn store_sps(&mut self, sps: Sps, body: &[u8]) -> bool {
        let id = sps.seq_parameter_set_id;
        if let Some((bytes, previous)) = self.sequences.get(&id) {
            if bytes.as_ref() == body {
                return false;
            }
            if previous.get_chroma_format_idc() != sps.get_chroma_format_idc() {
                Arc::make_mut(&mut self.pictures).retain(|_, (_, p)| p.seq_parameter_set_id != id);
            }
        }
        Arc::make_mut(&mut self.sequences)
            .insert(id, (Bytes::copy_from_slice(body), Arc::new(sps)));
        true
    }

    /// Inspect a PPS EBSP using the chroma format of its referenced SPS.
    pub fn inspect_pps(&self, body: Bytes) -> InspectReport<Pps, H264CodecError> {
        let chroma = self.pps_chroma(&body);
        Pps::inspect_bytes_with(body, chroma)
    }

    /// EBSP payloads active at a particular slice. Reusing an ID later must
    /// not change the SPS or PPS used to decode this picture.
    pub fn decoder_ebsp(&self, pps_id: u8) -> Option<(&[u8], &[u8])> {
        let (pps, picture) = self.pictures.get(&pps_id)?;
        let (sps, _) = self.sequences.get(&picture.seq_parameter_set_id)?;
        Some((sps, pps))
    }

    /// Look up the SPS referenced by a PPS EBSP, excluding its NAL header.
    pub(crate) fn pps_chroma(&self, body: &[u8]) -> Option<ChromaFormatIdc> {
        let (_, s) = self.sequences.get(&pps_sps_id(body)?)?;
        Some(
            s.get_chroma_format_idc()
                .unwrap_or(ChromaFormatIdc::Chroma420),
        )
    }

    /// Observe one complete NAL including its one-byte header. No Annex B
    /// start code or AVCC length prefix is expected.
    pub fn observe_bytes(&mut self, raw: Bytes) -> bool {
        if !matches!(
            raw.first().map(|&b| NALUType::from_header_byte(b)),
            Some(NALUType::SPS | NALUType::PPS)
        ) {
            return false;
        }
        NalUnit::decode_exact(raw).is_ok_and(|n| self.observe(&n))
    }

    /// Export every effective ID while preserving the original primary PPS and
    /// NAL framing. An SPS-only update may leave its PPS pending until a later AU.
    pub fn decoder_record(
        &self,
        base: &AvcDecoderConfigurationRecord,
    ) -> H264CodecResult<Option<AvcDecoderConfigurationRecord>> {
        let mut pictures: Vec<_> = self.pictures.values().map(|(_, p)| p.as_ref()).collect();
        let mut sequences: Vec<_> = self.sequences().collect();
        pictures.sort_by_key(|p| {
            base.picture_parameter_sets
                .iter()
                .position(|v| v.parameter_set.pic_parameter_set_id == p.pic_parameter_set_id)
                .unwrap_or(usize::MAX)
        });
        sequences.sort_by_key(|s| {
            base.sequence_parameter_sets
                .iter()
                .position(|v| v.parameter_set.seq_parameter_set_id == s.seq_parameter_set_id)
                .unwrap_or(usize::MAX)
        });
        let Some(&pps) = pictures.first() else {
            return Ok(None);
        };
        let Some((_, sps)) = self.sequences.get(&pps.seq_parameter_set_id) else {
            return Ok(None);
        };
        let mut record = AvcDecoderConfigurationRecord::try_from((sps.as_ref(), pps))?;
        record.length_size_minus_one = base.length_size_minus_one;
        record.num_of_sequence_parameter_sets = u8::try_from(sequences.len())
            .ok()
            .filter(|n| *n <= 31)
            .ok_or_else(|| H264CodecError::SyntaxError("too many SPS in avcC".into()))?;
        record.num_of_picture_parameter_sets = u8::try_from(pictures.len())
            .map_err(|_| H264CodecError::SyntaxError("too many PPS in avcC".into()))?;
        record.sequence_parameter_sets = sequences
            .into_iter()
            .map(Entry::<Sps>::try_new)
            .collect::<H264CodecResult<_>>()?;
        record.picture_parameter_sets = pictures
            .into_iter()
            .map(Entry::<Pps>::try_new)
            .collect::<H264CodecResult<_>>()?;
        if let (Some(fields), Some(ext)) = (&mut record.sps_ext_related, &base.sps_ext_related) {
            *fields = SpsExtRelated::try_new(
                fields.chroma_format_idc,
                fields.bit_depth_luma_minus8().into(),
                fields.bit_depth_chroma_minus8().into(),
                ext.extensions()
                    .iter()
                    .filter(|e| {
                        u8::try_from(e.seq_parameter_set_id)
                            .is_ok_and(|id| self.sequences.contains_key(&id))
                    })
                    .cloned()
                    .collect(),
            )?;
        }
        Ok(Some(record))
    }

    pub fn observe(&mut self, n: &NalUnit) -> bool {
        if n.header.nal_ref_idc == 0
            || n.body.len() >= usize::from(u16::MAX)
            || invalid_escape(&n.body).is_some()
        {
            return false;
        }
        let mut c = OwnedRbspBitReader::new(n.body.as_ref());
        match n.header.nal_unit_type {
            NALUType::SPS => {
                let Ok(s) = Sps::decode_bits_cursor(&mut c) else {
                    return false;
                };
                if !valid_sps(&s) || !complete(&mut c) {
                    return false;
                }
                return self.store_sps(s, &n.body);
            }
            NALUType::PPS => {
                let Some(chroma) = self.pps_chroma(&n.body) else {
                    return false;
                };
                let Ok(p) = Pps::decode_bits_with_cursor(chroma, &mut c) else {
                    return false;
                };
                let id = p.pic_parameter_set_id;
                if !complete(&mut c)
                    || !self
                        .sequences
                        .get(&p.seq_parameter_set_id)
                        .is_some_and(|(_, s)| valid_pps(&p, s))
                    || self
                        .pictures
                        .get(&id)
                        .is_some_and(|(body, _)| body == &n.body)
                {
                    return false;
                }
                Arc::make_mut(&mut self.pictures)
                    .insert(id, (Bytes::copy_from_slice(&n.body), Arc::new(p)));
            }
            _ => return false,
        }
        true
    }
}
