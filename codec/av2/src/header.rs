//! AV2 §5.2.2 and §6.2.2. There is no AV1 forbidden bit or size-present flag.

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    kind::Av2ObuType,
};

const TLAYER_BITS: u32 = 2;
const MLAYER_BITS: u32 = 3;
const XLAYER_BITS: u32 = 5;
const TYPE_BITS: u32 = 5;
const EXTENSION_FLAG: u8 = 1 << (TYPE_BITS + TLAYER_BITS);

/// Applies to all extended layers. An explicit global OBU must use the base temporal and embedded layers.
pub const GLOBAL_XLAYER_ID: u8 = (1 << XLAYER_BITS) - 1;

/// Fields present only when obu_header_extension_flag is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "obu_header_extension", spec = media_standards::AV2, syntax = "5.2.2", semantics = "6.2.2")]
struct Extension {
    /// Embedded layer of this OBU.
    #[wire(domain = Identifier)]
    obu_mlayer_id: u8,
    /// Extended layer identifier, with 31 applying to all extended layers.
    #[wire(domain = Identifier)]
    obu_xlayer_id: u8,
}

/// One- or two-byte AV2 header. Absence of the extension has type-dependent defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "obu_header", spec = media_standards::AV2, syntax = "5.2.2", semantics = "6.2.2")]
#[wire_scope(bits, doc = "First header byte, in MSB-first transmission order.")]
#[wire_transient(
    obu_header_extension_flag,
    domain = Flag,
    doc = "Set for explicit embedded and extended layer IDs. Clear to infer both from the OBU type."
)]
pub struct Av2ObuHeader {
    /// Payload syntax selector from Table 6.1.
    #[wire(values = Av2ObuType)]
    pub obu_type: Av2ObuType,
    /// Temporal layer of this OBU.
    #[wire(domain = Identifier)]
    obu_tlayer_id: u8,
    /// Optional embedded and extended layer identifiers.
    #[wire(rename = "obu_header_extension", domain = Structure)]
    extension: Option<Extension>,
}

impl Av2ObuHeader {
    /// Use the implicit layer identifiers for this OBU type.
    pub const fn new(obu_type: Av2ObuType) -> Self {
        Self {
            obu_type,
            obu_tlayer_id: 0,
            extension: None,
        }
    }

    /// Explicitly preserve the presence or absence of the (embedded, extended) layer pair.
    pub fn try_new(
        obu_type: Av2ObuType,
        tlayer_id: u8,
        extension: Option<(u8, u8)>,
    ) -> Av2CodecResult<Self> {
        let header = Self {
            obu_type,
            obu_tlayer_id: tlayer_id,
            extension: extension.map(|(obu_mlayer_id, obu_xlayer_id)| Extension {
                obu_mlayer_id,
                obu_xlayer_id,
            }),
        };
        header.validate()?;
        Ok(header)
    }

    pub const fn has_extension(self) -> bool {
        self.extension.is_some()
    }

    pub const fn encoded_len(self) -> usize {
        if self.has_extension() { 2 } else { 1 }
    }

    pub const fn tlayer_id(self) -> u8 {
        self.obu_tlayer_id
    }

    pub const fn mlayer_id(self) -> u8 {
        match self.extension {
            Some(ext) => ext.obu_mlayer_id,
            None => 0,
        }
    }

    pub const fn xlayer_id(self) -> u8 {
        match self.extension {
            Some(ext) => ext.obu_xlayer_id,
            None if self.obu_type.requires_global() => GLOBAL_XLAYER_ID,
            None => 0,
        }
    }

    fn check_temporal(kind: Av2ObuType, id: u8) -> Av2CodecResult<u8> {
        if id >= 1 << TLAYER_BITS || (kind.requires_base_temporal() && id != 0) {
            return Err(Av2CodecError::invalid("obu_tlayer_id", id));
        }
        Ok(id)
    }

    fn check_embedded(kind: Av2ObuType, id: u8) -> Av2CodecResult<u8> {
        if id >= 1 << MLAYER_BITS
            || ((kind.requires_base_layer() || kind.requires_global()) && id != 0)
        {
            return Err(Av2CodecError::invalid("obu_mlayer_id", id));
        }
        Ok(id)
    }

    fn check_extended(kind: Av2ObuType, temporal: u8, embedded: u8, id: u8) -> Av2CodecResult<u8> {
        let global = id == GLOBAL_XLAYER_ID;
        if id > GLOBAL_XLAYER_ID
            || (kind.requires_global() && !global)
            || (global && (!kind.allows_global() || temporal != 0 || embedded != 0))
        {
            return Err(Av2CodecError::invalid("obu_xlayer_id", id));
        }
        Ok(id)
    }

    pub(crate) fn validate(self) -> Av2CodecResult<()> {
        Self::check_temporal(self.obu_type, self.tlayer_id())?;
        Self::check_embedded(self.obu_type, self.mlayer_id())?;
        Self::check_extended(
            self.obu_type,
            self.tlayer_id(),
            self.mlayer_id(),
            self.xlayer_id(),
        )?;
        Ok(())
    }
}

impl WireInspect for Av2ObuHeader {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Av2CodecResult<Self> {
        let f = Self::F;
        let (has_extension, obu_type, obu_tlayer_id) =
            c.msb_fields::<1, _, _, Av2CodecError, _>(f.bits, |b| {
                let ext = b.bit(f.obu_header_extension_flag)?;
                let kind =
                    b.try_map_bits(f.obu_type, TYPE_BITS, |v| Av2ObuType::try_from(v as u8))?;
                let temporal = b.try_map_bits(f.obu_tlayer_id, TLAYER_BITS, |v| {
                    Self::check_temporal(kind, v as u8)
                })?;
                Ok((ext, kind, temporal))
            })?;
        let extension = if has_extension {
            let fields = Extension::F;
            Some(c.msb_fields::<1, _, _, Av2CodecError, _>(f.extension, |b| {
                let obu_mlayer_id = b.try_map_bits(fields.obu_mlayer_id, MLAYER_BITS, |v| {
                    Self::check_embedded(obu_type, v as u8)
                })?;
                let obu_xlayer_id = b.try_map_bits(fields.obu_xlayer_id, XLAYER_BITS, |v| {
                    Self::check_extended(obu_type, obu_tlayer_id, obu_mlayer_id, v as u8)
                })?;
                Ok(Extension {
                    obu_mlayer_id,
                    obu_xlayer_id,
                })
            })?)
        } else {
            None
        };
        Ok(Self {
            obu_type,
            obu_tlayer_id,
            extension,
        })
    }
}

impl WireDecode for Av2ObuHeader {
    type Error = Av2CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Av2CodecResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Av2ObuHeader {
    type Error = Av2CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Av2CodecResult<()> {
        self.validate()?;
        let extension_bit = if self.has_extension() {
            EXTENSION_FLAG
        } else {
            0
        };
        writer
            .write_u8(extension_bit | (self.obu_type.as_u8() << TLAYER_BITS) | self.obu_tlayer_id);
        if let Some(ext) = self.extension {
            writer.write_u8((ext.obu_mlayer_id << XLAYER_BITS) | ext.obu_xlayer_id);
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
