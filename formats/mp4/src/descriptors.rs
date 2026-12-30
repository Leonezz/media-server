//! ISO/IEC 14496-14 & 14496-1 MPEG-4 Systems descriptors (`esds`, `ES_Descriptor`,
//! `DecoderConfigDescriptor`, `DecoderSpecificInfo`) used to extract AAC `AudioSpecificConfig`.

use std::borrow::Cow;

use bytes::{Buf, Bytes, BytesMut};
use media_standards::{Mpeg4ObjectTypeIndication, Mpeg4StreamType};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, ComputedSpec, FieldSpec, InspectLabel,
    StructSchema, SyntaxValue, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, finish_exact_sub},
};

// Project the same assignments in both directions. The typed variants
// cover the formats handled here. Inspection also describes assigned codes
// which the decoder intentionally preserves in its raw fallback variant.
macro_rules! descriptor_codes {
    ($ty:ident, $fallback:ident, $registry:ident, [$($code:ident => $variant:ident),+ $(,)?]) => {
        impl From<u8> for $ty {
            #[inline]
            fn from(raw: u8) -> Self {
                match raw {
                    $($registry::$code => Self::$variant,)+
                    other => Self::$fallback(other),
                }
            }
        }

        impl From<$ty> for u8 {
            #[inline]
            fn from(value: $ty) -> Self {
                match value {
                    $($ty::$variant => $registry::$code,)+
                    $ty::$fallback(raw) => raw,
                }
            }
        }

        impl wire_codec::InspectValues for $ty {
            const TABLE: &'static wire_codec::ValueTable =
                <$registry as wire_codec::InspectValues>::TABLE;
        }
    };
}

wire_codec::value_table! {
    DescriptorClass, "mpeg4.descriptor_tag", media_standards::ISO_14496_1_2010, "Table 1",
    [
        (Exact(0), Forbidden, "Forbidden", "Forbidden descriptor tag."),
        (Exact(0x01), Assigned, "ObjectDescr", "Media object and its elementary streams."),
        (Exact(0x02), Assigned, "InitialObjectDescr", "Initial object and profile information."),
        (Exact(DescriptorClass::ES as u64), Assigned, "EsDescr", "Elementary stream description."),
        (Exact(DescriptorClass::DECODER_CONFIG as u64), Assigned, "DecoderConfigDescr", "Decoder configuration and buffer requirements."),
        (Exact(DescriptorClass::DECODER_SPECIFIC_INFO as u64), Assigned, "DecSpecificInfo", "Codec-specific initialization data."),
        (Exact(DescriptorClass::SL_CONFIG as u64), Assigned, "SlConfigDescr", "Synchronization layer configuration."),
        (Exact(0x07), Assigned, "ContentIdent", "Content identification."),
        (Exact(0x08), Assigned, "SupplContentIdent", "Supplemental content identification."),
        (Exact(0x09), Assigned, "IpiDescrPointer", "Reference to intellectual property identification."),
        (Exact(0x0a), Assigned, "IpmpDescrPointer", "Reference to an IPMP descriptor."),
        (Exact(0x0b), Assigned, "IpmpDescr", "Intellectual property management and protection."),
        (Exact(0x0c), Assigned, "QoS", "Quality-of-service requirements."),
        (Exact(0x0d), Assigned, "Registration", "Registered format identification."),
        (Exact(0x0e), Assigned, "EsIdInc", "Elementary stream inclusion in an MP4 file."),
        (Exact(0x0f), Assigned, "EsIdRef", "Elementary stream reference in an MP4 file."),
        (Exact(0x10), Assigned, "Mp4InitialObject", "Initial object descriptor for an MP4 file."),
        (Exact(0x11), Assigned, "Mp4Object", "Object descriptor for an MP4 file."),
        (Exact(0x12), Assigned, "IpiDescrPointerRef", "MP4 reference to an identification descriptor pointer."),
        (Exact(0x13), Assigned, "ExtensionProfileLevel", "Additional profile and level description."),
        (Exact(0x14), Assigned, "ProfileLevelIndicationIndex", "Index of a profile and level indication."),
        (Range(0x15, 0x3f), Reserved, "Reserved", "Reserved for ISO descriptor classes."),
        (Exact(0x40), Assigned, "ContentClassification", "Content classification information."),
        (Exact(0x41), Assigned, "Keyword", "Keywords describing the content."),
        (Exact(0x42), Assigned, "Rating", "Content rating."),
        (Exact(0x43), Assigned, "Language", "Language information."),
        (Exact(0x44), Assigned, "ShortTextual", "Short textual description."),
        (Exact(0x45), Assigned, "ExpandedTextual", "Expanded textual description."),
        (Exact(0x46), Assigned, "ContentCreatorName", "Name of the content creator."),
        (Exact(0x47), Assigned, "ContentCreationDate", "Date of content creation."),
        (Exact(0x48), Assigned, "OciCreatorName", "Creator of object content information."),
        (Exact(0x49), Assigned, "OciCreationDate", "Creation date of object content information."),
        (Exact(0x4a), Assigned, "SmpteCameraPosition", "Camera position in SMPTE coordinates."),
        (Exact(0x4b), Assigned, "Segment", "A segment of the media object."),
        (Exact(0x4c), Assigned, "MediaTime", "Media timeline point."),
        (Range(0x4d, 0x5f), Reserved, "Reserved", "Reserved for extensions of object content information."),
        (Exact(0x60), Assigned, "IpmpToolsList", "List of IPMP tools."),
        (Exact(0x61), Assigned, "IpmpTool", "IPMP tool identification."),
        (Exact(0x62), Assigned, "M4MuxTiming", "Timing for an MPEG-4 multiplex."),
        (Exact(0x63), Assigned, "M4MuxCodeTable", "Code table for multiplexed streams."),
        (Exact(0x64), Assigned, "ExtSlConfig", "Extended synchronization layer configuration."),
        (Exact(0x65), Assigned, "M4MuxBufferSize", "Multiplex buffer size."),
        (Exact(0x66), Assigned, "M4MuxIdent", "Multiplex identification."),
        (Exact(0x67), Assigned, "DependencyPointer", "Pointer to a dependency."),
        (Exact(0x68), Assigned, "DependencyMarker", "Dependency marker."),
        (Exact(0x69), Assigned, "M4MuxChannel", "Multiplex channel description."),
        (Range(0x6a, 0xbf), Reserved, "Reserved", "Reserved for ISO descriptor classes."),
        (Range(0xc0, 0xfe), Private, "Private", "User-defined descriptor class."),
        (Exact(0xff), Forbidden, "Forbidden", "Forbidden descriptor tag."),
    ]
}

