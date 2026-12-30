//! Length-delimited AV2 elementary streams. Annex B counts both the header
//! and payload in num_bytes_in_obu. The LEB128 field itself is excluded.

use std::fmt;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, BitRead, ByteCursor, ByteReader, ByteWriter, ScopeSpec, StructSchema,
    WireCodecError, WireDecode, WireEncode, WireFrame, WireInspect, WireInspectWith, WireSchema,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    atlas::Av2AtlasSegment,
    content::Av2ContentInterpretation,
    errors::{Av2CodecError, Av2CodecResult},
    film_grain::Av2FilmGrainObu,
    frame::{Av2FrameHeaderPrefix, Av2MultiFrameHeader, Av2ObuContexts},
    lcr::Av2LayerConfigurationRecord,
    metadata::{Av2Metadata, MetadataBudget},
    msdo::Av2Msdo,
    ops::Av2BufferRemovalTiming,
    ops::Av2OperatingPointSet,
    quantizer::Av2QuantizerMatrixObu,
    seq::{Av2SequenceHeader, Av2SequenceHeaderPrefix},
};
pub use crate::{
    header::{Av2ObuHeader, GLOBAL_XLAYER_ID},
    kind::{Av2ObuType, ReservedObuType},
};

/// AV2 §4.11.6 allows non-minimal representations up to eight bytes long.
pub(crate) const MAX_LEB128_BYTES: usize = 8;
const FRAME_PROBE_BYTES: usize = 32;
const BYTE_ALIGNED_STOP: u8 = 0x80;

/// Preserve non-minimal LEB128 forms without holding a second decoded size.
#[derive(Clone, PartialEq, Eq)]
struct LengthEncoding {
    bytes: [u8; MAX_LEB128_BYTES],
    width: u8,
}

impl LengthEncoding {
    // A completed zero has a known boundary even though it cannot contain an OBU header.
    fn read_size<C: ByteCursor>(c: &mut C) -> Av2CodecResult<usize> {
        let size =
            c.try_map_uleb128_bounded(Av2Obu::F.num_bytes_in_obu, MAX_LEB128_BYTES, |v| {
                u32::try_from(v).map_err(|_| Av2CodecError::InvalidObuSize(v))
            })?;
        Ok(size as usize)
    }

    fn parse<C: ByteCursor>(c: &mut C) -> Av2CodecResult<(Self, usize)> {
        let mut bytes = [0; MAX_LEB128_BYTES];
        c.peek_up_to(&mut bytes);
        let before = c.remaining();
        let len = Self::read_size(c)?;
        let width = before - c.remaining();
        if len == 0 || len.checked_add(width).is_none() {
            return Err(c.field_error(
                Av2Obu::F.num_bytes_in_obu,
                Av2CodecError::InvalidObuSize(len as u64),
            ));
        }
        bytes[width..].fill(0);
        Ok((
            Self {
                bytes,
                width: width as u8,
            },
            len,
        ))
    }

    fn canonical(size: usize) -> Av2CodecResult<Self> {
        let size = u32::try_from(size).map_err(|_| Av2CodecError::InvalidObuSize(size as u64))?;
        let mut encoded = BytesMut::with_capacity(MAX_LEB128_BYTES);
        ByteWriter::new(&mut encoded).write_uleb128(size.into());
        let mut bytes = [0; MAX_LEB128_BYTES];
        bytes[..encoded.len()].copy_from_slice(&encoded);
        Ok(Self {
            bytes,
            width: encoded.len() as u8,
        })
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.width)]
    }
}

