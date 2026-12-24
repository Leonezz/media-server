//! Base-layer slice segment headers (ITU-T H.265 §7.3.6).
//! Only header syntax is traced. CABAC data remains on the enclosing NAL.

pub(crate) mod parameters;
mod references;

pub(crate) use parameters::{SlicePps, SliceSps};
pub use references::{LongTermPic, ShortTermPic, SliceRps};

use std::sync::Arc;

use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, RbspBitReader, SyntaxTree, SyntaxValue, WireCodecError,
    WireCodecResult, WireDecode, WireEncode, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
    inspect_rbsp,
};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    hvcc::{HevcDecoderConfigurationRecord, HevcParameterSetArray, HevcTemporalLayerCount},
    nalu::{HevcLayerId, HevcNalUnit, HevcNaluHeader, HevcNaluType},
    params::{HevcChromaFormatIdc, HevcPps, HevcPpsId, HevcSps, HevcVps},
    ptl::HevcProfileIdc,
};

/// Copy-on-write snapshot of the base-layer parameter sets at a NAL boundary.
/// ID ranges are validated by the parameter set readers. No allocation is needed
/// for an empty context, and replacing one table shares all other tables.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct HevcParameterSets {
    vps: SetTable<HevcVps, 16>,
    sps: SetTable<SliceSps, 16>,
    pps: SetTable<SlicePps, 64>,
}

// Sharing individual sets keeps an in-band update from duplicating the RPS
// tables of every other SPS in the same snapshot.
type SetTable<T, const N: usize> = Option<Arc<[Option<StoredSet<T>>; N]>>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredSet<T> {
    parsed: Arc<T>,
    // Keep the EBSP, including decoding tools not retained by the header parser.
    nalu: HevcNalUnit,
}

fn update<T: Clone, const N: usize>(
    table: &mut SetTable<T, N>,
    id: u8,
    value: T,
    nalu: &HevcNalUnit,
) -> bool {
    let table = table.get_or_insert_with(|| Arc::new(std::array::from_fn(|_| None)));
    let i = usize::from(id);
    if table[i].as_ref().is_some_and(|old| old.nalu == *nalu) {
        return false;
    }
    Arc::make_mut(table)[i] = Some(StoredSet {
        parsed: Arc::new(value),
        nalu: HevcNalUnit::new(nalu.header, Bytes::copy_from_slice(&nalu.payload)),
    });
    true
}

/// Original base-layer NALs selected by one slice's PPS. Some captures
/// contain only an SPS and PPS. Do not manufacture a missing VPS.
pub struct DecoderParameterSets<'a> {
    pub vps: Option<&'a HevcNalUnit>,
    pub sps: &'a HevcNalUnit,
    pub pps: &'a HevcNalUnit,
    pub sequence: &'a crate::params::HevcSps,
    pub poc_lsb_bits: u32,
}

