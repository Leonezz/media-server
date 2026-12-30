//! H.266 D.8 and D.9. A prefix describes another payload. It does
//! not activate that payload or import any of its persistent state.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use super::{VvcAlphaSignal, VvcScalabilityDimensionInfo, VvcSeiMessages, repetition};
use super::{VvcPayloadSyntax, VvcSei, VvcSeiPayload};
use crate::{SeiData, SeiPayload, SeiReader, content_light};
use wire_codec::{
    BitCursor, BitRead, InspectLabel, MsbBitReader, WireCodecError, WireCodecResult, WireSchema,
};

pub(super) const PREFIX_INDICATION: u32 = 201;

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h266.manifest_sei_description", spec = media_standards::H266_V4, clause = "Table D.2")]
pub enum VvcManifestDescription {
    #[inspect(value = 0)]
    NotExpected,
    #[inspect(value = 1)]
    Necessary,
    #[inspect(value = 2)]
    Unnecessary,
    #[inspect(value = 3)]
    Undetermined,
    #[inspect(range = 4..=255, status = reserved)]
    Reserved(u8),
}

impl From<u8> for VvcManifestDescription {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::NotExpected,
            1 => Self::Necessary,
            2 => Self::Unnecessary,
            3 => Self::Undetermined,
            other => Self::Reserved(other),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "manifest_entry", spec = media_standards::H266_V4, syntax = "Annex D.8.1", semantics = "Annex D.8.2")]
pub struct VvcManifestEntry {
    /// Payload type described by this entry.
    #[wire(domain = Contextual)]
    pub manifest_sei_payload_type: u16,
    /// Expected presence and necessity, including the reserved code.
    #[wire(values = VvcManifestDescription)]
    pub manifest_sei_description: VvcManifestDescription,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sei_manifest", spec = media_standards::H266_V4, syntax = "Annex D.8.1", semantics = "Annex D.8.2")]
#[wire_transient(
    manifest_num_sei_msg_types,
    domain = Numeric,
    doc = "Number of distinct SEI payload types described."
)]
pub struct VvcSeiManifest {
    /// Entries in bitstream order, including entries ignored under D.8.2.
    #[wire(domain = Structure, rename = "entry")]
    pub entries: Arc<[VvcManifestEntry]>,
}

impl VvcSeiManifest {
    /// Index the unique payload types for NAL and CVS declaration checks.
    pub fn descriptions(&self) -> BTreeMap<u16, VvcManifestDescription> {
        self.entries
            .iter()
            .map(|e| (e.manifest_sei_payload_type, e.manifest_sei_description))
            .collect()
    }