impl DescriptorClass {
    const ES: u8 = 0x03;
    const DECODER_CONFIG: u8 = 0x04;
    const DECODER_SPECIFIC_INFO: u8 = 0x05;
    const SL_CONFIG: u8 = 0x06;
}

impl SlPredefined {
    const MP4: u8 = 2;
}

wire_codec::value_table! {
    SlPredefined, "mpeg4.sl_config.predefined", media_standards::ISO_14496_1_2010, "Table 13",
    [
        (Exact(0), Assigned, "Custom", "The descriptor supplies explicit synchronization layer parameters."),
        (Exact(1), Assigned, "Null", "An empty synchronization layer packet header."),
        (Exact(SlPredefined::MP4 as u64), Assigned, "Mp4", "The predefined synchronization layer configuration for MP4 files."),
        (Range(3, 255), Reserved, "Reserved", "Reserved for ISO synchronization layer configurations."),
    ]
}

/// MPEG-4 Systems descriptor tags (ISO/IEC 14496-1 §7.2.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum DescriptorTag {
    EsDescr,
    DecoderConfigDescr,
    DecSpecificInfo,
    SlConfigDescr,
    #[inspect(none)]
    Unknown(u8),
}

descriptor_codes!(DescriptorTag, Unknown, DescriptorClass, [
    ES => EsDescr,
    DECODER_CONFIG => DecoderConfigDescr,
    DECODER_SPECIFIC_INFO => DecSpecificInfo,
    SL_CONFIG => SlConfigDescr,
]);

/// MPEG-4 `objectTypeIndication` values (ISO/IEC 14496-1 §7.2.6.6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum ObjectTypeIndication {
    Mpeg4Visual,
    Mpeg4Audio,
    Mpeg2AudioAacMain,
    Mpeg2AudioAacLc,
    Mpeg2AudioAacSsr,
    /// ISO/IEC 13818-3. The audio frame header identifies the layer.
    Mpeg2Audio,
    /// ISO/IEC 11172-3. The audio frame header identifies the layer.
    Mpeg1Audio,
    #[inspect(none)]
    Other(u8),
}