impl HevcParameterSets {
    pub fn decoder_parameters(&self, pps_id: u8) -> Option<DecoderParameterSets<'_>> {
        let pps = self.pps.as_ref()?.get(usize::from(pps_id))?.as_ref()?;
        let sps = self.sps.as_ref()?[usize::from(pps.parsed.pps.sps_id.get())].as_ref()?;
        let sequence = &sps.parsed.sps;
        let vps = self
            .vps
            .as_ref()
            .and_then(|table| table[usize::from(sequence.vps_id.get())].as_ref());
        Some(DecoderParameterSets {
            vps: vps.map(|v| &v.nalu),
            sps: &sps.nalu,
            pps: &pps.nalu,
            sequence,
            poc_lsb_bits: sps.parsed.poc_lsb_bits,
        })
    }

    /// Parse one complete base-layer VCL NAL (including its two-byte header,
    /// without framing). Only the segment header is read, never the CABAC data.
    pub fn parse_slice(&self, nal: &[u8]) -> HevcCodecResult<SliceSegment> {
        self.slice_and_data(nal).map(|(header, _)| header)
    }

    /// The offset is in physical NAL bytes, including the two header bytes
    /// and all emulation-prevention bytes within the segment header.
    pub fn slice_and_data(&self, nal: &[u8]) -> HevcCodecResult<(SliceSegment, usize)> {
        let (&bytes, body) = nal
            .split_first_chunk::<2>()
            .ok_or(HevcCodecError::TruncatedNalHeader)?;
        let header = HevcNaluHeader::from_bytes(bytes)?;
        if !is_base_slice(header) {
            return Err(WireCodecError::InvalidData("expected a base-layer HEVC slice").into());
        }
        let mut reader = OwnedRbspBitReader::new(body);
        let parsed = decode_header(&mut reader, header, self)?
            .ok_or(WireCodecError::InvalidData("missing HEVC PPS or SPS"))?;
        let header_end = reader.wire_pos(0).byte as usize;
        validate_header_escape(&body[..header_end])?;
        Ok((parsed, HevcNaluHeader::LEN + header_end))
    }

    pub fn from_hvcc(record: &HevcDecoderConfigurationRecord) -> Self {
        let mut sets = Self::default();
        sets.update_from_hvcc(record);
        sets
    }

    /// Apply the supplied parameter sets by ID, retaining absent IDs for
    /// incremental updates. Use `from_hvcc` for a complete replacement.
    pub fn update_from_hvcc(&mut self, record: &HevcDecoderConfigurationRecord) {
        for array in &record.arrays {
            if array.nal_unit_type.is_parameter_set() {
                for raw in &array.nalus {
                    if raw
                        .first()
                        .is_some_and(|v| HevcNaluType::from_header_byte(*v) == array.nal_unit_type)
                    {
                        self.observe_bytes(raw.clone());
                    }
                }
            }
        }
    }

    pub(crate) fn sequences(&self) -> impl Iterator<Item = &SliceSps> {
        self.sps
            .iter()
            .flat_map(|table| table.iter().flatten().map(|set| set.parsed.as_ref()))
    }

    /// Observe a complete NAL (including its two-byte header, without framing).
    /// Returns true only when the encoded parameter set changes this snapshot.
    pub fn observe_bytes(&mut self, raw: Bytes) -> bool {
        HevcNalUnit::decode_exact(raw).is_ok_and(|nalu| self.observe(&nalu))
    }

    /// Update only the base-layer entries we parsed. Keep SEI, extension
    /// arrays, original array ordering, framing and non-base-layer NALs.
    pub fn decoder_record(
        &self,
        base: &HevcDecoderConfigurationRecord,
    ) -> HevcCodecResult<Option<HevcDecoderConfigurationRecord>> {
        fn merge<T, const N: usize>(
            record: &mut HevcDecoderConfigurationRecord,
            kind: HevcNaluType,
            table: &SetTable<T, N>,
            id: impl Fn(&HevcNalUnit) -> HevcCodecResult<u8>,
        ) -> HevcCodecResult<()> {
            let Some(table) = table else { return Ok(()) };
            let mut seen = [false; N];
            for array in record.arrays.iter_mut().filter(|a| a.nal_unit_type == kind) {
                for bytes in &mut array.nalus {
                    let unit = HevcNalUnit::decode_exact(bytes.clone())?;
                    if unit.header.layer_id != HevcLayerId::BASE {
                        continue;
                    }
                    let i = usize::from(id(&unit)?);
                    if let Some(replacement) = &table[i] {
                        *bytes = replacement.nalu.encode_to_bytes()?;
                        seen[i] = true;
                    }
                }
            }
            for (i, entry) in table.iter().enumerate() {
                if let Some(entry) = entry
                    && !seen[i]
                {
                    let bytes = entry.nalu.encode_to_bytes()?;
                    if let Some(array) = record.arrays.iter_mut().find(|a| a.nal_unit_type == kind)
                    {
                        array.nalus.push(bytes);
                    } else {
                        record.arrays.push(HevcParameterSetArray {
                            array_completeness: false,
                            nal_unit_type: kind,
                            nalus: vec![bytes],
                        });
                    }
                }
            }
            Ok(())
        }
        // A new PPS (or SPS) may precede its dependency in an earlier AU.
        // Keep that update pending without publishing an invalid hvcC.
        if self
            .pps
            .iter()
            .flat_map(|t| t.iter().flatten())
            .any(|p| self.decoder_parameters(p.parsed.pps.pps_id.get()).is_none())
            || self.vps.as_ref().is_some_and(|v| {
                self.sequences()
                    .any(|s| v[usize::from(s.sps.vps_id.get())].is_none())
            })
        {
            return Ok(None);
        }
        let mut record = base.clone();
        merge(&mut record, HevcNaluType::VpsNut, &self.vps, |n| {
            HevcVps::from_nalu(n).map(|p| p.vps_id.get())
        })?;
        merge(&mut record, HevcNaluType::SpsNut, &self.sps, |n| {
            HevcSps::from_nalu(n).map(|p| p.sps_id.get())
        })?;
        merge(&mut record, HevcNaluType::PpsNut, &self.pps, |n| {
            HevcPps::from_nalu(n).map(|p| p.pps_id.get())
        })?;
        let Some(pps) = record.first_nalu_of_type(HevcNaluType::PpsNut)? else {
            return Ok(None);
        };
        let pps = HevcPps::from_nalu(&pps)?;
        let Some(s) = self
            .sps
            .as_ref()
            .and_then(|sets| sets[usize::from(pps.sps_id.get())].as_ref())
        else {
            return Ok(None);
        };
        let s = &s.parsed.sps;
        record.profile_tier_level = s.profile_tier_level;
        record.chroma_format = s.chroma_format_idc;
        record.bit_depth_luma = s.bit_depth_luma;
        record.bit_depth_chroma = s.bit_depth_chroma;
        record.num_temporal_layers =
            HevcTemporalLayerCount::from_3bits(s.max_sub_layers_minus1.get() + 1);
        record.temporal_id_nested = s.temporal_id_nesting_flag;
        record.validate_layout()?;
        Ok(Some(record))
    }

    pub fn observe(&mut self, nalu: &HevcNalUnit) -> bool {
        if nalu.header.layer_id != HevcLayerId::BASE
            || nalu.payload.len() > usize::from(u16::MAX) - 2
        {
            return false;
        }
        match nalu.header.nal_unit_type {
            HevcNaluType::VpsNut => HevcVps::from_nalu(nalu)
                .is_ok_and(|v| update(&mut self.vps, v.vps_id.get(), v, nalu)),
            HevcNaluType::SpsNut => SliceSps::decode_rbsp(&mut RbspBitReader::new(&nalu.payload))
                .is_ok_and(|s| update(&mut self.sps, s.sps.sps_id.get(), s, nalu)),
            HevcNaluType::PpsNut => SlicePps::decode_rbsp(&mut RbspBitReader::new(&nalu.payload))
                .is_ok_and(|p| update(&mut self.pps, p.pps.pps_id.get(), p, nalu)),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
pub enum SliceType {
    B,
    P,
    I,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceSegment {
    pub nal_type: HevcNaluType,
    pub temporal_id: u8,
    pub pps_id: u8,
    /// CTB address in raster scan order. Zero identifies the first segment.
    pub address: u64,
    /// Dependent segments inherit their preceding independent header.
    pub independent: Option<IndependentSlice>,
    pub(crate) sps: Arc<SliceSps>,
    pub(crate) pps: Arc<SlicePps>,
    /// Substream sizes are measured in EBSP bytes, per §7.4.7.1.
    pub entry_sizes: Vec<u64>,
    pub(crate) coding: Option<SliceCoding>,
}

/// Resolved weights and offsets in the native sample domain (§§7.4.7.3 and 8.5.3.3.4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Weight {
    pub log2_denom: u8,
    pub weight: i16,
    pub offset: i32,
}

impl Weight {
    fn identity(log2_denom: u8) -> Self {
        Self {
            log2_denom,
            weight: 1 << log2_denom,
            offset: 0,
        }
    }
}

type Weights = [Vec<[Weight; 3]>; 2];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SliceCoding {
    pub output: bool,
    pub sao: [bool; 2],
    pub qp: i8,
    pub chroma_offsets: [i8; 2],
    pub chroma_qp_enabled: bool,
    pub deblock: Option<[i8; 2]>,
    pub loop_across_slices: bool,
    pub mvd_l1_zero: bool,
    pub cabac_init: bool,
    pub collocated: Option<(usize, usize)>,
    pub weights: Option<Weights>,
    pub max_merge: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndependentSlice {
    pub slice_type: SliceType,
    pub poc_lsb: u16,
    pub rps: SliceRps,
    /// Actual active counts for L0 and L1. Unused lists have count zero.
    pub active_refs: [u8; 2],
    /// Indices into RefPicListTemp0/1. An empty vector keeps default order.
    pub modifications: [Vec<u8>; 2],
}

#[derive(WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.6.1", semantics = "7.4.7")]
#[wire_scope(
    slice_segment_header,
    doc = "Base-layer HEVC slice segment header preceding the entropy-coded slice data."
)]
#[wire_transient(
    first_slice_segment_in_pic_flag,
    doc = "True if this slice segment starts the picture in decoding order. False signals a non-zero address and allows a dependent segment."
)]
#[wire_transient(
    no_output_of_prior_pics_flag,
    doc = "Controls whether pictures decoded before this IRAP picture are withheld from output."
)]
#[wire_transient(
    slice_pic_parameter_set_id,
    doc = "ID (0..=63) of the active PPS governing this slice segment and its referenced SPS."
)]
#[wire_transient(
    dependent_slice_segment_flag,
    doc = "True when a non-first segment inherits coding parameters from the preceding independent slice segment, omitting independent header fields."
)]
#[wire_transient(
    slice_segment_address,
    doc = "Non-zero raster-scan CTB address of the first coding tree block in a non-first slice segment, using uncropped picture CTB dimensions."
)]
#[wire_scope(
    extra_slice_header_bit,
    doc = "Indexed wrapper for each reserved extra slice header bit, repeated num_extra_slice_header_bits times."
)]
#[wire_transient(
    slice_reserved_flag,
    doc = "Reserved single-bit flag carried in the PPS-configured extra slice header bits."
)]
#[wire_transient(
    slice_type,
    doc = "Slice type selecting B (0), P (1) or I (2) coding. IRAP pictures use I slices."
)]
#[wire_transient(
    pic_output_flag,
    doc = "Marks the decoded picture as eligible for output when the PPS allows an explicit output flag."
)]
#[wire_transient(
    colour_plane_id,
    doc = "Colour plane identifier (0 = Y, 1 = Cb, 2 = Cr) present when separate_colour_plane_flag is set in the SPS."
)]
#[wire_transient(
    slice_pic_order_cnt_lsb,
    doc = "Picture order count modulo MaxPicOrderCntLsb for non-IDR slices, coded as a fixed-width unsigned integer of log2_max_pic_order_cnt_lsb_minus4 + 4 bits."
)]
#[wire_transient(
    slice_temporal_mvp_enabled_flag,
    doc = "Enables temporal motion vector prediction for this non-IDR slice and gates collocated reference signalling on inter slices."
)]
#[wire_transient(
    slice_sao_luma_flag,
    doc = "Enables sample adaptive offset (SAO) filtering for luma samples in this slice when SAO is enabled in the SPS."
)]
#[wire_transient(
    slice_sao_chroma_flag,
    doc = "Enables sample adaptive offset (SAO) filtering for chroma samples when SAO is enabled in the SPS and chroma is jointly coded."
)]
#[wire_transient(
    num_ref_idx_active_override_flag,
    doc = "True if this inter slice overrides the PPS default active reference picture counts for L0 and, on B slices, L1."
)]
#[wire_transient(
    num_ref_idx_l0_active_minus1,
    doc = "Active reference count minus 1 (0..=14, yielding 1..=15 entries) for list 0 when overriding PPS defaults."
)]
#[wire_transient(
    num_ref_idx_l1_active_minus1,
    doc = "Active reference count minus 1 (0..=14, yielding 1..=15 entries) for list 1 on B slices when overriding PPS defaults."
)]
#[wire_scope(
    ref_pic_lists_modification,
    doc = "Reference picture list reordering syntax, present when enabled in the PPS and more than one current reference picture exists."
)]
#[wire_transient(
    ref_pic_list_modification_flag_l0,
    doc = "Signals explicit list 0 reference selection through list_entry_l0 indices."
)]
#[wire_transient(
    ref_pic_list_modification_flag_l1,
    doc = "Signals explicit list 1 reference selection through list_entry_l1 indices in a B slice."
)]
#[wire_scope(
    list0,
    doc = "List 0 entry indexed by active reference slot, holding either a list reordering index or explicit prediction weights and offsets."
)]
#[wire_scope(
    list1,
    doc = "List 1 entry indexed by active reference slot on B slices, holding either a list reordering index or explicit prediction weights and offsets."
)]
#[wire_transient(
    list_entry_l0,
    doc = "Zero-based index into RefPicListTemp0 (0..NumPicTotalCurr) assigned to the current list 0 reference slot."
)]
#[wire_transient(
    list_entry_l1,
    doc = "Zero-based index into RefPicListTemp1 (0..NumPicTotalCurr) assigned to the current list 1 reference slot."
)]
#[wire_transient(
    mvd_l1_zero_flag,
    doc = "On B slices, omit list 1 motion vector differences for bidirectionally predicted units and infer them as zero when this flag is set."
)]
#[wire_transient(
    cabac_init_flag,
    doc = "Selects the CABAC initialization table for an inter slice when the PPS allows the choice."
)]
#[wire_transient(
    collocated_from_l0_flag,
    doc = "Present on B slices with temporal MVP enabled. True selects list 0 and false selects list 1 for the collocated picture."
)]
#[wire_transient(
    collocated_ref_idx,
    doc = "Reference index (0..active_count) within the selected collocated list identifying the collocated picture for temporal MVP."
)]
#[wire_scope(
    pred_weight_table,
    doc = "Explicit weighted prediction parameters for active reference lists, containing denominators, presence flags, weights, and offsets."
)]
#[wire_transient(
    luma_log2_weight_denom,
    doc = "Base-2 logarithm (0..=7) of the luma weighting denominator. Identity luma weight equals 1 << luma_log2_weight_denom."
)]
#[wire_transient(
    delta_chroma_log2_weight_denom,
    doc = "Signed delta added to luma_log2_weight_denom to obtain the chroma log2 weighting denominator (0..=7) when chroma is jointly coded."
)]
#[wire_scope(
    luma_l0,
    doc = "Per-reference wrapper indexed by list 0 reference slot holding luma_weight_l0_flag."
)]
#[wire_scope(
    luma_l1,
    doc = "Per-reference wrapper indexed by list 1 reference slot holding luma_weight_l1_flag."
)]
#[wire_scope(
    chroma_l0,
    doc = "Per-reference wrapper indexed by list 0 reference slot holding chroma_weight_l0_flag."
)]
#[wire_scope(
    chroma_l1,
    doc = "Per-reference wrapper indexed by list 1 reference slot holding chroma_weight_l1_flag."
)]
#[wire_scope(
    chroma,
    doc = "Chroma component pair indexed by plane (0 = Cb, 1 = Cr) holding a delta weight and delta offset."
)]
#[wire_transient(
    luma_weight_l0_flag,
    doc = "Signals a luma weight delta and offset for this list 0 slot. A clear bit selects identity weighting."
)]
#[wire_transient(
    luma_weight_l1_flag,
    doc = "Signals a luma weight delta and offset for this list 1 slot. A clear bit selects identity weighting."
)]
#[wire_transient(
    chroma_weight_l0_flag,
    doc = "Signals explicit Cb and Cr weight and offset deltas for this list 0 slot. A clear bit selects identity weighting."
)]
#[wire_transient(
    chroma_weight_l1_flag,
    doc = "Signals explicit Cb and Cr weight and offset deltas for this list 1 slot. A clear bit selects identity weighting."
)]
#[wire_transient(
    delta_luma_weight_l0,
    doc = "Signed delta (-128..=127) added to 1 << luma_log2_weight_denom to form the list 0 luma prediction weight."
)]
#[wire_transient(
    delta_luma_weight_l1,
    doc = "Signed delta (-128..=127) added to 1 << luma_log2_weight_denom to form the list 1 luma prediction weight."
)]
#[wire_transient(
    luma_offset_l0,
    doc = "Signed list 0 luma prediction offset, scaled to native luma bit depth unless high_precision_offsets_enabled_flag is set."
)]
#[wire_transient(
    luma_offset_l1,
    doc = "Signed list 1 luma prediction offset, scaled to native luma bit depth unless high_precision_offsets_enabled_flag is set."
)]
#[wire_transient(
    delta_chroma_weight_l0,
    doc = "Signed delta (-128..=127) added to 1 << chroma_log2_weight_denom to form the list 0 weight for the indexed chroma plane."
)]
#[wire_transient(
    delta_chroma_weight_l1,
    doc = "Signed delta (-128..=127) added to 1 << chroma_log2_weight_denom to form the list 1 weight for the indexed chroma plane."
)]
#[wire_transient(
    delta_chroma_offset_l0,
    doc = "Signed predictive delta for the list 0 chroma offset, reconstructed around midpoint scaling and scaled to native chroma bit depth."
)]
#[wire_transient(
    delta_chroma_offset_l1,
    doc = "Signed predictive delta for the list 1 chroma offset, reconstructed around midpoint scaling and scaled to native chroma bit depth."
)]
#[wire_transient(
    five_minus_max_num_merge_cand,
    doc = "Five minus the maximum number of merging MVP candidates for this inter slice (0..=4, yielding 5..=1 candidates)."
)]
#[wire_transient(
    slice_qp_delta,
    doc = "Signed delta added to 26 + init_qp_minus26 to derive the initial luma QP (slice_qp_y) for this slice."
)]
#[wire_computed(
    slice_qp_y,
    doc = "Initial luma quantizer for this slice, equal to 26 + init_qp_minus26 + slice_qp_delta."
)]
#[wire_transient(
    slice_cb_qp_offset,
    doc = "Slice-level signed delta (-12..=12) added to pps_cb_qp_offset (combined offset in -12..=12) when slice chroma QP offsets are enabled."
)]
#[wire_transient(
    slice_cr_qp_offset,
    doc = "Slice-level signed delta (-12..=12) added to pps_cr_qp_offset (combined offset in -12..=12) when slice chroma QP offsets are enabled."
)]
#[wire_transient(
    cu_chroma_qp_offset_enabled_flag,
    doc = "Enables coding-unit selection from the chroma QP offset list configured in the PPS."
)]
#[wire_transient(
    deblocking_filter_override_flag,
    doc = "Present when deblocking override is enabled in the PPS. True signals slice-specific deblocking enable and offset fields."
)]
#[wire_transient(
    slice_deblocking_filter_disabled_flag,
    doc = "Disables the deblocking filter for this slice when overriding the PPS. False signals explicit beta and tC offsets."
)]
#[wire_transient(
    slice_beta_offset_div2,
    doc = "Half of the slice deblocking filter beta offset (-6..=6, representing -12..=12 in steps of 2) when deblocking is active and overridden."
)]
#[wire_transient(
    slice_tc_offset_div2,
    doc = "Half of the slice deblocking filter tC offset (-6..=6, representing -12..=12 in steps of 2) when deblocking is active and overridden."
)]
#[wire_transient(
    slice_loop_filter_across_slices_enabled_flag,
    doc = "Enables SAO and deblocking across slice boundaries when permitted by the PPS and at least one loop filter is active."
)]
#[wire_transient(
    num_entry_point_offsets,
    doc = "Number of tile or wavefront substream entry point offsets signalled in this slice segment when tiles or WPP are enabled."
)]
#[wire_transient(
    offset_len_minus1,
    doc = "Bit width minus 1 (0..=31, yielding 1..=32 bits) of each entry_point_offset_minus1 field when entry points are present."
)]
#[wire_scope(
    entry_point,
    doc = "Indexed wrapper for each substream entry point offset, repeated num_entry_point_offsets times."
)]
#[wire_transient(
    entry_point_offset_minus1,
    doc = "Substream byte length minus 1 in EBSP bytes, coded as an unsigned integer of offset_len_minus1 + 1 bits."
)]
#[wire_transient(
    slice_segment_header_extension_length,
    doc = "Byte length (0..=256) of the slice segment header extension payload when extensions are enabled in the PPS."
)]
#[wire_scope(
    extension,
    doc = "Indexed wrapper for each byte of the slice segment header extension payload."
)]
#[wire_transient(
    slice_segment_header_extension_data_byte,
    hex,
    doc = "Raw 8-bit data byte within the slice segment header extension payload."
)]
#[wire_scope(
    byte_alignment,
    doc = "Trailing byte-alignment sequence terminating the slice segment header before CABAC slice data."
)]
#[wire_transient(
    alignment_bit_equal_to_one,
    doc = "Mandatory terminating bit with fixed value 1 marking the start of slice header byte alignment."
)]
#[wire_transient(
    alignment_bit_equal_to_zero,
    doc = "Padding bit with fixed value 0 repeated after alignment_bit_equal_to_one until the next byte boundary."
)]
#[wire_computed(
    missing_parameter_set,
    local,
    doc = "Type and ID of the PPS or SPS absent from the parameter sets supplied to the inspector."
)]
struct SliceHeader;