/// One immutable Annex B record. The original payload remains borrowed from
/// contiguous Bytes input and includes any trailing bits or padding.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_obu", spec = media_standards::AV2, syntax = "Annex B.2", semantics = "Annex B.3")]
#[wire_transient(
    num_bytes_in_obu,
    domain = Numeric,
    doc = "Length of the complete open bitstream unit, including its one- or two-byte header."
)]
#[wire_scope(
    open_bitstream_unit,
    syntax = "5.2.1",
    doc = "Exactly the number of bytes declared by num_bytes_in_obu."
)]
#[wire_scope(
    frame_fragment,
    doc = "Uninterpreted frame payload bits sharing a byte with the parsed header prefix."
)]
#[wire_opaque(
    payload_remainder,
    syntax = "5.2.1",
    doc = "Uninterpreted payload or suffix whose decoding depends on the OBU-specific grammar or frame context."
)]
#[wire_transient(
    obu_extension_flag,
    domain = Fixed,
    syntax = "5.2.1",
    doc = "Must be zero for extensible AV2 version 1.0.0 payloads."
)]
#[wire_transient(
    trailing_one_bit,
    domain = Fixed,
    syntax = "5.2.3",
    doc = "A one bit terminates the OBU payload before any zero padding."
)]
#[wire_transient(
    trailing_zero_bit,
    domain = Reserved,
    syntax = "5.2.3",
    doc = "Zero bits align the OBU and supply optional whole-byte padding."
)]
pub struct Av2Obu {
    #[wire(skip)]
    length: LengthEncoding,
    /// AV2 header and optional explicit layer extension.
    #[wire(rename = "obu_header", domain = Structure)]
    header: Av2ObuHeader,
    /// Payload syntax selected by the OBU type, including trailing bits and any unparsed suffix.
    #[wire(domain = Structure)]
    payload: Bytes,
    #[wire(skip)]
    syntax: PayloadInfo,
}

/// Only one class of payload syntax can belong to an OBU.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(variant_scopes, name = "av2_payload_syntax", spec = media_standards::AV2, syntax = "5.2.1", semantics = "6.2.1")]
enum PayloadInfo {
    /// Configuration, layer dependencies and coding tools.
    #[wire(rename = "sequence_header_obu")]
    Sequence(Box<Av2SequenceHeader>),
    /// Presentation, colour, sampling and display clock for one embedded layer.
    #[wire(rename = "content_interpretation_obu")]
    Content(Av2ContentInterpretation),
    /// Quantizer matrix updates, or an all-level reset.
    #[wire(rename = "quantizer_matrix_obu")]
    QuantizationMatrix(Av2QuantizerMatrixObu),
    /// Film grain model updates for one or more slots.
    #[wire(rename = "film_grain_obu")]
    FilmGrain(Av2FilmGrainObu),
    /// Frame boundary and association with parameter headers.
    FrameHeaderPrefix(Av2FrameHeaderPrefix),
    /// Typed short or grouped metadata, including header and extension ranges.
    Metadata(Av2Metadata),
    /// Reusable frame-level overrides.
    #[wire(rename = "multi_frame_header_obu")]
    MultiFrame(Av2MultiFrameHeader),
    /// Profile, layer and resource limits for independent sub-bitstreams.
    #[wire(rename = "multistream_decoder_operation_obu")]
    Msdo(Av2Msdo),
    /// Buffer removal timestamps for the selected operating points.
    #[wire(rename = "buffer_removal_timing_obu")]
    BufferRemovalTiming(Av2BufferRemovalTiming),
    /// Operating points selecting layers of the coded sequence.
    #[wire(rename = "operating_point_set_obu")]
    OperatingPointSet(Av2OperatingPointSet),
    /// Canvas segments and their layer associations.
    #[wire(rename = "atlas_segment_info_obu")]
    Atlas(Av2AtlasSegment),
    /// Layer configuration and aggregate resource signalling.
    #[wire(rename = "layer_config_record_obu")]
    Lcr(Av2LayerConfigurationRecord),
    #[wire(skip)]
    Other,
}

impl fmt::Debug for Av2Obu {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2Obu")
            .field("header", &self.header)
            .field("payload_len", &self.payload.len())
            .field("syntax", &self.syntax)
            .finish()
    }
}