    pub(super) fn detail_bytes(&self) -> usize {
        size_of_val(self.entries.as_ref()) + 2 * size_of::<usize>()
    }
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let n = b.u16_bits(f.manifest_num_sei_msg_types, 16)?;
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        for i in 0..n {
            entries.push(
                b.scope_indexed(f.entries, u32::from(i), |b| -> WireCodecResult<_> {
                    let e = VvcManifestEntry::F;
                    let kind = b.try_map_bits(e.manifest_sei_payload_type, 16, |v| {
                        let kind = v as u16;
                        seen.insert(kind)
                            .then_some(kind)
                            .ok_or(WireCodecError::InvalidData(
                                "duplicate manifest SEI payload type",
                            ))
                    })?;
                    let description = b.try_map_bits(e.manifest_sei_description, 8, |v| {
                        Ok::<_, WireCodecError>(VvcManifestDescription::from(v as u8))
                    })?;
                    Ok(VvcManifestEntry {
                        manifest_sei_payload_type: kind,
                        manifest_sei_description: description,
                    })
                })?,
            );
        }
        Ok(Self {
            entries: entries.into(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sei_prefix", spec = media_standards::H266_V4, syntax = "Annex D.9.1", semantics = "Annex D.9.2")]
#[wire_scope(alignment, doc = "One alignment bit after this prefix.")]
#[wire_transient(byte_alignment_bit_equal_to_one, domain = Reserved, doc = "One padding bit set to one.")]
pub struct VvcSeiPrefix {
    /// Exact length minus one. The final octet can hold fewer than eight bits.
    #[wire(domain = Numeric, unit = "bits")]
    pub num_bits_in_prefix_indication_minus1: u16,
    /// Packed MSB first, with unused low bits zeroed. Excludes alignment bits.
    #[wire(domain = Bytes)]
    pub sei_prefix_data_bit: Box<[u8]>,
}

impl VvcSeiPrefix {
    pub fn bit_len(&self) -> u32 {
        u32::from(self.num_bits_in_prefix_indication_minus1) + 1
    }

    fn decode<C: BitCursor, T>(
        b: &mut C,
        read: impl FnOnce(&mut C, u16) -> WireCodecResult<T>,
    ) -> WireCodecResult<T> {
        let f = Self::F;
        let len = b.u16_bits(f.num_bits_in_prefix_indication_minus1, 16)?;
        let data = read(b, len)?;
        let mut index = 0;
        while !b.is_byte_aligned() {
            b.scope_indexed(f.alignment, index, |b| {
                b.try_map_bit(f.byte_alignment_bit_equal_to_one, |v| {
                    v.then_some(())
                        .ok_or(WireCodecError::InvalidData("zero SEI prefix alignment bit"))
                })
            })?;
            index += 1;
        }
        Ok(data)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sei_prefix_indication", spec = media_standards::H266_V4, syntax = "Annex D.9.1", semantics = "Annex D.9.2")]
#[wire_transient(
    num_sei_prefix_indications_minus1,
    domain = Numeric,
    doc = "Number of indicated prefixes minus one."
)]
pub struct VvcSeiPrefixIndication {
    /// Payload type whose initial syntax elements are given here.
    #[wire(domain = Contextual)]
    pub prefix_sei_payload_type: u16,
    /// One to 256 independently aligned bit strings.
    #[wire(domain = Structure, rename = "indication")]
    pub indications: Box<[VvcSeiPrefix]>,
}

impl VvcSeiPrefixIndication {
    fn read<C: BitCursor, T>(
        b: &mut C,
        mut data: impl FnMut(&mut C, u16, u16) -> WireCodecResult<T>,
    ) -> WireCodecResult<(u16, Box<[T]>)> {
        let f = Self::F;
        let target = b.u16_bits(f.prefix_sei_payload_type, 16)?;
        let last = b.u8_bits(f.num_sei_prefix_indications_minus1, 8)?;
        let mut indications = Vec::new();
        for i in 0..=last {
            indications.push(b.scope_indexed(f.indications, u32::from(i), |b| {
                VvcSeiPrefix::decode(b, |b, len| data(b, target, len))
            })?);
        }
        Ok((target, indications.into_boxed_slice()))
    }

    pub(super) fn decode(b: &mut SeiReader<'_>) -> WireCodecResult<Self> {
        let (prefix_sei_payload_type, indications) = Self::read(b, |b, target, len| {
            let bits = u32::from(len) + 1;
            let data = b.bit_field(VvcSeiPrefix::F.sei_prefix_data_bit, |source| {
                // A short optional interpretation must still stop exactly
                // at this message's boundary. Read octets up to that limit.
                let available = source.available_bits_up_to(bits as usize);
                let mut data = Vec::with_capacity(available.div_ceil(8));
                for _ in 0..available / 8 {
                    data.push(source.read_u8(8)?);
                }
                if available < bits as usize {
                    return Err(WireCodecError::eof_bits(bits as usize, available));
                }
                let rest = bits % 8;
                if rest != 0 {
                    data.push(source.read_u8(rest)? << (8 - rest));
                }
                validate_prefix(target, &data, bits)?;
                Ok(data.into_boxed_slice())
            })?;
            Ok(VvcSeiPrefix {
                num_bits_in_prefix_indication_minus1: len,
                sei_prefix_data_bit: data,
            })
        })?;
        Ok(Self {
            prefix_sei_payload_type,
            indications,
        })
    }

    pub(super) fn detail_bytes(&self) -> usize {
        size_of_val(self.indications.as_ref())
            + self
                .indications
                .iter()
                .map(|p| p.sei_prefix_data_bit.len())
                .sum::<usize>()
    }
}

// A prefix may end immediately before the next syntax element, including a
// variable-length one. Read each primitive transactionally so a partial
// Exp-Golomb code cannot masquerade as an empty next field. The packed
// octets have already been unescaped by the original RBSP cursor.
struct PrefixReader<'a> {
    source: MsbBitReader<'a>,
    end: usize,
    neural_id: Option<u32>,
}

impl PrefixReader<'_> {
    fn element<T>(
        &mut self,
        read: impl FnOnce(&mut MsbBitReader<'_>) -> WireCodecResult<T>,
    ) -> WireCodecResult<T> {
        let mut next = self.source.clone();
        let value = read(&mut next)?;
        if next.position_bits() > self.end {
            return Err(WireCodecError::eof_bits(
                next.position_bits() - self.source.position_bits(),
                self.end - self.source.position_bits(),
            ));
        }
        self.source = next;
        Ok(value)
    }
}

impl BitRead for PrefixReader<'_> {
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        self.element(|s| s.read_bit())
    }

    fn read_bits(&mut self, count: u32) -> WireCodecResult<u64> {
        self.element(|s| s.read_bits(count))
    }

    fn read_ue(&mut self) -> WireCodecResult<u64> {
        self.element(|s| s.read_ue())
    }

    fn has_bits(&self, count: usize) -> bool {
        count <= self.end - self.source.position_bits()
    }

    fn is_byte_aligned(&self) -> bool {
        self.source.is_byte_aligned()
    }

    fn byte_align(&mut self) {
        let _ = self.element(|s| {
            s.byte_align();
            Ok(())
        });
    }
}

impl BitCursor for PrefixReader<'_> {}

impl super::neural::NeuralCursor for PrefixReader<'_> {
    fn neural_id(&mut self, id: u32) {
        self.neural_id = Some(id);
    }
    fn position(&self) -> u32 {
        self.source.position_bits() as u32
    }
    fn bitstream(&mut self, _: wire_codec::FieldSpec, _: Option<u32>) -> WireCodecResult<u32> {
        let bytes = (self.end - self.source.position_bits()) / 8;
        consume(self, bytes * 8)?;
        Ok(bytes as u32)
    }
    fn reserved(
        &mut self,
        _: wire_codec::ScopeSpec,
        _: wire_codec::FieldSpec,
        n: u32,
    ) -> WireCodecResult<()> {
        // The reserved u(v) is one syntax element even when longer than u64.
        self.element(|b| b.skip_bits(n))
    }
}

