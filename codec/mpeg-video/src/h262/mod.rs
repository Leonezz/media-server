//! Header inspection for an externally delimited H.262 sample or
//! configuration record. A slice is a separate, context-dependent layer.
//! A lone sequence_header is shared with MPEG-1 and does not prove H.262.
pub mod access;
pub mod block;
pub mod codes;
#[cfg(feature = "decode")]
pub mod decode;
mod layout;
mod matrices;
mod picture;
mod sequence;
pub mod slice;

use bytes::Buf;
use std::ops::Range;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, FieldSpec, ScopeSpec, StructSchema, WireDecode, WireInspect,
    WireSchema,
};

pub use codes::{ExtensionId, StartCode};
pub use picture::{CompositeDisplay, GroupHeader, PictureCoding, PictureHeader, TimeCode};
pub use sequence::{
    ColourDescription, EscapedProfileLevel, ProfileLevel, QuantMatrixExtension, QuantiserMatrix,
    Sequence, SequenceDisplay, SequenceExtension, SequenceHeader, StandardProfileLevel,
};

use crate::{VideoError, VideoResult, error::invalid, start};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2.2",semantics="6.3.4")]
#[wire_scope(
    sequence_extension,
    doc = "Profile, coded size, frame rate and sequence constraints."
)]
#[wire_scope(
    sequence_display_extension,
    doc = "Display size and optional colour description."
)]
#[wire_scope(quant_matrix_extension, doc = "In-band quantiser matrix updates.")]
#[wire_scope(picture_coding_extension, doc = "Field structure and coding tools.")]
pub struct Extension {
    /// Selects the interpretation of the remaining extension bits.
    #[wire(values = ExtensionId)]
    pub extension_start_code_identifier: ExtensionId,
    #[wire(skip)]
    pub data: ExtensionData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionData {
    Sequence(SequenceExtension),
    Display(SequenceDisplay),
    Matrices(QuantMatrixExtension),
    Coding(PictureCoding),
    /// Exact range after the identifier, pending a syntax-specific reader.
    Unparsed(ExtensionBits),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2.2",semantics="Table 6-2")]
#[wire_opaque(
    extension_bits,
    doc = "Uninterpreted extension bits following the identifier."
)]
pub struct ExtensionBits {
    #[wire(skip)]
    /// Physical bit range in the supplied sample.
    pub extension_bits: Range<usize>,
}

impl Extension {
    fn read(
        b: &mut impl BitCursor,
        payload: Range<usize>,
        base: Option<&SequenceHeader>,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let id = b.try_map_bits(f.extension_start_code_identifier, ExtensionId::BITS, |v| {
            ExtensionId::try_from(v as u8)
        })?;
        let data = match id {
            ExtensionId::Sequence => ExtensionData::Sequence(
                b.scope(f.sequence_extension, |b| SequenceExtension::read(b, base))?,
            ),
            ExtensionId::SequenceDisplay => ExtensionData::Display(
                b.scope(f.sequence_display_extension, SequenceDisplay::read)?,
            ),
            ExtensionId::QuantMatrix => ExtensionData::Matrices(
                b.scope(f.quant_matrix_extension, QuantMatrixExtension::read)?,
            ),
            ExtensionId::PictureCoding => {
                ExtensionData::Coding(b.scope(f.picture_coding_extension, PictureCoding::read)?)
            }
            _ => {
                let extension_bits =
                    payload.start * 8 + ExtensionId::BITS as usize..payload.end * 8;
                b.bit_range(ExtensionBits::F.extension_bits, extension_bits.len() as u32)?;
                ExtensionData::Unparsed(ExtensionBits { extension_bits })
            }
        };
        Ok(Self {
            extension_start_code_identifier: id,
            data,
        })
    }
}

/// A bounded payload owned by another syntax layer. Positions are absolute
/// byte offsets in this sample, excluding the prefix and code.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.1",semantics="Table 6-1")]
#[wire_opaque(
    range,
    doc = "Coded slice, application bytes or reserved start-code data."
)]
pub struct Payload {
    #[wire(skip)]
    /// Physical positions of the coded data in the supplied byte domain.
    pub range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Header {
    Sequence(SequenceHeader),
    Group(GroupHeader),
    Picture(PictureHeader),
    Extension(Extension),
    UserData(Payload),
    Slice(Payload),
    Reserved(Payload),
    SequenceEnd,
    SequenceError,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.1",semantics="Table 6-1")]
#[wire_transient(start_code_prefix, doc = "Byte-aligned prefix 00 00 01.")]
#[wire_transient(
    zero_bit,
    doc = "Alignment and zero stuffing up to the next start code."
)]
#[wire_scope(sequence_header, doc = "Base parameters from the sequence header.")]
#[wire_scope(
    group_of_pictures_header,
    doc = "Group time code and prediction boundary."
)]
#[wire_scope(picture_header, doc = "Picture type and temporal reference.")]
#[wire_scope(extension, doc = "Extension identified by its first four bits.")]
#[wire_scope(slice, doc = "Coded slice with this vertical position.")]
#[wire_scope(user_data, doc = "Application-specific bytes.")]
#[wire_scope(reserved, doc = "Reserved start-code payload.")]
pub struct Unit {
    #[wire(values=StartCode)]
    /// Video-layer value immediately following the fixed prefix.
    pub start_code: StartCode,
    #[wire(skip)]
    /// Physical positions of the coded data in the supplied byte domain.
    pub range: Range<usize>,
    #[wire(skip)]
    pub header: Header,
}