impl Av2Obu {
    /// Return the bounded Annex B record extent for recovery, including the length field.
    /// A zero length consumes just its own LEB128 encoding. A truncated or overflowing
    /// prefix, or a record extending beyond `buf`, gives no safe boundary.
    /// Use [`WireFrame::peek_frame_len`] for strict incremental framing.
    pub fn recovery_len(buf: &[u8]) -> Option<usize> {
        let mut reader = ByteReader::new(buf);
        let size = LengthEncoding::read_size(&mut reader).ok()?;
        (size <= reader.remaining()).then(|| buf.len() - reader.remaining() + size)
    }

    /// Construct a new record with the shortest Annex B length encoding.
    pub fn try_new(header: Av2ObuHeader, payload: Bytes) -> Av2CodecResult<Self> {
        header.validate()?;
        let length = LengthEncoding::canonical(header.encoded_len() + payload.len())?;
        let syntax = Self::parse_payload(&mut ByteReader::new(payload.clone()), header)?;
        Ok(Self {
            length,
            header,
            payload,
            syntax,
        })
    }

    pub const fn header(&self) -> Av2ObuHeader {
        self.header
    }
    pub const fn payload(&self) -> &Bytes {
        &self.payload
    }
    /// The initial configuration section without decoder tool data.
    pub fn sequence_header(&self) -> Option<&Av2SequenceHeaderPrefix> {
        self.sequence_syntax().map(|s| &s.prefix)
    }
    /// All signalled sequence parameters including tool flags and tile settings.
    pub fn sequence_syntax(&self) -> Option<&Av2SequenceHeader> {
        if let PayloadInfo::Sequence(seq) = &self.syntax {
            Some(seq)
        } else {
            None
        }
    }
    /// Frame reference identifiers, or the continuation flags of a later tile group.
    pub const fn frame_header(&self) -> Option<&Av2FrameHeaderPrefix> {
        if let PayloadInfo::FrameHeaderPrefix(prefix) = &self.syntax {
            Some(prefix)
        } else {
            None
        }
    }
    /// Signalled parameters only. Use the frame configuration for inheritance.
    pub const fn content_interpretation(&self) -> Option<&Av2ContentInterpretation> {
        if let PayloadInfo::Content(content) = &self.syntax {
            Some(content)
        } else {
            None
        }
    }
    /// Updates carried by this OBU. The coded frame resolves the selected levels.
    pub const fn quantization_matrix(&self) -> Option<&Av2QuantizerMatrixObu> {
        if let PayloadInfo::QuantizationMatrix(matrix) = &self.syntax {
            Some(matrix)
        } else {
            None
        }
    }
    /// Updates carried by this OBU. The coded frame resolves a selected model.
    pub const fn film_grain(&self) -> Option<&Av2FilmGrainObu> {
        if let PayloadInfo::FilmGrain(grain) = &self.syntax {
            Some(grain)
        } else {
            None
        }
    }
    pub const fn multi_frame_header(&self) -> Option<&Av2MultiFrameHeader> {
        if let PayloadInfo::MultiFrame(header) = &self.syntax {
            Some(header)
        } else {
            None
        }
    }
    pub const fn layer_configuration_record(&self) -> Option<&Av2LayerConfigurationRecord> {
        if let PayloadInfo::Lcr(value) = &self.syntax {
            Some(value)
        } else {
            None
        }
    }
    pub const fn atlas_segment(&self) -> Option<&Av2AtlasSegment> {
        if let PayloadInfo::Atlas(value) = &self.syntax {
            Some(value)
        } else {
            None
        }
    }
    pub const fn operating_point_set(&self) -> Option<&Av2OperatingPointSet> {
        if let PayloadInfo::OperatingPointSet(value) = &self.syntax {
            Some(value)
        } else {
            None
        }
    }
    /// §6.10.5. An operating point can signal a decoder model even
    /// when the sequence header itself carries no model parameters.
    pub fn has_ops_decoder_model(&self) -> bool {
        self.operating_point_set().is_some_and(|set| {
            set.operating_points()
                .iter()
                .any(|point| point.ops_decoder_model_info.is_some())
        })
    }
    pub const fn buffer_removal_timing(&self) -> Option<&Av2BufferRemovalTiming> {
        if let PayloadInfo::BufferRemovalTiming(value) = &self.syntax {
            Some(value)
        } else {
            None
        }
    }
    pub const fn msdo(&self) -> Option<&Av2Msdo> {
        if let PayloadInfo::Msdo(msdo) = &self.syntax {
            Some(msdo)
        } else {
            None
        }
    }
    /// Typed metadata units and their ranges in the original payload (§5.17).
    pub const fn metadata(&self) -> Option<&Av2Metadata> {
        if let PayloadInfo::Metadata(metadata) = &self.syntax {
            Some(metadata)
        } else {
            None
        }
    }