// Each inline IFM byte is a complete b(8) syntax element.
impl super::image_format::ImageCursor for PrefixReader<'_> {}

impl super::signed_content::SignedCursor for PrefixReader<'_> {
    fn content_uuid(&mut self, _: wire_codec::FieldSpec) -> WireCodecResult<u128> {
        self.element(|b| super::signed_content::uuid(b))
    }
    fn signature(&mut self, _: wire_codec::FieldSpec, len: u32) -> WireCodecResult<()> {
        self.element(|b| b.skip_bits(len * 8))
    }
}

impl super::text::TextCursor for PrefixReader<'_> {
    fn sei_text<T: super::text::TextField>(
        &mut self,
        _: wire_codec::FieldSpec,
        text: T,
    ) -> WireCodecResult<T::Value> {
        self.element(|b| text.read(b))
    }
}

fn consume(b: &mut PrefixReader<'_>, mut count: usize) -> WireCodecResult<()> {
    while count > 0 {
        let step = count.min(64);
        b.read_bits(step as u32)?;
        count -= step;
    }
    Ok(())
}

// Do not recursively interpret embedded indications. Their data bits are
// individual u(1) syntax elements and may be cut after any such bit.
fn indication_prefix(b: &mut PrefixReader<'_>) -> WireCodecResult<()> {
    VvcSeiPrefixIndication::read(b, |b, _, len| {
        let n = usize::from(len) + 1;
        let available = b.available_bits_up_to(n);
        consume(b, available)?;
        if available < n {
            return Err(WireCodecError::eof_bits(n, available));
        }
        Ok(())
    })
    .map(drop)
}

fn nesting_prefix(b: &mut PrefixReader<'_>, data: &[u8]) -> WireCodecResult<()> {
    let count = super::VvcScalableNesting::prefix_count(b)?;
    for _ in 0..count {
        let kind = crate::read_extended_value(b)?;
        if kind == super::nesting::SCALABLE_NESTING {
            return Err(WireCodecError::InvalidData("recursive scalable nesting"));
        }
        let size = crate::read_extended_value(b)? as usize;
        let start = b.source.position_bits();
        let left = b.end - start;
        if size > left / 8 {
            if left > 0
                && let Ok(target) = u16::try_from(kind)
            {
                validate_prefix(target, &data[start / 8..], left as u32)?;
            }
            return consume(b, left);
        }
        consume(b, size * 8)?;
    }
    Ok(())
}

