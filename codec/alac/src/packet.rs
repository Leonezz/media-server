//! A packet occupies exactly the byte range supplied by the container.
//! The End element and its byte alignment must finish within that range.
use std::{fmt, num::NonZeroU32, ops::Range};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, DEFAULT_MAX_WIRE_FRAME_LEN, InspectLabel,
    StructSchema, WireCodecError, WireDecodeWith, WireEncode, WireInspectWith, WireSchema,
};

use crate::{AlacError, AudioElement, SpecificConfig};

// Apple ALACAudioTypes.h, kALACMaxChannels. The other two are local
// allocation limits. A short zero-run code can describe many samples.
const MAX_CHANNELS: u8 = 8;
const MAX_ELEMENTS: u32 = 256;
pub(crate) const MAX_SAMPLES: u32 = 65_536;
const ELEMENT_BITS: u32 = 3;
pub(crate) const TAG_BITS: u32 = 4;
const _: () = assert!(DEFAULT_MAX_WIRE_FRAME_LEN <= u32::MAX as usize / 8);

/// A physical position in the original, untransformed MSB-first packet.
#[derive(Clone, Copy)]
pub(crate) struct Boundary(usize);
impl Boundary {
    #[inline]
    pub(crate) fn position(self, b: &impl BitCursor) -> u32 {
        (self.0 - b.available_bits_up_to(self.0)) as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table="alac.element", spec=media_standards::ALAC_REFERENCE)]
#[repr(u8)]
pub enum ElementKind {
    #[inspect(label = "Single channel (SCE)")]
    Single = 0,
    #[inspect(label = "Channel pair (CPE)")]
    Pair = 1,
    #[inspect(label = "Coupling channel (CCE)")]
    Coupling = 2,
    #[inspect(label = "Low-frequency effects (LFE)")]
    LowFrequency = 3,
    #[inspect(label = "Data stream (DSE)")]
    Data = 4,
    #[inspect(label = "Program configuration (PCE)")]
    Program = 5,
    #[inspect(label = "Fill (FIL)")]
    Fill = 6,
    #[inspect(label = "End (END)")]
    End = 7,
}

