//! AVC parameter snapshots in decoding order. A later update of an ID must
//! leave earlier snapshots intact.

use std::{collections::BTreeMap, sync::Arc};

use bytes::Bytes;
use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind};
use wire_codec::{
    BitEncode, BitRead, BitWrite, InspectReport, MsbBitWriter, WireDecode, WireInspectWith,
    ebsp::invalid_escape, inspect::OwnedRbspBitReader,
};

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
    pub(super) pictures: Arc<BTreeMap<u8, Arc<PictureDeclaration>>>,
}

/// A PPS belongs to its declaration, not to the lifetime of a particular SPS.
/// Keep the chroma context used to parse its scaling lists. A real PPS repeat
/// under another chroma format is a new parse, even for identical EBSP bytes.
#[derive(Debug)]
pub(super) struct PictureDeclaration {
    body: Bytes,
    parsed: Pps,
    chroma: ChromaFormatIdc,
}

impl PictureDeclaration {
    fn usable_with(&self, sps: &Sps) -> bool {
        self.chroma == sps.effective_chroma_format()
            && valid_pps(&self.parsed, sps)
            && sps.allows_pps_tools(&self.parsed)
    }
}

/// Read the SPS ID used to decode this PPS, excluding the NAL header.
pub fn pps_sps_id(body: &[u8]) -> H264CodecResult<u8> {
    pps_reference(body, &mut None)
}

fn pps_reference(body: &[u8], picture: &mut Option<u8>) -> H264CodecResult<u8> {
    let mut c = OwnedRbspBitReader::new(body);
    let pps_id = c.read_ue()?;
    if pps_id > 255 {
        return Err(H264CodecError::ParameterField {
            field: "pic_parameter_set_id",
        });
    }
    *picture = Some(pps_id as u8);
    let id = c.read_ue()?;
    if id > 31 {
        return Err(H264CodecError::ParameterField {
            field: "seq_parameter_set_id",
        });
    }
    Ok(id as u8)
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
        && p.groups_fit(s)
        && (-26 - qp_offset..=25).contains(&i64::from(p.pic_init_qp_minus26))
        && (-26..=25).contains(&p.pic_init_qs_minus26)
        && (-12..=12).contains(&p.chroma_qp_index_offset)
}

fn check_trailing_bits(c: &mut impl BitRead) -> H264CodecResult<()> {
    if !c.read_bit()? || c.has_bits(8) {
        return Err(H264CodecError::ParameterField {
            field: "rbsp_stop_one_bit",
        });
    }
    while c.has_bits(1) {
        if c.read_bit()? {
            return Err(H264CodecError::ParameterField {
                field: "rbsp_alignment_zero_bit",
            });
        }
    }
    Ok(())
}

fn parameter_reader(body: &[u8]) -> H264CodecResult<OwnedRbspBitReader<&[u8]>> {
    if let Some(offset) = invalid_escape(body) {
        return Err(H264CodecError::ParameterEscape { offset });
    }
    Ok(OwnedRbspBitReader::new(body))
}

impl Sps {
    // Annex A.2 constrains activated parameter sets. Check only the tools
    // signalled by this PPS when selecting the current SPS/PPS pair.
    // This does not validate the sequence or activate a picture on receipt.
    fn allows_pps_tools(&self, p: &Pps) -> bool {
        const BASELINE: u8 = 66;
        const EXTENDED: u8 = 88;
        const CAVLC_444_INTRA: u8 = 44;

        if p.more_data.is_some() && self.profile_idc_related.is_none() {
            return false;
        }
        if (p.num_slice_groups_minus1 != 0 || p.redundant_pic_cnt_present_flag)
            && (self.constraint_set1_flag || !matches!(self.profile_idc, BASELINE | EXTENDED))
        {
            return false;
        }
        let baseline = self.profile_idc == BASELINE || self.constraint_set0_flag;
        if baseline && (p.weighted_pred_flag || p.weighted_bipred_idc != 0) {
            return false;
        }
        let cavlc_only = baseline
            || self.constraint_set2_flag
            || matches!(self.profile_idc, EXTENDED | CAVLC_444_INTRA);
        !cavlc_only || !p.entropy_coding_mode_flag
    }