pub(super) fn validate_prefix(target: u16, data: &[u8], bits: u32) -> WireCodecResult<Option<u32>> {
    let mut b = PrefixReader {
        source: MsbBitReader::new(data),
        end: bits as usize,
        neural_id: None,
    };
    let kind = u32::from(target);
    let placement = if matches!(
        kind,
        super::nesting::DECODED_PICTURE_HASH
            | super::VvcSignedContentVerification::PAYLOAD_TYPE
            | super::VvcGenerativeFaceVideo::PAYLOAD_TYPE
            | super::VvcGenerativeEnhancementFaceVideo::PAYLOAD_TYPE
    ) {
        VvcSei::Suffix
    } else {
        VvcSei::Prefix
    };
    let invalid = WireCodecError::InvalidData("SEI prefix does not end on a syntax element");
    let result = match placement.syntax(kind) {
        // The indication describes payload syntax without a carrier TemporalId.
        VvcPayloadSyntax::SourcePictureTimingInfo => {
            super::VvcSourcePictureTiming::decode(&mut b, None).map(drop)
        }
        VvcPayloadSyntax::EncoderOptimizationInfo => {
            super::VvcEncoderOptimizationInfo::decode(&mut b).map(drop)
        }
        VvcPayloadSyntax::FilmGrainCharacteristics => {
            super::VvcFilmGrainCharacteristics::decode(&mut b, |b| b.has_bits(1)).map(drop)
        }
        VvcPayloadSyntax::AnnotatedRegions => super::VvcAnnotatedRegions::decode(&mut b).map(drop),
        VvcPayloadSyntax::ObjectMaskInfo => super::VvcObjectMaskInfo::decode(&mut b).map(drop),
        VvcPayloadSyntax::NeuralFilterCharacteristics => {
            super::VvcNeuralFilterCharacteristics::decode(&mut b, None, 0).map(drop)
        }
        // A prefix is not an activation. Its target can be PON-nested.
        VvcPayloadSyntax::NeuralFilterActivation { .. } => {
            super::VvcNeuralFilterActivation::decode(&mut b, true, 0, |b| b.has_bits(1)).map(drop)
        }
        VvcPayloadSyntax::GenerativeFaceVideo => {
            match super::VvcGenerativeFaceVideo::decode(&mut b, None, 0, None) {
                Ok(v) if v.needs_prediction().is_some() => return Ok(None),
                parsed => parsed.map(drop),
            }
        }
        VvcPayloadSyntax::GenerativeEnhancementFaceVideo => {
            match super::VvcGenerativeEnhancementFaceVideo::decode(&mut b, None, 0, None) {
                Ok(v) if v.needs_prediction().is_some() => return Ok(None),
                parsed => parsed.map(drop),
            }
        }
        VvcPayloadSyntax::SignedContentInitialization => {
            super::VvcSignedContentInitialization::decode(&mut b, 0).map(drop)
        }
        VvcPayloadSyntax::SignedContentSelection => {
            super::VvcSignedContentSelection::decode(&mut b).map(drop)
        }
        VvcPayloadSyntax::SignedContentVerification => {
            super::VvcSignedContentVerification::decode(&mut b).map(drop)
        }
        VvcPayloadSyntax::ImageFormatMetadata => {
            super::VvcImageFormatMetadata::decode(&mut b, 0).map(drop)
        }
        VvcPayloadSyntax::TextDescriptionInfo => {
            super::VvcTextDescriptionInfo::decode(&mut b, 0).map(drop)
        }
        VvcPayloadSyntax::PrefixIndication => indication_prefix(&mut b),
        VvcPayloadSyntax::ScalableNesting(_) => nesting_prefix(&mut b, data),
        VvcPayloadSyntax::DecodingUnitInfo => match super::VvcDecodingUnitInfo::index(&mut b) {
            Ok(_) => return Ok(None), // The remaining syntax depends on the active BP.
            Err(e) => Err(e),
        },
        VvcPayloadSyntax::Prefix(s) => match s.decode(&mut b) {
            Ok(value) if value.ignores_remainder() => return Ok(None),
            parsed => parsed.map(drop),
        },
        VvcPayloadSyntax::MasteringDisplay => super::prefix::mastering_display(&mut b).map(drop),
        VvcPayloadSyntax::ContentLight => content_light(&mut b).map(drop),
        VvcPayloadSyntax::BufferingPeriod => super::VvcBufferingPeriod::decode(&mut b).map(drop),
        VvcPayloadSyntax::DecodedPictureHash => {
            match super::VvcDecodedPictureHash::decode(&mut b) {
                Ok(hash) if matches!(hash.hash(), super::VvcPictureHash::Reserved { .. }) => {
                    return Ok(None);
                }
                parsed => parsed.map(drop),
            }
        }
        VvcPayloadSyntax::DependentRap | VvcPayloadSyntax::ConstrainedRasl => return Err(invalid),
        VvcPayloadSyntax::Filler => {
            return (bits.is_multiple_of(8) && data.iter().all(|&v| v == 0xff))
                .then_some(None)
                .ok_or(invalid);
        }
        // D.9.2 allows a partial byte in the externally defined data
        // following the country code (and its extension) or the UUID.
        VvcPayloadSyntax::Registered => {
            return (bits == 8 || bits >= if data[0] == 0xff { 16 } else { 8 })
                .then_some(None)
                .ok_or(invalid);
        }
        VvcPayloadSyntax::Unregistered => return (bits >= 128).then_some(None).ok_or(invalid),
        // Payloads requiring an external decoding context, and syntax we
        // do not interpret, retain their exact bits without inferring fields.
        _ => return Ok(None),
    };
    match result {
        Ok(()) | Err(WireCodecError::UnexpectedEof { .. }) if b.source.position_bits() == b.end => {
            Ok(b.neural_id)
        }
        Err(e) if !matches!(e, WireCodecError::UnexpectedEof { .. }) => Err(e),
        _ => Err(invalid),
    }
}