    /// Metadata ordering shared by short and grouped forms (§§5.17.2–3).
    pub const fn metadata_is_suffix(&self) -> Option<bool> {
        match self.metadata() {
            Some(metadata) => Some(metadata.metadata_is_suffix),
            None => None,
        }
    }

    /// Payload plus retained collection capacities and boxed syntax.
    /// Shared Bytes are charged once per retaining object.
    pub fn retained_heap_bytes(&self) -> usize {
        use crate::seq::Av2TileLayout;
        fn storage<T>(items: &Vec<T>) -> usize {
            items.capacity() * size_of::<T>()
        }
        self.payload.len()
            + match &self.syntax {
                PayloadInfo::Sequence(seq) => {
                    size_of::<Av2SequenceHeader>()
                        + seq.mlayer_dependency_map.as_ref().map_or(0, storage)
                        + storage(&seq.tlayer_dependency_map)
                        + seq.tlayer_dependency_map.iter().map(storage).sum::<usize>()
                        + storage(&seq.sequence_segment_config.segments)
                        + seq
                            .sequence_tile_config
                            .as_ref()
                            .map_or(0, |cfg| match &cfg.layout {
                                Av2TileLayout::Uniform(u) => {
                                    storage(&u.increment_tile_cols_log2)
                                        + storage(&u.increment_tile_rows_log2)
                                }
                                Av2TileLayout::Explicit(e) => {
                                    storage(&e.width_in_sbs_minus_1)
                                        + storage(&e.height_in_sbs_minus_1)
                                }
                            })
                }
                PayloadInfo::MultiFrame(mfh) => storage(&mfh.segments),
                PayloadInfo::QuantizationMatrix(matrix) => matrix.retained_heap_bytes(),
                PayloadInfo::FilmGrain(grain) => grain.retained_heap_bytes(),
                // The original payload above already covers the byte ranges.
                PayloadInfo::Metadata(metadata) => metadata.retained_heap_bytes(),
                PayloadInfo::Lcr(value) => value.retained_heap_bytes(),
                PayloadInfo::Atlas(value) => value.retained_heap_bytes(),
                PayloadInfo::OperatingPointSet(value) => value.retained_heap_bytes(),
                PayloadInfo::BufferRemovalTiming(value) => value.retained_heap_bytes(),
                PayloadInfo::Msdo(msdo) => storage(&msdo.sub_streams),
                _ => 0,
            }
    }

    /// Avoid retaining an arbitrarily large input allocation in the parameter cache.
    pub(crate) fn detached(&self) -> Self {
        let mut copy = self.clone();
        copy.payload = Bytes::copy_from_slice(&self.payload);
        copy
    }

    /// True for the first tile group and standalone SEF, TIP and bridge frame headers.
    pub fn starts_frame(&self) -> bool {
        self.frame_header()
            .is_some_and(Av2FrameHeaderPrefix::starts_frame)
    }

    /// Exact length of this input record, including the original LEB128 width.
    pub fn encoded_len(&self) -> usize {
        self.length.as_slice().len() + self.num_bytes_in_obu()
    }
    pub fn num_bytes_in_obu(&self) -> usize {
        self.header.encoded_len() + self.payload.len()
    }
    pub fn length_field_len(&self) -> usize {
        self.length.as_slice().len()
    }