impl ObjectTypeIndication {
    #[inline]
    pub const fn may_contain_aac(self) -> bool {
        matches!(
            self,
            Self::Mpeg4Audio
                | Self::Mpeg2AudioAacMain
                | Self::Mpeg2AudioAacLc
                | Self::Mpeg2AudioAacSsr
        )
    }
}

descriptor_codes!(ObjectTypeIndication, Other, Mpeg4ObjectTypeIndication, [
    MPEG4_VISUAL => Mpeg4Visual,
    MPEG4_AUDIO => Mpeg4Audio,
    MPEG2_AUDIO_AAC_MAIN => Mpeg2AudioAacMain,
    MPEG2_AUDIO_AAC_LC => Mpeg2AudioAacLc,
    MPEG2_AUDIO_AAC_SSR => Mpeg2AudioAacSsr,
    MPEG2_AUDIO => Mpeg2Audio,
    MPEG1_AUDIO => Mpeg1Audio,
]);

/// MPEG-4 `streamType` values (ISO/IEC 14496-1 §7.2.6.6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum StreamType {
    VisualStream,
    AudioStream,
    #[inspect(none)]
    Other(u8),
}

descriptor_codes!(StreamType, Other, Mpeg4StreamType, [
    VISUAL_STREAM => VisualStream,
    AUDIO_STREAM => AudioStream,
]);

#[derive(WireSchema)]
#[wire(spec = media_standards::ISO_14496_1_2010)]
#[wire_transient(
    size_byte,
    domain = Bitmask,
    hex,
    doc = "One byte of a 1-to-4-byte variable-length descriptor size, indexed from zero. Bit 7 (`0x80`) signals continuation and bits 6..0 carry 7 size bits, MSB-first."
)]
struct ExpandableSizeHelper;

/// Read an expandable 1..=4-byte big-endian 7-bit-per-byte size field via [`ByteCursor`].
pub(crate) fn read_expandable_size_cursor<C: ByteCursor>(
    c: &mut C,
    size_byte_field: FieldSpec,
    size_computed: Option<ComputedSpec>,
) -> Mp4FormatResult<u32> {
    let mut size = 0u32;
    for i in 0..4u32 {
        let byte = c.u8_indexed(size_byte_field, i)?;
        size = (size << 7) | u32::from(byte & 0x7F);
        if (byte & 0x80) == 0 {
            if let Some(comp) = size_computed {
                c.computed(comp, || (SyntaxValue::UInt(u64::from(size)), None));
            }
            return Ok(size);
        }
        if i == 3 {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: 0,
                reason: "descriptor size exceeded 4 bytes".to_owned(),
            });
        }
    }
    unreachable!()
}

/// Read an expandable 1..=4-byte big-endian 7-bit-per-byte size field (ISO/IEC 14496-1 §8.3.3).
pub fn read_expandable_size<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<u32> {
    read_expandable_size_cursor(reader, ExpandableSizeHelper::F.size_byte, None)
}

/// Write an expandable size field using minimal 1..=4 bytes (or 4 bytes if needed).
pub fn write_expandable_size(writer: &mut ByteWriter<'_>, size: u32) -> Mp4FormatResult<()> {
    if size >= (1 << 28) {
        return Err(Mp4FormatError::SizeOverflow("mpeg4 descriptor size"));
    }
    if size < (1 << 7) {
        writer.write_u8(size as u8);
    } else if size < (1 << 14) {
        writer.write_u8(((size >> 7) as u8 & 0x7F) | 0x80);
        writer.write_u8((size as u8) & 0x7F);
    } else if size < (1 << 21) {
        writer.write_u8(((size >> 14) as u8 & 0x7F) | 0x80);
        writer.write_u8(((size >> 7) as u8 & 0x7F) | 0x80);
        writer.write_u8((size as u8) & 0x7F);
    } else {
        writer.write_u8(((size >> 21) as u8 & 0x7F) | 0x80);
        writer.write_u8(((size >> 14) as u8 & 0x7F) | 0x80);
        writer.write_u8(((size >> 7) as u8 & 0x7F) | 0x80);
        writer.write_u8((size as u8) & 0x7F);
    }
    Ok(())
}