impl TryFrom<u8> for ElementKind {
    type Error = AlacError;
    fn try_from(value: u8) -> Result<Self, AlacError> {
        Ok(match value {
            0 => Self::Single,
            1 => Self::Pair,
            2 => Self::Coupling,
            3 => Self::LowFrequency,
            4 => Self::Data,
            5 => Self::Program,
            6 => Self::Fill,
            7 => Self::End,
            _ => return Err(WireCodecError::InvalidData("invalid ALAC element code").into()),
        })
    }
}
impl From<ElementKind> for u8 {
    fn from(kind: ElementKind) -> Self {
        kind as u8
    }
}
impl ElementKind {
    pub const fn channels(self) -> u8 {
        match self {
            Self::Single | Self::LowFrequency => 1,
            Self::Pair => 2,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp DataStreamElement", doc="Ancillary data associated with an audio element.")]
#[wire_transient(count, doc = "Byte count or the extended-length sentinel.")]
#[wire_transient(extension, doc = "Bytes in addition to the short count limit.")]
#[wire_transient(alignment, doc = "Byte-alignment padding before ancillary data.")]
pub struct DataStream {
    /// Associated element instance tag.
    pub tag: u8,
    /// Whether byte alignment was requested.
    pub byte_aligned: bool,
    /// Packet-relative physical bits, without the header and alignment.
    pub payload: Range<u32>,
}

fn byte_payload(
    b: &mut impl BitCursor,
    packet: Boundary,
    field: wire_codec::FieldSpec,
    count: u16,
) -> Result<Range<u32>, AlacError> {
    let start = packet.position(b);
    let bits = u32::from(count) * 8;
    if bits != 0 {
        b.bit_range(field, bits)?;
    }
    Ok(start..start + bits)
}

impl DataStream {
    fn read(b: &mut impl BitCursor, packet: Boundary) -> Result<Self, AlacError> {
        let f = Self::F;
        let tag = b.u8_bits(f.tag, TAG_BITS)?;
        let byte_aligned = b.bit(f.byte_aligned)?;
        let count = b.u8_bits(f.count, u8::BITS)?;
        let extension = if count == u8::MAX {
            b.u8_bits(f.extension, u8::BITS)?
        } else {
            0
        };
        if byte_aligned {
            b.align_byte(f.alignment);
        }
        let payload = byte_payload(
            b,
            packet,
            f.payload,
            u16::from(count) + u16::from(extension),
        )?;
        Ok(Self {
            tag,
            byte_aligned,
            payload,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp FillElement", doc="Fill element with short or extended byte length.")]
#[wire_transient(count, doc = "Short count or extension sentinel.")]
#[wire_transient(extension, doc = "Biased extension count.")]
pub struct Fill {
    /// Packet-relative physical filler bits.
    pub payload: Range<u32>,
}
impl Fill {
    fn read(b: &mut impl BitCursor, packet: Boundary) -> Result<Self, AlacError> {
        const COUNT_BITS: u32 = 4;
        const EXTENDED: u16 = (1 << COUNT_BITS) - 1;
        let f = Self::F;
        let short = b.u16_bits(f.count, COUNT_BITS)?;
        let count = if short == EXTENDED {
            EXTENDED - 1 + b.u16_bits(f.extension, u8::BITS)?
        } else {
            short
        };
        Ok(Self {
            payload: byte_payload(b, packet, f.payload, count)?,
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum ElementBody {
    Audio(AudioElement),
    Data(DataStream),
    Fill(Fill),
    End,
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp Decode", doc="One typed element in bitstream order.")]
pub struct Element {
    #[wire(values=ElementKind, doc="Element identifier.")]
    kind: ElementKind,
    /// Payload selected by the element identifier.
    body: ElementBody,
    #[wire(skip)]
    bits: Range<u32>,
}

impl Element {
    pub const fn kind(&self) -> ElementKind {
        self.kind
    }
    pub const fn body(&self) -> &ElementBody {
        &self.body
    }
    /// Physical bit range including the three-bit identifier.
    pub fn bit_range(&self) -> Range<u32> {
        self.bits.clone()
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="alac_packet", reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp Decode", doc="Exactly one Apple Lossless access unit.")]
#[wire_scope(body, local, doc = "Audio and ancillary elements through END.")]
#[wire_transient(alignment, doc = "Byte alignment following the end element.")]
#[wire_computed(
    exceeds_max_frame_bytes,
    doc = "The actual packet is larger than the declared maximum."
)]
pub struct Packet {
    /// Entire original packet, including the end marker and alignment.
    encoded: Bytes,
    /// Includes the terminal element.
    elements: Vec<Element>,
    #[wire(skip)]
    config: SpecificConfig,
    #[wire(skip)]
    samples: NonZeroU32,
}

impl fmt::Debug for Packet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Packet")
            .field("bytes", &self.encoded.len())
            .field("elements", &self.elements.len())
            .field("channels", &self.config.num_channels)
            .field("samples", &self.samples)
            .finish_non_exhaustive()
    }
}

impl SpecificConfig {
    /// Check the channel budget at description binding and again for callers
    /// that supply a configuration directly. The sample budget applies to
    /// the actual count, which a short packet can override.
    pub fn check_packet_channels(&self) -> Result<(), AlacError> {
        if self.num_channels.get() > MAX_CHANNELS {
            return Err(AlacError::PacketChannelLimit(self.num_channels.get()));
        }
        Ok(())
    }
}

impl Packet {
    pub const fn config(&self) -> &SpecificConfig {
        &self.config
    }
    pub const fn samples_per_channel(&self) -> u32 {
        self.samples.get()
    }
    pub fn elements(&self) -> &[Element] {
        &self.elements
    }
    /// Some multi-element encoders count only one header in the cookie.
    /// Keep the discrepancy observable. Only the caller sets byte boundaries.
    pub fn exceeds_max_frame_bytes(&self) -> bool {
        self.config
            .max_frame_bytes
            .is_some_and(|max| self.encoded.len() > max.get() as usize)
    }

    fn read_elements(
        b: &mut impl BitCursor,
        config: &SpecificConfig,
        packet: Boundary,
    ) -> Result<(Vec<Element>, NonZeroU32), AlacError> {
        let mut elements = Vec::new();
        let mut samples = None;
        let mut channels = 0;
        let expected = config.num_channels.get();
        let f = Element::F;
        for index in 0..MAX_ELEMENTS {
            let element = b.scope_indexed(Self::F.elements, index, |b| {
                let start = packet.position(b);
                let kind = b.try_map_bits(f.kind, ELEMENT_BITS, |v| {
                    let kind = ElementKind::try_from(v as u8)?;
                    let actual = channels + kind.channels();
                    if actual > expected || (kind == ElementKind::End && actual != expected) {
                        return Err(AlacError::PacketChannels { expected, actual });
                    }
                    Ok(kind)
                })?;
                let body = match kind {
                    ElementKind::Single | ElementKind::LowFrequency | ElementKind::Pair => {
                        let audio = b.scope(f.body, |b| {
                            AudioElement::read(b, packet, config, kind.channels(), samples)
                        })?;
                        samples = Some(audio.samples(config));
                        channels += kind.channels();
                        ElementBody::Audio(audio)
                    }
                    ElementKind::Fill => {
                        ElementBody::Fill(b.scope(f.body, |b| Fill::read(b, packet))?)
                    }
                    ElementKind::Data => {
                        ElementBody::Data(b.scope(f.body, |b| DataStream::read(b, packet))?)
                    }
                    ElementKind::End => ElementBody::End,
                    ElementKind::Coupling | ElementKind::Program => {
                        return Err(b.field_error(f.kind, AlacError::UnsupportedElement(kind)));
                    }
                };
                Ok::<_, AlacError>(Element {
                    kind,
                    body,
                    bits: start..packet.position(b),
                })
            })?;
            let end = element.kind == ElementKind::End;
            elements.push(element);
            if end {
                b.align_byte(Self::F.alignment);
                let remaining = b.available_bits_up_to(packet.0) / 8;
                if remaining != 0 {
                    return Err(WireCodecError::TrailingBytes(remaining).into());
                }
                return Ok((
                    elements,
                    samples.ok_or(AlacError::PacketChannels {
                        expected,
                        actual: channels,
                    })?,
                ));
            }
        }
        Err(AlacError::ElementLimit)
    }
}

impl WireInspectWith<&SpecificConfig> for Packet {
    type Error = AlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        config: &SpecificConfig,
    ) -> Result<Self, AlacError> {
        let len = c.remaining();
        if len > DEFAULT_MAX_WIRE_FRAME_LEN {
            return Err(WireCodecError::LengthOverflow {
                value: len,
                max: DEFAULT_MAX_WIRE_FRAME_LEN,
            }
            .into());
        }
        config.check_packet_channels()?;
        let f = Self::F;
        let (encoded, (elements, samples)) = c.sub_bytes_with_raw(f.encoded, len, |c| {
            c.msb_bits(f.body, len, |b| {
                Self::read_elements(b, config, Boundary(len * 8))
            })
        })?;
        let packet = Self {
            encoded,
            elements,
            samples,
            config: *config,
        };
        if config.max_frame_bytes.is_some() {
            c.computed(f.exceeds_max_frame_bytes, || {
                (
                    wire_codec::SyntaxValue::Bool(packet.exceeds_max_frame_bytes()),
                    None,
                )
            });
        }
        Ok(packet)
    }
}

impl WireDecodeWith<&SpecificConfig> for Packet {
    type Error = AlacError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        config: &SpecificConfig,
    ) -> Result<Self, AlacError> {
        Self::decode_wire_with(c, config)
    }
}

impl WireEncode for Packet {
    type Error = AlacError;
    fn encoded_size_hint(&self) -> usize {
        self.encoded.len()
    }
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), AlacError> {
        writer.write_slice(&self.encoded);
        Ok(())
    }
}
