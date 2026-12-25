use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{errors::Mp4FormatError, fourcc::FourCC};

/// `FileTypeBox` (`ftyp` payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ftyp", spec = media_standards::ISO_14496_12_2026, syntax = "5.2.2")]
pub struct FileTypeBox {
    /// Primary 4-character brand identifier describing the best-use file specification.
    #[wire(fourcc)]
    pub major_brand: FourCC,
    /// Informative integer version associated with major_brand.
    pub minor_version: u32,
    /// Sequential 4-character brand identifiers (indexed from 0) to the end of the box listing compatible specifications.
    #[wire(fourcc)]
    pub compatible_brands: Vec<FourCC>,
}

impl FileTypeBox {
    pub fn has_compatible_brand(&self, brand: FourCC) -> bool {
        self.major_brand == brand || self.compatible_brands.contains(&brand)
    }
}

impl WireInspect for FileTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let major_brand = FourCC::from_be_u32(c.u32_be(f.major_brand)?);
        let minor_version = c.u32_be(f.minor_version)?;
        if !c.remaining().is_multiple_of(4) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::FTYP,
                field: "compatible_brands",
                reason: "trailing non-4-byte-aligned compatible brands".to_owned(),
            });
        }
        let mut compatible_brands = Vec::with_capacity(c.remaining() / 4);
        let mut idx = 0u32;
        while c.has_remaining() {
            compatible_brands.push(FourCC::from_be_u32(
                c.u32_be_indexed(f.compatible_brands, idx)?,
            ));
            idx = idx.saturating_add(1);
        }
        Ok(Self {
            major_brand,
            minor_version,
            compatible_brands,
        })
    }
}

impl WireDecode for FileTypeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for FileTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(self.major_brand.as_bytes());
        writer.write_u32_be(self.minor_version);
        for brand in &self.compatible_brands {
            writer.write_slice(brand.as_bytes());
        }
        Ok(())
    }
}