    /// Read a complete sequence parameter set body without the NAL header.
    /// Apply the same checks used before committing an in-band update.
    pub fn from_complete_ebsp(body: &[u8]) -> H264CodecResult<Self> {
        Self::read_complete(body, &mut None)
    }

    fn read_complete(body: &[u8], id: &mut Option<u8>) -> H264CodecResult<Self> {
        let mut c = parameter_reader(body)?;
        let sps = Self::decode_bits_cursor(&mut c)?;
        *id = Some(sps.seq_parameter_set_id);
        check_trailing_bits(&mut c)?;
        if !valid_sps(&sps) {
            return Err(H264CodecError::ParameterField { field: "sps" });
        }
        Ok(sps)
    }
}

impl AvcParameterSets {
    /// A negative answer lets a sample reader skip field pairing entirely.
    /// The selected SPS and slice header still decide each actual picture.
    pub fn may_contain_fields(&self) -> bool {
        self.sequences
            .values()
            .any(|(_, sps)| !sps.frame_mbs_only())
    }

    /// Replay the entire active configuration in dependency order. Each map
    /// is keyed by parameter-set ID, including IDs unused by the first slice.
    pub fn annex_b(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (body, _) in self.sequences.values() {
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x67]);
            bytes.extend_from_slice(body);
        }
        for picture in self.usable_pictures() {
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x68]);
            bytes.extend_from_slice(&picture.body);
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
        self.update_from_avcc_with(avcc, |_, _| {});
    }

    /// The ordinal counts the original SPS list followed by the PPS list.
    /// Changes to dependent slots share the ordinal of the replacing SPS.
    pub fn update_from_avcc_with(
        &mut self,
        avcc: &AvcDecoderConfigurationRecord,
        mut emit: impl FnMut(usize, ParameterEffect),
    ) {
        for (ordinal, entry) in avcc.sequence_parameter_sets.iter().enumerate() {
            let s = &entry.parameter_set;
            let effect = if valid_sps(s)
                && let Some(body) = encoded(s)
            {
                self.store_sps(s.clone(), &body, |effect| emit(ordinal, effect))
            } else {
                ParameterEffect::Rejected {
                    kind: ParameterKind::Sps,
                    id: Some(s.seq_parameter_set_id),
                }
            };
            emit(ordinal, effect);
        }
        for (index, entry) in avcc.picture_parameter_sets.iter().enumerate() {
            let p = &entry.parameter_set;
            let effect = if let Some((_, s)) = self.sequences.get(&p.seq_parameter_set_id)
                && valid_pps(p, s)
                && let Some(body) = encoded(p)
            {
                self.store_pps(
                    p.pic_parameter_set_id,
                    s.effective_chroma_format(),
                    body,
                    |body| (body, p.clone()),
                )
            } else {
                ParameterEffect::Rejected {
                    kind: ParameterKind::Pps,
                    id: Some(p.pic_parameter_set_id),
                }
            };
            emit(avcc.sequence_parameter_sets.len() + index, effect);
        }
    }

    fn store_sps(
        &mut self,
        sps: Sps,
        body: &[u8],
        mut emit: impl FnMut(ParameterEffect),
    ) -> ParameterEffect {
        let id = sps.seq_parameter_set_id;
        let key = ParameterKey::new(ParameterKind::Sps, id);
        if let Some((bytes, previous)) = self.sequences.get(&id) {
            if bytes.as_ref() == body {
                return ParameterEffect::Unchanged(key);
            }
            // §7.4.1.2.1: replacing an SPS can change PPS usability but
            // cannot replace its declaration. Derive both the notifications
            // and the effective view from the same dependency check.
            for (&pps_id, p) in self.pictures.iter() {
                if p.parsed.seq_parameter_set_id != id {
                    continue;
                }
                let pps = ParameterKey::new(ParameterKind::Pps, pps_id);
                match (p.usable_with(previous), p.usable_with(&sps)) {
                    (true, false) => emit(ParameterEffect::Suspended(pps)),
                    (false, true) => emit(ParameterEffect::Resumed(pps)),
                    _ => {}
                }
            }
        }
        Arc::make_mut(&mut self.sequences)
            .insert(id, (Bytes::copy_from_slice(body), Arc::new(sps)));
        ParameterEffect::Installed(key)
    }

    // A record owns its encoded bytes, whereas a NAL may borrow a whole sample.
    // Materialize the stored pair only if a replacement is needed.
    fn store_pps<B: AsRef<[u8]>>(
        &mut self,
        id: u8,
        chroma: ChromaFormatIdc,
        body: B,
        stored: impl FnOnce(B) -> (Bytes, Pps),
    ) -> ParameterEffect {
        let key = ParameterKey::new(ParameterKind::Pps, id);
        if self
            .pictures
            .get(&id)
            .is_some_and(|old| old.chroma == chroma && old.body.as_ref() == body.as_ref())
        {
            return ParameterEffect::Unchanged(key);
        }
        let (body, parsed) = stored(body);
        Arc::make_mut(&mut self.pictures).insert(
            id,
            Arc::new(PictureDeclaration {
                body,
                parsed,
                chroma,
            }),
        );
        ParameterEffect::Installed(key)
    }

    fn usable(&self, picture: &PictureDeclaration) -> bool {
        self.sequences
            .get(&picture.parsed.seq_parameter_set_id)
            .is_some_and(|(_, sps)| picture.usable_with(sps))
    }

    fn usable_pictures(&self) -> impl Iterator<Item = &PictureDeclaration> {
        self.pictures
            .values()
            .map(Arc::as_ref)
            .filter(|p| self.usable(p))
    }

    /// Inspect a PPS EBSP using the chroma format of its referenced SPS.
    pub fn inspect_pps(&self, body: Bytes) -> InspectReport<Pps, H264CodecError> {
        let chroma = self.pps_chroma(&body);
        Pps::inspect_bytes_with(body, chroma)
    }

    /// EBSP payloads active at a particular slice. Reusing an ID later must
    /// not change the SPS or PPS used to decode this picture.
    pub fn decoder_ebsp(&self, pps_id: u8) -> Option<(&[u8], &[u8])> {
        let picture = self.pictures.get(&pps_id)?;
        let (body, sps) = self.sequences.get(&picture.parsed.seq_parameter_set_id)?;
        picture.usable_with(sps).then_some((body, &picture.body))
    }

    /// Keep a known but incompatible declaration distinct from missing input.
    pub(crate) fn picture_parameters(&self, id: u8) -> H264CodecResult<(&Pps, &Sps)> {
        let picture = self
            .pictures
            .get(&id)
            .ok_or(H264CodecError::MissingPps { id })?;
        let sps_id = picture.parsed.seq_parameter_set_id;
        let (_, sps) = self
            .sequences
            .get(&sps_id)
            .ok_or(H264CodecError::MissingSps { id: sps_id })?;
        if !picture.usable_with(sps) {
            return Err(H264CodecError::IncompatiblePps { id, sps_id });
        }
        Ok((&picture.parsed, sps))
    }

    /// Look up the SPS referenced by a PPS EBSP, excluding its NAL header.
    pub(crate) fn pps_chroma(&self, body: &[u8]) -> Option<ChromaFormatIdc> {
        let (_, s) = self.sequences.get(&pps_sps_id(body).ok()?)?;
        Some(s.effective_chroma_format())
    }

    /// Observe one complete NAL including its one-byte header. No Annex B
    /// start code or AVCC length prefix is expected.
    pub fn observe_bytes(&mut self, raw: Bytes) -> bool {
        if raw
            .first()
            .and_then(|&b| NALUType::from_header_byte(b).parameter_kind())
            .is_none()
        {
            return false;
        }
        NalUnit::decode_exact(raw).is_ok_and(|n| self.observe(&n))
    }

    /// Export every effective ID while preserving the original primary PPS and
    /// NAL framing. With no base, use stable ID order and four-byte lengths.
    /// An SPS-only update may leave its PPS pending until a later AU.
    pub fn decoder_record(
        &self,
        base: Option<&AvcDecoderConfigurationRecord>,
    ) -> H264CodecResult<Option<AvcDecoderConfigurationRecord>> {
        let mut pictures: Vec<_> = self.usable_pictures().map(|p| &p.parsed).collect();
        let mut sequences: Vec<_> = self.sequences().collect();
        if let Some(base) = base {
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
        }
        let Some(&pps) = pictures.first() else {
            return Ok(None);
        };
        let Some((_, sps)) = self.sequences.get(&pps.seq_parameter_set_id) else {
            return Ok(None);
        };
        let mut record = AvcDecoderConfigurationRecord::try_from((sps.as_ref(), pps))?;
        if let Some(base) = base {
            record.length_size_minus_one = base.length_size_minus_one;
        }
        (
            record.num_of_sequence_parameter_sets,
            record.num_of_picture_parameter_sets,
        ) = AvcDecoderConfigurationRecord::counts(sequences.len(), pictures.len())?;
        record.sequence_parameter_sets = sequences
            .into_iter()
            .map(Entry::<Sps>::try_new)
            .collect::<H264CodecResult<_>>()?;
        record.picture_parameter_sets = pictures
            .into_iter()
            .map(Entry::<Pps>::try_new)
            .collect::<H264CodecResult<_>>()?;
        if let (Some(fields), Some(ext)) = (
            &mut record.sps_ext_related,
            base.and_then(|b| b.sps_ext_related.as_ref()),
        ) {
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

    /// Best-effort inspection may keep indexing pictures after a broken set.
    pub fn observe(&mut self, n: &NalUnit) -> bool {
        self.try_observe(n).unwrap_or(false)
    }

    /// An external table can replace a PPS before the referenced SPS arrives.
    /// Until the new bytes can be interpreted, no slice may use its predecessor.
    pub fn remove_picture(&mut self, pps_id: u8) {
        Arc::make_mut(&mut self.pictures).remove(&pps_id);
    }

    /// Check a complete SPS or PPS before replacing its ID. Unrelated units
    /// and exact repeats leave the snapshot unchanged.
    pub fn try_observe(&mut self, n: &NalUnit) -> H264CodecResult<bool> {
        self.try_observe_with(n, |_| {})
    }

    /// Report the table's decisions, including PPS suspension and resumption.
    /// An error never transfers ownership of a slot.
    pub fn try_observe_with(
        &mut self,
        n: &NalUnit,
        mut emit: impl FnMut(ParameterEffect),
    ) -> H264CodecResult<bool> {
        let Some(kind) = n.header.nal_unit_type.parameter_kind() else {
            return Ok(false);
        };
        let mut id = None;
        let effect = self.apply(n, &mut id, &mut emit).inspect_err(|_| {
            emit(ParameterEffect::Rejected { kind, id });
        })?;
        emit(effect);
        Ok(effect.changed())
    }

    fn apply(
        &mut self,
        n: &NalUnit,
        id: &mut Option<u8>,
        emit: impl FnMut(ParameterEffect),
    ) -> H264CodecResult<ParameterEffect> {
        if n.header.nal_ref_idc == 0 {
            return Err(H264CodecError::ParameterField {
                field: "nal_ref_idc",
            });
        }
        if n.body.len() >= usize::from(u16::MAX) {
            return Err(H264CodecError::ParameterField {
                field: "parameter_set_length",
            });
        }
        if n.header.nal_unit_type == NALUType::SPS {
            let s = Sps::read_complete(&n.body, id)?;
            return Ok(self.store_sps(s, &n.body, emit));
        }
        let mut c = parameter_reader(&n.body)?;
        let sps_id = pps_reference(&n.body, id)?;
        let (_, sps) = self
            .sequences
            .get(&sps_id)
            .ok_or(H264CodecError::MissingSps { id: sps_id })?;
        let chroma = sps.effective_chroma_format();
        let p = Pps::decode_bits_with_cursor(chroma, &mut c)?;
        check_trailing_bits(&mut c)?;
        if !valid_pps(&p, sps) {
            return Err(H264CodecError::ParameterField { field: "pps" });
        }
        Ok(
            self.store_pps(p.pic_parameter_set_id, chroma, &n.body, |body| {
                (Bytes::copy_from_slice(body), p)
            }),
        )
    }
}