fn write_tagged_descriptor(
    writer: &mut ByteWriter<'_>,
    tag: DescriptorTag,
    body: &[u8],
) -> Mp4FormatResult<()> {
    writer.write_u8(tag.into());
    let size = u32::try_from(body.len()).map_err(|_| Mp4FormatError::SizeOverflow("descriptor"))?;
    write_expandable_size(writer, size)?;
    writer.write_slice(body);
    Ok(())
}

/// `DecoderConfigDescriptor` (tag `0x04`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_1_2010, syntax = "7.2.6.6")]
#[wire(name = "decoder_config_descriptor")]
#[wire_scope(
    stream_flags,
    doc = "Packed byte holding `stream_type` (6 bits), `up_stream` (1 bit), and `reserved_1bit` (1 bit)."
)]
#[wire_transient(
    reserved_1bit,
    domain = Reserved,
    doc = "Trailing reserved bit in `stream_flags`, normally set to 1."
)]
#[wire_scope(
    sub_descriptor,
    doc = "Child descriptor nested inside `DecoderConfigDescriptor`, indexed from zero in wire order."
)]
#[wire_transient(
    sub_tag,
    values = DescriptorTag,
    hex,
    doc = "Descriptor class tag byte identifying the child descriptor type (such as `0x05` for `DecoderSpecificInfo`)."
)]
#[wire_transient(
    sub_size_byte,
    domain = Bitmask,
    hex,
    doc = "One byte of the child descriptor's 1-to-4-byte variable-length body size, indexed from zero. Bit 7 signals continuation and bits 6..0 carry 7 size bits, MSB-first."
)]
#[wire_computed(
    sub_size,
    domain = Numeric,
    unit = "bytes",
    doc = "Child descriptor body length from the low seven bits of successive size bytes, most significant group first."
)]
#[wire_transient(
    unknown_sub_descriptor,
    domain = Opaque,
    doc = "Skipped payload bytes of a child descriptor that is unrecognized or a duplicate `DecoderSpecificInfo`."
)]
pub struct DecoderConfigDescriptor {
    /// MPEG-4 object type code identifying the codec family (for example `0x40` for MPEG-4 Audio or `0x20` for MPEG-4 Visual).
    #[wire(values = ObjectTypeIndication, hex)]
    pub object_type_indication: ObjectTypeIndication,
    /// Six-bit elementary stream class code (such as `0x04` for visual or `0x05` for audio).
    #[wire(values = StreamType)]
    pub stream_type: StreamType,
    /// One signals upstream information. Zero indicates a downstream elementary stream.
    #[wire(domain = Flag)]
    pub up_stream: bool,
    /// 24-bit size of the decoding buffer for the elementary stream.
    #[wire(domain = Numeric, unit = "bytes")]
    pub buffer_size_db: u32,
    /// Maximum bitrate of the elementary stream over any one-second window.
    #[wire(domain = Numeric, unit = "bps")]
    pub max_bitrate: u32,
    /// Average bitrate of the elementary stream, or 0 for variable bitrate streams with unspecified average.
    #[wire(domain = Numeric, unit = "bps")]
    pub avg_bitrate: u32,
    /// Raw `DecoderSpecificInfo` (`0x05`) payload bytes (for AAC: `AudioSpecificConfig`).
    #[wire(domain = Opaque)]
    pub decoder_specific_info: Option<Bytes>,
}

