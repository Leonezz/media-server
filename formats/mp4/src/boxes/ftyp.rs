use bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{errors::Mp4FormatError, fourcc::FourCC};

/// ISO/IEC 14496-12 §4.3 `FileTypeBox` (`ftyp` payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTypeBox {
    pub major_brand: FourCC,
    pub minor_version: u32,
    pub compatible_brands: Vec<FourCC>,
}

impl FileTypeBox {
    pub fn has_compatible_brand(&self, brand: FourCC) -> bool {
        self.major_brand == brand || self.compatible_brands.contains(&brand)
    }
}

impl WireDecode for FileTypeBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let major_brand = FourCC::new(reader.read_array::<4>()?);
        let minor_version = reader.read_u32_be()?;
        if !reader.remaining().is_multiple_of(4) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::FTYP,
                field: "compatible_brands",
                reason: "trailing non-4-byte-aligned compatible brands".to_owned(),
            });
        }
        let mut compatible_brands = Vec::with_capacity(reader.remaining() / 4);
        while reader.has_remaining() {
            compatible_brands.push(FourCC::new(reader.read_array::<4>()?));
        }
        Ok(Self {
            major_brand,
            minor_version,
            compatible_brands,
        })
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