pub(crate) fn is_base_slice(header: HevcNaluHeader) -> bool {
    header.layer_id == HevcLayerId::BASE && matches!(header.nal_unit_type.as_u8(), 0..=9 | 16..=21)
}

// Only check the byte-aligned header, never scan the coded picture.
fn validate_header_escape(prefix: &[u8]) -> HevcCodecResult<()> {
    for (i, bytes) in prefix.windows(3).enumerate() {
        if matches!(bytes, [0, 0, 0..=2])
            || (bytes == [0, 0, 3] && prefix.get(i + 3).is_none_or(|&next| next > 3))
        {
            return Err(WireCodecError::InvalidData("invalid HEVC slice header escape").into());
        }
    }
    Ok(())
}

pub(crate) fn inspect_slice(
    payload: &[u8],
    header: HevcNaluHeader,
    sets: &HevcParameterSets,
) -> SyntaxTree {
    inspect_rbsp(SliceHeader::F.slice_segment_header, payload, |b| {
        if decode_header(b, header, sets)?.is_some() {
            validate_header_escape(&payload[..b.current_pos().byte as usize])?;
        }
        Ok::<_, HevcCodecError>(())
    })
    .tree
}

fn decode_header<C: BitCursor>(
    b: &mut C,
    header: HevcNaluHeader,
    sets: &HevcParameterSets,
) -> HevcCodecResult<Option<SliceSegment>> {
    let f = SliceHeader::F;
    let ty = header.nal_unit_type;
    let temporal_id = header.temporal_id_plus1.temporal_id();
    let first = b.bit(f.first_slice_segment_in_pic_flag)?;
    if ty.is_irap() {
        b.bit(f.no_output_of_prior_pics_flag)?;
    }
    let id = b.try_map_ue(f.slice_pic_parameter_set_id, HevcPpsId::try_from_u64)?;
    let Some(pps) = sets
        .pps
        .as_ref()
        .and_then(|t| t[usize::from(id.get())].as_ref())
        .map(|set| &set.parsed)
    else {
        b.computed(f.missing_parameter_set, || {
            (SyntaxValue::Text(format!("PPS {}", id.get()).into()), None)
        });
        return Ok(None);
    };
    let sps = sets
        .sps
        .as_ref()
        .and_then(|t| t[usize::from(pps.pps.sps_id.get())].as_ref())
        .map(|set| &set.parsed);
    let missing_sps = || {
        (
            SyntaxValue::Text(format!("SPS {}", pps.pps.sps_id.get()).into()),
            None,
        )
    };
    let finish = |b: &mut C, sps: &Arc<SliceSps>, address, independent, coding| {
        let entry_sizes = finish_header(b, sps, pps)?;
        if temporal_id > sps.sps.max_sub_layers_minus1.get() || (ty.is_irap() && temporal_id != 0) {
            return Err(WireCodecError::InvalidData("invalid HEVC slice temporal ID").into());
        }
        Ok(Some(SliceSegment {
            nal_type: ty,
            temporal_id,
            pps_id: id.get(),
            address,
            independent,
            sps: Arc::clone(sps),
            pps: Arc::clone(pps),
            entry_sizes,
            coding,
        }))
    };
    let mut address = 0;
    if !first {
        let dependent = pps.pps.dependent_slice_segments_enabled_flag
            && b.bit(f.dependent_slice_segment_flag)?;
        let Some(sps) = sps else {
            b.computed(f.missing_parameter_set, missing_sps);
            return Ok(None);
        };
        let count = sps.pic_size_in_ctbs;
        let bits = u64::BITS - (count - 1).leading_zeros();
        address = b.try_map_bits(f.slice_segment_address, bits, |address| {
            if address == 0 || address >= count {
                return Err(WireCodecError::InvalidData(
                    "invalid HEVC non-first slice address",
                ));
            }
            Ok(address)
        })?;
        if dependent {
            return finish(b, sps, address, None, None);
        }
    }
    for i in 0..u32::from(pps.pps.num_extra_slice_header_bits.get()) {
        b.scope_indexed(f.extra_slice_header_bit, i, |r| {
            r.bit(f.slice_reserved_flag)
        })?;
    }
    let slice_type = b.try_map_ue(f.slice_type, |v| match v {
        0 if !ty.is_irap() => Ok(SliceType::B),
        1 if !ty.is_irap() => Ok(SliceType::P),
        2 => Ok(SliceType::I),
        0 | 1 => Err(WireCodecError::InvalidData(
            "HEVC IRAP requires intra slices",
        )),
        _ => Err(WireCodecError::InvalidData("invalid HEVC slice_type")),
    })?;
    let output = !pps.pps.output_flag_present_flag || b.bit(f.pic_output_flag)?;
    let Some(sps) = sps else {
        b.computed(f.missing_parameter_set, missing_sps);
        return Ok(None);
    };
    if sps.sps.separate_colour_plane_flag {
        b.try_map_bits(f.colour_plane_id, 2, |v| match v {
            0..=2 => Ok(v),
            _ => Err(WireCodecError::InvalidData("invalid HEVC colour_plane_id")),
        })?;
    }
    let poc_lsb = if ty.is_idr() {
        0
    } else {
        b.u16_bits(f.slice_pic_order_cnt_lsb, sps.poc_lsb_bits)?
    };
    // Screen-content streams may signal more fields via SPS extensions. Do not
    // let unparsed extensions shift the quantizer and CABAC boundary.
    if sps.sps_scc_extension_flag
        || matches!(
            sps.sps.profile_tier_level.general_profile_idc,
            HevcProfileIdc::ScreenContentCoding | HevcProfileIdc::HighThroughputScreenContentCoding
        )
    {
        return Err(WireCodecError::InvalidData(
            "HEVC screen content slice extensions are unsupported",
        )
        .into());
    }
    let (rps, temporal_mvp) = if ty.is_idr() {
        (SliceRps::default(), false)
    } else {
        let rps = sps.rps.decode_slice(b)?;
        let enabled =
            sps.sps_temporal_mvp_enabled_flag && b.bit(f.slice_temporal_mvp_enabled_flag)?;
        (rps, enabled)
    };
    let chroma = !sps.sps.separate_colour_plane_flag
        && sps.sps.chroma_format_idc != HevcChromaFormatIdc::Monochrome;
    let sao_luma = sps.sample_adaptive_offset_enabled_flag && b.bit(f.slice_sao_luma_flag)?;
    let sao_chroma =
        sps.sample_adaptive_offset_enabled_flag && chroma && b.bit(f.slice_sao_chroma_flag)?;
    let mut independent = IndependentSlice {
        slice_type,
        poc_lsb,
        rps,
        active_refs: [0; 2],
        modifications: Default::default(),
    };
    let mut coding = SliceCoding {
        output,
        sao: [sao_luma, sao_chroma],
        ..Default::default()
    };
    if slice_type != SliceType::I {
        prediction(b, &mut independent, pps, sps, temporal_mvp, &mut coding)?;
    }
    quantization_and_filters(b, sps, pps, &mut coding)?;
    finish(b, sps, address, Some(independent), Some(coding))
}