    fn parse_payload<C: ByteCursor>(
        c: &mut C,
        header: Av2ObuHeader,
    ) -> Av2CodecResult<PayloadInfo> {
        let kind = header.obu_type;
        let f = Self::F;
        let syntax = PayloadInfo::F;
        match kind {
            Av2ObuType::SequenceHeader => {
                Self::complete_payload(c, syntax.sequence, kind, Av2SequenceHeader::parse)
                    .map(|header| PayloadInfo::Sequence(Box::new(header)))
            }
            Av2ObuType::ContentInterpretation => {
                Self::complete_payload(c, syntax.content, kind, Av2ContentInterpretation::parse)
                    .map(PayloadInfo::Content)
            }
            Av2ObuType::QuantizationMatrix => Self::complete_payload(
                c,
                syntax.quantization_matrix,
                kind,
                Av2QuantizerMatrixObu::parse,
            )
            .map(PayloadInfo::QuantizationMatrix),
            Av2ObuType::FilmGrain => {
                Self::complete_payload(c, syntax.film_grain, kind, Av2FilmGrainObu::parse)
                    .map(PayloadInfo::FilmGrain)
            }
            Av2ObuType::MultiFrameHeader => {
                Self::complete_payload(c, syntax.multi_frame, kind, Av2MultiFrameHeader::parse)
                    .map(PayloadInfo::MultiFrame)
            }
            Av2ObuType::Msdo => {
                Self::complete_payload(c, syntax.msdo, kind, Av2Msdo::parse).map(PayloadInfo::Msdo)
            }
            Av2ObuType::LayerConfigurationRecord => c
                .scope(syntax.lcr, |c| {
                    Av2LayerConfigurationRecord::parse(c, header)
                })
                .map(PayloadInfo::Lcr),
            Av2ObuType::AtlasSegment => {
                Self::complete_payload(c, syntax.atlas, kind, |b| Av2AtlasSegment::parse(b, header))
                    .map(PayloadInfo::Atlas)
            }
            Av2ObuType::OperatingPointSet => c
                .scope(syntax.operating_point_set, |c| {
                    Av2OperatingPointSet::parse(c, header)
                })
                .map(PayloadInfo::OperatingPointSet),
            Av2ObuType::BufferRemovalTiming => Self::complete_payload(
                c,
                syntax.buffer_removal_timing,
                kind,
                Av2BufferRemovalTiming::parse,
            )
            .map(PayloadInfo::BufferRemovalTiming),
            kind if kind.is_frame() => Self::bounded_prefix(c, syntax.frame_header_prefix, |b| {
                Av2FrameHeaderPrefix::parse(b, kind)
            })
            .map(PayloadInfo::FrameHeaderPrefix),
            Av2ObuType::MetadataShort | Av2ObuType::MetadataGroup => c
                .scope(syntax.metadata, |c| Av2Metadata::parse(c, header))
                .map(PayloadInfo::Metadata),
            Av2ObuType::TemporalDelimiter => {
                if c.has_remaining() {
                    c.msb_bits(f.payload, c.remaining(), Self::trailing_bits)?;
                }
                Ok(PayloadInfo::Other)
            }
            Av2ObuType::Padding => {
                if c.has_remaining() {
                    let payload = c.remaining_bytes(f.payload);
                    let stop = payload.iter().rev().copied().find(|&v| v != 0).unwrap_or(0);
                    if stop != BYTE_ALIGNED_STOP {
                        return Err(c.field_error(
                            f.payload,
                            Av2CodecError::invalid("obu_padding_trailing_bits", stop),
                        ));
                    }
                }
                Ok(PayloadInfo::Other)
            }
            // §5.3 allows header-only reserved OBUs. Nonempty payloads still need a stop bit.
            Av2ObuType::Reserved(_) if !c.has_remaining() => Ok(PayloadInfo::Other),
            _ => {
                Self::opaque_remainder(c, false)?;
                Ok(PayloadInfo::Other)
            }
        }
    }