impl WireInspect for DecoderConfigDescriptor {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if c.remaining() < 13 {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: u8::from(DescriptorTag::DecoderConfigDescr),
                reason: "DecoderConfigDescriptor shorter than 13 bytes".to_owned(),
            });
        }
        let oti = c.try_map_u8(f.object_type_indication, |b| {
            Ok::<_, Mp4FormatError>(ObjectTypeIndication::from(b))
        })?;
        let (stream_type, up_stream) =
            c.msb_fields::<1, _, _, Mp4FormatError, _>(f.stream_flags, |b| {
                let st = b.try_map_bits(f.stream_type, 6, |v| {
                    Ok::<_, Mp4FormatError>(StreamType::from(v as u8))
                })?;
                let up = b.bit(f.up_stream)?;
                let _reserved = b.bit(f.reserved_1bit)?;
                Ok((st, up))
            })?;
        let buffer_size_db = c.u24_be(f.buffer_size_db)?;
        let max_bitrate = c.u32_be(f.max_bitrate)?;
        let avg_bitrate = c.u32_be(f.avg_bitrate)?;

        let mut decoder_specific_info = None;
        let mut sub_idx = 0u32;
        while c.has_remaining() {
            c.scope_indexed(f.sub_descriptor, sub_idx, |sc| {
                let sub_tag = sc.try_map_u8(f.sub_tag, |b| {
                    Ok::<_, Mp4FormatError>(DescriptorTag::from(b))
                })?;
                if let Some(lbl) = sub_tag.inspect_label() {
                    sc.label_scope(|| lbl);
                }
                let sub_len =
                    read_expandable_size_cursor(sc, f.sub_size_byte, Some(f.sub_size))? as usize;
                if sc.remaining() < sub_len {
                    return Err(Mp4FormatError::InvalidDescriptor {
                        tag: sub_tag.into(),
                        reason: format!("truncated sub-descriptor (need {sub_len})"),
                    });
                }
                if sub_tag == DescriptorTag::DecSpecificInfo && decoder_specific_info.is_none() {
                    decoder_specific_info = Some(sc.bytes(f.decoder_specific_info, sub_len)?);
                } else {
                    sc.advance(f.unknown_sub_descriptor, sub_len)?;
                }
                Ok::<_, Mp4FormatError>(())
            })?;
            sub_idx = sub_idx.saturating_add(1);
        }

        Ok(Self {
            object_type_indication: oti,
            stream_type,
            up_stream,
            buffer_size_db,
            max_bitrate,
            avg_bitrate,
            decoder_specific_info,
        })
    }
}

impl DecoderConfigDescriptor {
    fn encode_body(&self) -> Mp4FormatResult<Bytes> {
        let mut buf = BytesMut::with_capacity(32);
        {
            let mut w = ByteWriter::new(&mut buf);
            w.write_u8(self.object_type_indication.into());
            let stream_flags =
                ((u8::from(self.stream_type) & 0x3F) << 2) | (u8::from(self.up_stream) << 1) | 0x01; // reserved bit = 1 per spec
            w.write_u8(stream_flags);
            w.write_u24_be(self.buffer_size_db & 0x00FF_FFFF)?;
            w.write_u32_be(self.max_bitrate);
            w.write_u32_be(self.avg_bitrate);
            if let Some(dsi) = &self.decoder_specific_info {
                write_tagged_descriptor(&mut w, DescriptorTag::DecSpecificInfo, dsi)?;
            }
        }
        Ok(buf.freeze())
    }
}

/// `ES_Descriptor` (tag `0x03`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "es_descriptor", spec = media_standards::ISO_14496_1_2010, syntax = "7.2.6.5")]
#[wire_scope(
    es_flags,
    doc = "Packed byte holding `stream_dependence_flag`, `url_flag`, `ocr_stream_flag`, and 5-bit `stream_priority`."
)]
#[wire_transient(
    url_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Byte length of the following UTF-8 `url` string, present only when `url_flag` is set."
)]
#[wire_scope(
    sub_descriptor,
    doc = "Child descriptor nested inside `ES_Descriptor`, indexed from zero in wire order."
)]
#[wire_transient(
    sub_tag,
    values = DescriptorTag,
    hex,
    doc = "Descriptor class tag byte identifying the child descriptor (such as `0x04` for `DecoderConfigDescriptor` or `0x06` for `SLConfigDescriptor`)."
)]
#[wire_transient(
    sub_size_byte,
    domain = Bitmask,
    hex,
    doc = "One byte of the child descriptor's 1-to-4-byte variable-length body size, indexed from zero. Bit 7 signals continuation and bits 6..0 carry 7 size bits, MSB-first."
)]
#[wire_computed(
    sub_size,
    domain = Numeric,
    unit = "bytes",
    doc = "Child descriptor body length from the low seven bits of successive size bytes, most significant group first."
)]
#[wire_transient(
    unknown_sub_descriptor,
    domain = Opaque,
    doc = "Skipped bytes of an unrecognized child descriptor, a duplicate `DecoderConfigDescriptor`, or trailing bytes after `sl_config_predefined`."
)]
pub struct EsDescriptor {
    /// Elementary stream identifier within the presentation (typically 0 in MP4 `esds`).
    #[wire(domain = Identifier)]
    pub es_id: u16,
    /// One supplies `depends_on_es_id`. Zero omits the dependency reference.
    #[wire(domain = Flag)]
    pub stream_dependence_flag: bool,
    /// One supplies `url_length` and `url`. Zero omits both fields.
    #[wire(domain = Flag)]
    pub url_flag: bool,
    /// One supplies `ocr_es_id`. Zero omits the clock reference stream identifier.
    #[wire(domain = Flag)]
    pub ocr_stream_flag: bool,
    /// Five-bit relative priority of the elementary stream (0 is lowest, 31 is highest).
    #[wire(domain = Numeric)]
    pub stream_priority: u8,
    /// Identifier of another elementary stream that this stream depends on, present only when `stream_dependence_flag` is set.
    #[wire(domain = Identifier)]
    pub depends_on_es_id: Option<u16>,
    /// UTF-8 URL string referencing the elementary stream location, present only when `url_flag` is set.
    #[wire(domain = Text)]
    pub url: Option<String>,
    /// Identifier of the elementary stream carrying the object clock reference, present only when `ocr_stream_flag` is set.
    #[wire(domain = Identifier)]
    pub ocr_es_id: Option<u16>,
    /// Nested `DecoderConfigDescriptor` (tag `0x04`) carrying codec type, bitrates, and optional `DecoderSpecificInfo`.
    #[wire(domain = Structure)]
    pub decoder_config: Option<DecoderConfigDescriptor>,
    /// First byte (`predefined` profile code, typically `2` for MP4) of a nested `SLConfigDescriptor` (tag `0x06`) when non-empty.
    #[wire(values = SlPredefined)]
    pub sl_config_predefined: Option<u8>,
}