/// H.266 D.8.2–D.9.2 and H.274 §§8.19–8.23, 8.33. A prefix
/// identifies its subject without instantiating it. Persistent declarations
/// compare full RBSP payloads, including extensions, at the logical offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcSeiDeclaration {
    Manifest(VvcSeiManifest),
    PrefixIndication(u16),
    ScalabilityDimensionInfo(VvcScalabilityDimensionInfo),
    MultiviewAcquisitionInfo {
        num_views: u8,
    },
    MultiviewViewPosition {
        num_views: u8,
    },
    /// The containing layer is implicit, also for nested DRI.
    DepthRepresentationInfo {
        additional_layers: u64,
    },
    /// The target is a primary layer. None is a cancellation in output order.
    ObjectMaskInfo {
        additional_layers: u64,
        update: Option<super::object_mask::VvcObjectMaskSummary>,
    },
    /// Both activation and cancellation require an alpha layer. The NAL
    /// layer is implicit in the scalable nesting syntax.
    AlphaChannel {
        additional_layers: u64,
        update: VvcAlphaSignal,
    },
}

impl VvcSeiDeclaration {
    /// Target layers of ACI, DRI or OMI, including the containing NAL layer.
    pub fn auxiliary_layers(&self, nal_layer_id: u8) -> Option<u64> {
        match *self {
            Self::AlphaChannel {
                additional_layers, ..
            }
            | Self::ObjectMaskInfo {
                additional_layers, ..
            }
            | Self::DepthRepresentationInfo { additional_layers } => {
                Some(repetition::layer_mask(nal_layer_id, additional_layers))
            }
            _ => None,
        }
    }
}

type Record = (SeiPayload, u32, VvcSeiDeclaration);

fn direct(h: SeiPayload, offset: u32, data: &SeiData<VvcSeiPayload>) -> Option<Record> {
    let value = match data {
        SeiData::Codec(VvcSeiPayload::Manifest(m)) => VvcSeiDeclaration::Manifest(m.clone()),
        SeiData::Codec(VvcSeiPayload::PrefixIndication(p)) => {
            VvcSeiDeclaration::PrefixIndication(p.prefix_sei_payload_type)
        }
        SeiData::Codec(VvcSeiPayload::ScalabilityDimensionInfo(sdi)) => {
            VvcSeiDeclaration::ScalabilityDimensionInfo(sdi.clone())
        }
        SeiData::Codec(VvcSeiPayload::MultiviewAcquisitionInfo(mai)) => {
            VvcSeiDeclaration::MultiviewAcquisitionInfo {
                num_views: mai.num_views_minus1 + 1,
            }
        }
        SeiData::Codec(VvcSeiPayload::MultiviewViewPosition(mvp)) => {
            VvcSeiDeclaration::MultiviewViewPosition {
                num_views: mvp.view_position.len() as u8,
            }
        }
        SeiData::Codec(VvcSeiPayload::DepthRepresentationInfo(_)) => {
            VvcSeiDeclaration::DepthRepresentationInfo {
                additional_layers: 0,
            }
        }
        SeiData::Codec(VvcSeiPayload::ObjectMaskInfo(value)) => VvcSeiDeclaration::ObjectMaskInfo {
            additional_layers: 0,
            update: value.as_ref().map(super::VvcObjectMaskInfo::summary),
        },
        SeiData::Codec(VvcSeiPayload::AlphaChannel(aci)) => VvcSeiDeclaration::AlphaChannel {
            additional_layers: 0,
            update: VvcAlphaSignal::from_message(*aci)?,
        },
        _ => return None,
    };
    Some((h, offset, value))
}