fn header_bits<C: ByteCursor>(
    c: &mut C,
    scope: wire_codec::ScopeSpec,
    size: usize,
    read: impl FnOnce(&mut C::MsbSlice) -> VideoResult<Header>,
) -> VideoResult<Header> {
    c.msb_bits(scope, size, |b| {
        let header = read(b)?;
        start::padding(b, Unit::F.zero_bit)?;
        Ok(header)
    })
}

impl Unit {
    fn read(c: &mut impl ByteCursor, offset: usize, previous: Option<&Self>) -> VideoResult<Self> {
        let f = Self::F;
        start::prefix(c, f.start_code_prefix)?;
        let code = c.try_map_u8(f.start_code, StartCode::try_from)?;
        let size = start::payload_bytes(c)?;
        let body = offset + start::HEADER_BYTES;
        let end = body + size;
        let mut raw = |scope| {
            c.scope(scope, |c| {
                if size == 0 && matches!(code, StartCode::Slice(_)) {
                    return Err(VideoError::Missing {
                        syntax: "slice data",
                    });
                }
                if size != 0 {
                    c.advance(Payload::F.range, size)?;
                }
                Ok::<_, VideoError>(Payload { range: body..end })
            })
        };
        let header = match code {
            StartCode::Slice(_) => Header::Slice(raw(f.slice)?),
            StartCode::UserData => Header::UserData(raw(f.user_data)?),
            StartCode::Reserved(_) => Header::Reserved(raw(f.reserved)?),
            StartCode::SequenceEnd | StartCode::SequenceError => {
                let zeroes = c.peek_prefix_len(size, |v| v == 0);
                if zeroes != 0 {
                    c.advance(f.zero_bit, zeroes)?;
                }
                if zeroes != size {
                    c.try_map_u8(f.zero_bit, |v| Err::<(), _>(invalid("zero_bit", v)))?;
                }
                if code == StartCode::SequenceEnd {
                    Header::SequenceEnd
                } else {
                    Header::SequenceError
                }
            }
            StartCode::SequenceHeader => header_bits(c, f.sequence_header, size, |b| {
                SequenceHeader::read(b).map(Header::Sequence)
            })?,
            StartCode::Group => header_bits(c, f.group_of_pictures_header, size, |b| {
                GroupHeader::read(b).map(Header::Group)
            })?,
            StartCode::Picture => header_bits(c, f.picture_header, size, |b| {
                PictureHeader::read(b).map(Header::Picture)
            })?,
            StartCode::Extension => {
                let base = previous.and_then(|unit| match &unit.header {
                    Header::Sequence(base) => Some(base),
                    _ => None,
                });
                header_bits(c, f.extension, size, |b| {
                    Extension::read(b, body..end, base).map(Header::Extension)
                })?
            }
        };
        Ok(Self {
            start_code: code,
            range: offset..end,
            header,
        })
    }
}

/// One bounded collection of start-code units. Configuration records
/// may omit all picture data and inter samples may omit the sequence.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012,syntax="6.2.2",semantics="6.3.2")]
#[wire_scope(bitstream, doc = "The complete bounded record in transmission order.")]
#[wire_transient(leading_zero, doc = "Zero octets preceding the first prefix.")]
#[wire_scope(
    unit,
    doc = "One byte-aligned video start code and its bounded payload."
)]
pub struct Headers {
    #[wire(skip)]
    units: Vec<Unit>,
}

impl Headers {
    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    /// Header pairs in transmission order. Do not combine a later extension
    /// with a stale or incomplete header from another access unit.
    pub fn sequences(&self) -> impl Iterator<Item = Sequence<'_>> {
        self.units
            .windows(2)
            .filter_map(|pair| match (&pair[0].header, &pair[1].header) {
                (
                    Header::Sequence(header),
                    Header::Extension(Extension {
                        data: ExtensionData::Sequence(extension),
                        ..
                    }),
                ) => Some(Sequence { header, extension }),
                _ => None,
            })
    }
}

impl WireDecode for Headers {
    type Error = VideoError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> VideoResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for Headers {
    type Error = VideoError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> VideoResult<Self> {
        c.scope(Self::F.bitstream, |c| {
            let units = start::units(c, Self::F.leading_zero, Self::F.unit, Unit::read)?;
            Ok(Self { units })
        })
    }
}

// Normative Annex B tables are checked at constant evaluation.
const fn codebook<T: Copy, const N: usize>(codes: &[(&str, T)]) -> wire_codec::VlcTable<T, N> {
    match wire_codec::VlcTable::try_new(codes) {
        Ok(book) => book,
        Err(_) => panic!("invalid H.262 codebook"),
    }
}

// Picture and slice headers use the same flag-delimited extra octets.
fn extra_information(
    b: &mut impl BitCursor,
    bit: FieldSpec,
    scope: ScopeSpec,
    information: FieldSpec,
    resource: &'static str,
) -> VideoResult<Vec<u8>> {
    const MAX_EXTRA: usize = 4096;
    let mut out = Vec::new();
    while b.bit(bit)? {
        if out.len() == MAX_EXTRA {
            return Err(b.field_error(
                bit,
                VideoError::Limit {
                    resource,
                    limit: MAX_EXTRA,
                },
            ));
        }
        let value = b.scope_indexed(scope, out.len() as u32, |b| b.u8_bits(information, 8))?;
        out.push(value);
    }
    Ok(out)
}