impl WireInspect for EsDescriptor {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if c.remaining() < 3 {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: u8::from(DescriptorTag::EsDescr),
                reason: "ES_Descriptor shorter than 3 bytes".to_owned(),
            });
        }
        let es_id = c.u16_be(f.es_id)?;
        let (stream_dependence_flag, url_flag, ocr_stream_flag, stream_priority) =
            c.msb_fields::<1, _, _, Mp4FormatError, _>(f.es_flags, |b| {
                let dep = b.bit(f.stream_dependence_flag)?;
                let url = b.bit(f.url_flag)?;
                let ocr = b.bit(f.ocr_stream_flag)?;
                let prio = b.u8_bits(f.stream_priority, 5)?;
                Ok((dep, url, ocr, prio))
            })?;

        let depends_on_es_id = if stream_dependence_flag {
            Some(c.u16_be(f.depends_on_es_id)?)
        } else {
            None
        };
        let url = if url_flag {
            let url_len = usize::from(c.u8(f.url_length)?);
            let url_str = c.try_map_bytes(f.url, url_len, |raw| {
                std::str::from_utf8(&raw)
                    .map(str::to_owned)
                    .map_err(|source| Mp4FormatError::InvalidUtf8 {
                        box_type: FourCC::ESDS,
                        field: "url",
                        source,
                    })
            })?;
            c.annotate_field(f.url, || {
                (SyntaxValue::Text(Cow::Owned(url_str.clone())), None)
            });
            Some(url_str)
        } else {
            None
        };
        let ocr_es_id = if ocr_stream_flag {
            Some(c.u16_be(f.ocr_es_id)?)
        } else {
            None
        };

        let mut decoder_config = None;
        let mut sl_config_predefined = None;
        let mut sub_idx = 0u32;
        while c.has_remaining() {
            c.scope_indexed(f.sub_descriptor, sub_idx, |sc| {
                let sub_tag = sc.try_map_u8(f.sub_tag, |b| {
                    Ok::<_, Mp4FormatError>(DescriptorTag::from(b))
                })?;
                if let Some(lbl) = sub_tag.inspect_label() {
                    sc.label_scope(|| lbl);
                }
                let sub_len =
                    read_expandable_size_cursor(sc, f.sub_size_byte, Some(f.sub_size))? as usize;
                if sc.remaining() < sub_len {
                    return Err(Mp4FormatError::InvalidDescriptor {
                        tag: sub_tag.into(),
                        reason: format!("truncated ES sub-descriptor (need {sub_len})"),
                    });
                }
                match sub_tag {
                    DescriptorTag::DecoderConfigDescr if decoder_config.is_none() => {
                        let parsed = sc.sub_bytes(f.decoder_config, sub_len, |sub| {
                            let cfg = DecoderConfigDescriptor::decode_wire(sub)?;
                            finish_exact_sub(sub)?;
                            Ok::<_, Mp4FormatError>(cfg)
                        })?;
                        decoder_config = Some(parsed);
                    }
                    DescriptorTag::SlConfigDescr if sub_len > 0 => {
                        sl_config_predefined = Some(sc.u8(f.sl_config_predefined)?);
                        if sub_len > 1 {
                            sc.advance(f.unknown_sub_descriptor, sub_len - 1)?;
                        }
                    }
                    _ => {
                        sc.advance(f.unknown_sub_descriptor, sub_len)?;
                    }
                }
                Ok::<_, Mp4FormatError>(())
            })?;
            sub_idx = sub_idx.saturating_add(1);
        }

        Ok(Self {
            es_id,
            stream_dependence_flag,
            url_flag,
            ocr_stream_flag,
            stream_priority,
            depends_on_es_id,
            url,
            ocr_es_id,
            decoder_config,
            sl_config_predefined,
        })
    }
}