    // Two bounded UVLCs, up to seven 7-bit long-term references and all
    // conditional fields through implicit_output_frame fit in this window.
    pub(crate) fn bounded_prefix<C: ByteCursor, T>(
        c: &mut C,
        scope: ScopeSpec,
        parse: impl for<'a> FnOnce(&mut C::MsbPrefix<'a>) -> Av2CodecResult<T>,
    ) -> Av2CodecResult<T> {
        let (prefix, has_one) = Self::read_prefix(c, scope, parse)?;
        if c.has_remaining() {
            Self::opaque_remainder(c, has_one)?;
        }
        Ok(prefix)
    }

    pub(crate) fn read_prefix<C: ByteCursor, T>(
        c: &mut C,
        scope: ScopeSpec,
        parse: impl for<'a> FnOnce(&mut C::MsbPrefix<'a>) -> Av2CodecResult<T>,
    ) -> Av2CodecResult<(T, bool)> {
        let f = Self::F;
        c.msb_prefix::<FRAME_PROBE_BYTES, _, _, Av2CodecError, _>(scope, |b| {
            let prefix = parse(b)?;
            // When less than a byte remains, require the payload stop bit
            // here. An exactly exhausted prefix must report EOF.
            if !b.has_bits(u8::BITS as usize) {
                let width = (1..u8::BITS)
                    .rfind(|&n| b.has_bits(n as usize))
                    .unwrap_or(1);
                let has_one = b.try_map_bits(f.payload_remainder, width, |bits| {
                    Self::require_stop_bit(bits != 0)
                })?;
                return Ok((prefix, has_one));
            }
            let mut has_one = false;
            let mut bit = 0;
            while !b.is_byte_aligned() {
                has_one |=
                    b.scope_indexed(f.frame_fragment, bit, |b| b.bit(f.payload_remainder))?;
                bit += 1;
            }
            Ok((prefix, has_one))
        })
    }

    // §6.2.1 requires a stop bit somewhere in the unparsed payload, which may
    // start in the partial byte following a frame header prefix.
    pub(crate) fn opaque_remainder<C: ByteCursor>(
        c: &mut C,
        partial_has_one: bool,
    ) -> Av2CodecResult<()> {
        let field = Self::F.payload_remainder;
        let bytes = c.bytes(field, c.remaining().max(1))?;
        Self::require_stop_bit(partial_has_one || bytes.iter().rev().any(|&v| v != 0))
            .map_err(|e| c.field_error(field, e))?;
        Ok(())
    }

    fn complete_payload<C: ByteCursor, T>(
        c: &mut C,
        scope: ScopeSpec,
        kind: Av2ObuType,
        parse: impl FnOnce(&mut C::MsbSlice) -> Av2CodecResult<T>,
    ) -> Av2CodecResult<T> {
        c.msb_bits(scope, c.remaining(), |b| {
            let result = parse(b)?;
            Self::finish_payload(b, kind)?;
            Ok(result)
        })
    }

    pub(crate) fn finish_payload<B: BitCursor>(b: &mut B, kind: Av2ObuType) -> Av2CodecResult<()> {
        if kind.is_extensible() {
            b.try_map_bit(Self::F.obu_extension_flag, |bit| {
                if bit {
                    Err(Av2CodecError::invalid("obu_extension_flag", bit))
                } else {
                    Ok(bit)
                }
            })?;
        }
        Self::trailing_bits(b)
    }

    fn require_stop_bit(present: bool) -> Av2CodecResult<bool> {
        present
            .then_some(present)
            .ok_or_else(|| Av2CodecError::invalid("trailing_one_bit", present))
    }

    pub(crate) fn trailing_bits<B: BitCursor>(b: &mut B) -> Av2CodecResult<()> {
        let f = Self::F;
        b.try_map_bit(f.trailing_one_bit, Self::require_stop_bit)?;
        while b.has_bits(1) {
            let count = if b.has_bits(64) {
                64
            } else if b.has_bits(8) {
                8
            } else {
                1
            };
            b.try_map_bits(f.trailing_zero_bit, count, |v| {
                (v == 0)
                    .then_some(v)
                    .ok_or_else(|| Av2CodecError::invalid("trailing_zero_bit", v))
            })?;
        }
        Ok(())
    }
}