pub(crate) fn ue(b: &mut impl BitCursor, field: FieldSpec, max: u64) -> WireCodecResult<u64> {
    b.try_map_ue(field, |v| {
        if v <= max {
            Ok(v)
        } else {
            Err(WireCodecError::Malformed(format!(
                "{} exceeds {max}",
                field.descriptor().name
            )))
        }
    })
}

pub(crate) fn se(
    b: &mut impl BitCursor,
    field: FieldSpec,
    min: i64,
    max: i64,
) -> WireCodecResult<i64> {
    b.try_map_se(field, |v| {
        if (min..=max).contains(&v) {
            Ok(v)
        } else {
            Err(WireCodecError::Malformed(format!(
                "{} outside {min}..={max}",
                field.descriptor().name
            )))
        }
    })
}

fn prediction(
    b: &mut impl BitCursor,
    slice: &mut IndependentSlice,
    pps: &SlicePps,
    sps: &SliceSps,
    temporal_mvp: bool,
    coding: &mut SliceCoding,
) -> HevcCodecResult<()> {
    let f = SliceHeader::F;
    let bi = slice.slice_type == SliceType::B;
    let total_curr = slice.rps.num_pic_total_curr();
    if total_curr == 0 {
        return Err(
            WireCodecError::InvalidData("HEVC inter slice has no current references").into(),
        );
    }
    let mut counts = [
        pps.num_ref_idx_l0_default_active_minus1 + 1,
        pps.num_ref_idx_l1_default_active_minus1 + 1,
    ];
    if b.bit(f.num_ref_idx_active_override_flag)? {
        counts[0] = ue(b, f.num_ref_idx_l0_active_minus1, 14)? as u8 + 1;
        if bi {
            counts[1] = ue(b, f.num_ref_idx_l1_active_minus1, 14)? as u8 + 1;
        }
    }
    let lists = &counts[..if bi { 2 } else { 1 }];
    slice.active_refs[..lists.len()].copy_from_slice(lists);
    if pps.lists_modification_present_flag && total_curr > 1 {
        b.scope(f.ref_pic_lists_modification, |c| -> WireCodecResult<()> {
            let width = u32::BITS - (total_curr - 1).leading_zeros();
            for (list, &count) in lists.iter().enumerate() {
                let (flag, scope, entry) = if list == 0 {
                    (
                        f.ref_pic_list_modification_flag_l0,
                        f.list0,
                        f.list_entry_l0,
                    )
                } else {
                    (
                        f.ref_pic_list_modification_flag_l1,
                        f.list1,
                        f.list_entry_l1,
                    )
                };
                if c.bit(flag)? {
                    for i in 0..u32::from(count) {
                        let index = c.scope_indexed(scope, i, |c| {
                            c.try_map_bits(entry, width, |idx| {
                                if idx < u64::from(total_curr) {
                                    Ok(idx as u8)
                                } else {
                                    Err(WireCodecError::InvalidData(
                                        "HEVC reference list entry out of range",
                                    ))
                                }
                            })
                        })?;
                        slice.modifications[list].push(index);
                    }
                }
            }
            Ok(())
        })?;
    }
    coding.mvd_l1_zero = bi && b.bit(f.mvd_l1_zero_flag)?;
    coding.cabac_init = pps.cabac_init_present_flag && b.bit(f.cabac_init_flag)?;
    if temporal_mvp {
        let from_l0 = !bi || b.bit(f.collocated_from_l0_flag)?;
        let count = counts[usize::from(!from_l0)];
        let index = if count > 1 {
            ue(b, f.collocated_ref_idx, u64::from(count - 1))? as usize
        } else {
            0
        };
        coding.collocated = Some((usize::from(!from_l0), index));
    }
    if (bi && pps.weighted_bipred_flag) || (!bi && pps.weighted_pred_flag) {
        coding.weights = Some(b.scope(f.pred_weight_table, |c| weights(c, sps, lists))?);
    }
    coding.max_merge = 5 - ue(b, f.five_minus_max_num_merge_cand, 4)? as u8;
    Ok(())
}