fn declarations(
    h: SeiPayload,
    offset: u32,
    data: &SeiData<VvcSeiPayload>,
) -> impl Iterator<Item = Record> + '_ {
    let nested = match data {
        SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => Some(sn),
        _ => None,
    };
    direct(h, offset, data)
        .into_iter()
        .chain(nested.into_iter().flat_map(|sn| {
            let inner = &sn.nested;
            let more = repetition::additional(sn);
            inner
                .messages
                .iter()
                .filter_map(|m| direct(m.header, m.rbsp_offset, &m.data))
                .chain(inner.omitted_declarations.iter().cloned())
                .map(move |(h, offset, mut item)| {
                    if let VvcSeiDeclaration::AlphaChannel {
                        additional_layers, ..
                    }
                    | VvcSeiDeclaration::ObjectMaskInfo {
                        additional_layers, ..
                    }
                    | VvcSeiDeclaration::DepthRepresentationInfo { additional_layers } =
                        &mut item
                    {
                        *additional_layers = more;
                    }
                    (h, offset, item)
                })
        }))
}

impl VvcSeiMessages {
    /// Declarations that persist for a CVS, in bitstream order, including
    /// nested records and those whose optional detail is no longer retained.
    pub fn declarations(&self) -> impl Iterator<Item = (SeiPayload, u32, VvcSeiDeclaration)> + '_ {
        self.messages
            .iter()
            .flat_map(|m| declarations(m.header, m.rbsp_offset, &m.data))
            .chain(self.omitted_declarations.iter().cloned())
    }

    pub(super) fn keep_declarations(
        &mut self,
        h: SeiPayload,
        offset: u32,
        data: &SeiData<VvcSeiPayload>,
    ) {
        for record in declarations(h, offset, data) {
            if let VvcSeiDeclaration::DepthRepresentationInfo { additional_layers } = record.2 {
                self.omitted_depth
                    .get_or_insert_with(Default::default)
                    .keep(record.0, record.1, additional_layers, data);
            }
            self.omitted_declarations.push(record);
        }
    }

    pub(super) fn declaration_bytes(&self) -> usize {
        super::buffer_bytes(&self.omitted_declarations)
            + self
                .omitted_declarations
                .iter()
                .map(|(_, _, item)| match item {
                    VvcSeiDeclaration::Manifest(m) => m.detail_bytes(),
                    VvcSeiDeclaration::ScalabilityDimensionInfo(sdi) => sdi.retained_heap_bytes(),
                    VvcSeiDeclaration::ObjectMaskInfo {
                        update: Some(u), ..
                    } => u.detail_bytes(),
                    _ => 0,
                })
                .sum::<usize>()
    }
}

// The manifest must be first. Index it once so checking many prefix
// indications does not scan the same list for each target. This temporary
// state is discarded even when the caller retains the inspection detail.
#[derive(Default)]
pub(super) struct Composition {
    descriptions: Option<BTreeMap<u16, VvcManifestDescription>>,
    targets: BTreeSet<u16>,
}

impl Composition {
    pub(super) fn accepts(&mut self, data: &SeiData<VvcSeiPayload>) -> bool {
        match data {
            SeiData::Codec(VvcSeiPayload::Manifest(m)) => {
                if self.descriptions.is_some() || !self.targets.is_empty() {
                    return false;
                }
                self.descriptions = Some(m.descriptions());
                true
            }
            SeiData::Codec(VvcSeiPayload::PrefixIndication(p)) => {
                let target = p.prefix_sei_payload_type;
                self.targets.insert(target)
                    && self.descriptions.as_ref().is_none_or(|d| {
                        !matches!(
                            d.get(&target),
                            None | Some(VvcManifestDescription::NotExpected)
                        )
                    })
            }
            _ => true,
        }
    }
}