impl Av2Obu {
    // A contextual frame parser replaces the short prefix parser inside the
    // same physical length boundary, so no bits appear in the tree twice.
    pub(crate) fn decode_frame_with<C: ByteCursor, T>(
        c: &mut C,
        parse: impl FnOnce(&mut C::Sub, Av2ObuHeader) -> Av2CodecResult<(Av2FrameHeaderPrefix, T)>,
    ) -> Av2CodecResult<(Self, T)> {
        Self::decode_with(c, |payload, header, _| {
            let (prefix, frame) = parse(payload, header)?;
            Ok((PayloadInfo::FrameHeaderPrefix(prefix), frame))
        })
    }

    fn decode_with<C: ByteCursor, T>(
        c: &mut C,
        parse: impl FnOnce(&mut C::Sub, Av2ObuHeader, usize) -> Av2CodecResult<(PayloadInfo, T)>,
    ) -> Av2CodecResult<(Self, T)> {
        let (length, size) = LengthEncoding::parse(c)?;
        let f = Self::F;
        let (raw, (header, (syntax, detail))) =
            c.sub_bytes_with_raw(f.open_bitstream_unit, size, |obu| {
                let header = obu.scope(f.header, Av2ObuHeader::decode_wire)?;
                let info = parse(obu, header, size + length.as_slice().len())?;
                Ok::<_, Av2CodecError>((header, info))
            })?;
        let payload = raw.slice(header.encoded_len()..);
        let obu = Self {
            length,
            header,
            payload,
            syntax,
        };
        Ok((obu, detail))
    }
}

impl WireInspect for Av2Obu {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Av2CodecResult<Self> {
        let (obu, ()) = Self::decode_with(c, |payload, header, _| {
            Ok((Self::parse_payload(payload, header)?, ()))
        })?;
        Ok(obu)
    }
}