// The two flag arrays precede the weight values for each list. Keep the
// original order so every flag and offset can be located on the wire.
fn weights(b: &mut impl BitCursor, sps: &SliceSps, lists: &[u8]) -> WireCodecResult<Weights> {
    let f = SliceHeader::F;
    let chroma = !sps.sps.separate_colour_plane_flag
        && sps.sps.chroma_format_idc != HevcChromaFormatIdc::Monochrome;
    let denom = ue(b, f.luma_log2_weight_denom, 7)? as i64;
    let chroma_denom = if chroma {
        denom + se(b, f.delta_chroma_log2_weight_denom, -denom, 7 - denom)?
    } else {
        0
    };
    let [y, c] = [sps.sps.bit_depth_luma.get(), sps.sps.bit_depth_chroma.get()];
    let [sy, sc] = if sps.range.high_precision_offsets {
        [0, 0]
    } else {
        [y - 8, c - 8]
    };
    let y_range = 1i64 << (y - sy - 1);
    let c_range = 1i64 << (c - sc - 1);
    let mut result = Weights::default();
    for (list, &count) in lists.iter().enumerate() {
        let (y_scope, c_scope, scope, y_flag, c_flag, dy, oy, dc, oc) = if list == 0 {
            (
                f.luma_l0,
                f.chroma_l0,
                f.list0,
                f.luma_weight_l0_flag,
                f.chroma_weight_l0_flag,
                f.delta_luma_weight_l0,
                f.luma_offset_l0,
                f.delta_chroma_weight_l0,
                f.delta_chroma_offset_l0,
            )
        } else {
            (
                f.luma_l1,
                f.chroma_l1,
                f.list1,
                f.luma_weight_l1_flag,
                f.chroma_weight_l1_flag,
                f.delta_luma_weight_l1,
                f.luma_offset_l1,
                f.delta_chroma_weight_l1,
                f.delta_chroma_offset_l1,
            )
        };
        let mut flags = [(false, false); 15];
        let refs = &mut flags[..usize::from(count)];
        for (i, (luma, _)) in refs.iter_mut().enumerate() {
            *luma = b.scope_indexed(y_scope, i as u32, |c| c.bit(y_flag))?;
        }
        if chroma {
            for (i, (_, present)) in refs.iter_mut().enumerate() {
                *present = b.scope_indexed(c_scope, i as u32, |c| c.bit(c_flag))?;
            }
        }
        let neutral = [
            Weight::identity(denom as u8),
            Weight::identity(chroma_denom as u8),
            Weight::identity(chroma_denom as u8),
        ];
        result[list].resize(refs.len(), neutral);
        for (i, &(luma, colour)) in refs.iter().enumerate() {
            if !luma && !colour {
                continue;
            }
            b.scope_indexed(scope, i as u32, |c| -> WireCodecResult<()> {
                if luma {
                    let w = &mut result[list][i][0];
                    w.weight += se(c, dy, -128, 127)? as i16;
                    w.offset = (se(c, oy, -y_range, y_range - 1)? << sy) as i32;
                }
                if colour {
                    for j in 0..2 {
                        c.scope_indexed(f.chroma, j, |c| -> WireCodecResult<()> {
                            let w = &mut result[list][i][j as usize + 1];
                            w.weight += se(c, dc, -128, 127)? as i16;
                            let delta = se(c, oc, -4 * c_range, 4 * c_range - 1)?;
                            let center = (c_range * i64::from(w.weight)) >> chroma_denom;
                            w.offset = ((c_range + delta - center).clamp(-c_range, c_range - 1)
                                << sc) as i32;
                            Ok(())
                        })?;
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(result)
}

fn quantization_and_filters(
    b: &mut impl BitCursor,
    sps: &SliceSps,
    pps: &SlicePps,
    coding: &mut SliceCoding,
) -> WireCodecResult<()> {
    let f = SliceHeader::F;
    let initial = 26 + pps.init_qp_minus26;
    let min = -6 * i64::from(sps.sps.bit_depth_luma.minus8());
    let delta = se(b, f.slice_qp_delta, min - initial, 51 - initial)?;
    b.computed(f.slice_qp_y, || (SyntaxValue::Int(initial + delta), None));
    coding.qp = (initial + delta) as i8;
    for (value, (field, offset)) in coding.chroma_offsets.iter_mut().zip([
        (f.slice_cb_qp_offset, pps.pps_cb_qp_offset),
        (f.slice_cr_qp_offset, pps.pps_cr_qp_offset),
    ]) {
        let delta = if pps.pps_slice_chroma_qp_offsets_present_flag {
            se(b, field, (-12 - offset).max(-12), (12 - offset).min(12))?
        } else {
            0
        };
        *value = (offset + delta) as i8;
    }
    coding.chroma_qp_enabled =
        pps.chroma_qp_offset_list_enabled_flag && b.bit(f.cu_chroma_qp_offset_enabled_flag)?;
    let mut limits = [pps.pps_beta_offset_div2, pps.pps_tc_offset_div2];
    let mut disabled = pps.pps_deblocking_filter_disabled_flag;
    if pps.deblocking_filter_override_enabled_flag && b.bit(f.deblocking_filter_override_flag)? {
        disabled = b.bit(f.slice_deblocking_filter_disabled_flag)?;
        if !disabled {
            limits = [
                se(b, f.slice_beta_offset_div2, -6, 6)? as i8,
                se(b, f.slice_tc_offset_div2, -6, 6)? as i8,
            ];
        }
    }
    coding.deblock = (!disabled).then_some(limits);
    coding.loop_across_slices = pps.pps_loop_filter_across_slices_enabled_flag
        && ((!coding.sao.contains(&true) && disabled)
            || b.bit(f.slice_loop_filter_across_slices_enabled_flag)?);
    Ok(())
}

// Dependent segments inherit prediction and QP, but still have their own
// entry points, extension bytes and alignment before the entropy-coded data.
fn finish_header(
    b: &mut impl BitCursor,
    sps: &SliceSps,
    pps: &SlicePps,
) -> HevcCodecResult<Vec<u64>> {
    let mut sizes = Vec::new();
    let f = SliceHeader::F;
    if pps.tiles_enabled_flag || pps.entropy_coding_sync_enabled_flag {
        let columns = u64::from(pps.num_tile_columns_minus1) + 1;
        let rows = if pps.entropy_coding_sync_enabled_flag {
            sps.pic_height_in_ctbs
        } else {
            u64::from(pps.num_tile_rows_minus1) + 1
        };
        // Cap syntax-tree growth independently of untrusted coded dimensions.
        let max = columns.saturating_mul(rows).saturating_sub(1).min(16_384);
        let count = ue(b, f.num_entry_point_offsets, max)? as u32;
        if count != 0 {
            let width = ue(b, f.offset_len_minus1, 31)? as u32 + 1;
            for i in 0..count {
                let size = b.scope_indexed(f.entry_point, i, |c| {
                    c.bits(f.entry_point_offset_minus1, width)
                })?;
                sizes.push(size + 1);
            }
        }
    }
    if pps.slice_segment_header_extension_present_flag {
        let len = ue(b, f.slice_segment_header_extension_length, 256)? as u32;
        for i in 0..len {
            b.scope_indexed(f.extension, i, |c| {
                c.u8_bits(f.slice_segment_header_extension_data_byte, 8)
            })?;
        }
    }
    b.scope(f.byte_alignment, |c| -> WireCodecResult<()> {
        c.try_map_bit(f.alignment_bit_equal_to_one, |v| {
            if v {
                Ok(())
            } else {
                Err(WireCodecError::InvalidData(
                    "missing slice header alignment bit",
                ))
            }
        })?;
        while !c.is_byte_aligned() {
            c.try_map_bit(f.alignment_bit_equal_to_zero, |v| {
                if v {
                    Err(WireCodecError::InvalidData(
                        "nonzero slice header alignment padding",
                    ))
                } else {
                    Ok(())
                }
            })?;
        }
        Ok(())
    })?;
    Ok(sizes)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_codec::{
        BitPos, BitWrite, MsbBitWriter, NodeStatus, WireEncode, WireInspect, WireInspectWith,
    };

    use super::*;
    use crate::{
        hvcc::HvccNaluStream,
        params::{HevcExtraSliceHeaderBits, HevcPps, HevcSps, HevcSpsId},
        ptl::{HevcProfileTierLevel, HevcSubLayerCountMinus1},
    };

    fn config() -> HevcDecoderConfigurationRecord {
        let sps = HevcSps::minimal_main(
            NonZeroU32::new(640).unwrap(),
            NonZeroU32::new(360).unwrap(),
            Default::default(),
        );
        HevcDecoderConfigurationRecord::try_from_parameter_sets(
            vec![HevcVps::default().to_nalu().encode_to_bytes().unwrap()],
            vec![sps.to_nalu().encode_to_bytes().unwrap()],
            vec![HevcPps::default().to_nalu().encode_to_bytes().unwrap()],
            &sps,
        )
        .unwrap()
    }

    #[test]
    fn broken_first_entry_is_distinct_from_absence_and_does_not_replace_a_snapshot() {
        let mut base = config();
        let original = base.clone();
        let sets = HevcParameterSets::from_hvcc(&base);
        assert!(
            base.first_nalu_of_type(HevcNaluType::PrefixSeiNut)
                .unwrap()
                .is_none()
        );
        let pps = base
            .arrays
            .iter_mut()
            .find(|a| a.nal_unit_type == HevcNaluType::PpsNut)
            .unwrap();
        pps.nalus
            .insert(0, Bytes::from_static(b"\x44\0PRIVATE_NAL"));
        assert!(!format!("{base:?}").contains("PRIVATE_NAL"));
        assert!(matches!(
            base.first_nalu_of_type(HevcNaluType::PpsNut),
            Err(HevcCodecError::InvalidTemporalIdPlus1(0))
        ));
        assert!(matches!(
            sets.decoder_record(&base),
            Err(HevcCodecError::InvalidTemporalIdPlus1(0))
        ));
        assert_eq!(sets.decoder_record(&original).unwrap().unwrap(), original);
    }

    #[test]
    fn first_segment_stops_at_missing_context_and_idr_has_no_poc() {
        let raw = Bytes::from_static(&[0x26, 1, 0xef, 0xca, 0xba]); // IDR, QP delta 0, alignment, CABAC
        let bare = HevcNalUnit::inspect_bytes(raw.clone());
        let tree = &bare.tree;
        assert!(tree.diagnostics.is_empty());
        assert_eq!(
            tree.find_by_path("slice_pic_parameter_set_id")
                .unwrap()
                .span
                .start,
            BitPos::new(2, 2)
        );
        let missing = tree.find_by_path("missing_parameter_set").unwrap();
        assert_eq!(missing.span.effective_bits, 0);
        assert_eq!(
            missing.desc.semantics.citation_policy,
            wire_codec::CitationPolicy::Local
        );
        assert!(missing.semantics().refs().next().is_none());
        assert!(tree.find_by_path("slice_type").is_none());
        let mut sets = HevcParameterSets::default();
        assert!(sets.parse_slice(&raw).is_err());
        assert!(sets.observe_bytes(HevcPps::default().to_nalu().encode_to_bytes().unwrap()));
        assert!(sets.parse_slice(&raw).is_err());
        let without_sps = HevcNalUnit::inspect_bytes_with(raw.clone(), &sets).tree;
        assert_eq!(
            without_sps
                .find_by_path("slice_type")
                .unwrap()
                .meaning
                .as_deref(),
            Some("I")
        );
        assert!(without_sps.find_by_path("missing_parameter_set").is_some());
        let sets = HevcParameterSets::from_hvcc(&config());
        let idr = sets.parse_slice(&raw).unwrap();
        assert_eq!(idr.nal_type, HevcNaluType::IdrWRadl);
        assert_eq!((idr.temporal_id, idr.address, idr.pps_id), (0, 0, 0));
        assert_eq!(idr.sps.max_dec_pic_buffering, 2);
        assert!(Arc::ptr_eq(
            &idr.sps,
            &sets.sps.as_ref().unwrap()[0].as_ref().unwrap().parsed
        ));
        assert_eq!(
            idr.independent.unwrap(),
            IndependentSlice {
                slice_type: SliceType::I,
                poc_lsb: 0,
                rps: SliceRps::default(),
                active_refs: [0, 0],
                modifications: [vec![], vec![]],
            }
        );
        let traced = HevcNalUnit::inspect_bytes_with(raw.clone(), &sets);
        assert_eq!(
            traced.parsed.unwrap(),
            HevcNalUnit::decode_exact(raw).unwrap()
        );
        assert_eq!(
            traced
                .tree
                .find_by_path("no_output_of_prior_pics_flag")
                .unwrap()
                .value,
            SyntaxValue::Bool(true)
        );
        assert!(
            traced
                .tree
                .find_by_path("slice_pic_order_cnt_lsb")
                .is_none()
        );
        assert!(traced.tree.find_by_path("missing_parameter_set").is_none());
        assert_eq!(
            traced
                .tree
                .find_by_path("slice_segment_header")
                .unwrap()
                .span
                .end,
            BitPos::from_byte(3)
        );
        assert!(traced.tree.diagnostics.is_empty());
        let delta = traced.tree.find_by_path("slice_qp_delta").unwrap();
        assert_eq!(delta.span.start, BitPos::new(2, 6));
        assert_eq!(delta.value, SyntaxValue::Int(0));
        let qp = traced.tree.find_by_path("slice_qp_y").unwrap();
        assert_eq!(qp.span.effective_bits, 0);
        assert_eq!(qp.value, SyntaxValue::Int(26));
        assert_eq!(
            traced
                .tree
                .find_by_path("ebsp_payload")
                .unwrap()
                .span
                .byte_range(),
            2..5
        );
    }

    #[test]
    fn in_band_pps_changes_only_following_nals_and_snapshot_updates_are_isolated() {
        let cfg = config();
        let sets = HevcParameterSets::from_hvcc(&cfg);
        let mut newer = sets.clone();
        for array in &cfg.arrays {
            assert!(!newer.observe_bytes(array.nalus[0].clone()));
        }
        let updated = HevcPps {
            num_extra_slice_header_bits: HevcExtraSliceHeaderBits::try_new(1).unwrap(),
            ..Default::default()
        }
        .to_nalu()
        .encode_to_bytes()
        .unwrap();
        assert!(newer.observe_bytes(updated.clone()));
        let active = newer.decoder_parameters(0).unwrap();
        let mut base = cfg.clone();
        base.length_size = crate::hvcc::HevcNaluLengthSize::TwoBytes;
        base.avg_frame_rate = 123;
        let refreshed = newer.decoder_record(&base).unwrap().unwrap();
        assert_eq!(
            refreshed.first_raw_of_type(HevcNaluType::PpsNut),
            Some(&updated)
        );
        assert_eq!(refreshed.length_size, base.length_size);
        assert_eq!(refreshed.avg_frame_rate, 123);
        assert_eq!(
            refreshed.first_raw_of_type(HevcNaluType::SpsNut),
            base.first_raw_of_type(HevcNaluType::SpsNut)
        );
        assert_eq!(active.pps.encode_to_bytes().unwrap(), updated);
        assert_ne!(sets.decoder_parameters(0).unwrap().pps, active.pps);
        assert!(newer.decoder_parameters(u8::MAX).is_none());
        assert!(Arc::ptr_eq(
            sets.sps.as_ref().unwrap(),
            newer.sps.as_ref().unwrap()
        ));
        assert!(!newer.observe_bytes(updated.slice(..2)));
        assert!(!newer.observe_bytes(Bytes::from_static(&[0x44, 9, 0xc0]))); // another layer
        assert!(!newer.observe_bytes(Bytes::from_static(&[0x44, 0, 0xc0]))); // invalid temporal id

        // The second sample has a reserved bit before its P slice. Each
        // sample has a one-picture inline RPS, then QP and byte alignment.
        let sample = |extra: bool| {
            let mut w = MsbBitWriter::new();
            w.write_bit(true);
            w.write_ue(0).unwrap();
            if extra {
                w.write_bit(true);
            }
            w.write_ue(u64::from(extra)).unwrap();
            w.write_bits(8, 7).unwrap();
            w.write_bit(false);
            for v in [1, 0, 0] {
                w.write_ue(v).unwrap();
            }
            w.write_bit(true);
            w.write_bit(false);
            if !extra {
                w.write_bit(false);
            }
            w.write_ue(0).unwrap();
            w.write_se(-2).unwrap();
            w.write_rbsp_trailing_bits();
            HevcNalUnit::new(
                HevcNaluHeader::new(HevcNaluType::TrailR),
                w.into_ebsp_bytes(),
            )
            .encode_to_bytes()
            .unwrap()
        };
        let first = sample(false);
        let next = sample(true);
        for (ctx, nal, kind, counts) in [
            (&sets, &first, SliceType::B, [1, 1]),
            (&newer, &next, SliceType::P, [1, 0]),
        ] {
            let segment = ctx.parse_slice(nal).unwrap().independent.unwrap();
            assert_eq!((segment.slice_type, segment.poc_lsb), (kind, 7));
            assert_eq!(segment.active_refs, counts);
            assert_eq!(
                segment.rps.short_term,
                [ShortTermPic {
                    delta_poc: -1,
                    used: true
                }]
            );
            assert_eq!(segment.modifications, [vec![], vec![]]);
        }
        let mut raw = Vec::new();
        for bytes in [&first, &updated, &next] {
            raw.push(bytes.len() as u8);
            raw.extend_from_slice(bytes);
        }
        let report = HvccNaluStream::inspect_slice_with(&raw, (1, &sets));
        assert!(report.tree.diagnostics.is_empty());
        for (index, ctx, sample, kind, start) in [
            (0, &sets, &first, "B", 1),
            (2, &newer, &next, "P", 3 + first.len() + updated.len()),
        ] {
            let standalone = HevcNalUnit::inspect_bytes_with(sample.clone(), ctx).tree;
            let path = format!("entry[{index}].nalu.slice_segment_header");
            let field = report
                .tree
                .find_by_path(&format!("{path}.slice_type"))
                .unwrap();
            assert_eq!(field.meaning.as_deref(), Some(kind));
            let poc = report
                .tree
                .find_by_path(&format!("{path}.slice_pic_order_cnt_lsb"))
                .unwrap();
            assert_eq!(poc.span.effective_bits, 8);
            assert_eq!(
                report
                    .tree
                    .find_by_path(&format!("{path}.slice_qp_y"))
                    .unwrap()
                    .value,
                SyntaxValue::Int(24)
            );
            assert_eq!(
                poc.span,
                standalone
                    .find_by_path("slice_pic_order_cnt_lsb")
                    .unwrap()
                    .span
                    .shifted_bytes(start as u32)
            );
        }
    }

    // Override the parsed test context without constructing a new bitstream.
    fn override_first<T: Clone, const N: usize>(table: &mut SetTable<T, N>, parsed: T) {
        Arc::make_mut(table.as_mut().unwrap())[0]
            .as_mut()
            .unwrap()
            .parsed = Arc::new(parsed);
    }

    #[test]
    fn typed_slice_and_inspection_keep_both_list_edits_and_unused_references() {
        let mut sets = HevcParameterSets::from_hvcc(&config());
        let mut sps = sets.sequences().next().unwrap().clone();
        sps.max_dec_pic_buffering = 5;
        override_first(&mut sets.sps, sps);
        override_first(
            &mut sets.pps,
            SlicePps {
                lists_modification_present_flag: true,
                ..Default::default()
            },
        );
        let sample = |l1| {
            let mut w = MsbBitWriter::new();
            w.write_bits(3, 0b111).unwrap(); // first segment, PPS 0, B
            w.write_bits(8, 9).unwrap();
            w.write_bit(false); // inline RPS
            w.write_ue(3).unwrap();
            w.write_ue(1).unwrap();
            for (step, used) in [(1, true), (1, false), (2, true), (1, true)] {
                w.write_ue(step - 1).unwrap();
                w.write_bit(used);
            }
            w.write_bit(true); // active count override
            w.write_ue(2).unwrap();
            w.write_ue(0).unwrap();
            w.write_bit(true);
            w.write_bits(6, 0b10_00_10).unwrap();
            w.write_bit(true);
            w.write_bits(2, l1).unwrap();
            w.write_bit(false); // mvd_l1_zero_flag
            w.write_ue(0).unwrap();
            w.write_se(0).unwrap();
            w.write_rbsp_trailing_bits();
            HevcNalUnit::new(
                HevcNaluHeader::new(HevcNaluType::TrailR),
                w.into_ebsp_bytes(),
            )
            .encode_to_bytes()
            .unwrap()
        };
        let nal = sample(1);
        let slice = sets.parse_slice(&nal).unwrap().independent.unwrap();
        assert_eq!(slice.active_refs, [3, 1]);
        assert_eq!(slice.modifications, [vec![2, 0, 2], vec![1]]);
        assert!(
            slice
                .rps
                .short_term
                .iter()
                .map(|p| (p.delta_poc, p.used))
                .eq([(-1, true), (-2, false), (-4, true), (1, true)])
        );
        let tree = HevcNalUnit::inspect_bytes_with(nal, &sets).tree;
        assert_eq!(
            tree.find_by_path("num_pic_total_curr").unwrap().value,
            SyntaxValue::UInt(3)
        );
        for (list, indices) in slice.modifications.iter().enumerate() {
            for (i, &idx) in indices.iter().enumerate() {
                let path = format!("ref_pic_lists_modification.list{list}[{i}].list_entry_l{list}");
                assert_eq!(
                    tree.find_by_path(&path).unwrap().value,
                    SyntaxValue::UInt(idx.into())
                );
            }
        }
        let invalid = sample(3);
        assert!(sets.parse_slice(&invalid).is_err());
        let tree = HevcNalUnit::inspect_bytes_with(invalid, &sets).tree;
        assert_eq!(
            tree.find_by_path("list_entry_l1").unwrap().status,
            NodeStatus::Invalid
        );
    }

    fn separate_colour_planes(scc: bool) -> HevcParameterSets {
        let mut b = MsbBitWriter::new();
        b.write_bits(4, 0).unwrap();
        b.write_bits(3, 1).unwrap();
        b.write_bit(true);
        HevcProfileTierLevel {
            general_profile_idc: HevcProfileIdc::try_from_u8(0).unwrap(),
            general_profile_compatibility_flags: 1 << (31 - 9),
            ..Default::default()
        }
        .write_rbsp(&mut b, HevcSubLayerCountMinus1::try_new(1).unwrap())
        .unwrap();
        b.write_ue(3).unwrap(); // SPS 3
        b.write_ue(3).unwrap(); // 4:4:4
        b.write_bit(true); // separate colour planes
        b.write_ue(80).unwrap();
        b.write_ue(55).unwrap();
        b.write_bit(true);
        for value in [0, 16, 0, 0, 0, 0, 0] {
            // crop width to 64, bit depths, 4-bit POC
            b.write_ue(value).unwrap();
        }
        b.write_bit(true); // both sub-layer ordering records present
        for value in [1, 0, 0, 3, 0, 0, 0, 2] {
            // 32x32 CTBs, 3 columns x 2 rows
            b.write_ue(value).unwrap();
        }
        for _ in 0..4 {
            b.write_ue(0).unwrap();
        }
        b.write_bits(4, 0).unwrap(); // scaling, AMP, SAO and PCM
        b.write_ue(0).unwrap(); // no short-term sets in SPS
        b.write_bits(4, 0).unwrap(); // no long-term refs, MVP, smoothing or VUI
        b.write_bit(scc);
        if scc {
            b.write_bits(8, 0x10).unwrap(); // sps_scc_extension_flag
            b.write_bits(5, 0).unwrap(); // all SCC tools disabled
        }
        b.write_rbsp_trailing_bits();
        let sps = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::SpsNut),
            b.into_ebsp_bytes(),
        );
        let pps = HevcPps {
            pps_id: HevcPpsId::try_new(2).unwrap(),
            sps_id: HevcSpsId::try_new(3).unwrap(),
            dependent_slice_segments_enabled_flag: true,
            output_flag_present_flag: true,
            num_extra_slice_header_bits: HevcExtraSliceHeaderBits::try_new(2).unwrap(),
        };
        let mut cfg = config();
        cfg.arrays[1].nalus.push(sps.encode_to_bytes().unwrap());
        cfg.arrays[2]
            .nalus
            .push(pps.to_nalu().encode_to_bytes().unwrap());
        HevcParameterSets::from_hvcc(&cfg)
    }

    #[test]
    fn scc_extension_is_detected_even_with_unspecified_profile() {
        let nal = &[2, 2, 0x35, 0x56, 0xa2, 0xee];
        assert!(separate_colour_planes(false).parse_slice(nal).is_ok());
        let err = separate_colour_planes(true).parse_slice(nal).unwrap_err();
        assert!(err.to_string().contains("screen content"));
    }

    #[test]
    fn non_first_slice_uses_uncropped_ctb_geometry_and_the_referenced_sps() {
        let sets = separate_colour_planes(false);
        let inspect = |data: &[u8]| HevcNalUnit::inspect_slice_with(data, &sets).tree;
        let segment = sets.parse_slice(&[2, 2, 0x35, 0x56, 0xa2, 0xee]).unwrap();
        assert_eq!(
            (segment.temporal_id, segment.pps_id, segment.address),
            (1, 2, 5)
        );
        assert_eq!(segment.sps.max_dec_pic_buffering, 4);
        assert_eq!(segment.independent.unwrap().poc_lsb, 10);
        assert!(sets.parse_slice(&[2, 3, 0x35, 0x56, 0xa2, 0xee]).is_err());
        let tree = inspect(&[2, 1, 0x35, 0x56, 0xa2, 0xee]);
        assert!(tree.diagnostics.is_empty());
        let addr = tree.find_by_path("slice_segment_address").unwrap();
        assert_eq!(addr.value, SyntaxValue::UInt(5));
        assert_eq!(addr.span.start, BitPos::new(2, 5));
        assert_eq!(
            tree.find_by_path("pic_output_flag").unwrap().value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(
            tree.find_by_path("colour_plane_id").unwrap().value,
            SyntaxValue::UInt(2)
        );
        let poc = tree.find_by_path("slice_pic_order_cnt_lsb").unwrap();
        assert_eq!(poc.value, SyntaxValue::UInt(10));
        assert_eq!(poc.span.end, BitPos::new(4, 4));
        let dependent = inspect(&[2, 1, 0x3d, 0x80]);
        let segment = sets.parse_slice(&[2, 1, 0x3d, 0x80]).unwrap();
        assert_eq!((segment.pps_id, segment.address), (2, 5));
        assert!(segment.independent.is_none());
        assert!(dependent.diagnostics.is_empty());
        assert!(dependent.find_by_path("slice_type").is_none());
        assert!(dependent.find_by_path("slice_qp_y").is_none());
        assert_eq!(
            dependent
                .find_by_path("byte_alignment")
                .unwrap()
                .span
                .byte_range(),
            3..4
        );
        for (raw, name, status) in [
            (
                &[2, 1, 0x3e][..],
                "slice_segment_address",
                NodeStatus::Invalid,
            ),
            (
                &[2, 1, 0x35, 0x56],
                "slice_pic_order_cnt_lsb",
                NodeStatus::Truncated,
            ),
            (&[2, 1, 0x35, 0x08], "slice_type", NodeStatus::Invalid),
        ] {
            assert!(sets.parse_slice(raw).is_err());
            let bad = inspect(raw);
            let field = bad.find_by_path(name).unwrap();
            assert_eq!(field.status, status);
            assert_eq!(bad.diagnostics[0].node_id, field.id);
            assert_eq!(
                bad.find_by_path("ebsp_payload").unwrap().span.byte_range(),
                2..raw.len()
            );
        }
    }

    // Real x265 headers plus two CABAC bytes. Expected values and RBSP
    // bit coordinates were independently checked with FFmpeg trace_headers.
    #[test]
    fn weighted_b_slice_keeps_both_lists_and_stops_before_cabac() {
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::from_static(&[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x3c, 0xa0, 0x08, 0x08, 0x0c, 0x16, 0x59, 0x59, 0x64, 0x93, 0x2b,
            0xc0, 0x5a, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x30, 0x10
        ])));
        assert!(sets.observe_bytes(Bytes::from_static(&[
            0x44, 0x01, 0xc1, 0x72, 0xb6, 0x22, 0x40
        ])));
        let raw = Bytes::from_static(&[
            0x02, 0x01, 0xe0, 0x82, 0x25, 0xf5, 0xf7, 0x0d, 0x90, 0x1f, 0x07, 0xc1, 0xf4, 0x1f,
            0x70, 0xb8, 0xc0, 0xbc, 0x2f, 0x61, 0x0c, 0xfb, 0x45,
        ]);
        let report = HevcNalUnit::inspect_bytes_with(raw.clone(), &sets);
        assert!(
            report.tree.diagnostics.is_empty(),
            "{:?}",
            report.tree.diagnostics
        );
        let field = |path| report.tree.find_by_path(path).unwrap();
        let (segment, start) = sets.slice_and_data(&raw).unwrap();
        assert_eq!(start, 21);
        let slice = segment.independent.unwrap();
        let coding = segment.coding.unwrap();
        assert_eq!(coding.qp, 34);
        assert!(coding.sao[1]);
        let weights = coding.weights.unwrap();
        for (list, delta) in weights.iter().zip([31, -11]) {
            assert!(
                list.iter()
                    .any(|entry| entry[0].weight == (1 << entry[0].log2_denom) + delta)
            );
        }
        assert_eq!(slice.slice_type, SliceType::B);
        assert_eq!(slice.rps.num_pic_total_curr(), 4);
        assert_eq!(
            field("slice_pic_order_cnt_lsb").value,
            SyntaxValue::UInt(slice.poc_lsb.into())
        );
        assert!(sets.parse_slice(&raw[..20]).is_err());
        assert!(sets.parse_slice(&raw[..21]).is_ok());
        assert_eq!(field("num_pic_total_curr").value, SyntaxValue::UInt(4));
        assert_eq!(
            field("slice_temporal_mvp_enabled_flag").value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(
            field("slice_sao_chroma_flag").value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(field("delta_luma_weight_l0").value, SyntaxValue::Int(31));
        assert_eq!(field("delta_luma_weight_l1").value, SyntaxValue::Int(-11));
        assert_eq!(field("slice_qp_delta").span.start, BitPos::new(19, 3));
        assert_eq!(field("slice_qp_y").value, SyntaxValue::Int(34));
        assert_eq!(
            field("slice_segment_header").span.end,
            BitPos::from_byte(21)
        );
        assert_eq!(field("ebsp_payload").span.byte_range(), 2..raw.len());

        // Never infer the QP when a weight table ended early.
        let short = HevcNalUnit::inspect_bytes_with(raw.slice(..15), &sets).tree;
        assert!(short.find_by_path("slice_qp_y").is_none());
        assert_eq!(
            short.find_by_path("delta_luma_weight_l1").unwrap().status,
            NodeStatus::Truncated
        );
    }

    #[test]
    fn wavefront_offsets_are_bounded_and_alignment_errors_are_local() {
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::from_static(&[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x3c, 0xa0, 0x0c, 0x08, 0x04, 0x05, 0x96, 0x56, 0x54, 0xa4, 0xc2,
            0xf0, 0x16, 0x80, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0c, 0x84
        ])));
        assert!(sets.observe_bytes(Bytes::from_static(&[0x44, 0x01, 0xc0, 0x73, 0xc1, 0x09])));
        let raw = Bytes::from_static(&[
            0x28, 0x01, 0xac, 0x71, 0x05, 0xce, 0x25, 0xcc, 0x9d, 0xe0, 0xa0, 0xf5,
        ]);
        let inspect = |data| HevcNalUnit::inspect_bytes_with(data, &sets).tree;
        let tree = inspect(raw.clone());
        assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
        let (segment, start) = sets.slice_and_data(&raw).unwrap();
        assert_eq!(start, 10);
        assert_eq!(segment.entry_sizes, [1251, 743, 632]);
        for (i, expected) in [1250, 742, 631].into_iter().enumerate() {
            let offset = tree
                .find_by_path(&format!("entry_point[{i}].entry_point_offset_minus1"))
                .unwrap();
            assert_eq!(offset.span.effective_bits, 11);
            assert_eq!(offset.value, SyntaxValue::UInt(expected));
        }
        assert_eq!(
            tree.find_by_path("byte_alignment").unwrap().span.end,
            BitPos::from_byte(10)
        );
        let short = inspect(raw.slice(..9));
        assert_eq!(
            short
                .find_by_path("entry_point[2].entry_point_offset_minus1")
                .unwrap()
                .status,
            NodeStatus::Truncated
        );
        assert!(short.find_by_path("byte_alignment").is_none());
        for (mask, name) in [
            (0x20, "alignment_bit_equal_to_one"),
            (0x10, "alignment_bit_equal_to_zero"),
        ] {
            let mut bad = raw.to_vec();
            bad[9] ^= mask;
            let broken = inspect(bad.into());
            let invalid = broken.find_by_path(name).unwrap();
            assert_eq!(invalid.status, NodeStatus::Invalid);
            assert_eq!(broken.diagnostics[0].node_id, invalid.id);
            assert_eq!(
                broken.find_by_path("slice_qp_y").unwrap().value,
                SyntaxValue::Int(33)
            );
        }
    }

    #[test]
    fn overridden_filter_and_tile_extension_bits_preserve_wire_offsets() {
        let mut sets = HevcParameterSets::from_hvcc(&config());
        let pps = SlicePps {
            init_qp_minus26: -2,
            pps_slice_chroma_qp_offsets_present_flag: true,
            chroma_qp_offset_list_enabled_flag: true,
            deblocking_filter_override_enabled_flag: true,
            pps_deblocking_filter_disabled_flag: true,
            pps_loop_filter_across_slices_enabled_flag: true,
            tiles_enabled_flag: true,
            num_tile_columns_minus1: 1,
            slice_segment_header_extension_present_flag: true,
            ..Default::default()
        };
        override_first(&mut sets.pps, pps);
        let mut w = MsbBitWriter::new();
        w.write_bits(6, 0b101011).unwrap(); // first IDR, PPS 0, I
        for v in [-4, 2, -1] {
            w.write_se(v).unwrap();
        }
        w.write_bits(3, 0b110).unwrap(); // CU offsets, override, enable deblocking
        w.write_se(-3).unwrap();
        w.write_se(2).unwrap();
        w.write_bit(true); // filter across slices
        w.write_ue(1).unwrap();
        w.write_ue(7).unwrap();
        w.write_bits(8, 137).unwrap();
        w.write_ue(4).unwrap();
        w.write_bits(32, 1).unwrap(); // emulation-prevention byte inside extension
        w.write_rbsp_trailing_bits();
        let raw = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::IdrNLp),
            w.into_ebsp_bytes(),
        )
        .encode_to_bytes()
        .unwrap();
        let tree = HevcNalUnit::inspect_bytes_with(raw.clone(), &sets).tree;
        assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
        let field = |path| tree.find_by_path(path).unwrap();
        assert_eq!(field("slice_qp_y").value, SyntaxValue::Int(20));
        assert_eq!(field("slice_tc_offset_div2").value, SyntaxValue::Int(2));
        assert_eq!(field("slice_beta_offset_div2").value, SyntaxValue::Int(-3));
        assert_eq!(
            field("entry_point_offset_minus1").value,
            SyntaxValue::UInt(137)
        );
        assert_eq!(
            field("extension[3].slice_segment_header_extension_data_byte").value,
            SyntaxValue::UInt(1)
        );
        assert_eq!(
            field("byte_alignment").span.end,
            BitPos::from_byte(raw.len())
        );
        assert!(!tree.ebsp_escapes.is_empty());
        let parsed = sets.parse_slice(&raw).unwrap();
        let mut unescaped = raw.to_vec();
        unescaped.remove(tree.ebsp_escapes[0] as usize);
        assert!(sets.parse_slice(&unescaped).is_err());
        let mut with_tail = raw.to_vec();
        with_tail.extend_from_slice(&[0, 0, 3, 9]);
        assert_eq!(sets.parse_slice(&with_tail).unwrap(), parsed);
    }

    #[test]
    fn typed_segment_rejects_non_base_invalid_and_non_slice_nals() {
        let sets = HevcParameterSets::from_hvcc(&config());
        for nal in [
            &[0x26][..],
            &[0x26, 1],
            &[0xa6, 1, 0xef],
            &[0x26, 0, 0xef],
            &[0x26, 9, 0xef],
            &[0x26, 2, 0xef],
            &[0x2c, 1, 0xef],
            &[0x42, 1, 0xef],
        ] {
            assert!(sets.parse_slice(nal).is_err(), "{nal:02x?}");
        }
    }

    #[test]
    fn auxiliary_nals_are_anchored_after_the_header_and_reserved_slices_stay_opaque() {
        for ty in [39, 40] {
            let tree = HevcNalUnit::inspect_slice(&[ty << 1, 1, 200, 1, 0x42, 0x80]).tree;
            let kind = tree
                .find_by_path("sei_rbsp.message[0].payload_type")
                .unwrap();
            assert_eq!(kind.span.byte_range(), 2..3);
        }
        let aud = HevcNalUnit::inspect_slice(&[0x46, 1, 0x50]).tree;
        assert_eq!(
            aud.find_by_path("aud_rbsp.pic_type").unwrap().span.start,
            BitPos::from_byte(2)
        );
        for raw in [[0x2c, 1, 0x80], [2, 9, 0x80]] {
            let tree = HevcNalUnit::inspect_slice(&raw).tree;
            assert!(tree.find_by_path("ebsp_payload").is_some());
            assert!(tree.find_by_path("slice_segment_header").is_none());
        }
    }
}