impl EsDescriptor {
    fn encode_body(&self) -> Mp4FormatResult<Bytes> {
        let mut buf = BytesMut::with_capacity(48);
        {
            let mut w = ByteWriter::new(&mut buf);
            w.write_u16_be(self.es_id);
            let has_dep = self.stream_dependence_flag || self.depends_on_es_id.is_some();
            let has_url = self.url_flag || self.url.is_some();
            let has_ocr = self.ocr_stream_flag || self.ocr_es_id.is_some();
            let flags = (u8::from(has_dep) << 7)
                | (u8::from(has_url) << 6)
                | (u8::from(has_ocr) << 5)
                | (self.stream_priority & 0x1F);
            w.write_u8(flags);
            if has_dep {
                w.write_u16_be(self.depends_on_es_id.unwrap_or(0));
            }
            if has_url {
                let s = self.url.as_deref().unwrap_or("");
                let ulen = u8::try_from(s.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("ES_Descriptor URL"))?;
                w.write_u8(ulen);
                w.write_slice(s.as_bytes());
            }
            if has_ocr {
                w.write_u16_be(self.ocr_es_id.unwrap_or(0));
            }
            if let Some(dc) = &self.decoder_config {
                let dc_body = dc.encode_body()?;
                write_tagged_descriptor(&mut w, DescriptorTag::DecoderConfigDescr, &dc_body)?;
            }
            if let Some(predef) = self.sl_config_predefined {
                write_tagged_descriptor(&mut w, DescriptorTag::SlConfigDescr, &[predef])?;
            }
        }
        Ok(buf.freeze())
    }
}

/// `ESDBox` (`esds` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "esds", spec = media_standards::ISO_14496_14_2020, syntax = "6.7.2")]
#[wire_transient(
    descriptor_tag,
    values = DescriptorTag,
    hex,
    doc = "Top-level MPEG-4 descriptor tag identifying an elementary stream descriptor (0x03)."
)]
#[wire_transient(
    descriptor_size_byte,
    domain = Bitmask,
    hex,
    doc = "One byte of the `ES_Descriptor` 1-to-4-byte variable-length body size, indexed from zero. Bit 7 signals continuation and bits 6..0 carry 7 size bits, MSB-first."
)]
#[wire_computed(descriptor_size, domain = Numeric, unit = "bytes", spec = media_standards::ISO_14496_1_2010, doc = "ES descriptor body length from the low seven bits of successive size bytes, most significant group first.")]
pub struct EsdsBox {
    /// Version 0 and the 24-bit FullBox flags.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Top-level `ES_Descriptor` payload bounded by `descriptor_size`.
    #[wire(domain = Structure)]
    pub es_descriptor: EsDescriptor,
}

impl EsdsBox {
    /// Construct a standard version-0 `esds` box wrapping `AudioSpecificConfig` bytes for AAC.
    pub fn from_aac_audio_specific_config(es_id: u16, asc: Bytes, avg_bitrate: u32) -> Self {
        Self::audio(
            es_id,
            ObjectTypeIndication::Mpeg4Audio,
            Some(asc),
            avg_bitrate,
        )
    }