impl WireDecode for Av2Obu {
    type Error = Av2CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Av2CodecResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for Av2Obu {
    fn peek_frame_len(buf: &[u8]) -> Av2CodecResult<Option<usize>> {
        match LengthEncoding::parse(&mut ByteReader::new(buf)) {
            Ok((encoding, size)) => Ok(Some(encoding.as_slice().len() + size)),
            Err(Av2CodecError::Wire(WireCodecError::UnexpectedEof { .. })) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl WireEncode for Av2Obu {
    type Error = Av2CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Av2CodecResult<()> {
        writer.transaction(|w| {
            w.write_slice(self.length.as_slice());
            self.header.encode(w)?;
            w.write_slice(&self.payload);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

/// Bounded materialization of consecutive Annex B records. Use Av2Obu::decode_prefix
/// for incremental processing of larger streams.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_obu_stream", spec = media_standards::AV2, syntax = "Annex B.2", semantics = "Annex B.3")]
pub struct Av2ObuStream {
    /// Length-prefixed OBUs in bitstream order.
    #[wire(rename = "obu", domain = Structure)]
    pub obus: Vec<Av2Obu>,
}

impl Av2ObuStream {
    /// Upper bound on the number of retained records per materialized input.
    pub const MAX_OBUS: u32 = 16_384;
    /// Local allocation limit for nested unit descriptors in a materialized
    /// stream or temporal unit. A single metadata group may carry up to 16,383.
    pub const MAX_METADATA_UNITS: usize = 16_384;
    /// Local aggregate limit for expanded metadata syntax, including
    /// registered provider records, layer maps and banding grids.
    pub const MAX_METADATA_HEAP_BYTES: usize = 16 * 1024 * 1024;
    /// Cumulative storage for expanded quantizer weights and syntax in a
    /// stream or TU. Plane copies and repeat markers can expand short OBUs.
    pub const MAX_QUANTIZER_HEAP_BYTES: usize = 16 * 1024 * 1024;
    /// Aggregate storage for layer and operating point declarations, atlas
    /// layouts and removal time lists, independently of their wire length.
    pub const MAX_LAYER_HEAP_BYTES: usize = 16 * 1024 * 1024;
}

/// Bound nested syntax independently of the envelope and record count.
#[derive(Debug, Clone, Default)]
pub struct Av2ObuBudget {
    metadata: MetadataBudget,
    quantizer_bytes: usize,
    layer_bytes: usize,
}

impl Av2ObuBudget {
    /// Charge a single parsed OBU before retaining it. On error the
    /// failed record contributes nothing. The enclosing format still
    /// owns its count limit, encoded byte limit and framing rules.
    pub fn charge(&mut self, obu: &Av2Obu) -> Av2CodecResult<()> {
        if matches!(
            obu.header().obu_type,
            Av2ObuType::LayerConfigurationRecord
                | Av2ObuType::AtlasSegment
                | Av2ObuType::OperatingPointSet
                | Av2ObuType::BufferRemovalTiming
        ) {
            let max = Av2ObuStream::MAX_LAYER_HEAP_BYTES;
            let bytes = obu.retained_heap_bytes() - obu.payload.len();
            if bytes > max - self.layer_bytes {
                return Err(Av2CodecError::LayerStorageLimit { max });
            }
            self.layer_bytes += bytes;
        }
        if let Some(update) = obu.quantization_matrix() {
            let max = Av2ObuStream::MAX_QUANTIZER_HEAP_BYTES;
            let bytes = update.retained_heap_bytes();
            if bytes > max - self.quantizer_bytes {
                return Err(Av2CodecError::QuantizerLimit { max });
            }
            self.quantizer_bytes += bytes;
        }
        self.metadata.charge(obu)
    }
}

impl Av2ObuStream {
    fn decode_records<C: ByteCursor>(
        c: &mut C,
        mut decode: impl FnMut(&mut C, usize, usize) -> Av2CodecResult<Av2Obu>,
    ) -> Av2CodecResult<Self> {
        let mut obus = Vec::new();
        let mut budget = Av2ObuBudget::default();
        let total = c.remaining();
        while c.has_remaining() {
            let index = obus.len() as u32;
            let offset = total - c.remaining();
            let result = c.scope_indexed(Self::F.obus, index, |record| {
                if index >= Self::MAX_OBUS {
                    return Err(Av2CodecError::ObuLimit {
                        max: Self::MAX_OBUS,
                    });
                }
                let obu = decode(record, index as usize, offset)?;
                budget.charge(&obu)?;
                Ok(obu)
            });
            obus.push(result.ctx(Av2CodecError::StreamObu, |e| {
                frame!("av2.decode_obu", index, offset).with_reason(e.diagnostic())
            })?);
        }
        Ok(Self { obus })
    }
}

impl WireInspect for Av2ObuStream {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Av2CodecResult<Self> {
        Self::decode_records(c, |record, _, _| Av2Obu::decode_wire(record))
    }
}

impl<P: Av2ObuContexts> WireInspectWith<&mut P> for Av2ObuStream {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, contexts: &mut P) -> Av2CodecResult<Self> {
        Self::decode_records(c, |record, index, start| {
            let (obu, missing) = Av2Obu::decode_with(record, |payload, header, len| {
                if header.obu_type.is_frame()
                    && let Some(ctx) = contexts.context(index, start..start + len)
                {
                    let (prefix, missing) = ctx.decode_payload(payload, header)?;
                    Ok((PayloadInfo::FrameHeaderPrefix(prefix), missing))
                } else {
                    Ok((Av2Obu::parse_payload(payload, header)?, false))
                }
            })?;
            if missing {
                contexts.missing_history(index, start..start + obu.encoded_len());
            }
            Ok(obu)
        })
    }
}

impl WireDecode for Av2ObuStream {
    type Error = Av2CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Av2CodecResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Av2ObuStream {
    type Error = Av2CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Av2CodecResult<()> {
        if self.obus.len() > Self::MAX_OBUS as usize {
            return Err(Av2CodecError::ObuLimit {
                max: Self::MAX_OBUS,
            });
        }
        writer.transaction(|w| {
            let mut budget = Av2ObuBudget::default();
            for obu in &self.obus {
                budget.charge(obu)?;
                obu.encode(w)?;
            }
            Ok(())
        })
    }
}