    /// MPEG-1/2 Audio carries its configuration in-band. ES_ID in an MP4 entry is zero.
    pub fn from_mpeg_audio(oti: ObjectTypeIndication, avg_bitrate: u32) -> Mp4FormatResult<Self> {
        if !matches!(
            oti,
            ObjectTypeIndication::Mpeg1Audio | ObjectTypeIndication::Mpeg2Audio
        ) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::ESDS,
                field: "object_type_indication",
                reason: format!("expected MPEG-1/2 Audio, got {oti:?}"),
            });
        }
        Ok(Self::audio(0, oti, None, avg_bitrate))
    }

    fn audio(
        es_id: u16,
        object_type_indication: ObjectTypeIndication,
        decoder_specific_info: Option<Bytes>,
        avg_bitrate: u32,
    ) -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            es_descriptor: EsDescriptor {
                es_id,
                stream_dependence_flag: false,
                url_flag: false,
                ocr_stream_flag: false,
                stream_priority: 0,
                depends_on_es_id: None,
                url: None,
                ocr_es_id: None,
                decoder_config: Some(DecoderConfigDescriptor {
                    object_type_indication,
                    stream_type: StreamType::AudioStream,
                    up_stream: false,
                    buffer_size_db: 0,
                    max_bitrate: avg_bitrate,
                    avg_bitrate,
                    decoder_specific_info,
                }),
                sl_config_predefined: Some(SlPredefined::MP4),
            },
        }
    }
}

impl WireInspect for EsdsBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::ESDS))?;
        let _tag = c.try_map_u8(f.descriptor_tag, |raw_tag| {
            let tag = DescriptorTag::from(raw_tag);
            if tag != DescriptorTag::EsDescr {
                return Err(Mp4FormatError::InvalidDescriptor {
                    tag: raw_tag,
                    reason: "expected ES_Descriptor tag 0x03 at top of esds".to_owned(),
                });
            }
            Ok(tag)
        })?;
        let len = read_expandable_size_cursor(c, f.descriptor_size_byte, Some(f.descriptor_size))?
            as usize;
        if c.remaining() < len {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: DescriptorTag::EsDescr.into(),
                reason: format!("truncated ES_Descriptor (need {len})"),
            });
        }
        let es_descriptor = c.sub_bytes(f.es_descriptor, len, |sub| {
            let d = EsDescriptor::decode_wire(sub)?;
            finish_exact_sub(sub)?;
            Ok::<_, Mp4FormatError>(d)
        })?;
        Ok(Self {
            full_header,
            es_descriptor,
        })
    }
}

impl WireDecode for EsdsBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for EsdsBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::ESDS)?;
        let body = self.es_descriptor.encode_body()?;
        write_tagged_descriptor(writer, DescriptorTag::EsDescr, &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{InspectValues, NodeStatus};

    #[test]
    fn descriptors_share_mpeg4_assignments_and_preserve_unsupported_codes() {
        for raw in 0..=u8::MAX {
            assert_eq!(u8::from(DescriptorTag::from(raw)), raw);
            assert_eq!(u8::from(ObjectTypeIndication::from(raw)), raw);
            assert_eq!(u8::from(StreamType::from(raw)), raw);
        }
        assert!(std::ptr::eq(
            ObjectTypeIndication::TABLE,
            Mpeg4ObjectTypeIndication::TABLE
        ));
        assert!(std::ptr::eq(StreamType::TABLE, Mpeg4StreamType::TABLE));
        let mut raw = [0; 13];
        raw[..2].copy_from_slice(&[0xad, 0x15]);
        let report = DecoderConfigDescriptor::inspect_slice(&raw);
        let config = report.parsed.unwrap();
        assert_eq!(
            config.object_type_indication,
            ObjectTypeIndication::Other(0xad)
        );
        assert_eq!(config.stream_type, StreamType::AudioStream);
        for (path, label) in [
            ("object_type_indication", "Opus"),
            ("stream_flags.stream_type", "AudioStream"),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.value_info().unwrap().label, label);
        }

        // A decoder configuration has a real descriptor tag even though it
        // cannot replace the mandatory top-level ES descriptor.
        let report = EsdsBox::inspect_slice(b"\0\0\0\0\x04");
        let node = report.tree.find_by_path("descriptor_tag").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.value_info().unwrap().label, "DecoderConfigDescr");
        let short = EsdsBox::inspect_slice(b"\0\0\0\0");
        let node = short.tree.find_by_path("descriptor_tag").unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
        assert!(node.value_info().is_none());
    }
}
