//! Keep codec payloads and content transformations separate. These
//! records describe the wrappers without interpreting protected data.
use std::{collections::BTreeSet, ops::Range};

use wire_codec::{ByteCursor, WireSchema};

use crate::{MatroskaError as Error, Result, fields::*};

const ENCODING: u32 = 0x6240;
const ORDER: u32 = 0x5031;
const SCOPE: u32 = 0x5032;
const KIND: u32 = 0x5033;
const COMPRESSION: u32 = 0x5034;
const ENCRYPTION: u32 = 0x5035;
const COMP_ALGO: u32 = 0x4254;
const COMP_SETTINGS: u32 = 0x4255;
const ENC_ALGO: u32 = 0x47e1;
const ENC_KEY_ID: u32 = 0x47e2;
const AES_SETTINGS: u32 = 0x47e7;
const CIPHER_MODE: u32 = 0x47e8;
const BLOCK_MORE: u32 = 0xa6;
const ADD_ID: u32 = 0xee;
const ADDITIONAL: u32 = 0xa5;

/// Offsets of the list, compression settings and key identifiers all refer
/// to the enclosing TrackEntry body. No encoded data is copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentEncodings {
    pub range: Range<usize>,
    /// Source order. The decoding order is carried by each entry.
    pub items: Vec<ContentEncoding>,
}

/// RFC 9559 Table 21. Preserve additional scope bits for later registrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodingScope(u64);
impl EncodingScope {
    pub const FRAMES: u64 = 1;
    pub const CODEC_PRIVATE: u64 = 2;
    pub const NEXT_ENCODING: u64 = 4;
    pub const fn bits(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodingType {
    Compression,
    Encryption,
    Other(u64),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionAlgorithm {
    Zlib,
    Bzip2,
    Lzo1x,
    HeaderStripping,
    Other(u64),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptionAlgorithm {
    Unencrypted,
    Des,
    TripleDes,
    Twofish,
    Blowfish,
    Aes,
    Other(u64),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CipherMode {
    Ctr,
    Cbc,
    Other(u64),
}

// RFC 9559 Tables 22, 23, 24 and 26 define extensible registries.
impl From<u64> for EncodingType {
    fn from(value: u64) -> Self {
        match value {
            0 => Self::Compression,
            1 => Self::Encryption,
            n => Self::Other(n),
        }
    }
}
impl From<u64> for CompressionAlgorithm {
    fn from(value: u64) -> Self {
        match value {
            0 => Self::Zlib,
            1 => Self::Bzip2,
            2 => Self::Lzo1x,
            3 => Self::HeaderStripping,
            n => Self::Other(n),
        }
    }
}
impl From<u64> for EncryptionAlgorithm {
    fn from(value: u64) -> Self {
        match value {
            0 => Self::Unencrypted,
            1 => Self::Des,
            2 => Self::TripleDes,
            3 => Self::Twofish,
            4 => Self::Blowfish,
            5 => Self::Aes,
            n => Self::Other(n),
        }
    }
}
impl From<u64> for CipherMode {
    fn from(value: u64) -> Self {
        match value {
            1 => Self::Ctr,
            2 => Self::Cbc,
            n => Self::Other(n),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1.31")]
#[wire(name = "matroska_content_encoding")]
pub struct ContentEncoding {
    #[wire(
        rename = "content_encoding_order",
        semantics = "5.1.4.1.31.2",
        doc = "Position in the encoding chain, undone in descending order during decoding."
    )]
    pub order: u64,
    #[wire(
        rename = "content_encoding_scope",
        semantics = "5.1.4.1.31.3",
        doc = "Bit mask specifying whether the encoding covers frame data, codec initialization data or another encoding."
    )]
    pub scope: EncodingScope,
    #[wire(
        rename = "content_encoding_type",
        semantics = "5.1.4.1.31.4",
        doc = "Selects compression or encryption for this transformation."
    )]
    pub kind: EncodingType,
    #[wire(
        semantics = "5.1.4.1.31.5",
        doc = "Compression algorithm and parameters."
    )]
    pub compression: Option<Compression>,
    #[wire(
        semantics = "5.1.4.1.31.8",
        doc = "Encryption parameters, ignored for compression."
    )]
    pub encryption: Option<Encryption>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="matroska_compression",spec=media_standards::RFC9559,syntax="5.1.4.1.31.5")]
pub struct Compression {
    #[wire(
        rename = "content_comp_algo",
        semantics = "5.1.4.1.31.6",
        doc = "Compression method applied to the selected data."
    )]
    pub algorithm: CompressionAlgorithm,
    #[wire(
        rename = "content_comp_settings",
        semantics = "5.1.4.1.31.7",
        doc = "Method-specific compression parameters, including stripped header bytes when applicable."
    )]
    pub settings: Option<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="matroska_encryption",spec=media_standards::RFC9559,syntax="5.1.4.1.31.8")]
pub struct Encryption {
    #[wire(
        rename = "content_enc_algo",
        semantics = "5.1.4.1.31.9",
        doc = "Encryption algorithm used for the selected data."
    )]
    pub algorithm: EncryptionAlgorithm,
    #[wire(
        rename = "content_enc_key_id",
        semantics = "5.1.4.1.31.10",
        doc = "Opaque identifier of the key associated with this encryption."
    )]
    pub key_id: Option<Range<usize>>,
    #[wire(
        rename = "aes_settings_cipher_mode",
        semantics = "5.1.4.1.31.12",
        doc = "Block cipher mode used for AES encryption."
    )]
    pub cipher_mode: Option<CipherMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.3.5.2.1")]
#[wire(name = "matroska_block_more")]
pub struct Addition {
    #[wire(
        rename = "block_add_id",
        semantics = "5.1.3.5.2.3",
        doc = "Identifies the mapping that defines the interpretation of the additional block data."
    )]
    pub id: u64,
    #[wire(
        rename = "block_additional",
        semantics = "5.1.3.5.2.2",
        doc = "Supplementary bytes associated with the block and identified by BlockAddID."
    )]
    pub data: Range<usize>,
}

impl Addition {
    /// RFC 9559 §5.1.3.5.2.3. The default ID is reserved for the codec.
    pub const CODEC_ID: u64 = 1;
}

pub(super) fn encodings(
    c: &mut impl ByteCursor,
    context: &mut Children,
) -> Result<Vec<ContentEncoding>> {
    let mut orders = BTreeSet::new();
    let mut items = Vec::new();
    context.read(c, |id, _, v, child| {
        if id != ENCODING {
            return child.extension(v);
        }
        let entry = encoding(v, child)?;
        if !orders.insert(entry.order) {
            return Err(Error::Duplicate { id: ORDER });
        }
        items.push(entry);
        Ok(())
    })?;
    if items.is_empty() {
        return Err(Error::Missing { id: ENCODING });
    }
    Ok(items)
}

fn encoding(c: &mut impl ByteCursor, context: &mut Children) -> Result<ContentEncoding> {
    let f = ContentEncoding::F;
    let (mut order, mut scope, mut kind, mut comp, mut enc) = (None, None, None, None, None);
    context.read(c, |id, _, v, child| match id {
        ORDER => once(&mut order, id, unsigned(v, f.order, id)?),
        SCOPE => once(
            &mut scope,
            id,
            EncodingScope(default_uint(v, f.scope, id, EncodingScope::FRAMES, |n| {
                n > 0
            })?),
        ),
        KIND => once(&mut kind, id, EncodingType::from(unsigned(v, f.kind, id)?)),
        COMPRESSION => once(
            &mut comp,
            id,
            v.scope(f.compression, |v| compression(v, child))?,
        ),
        ENCRYPTION => once(
            &mut enc,
            id,
            v.scope(f.encryption, |v| encryption(v, child))?,
        ),
        _ => child.extension(v),
    })?;
    let kind = kind.unwrap_or(EncodingType::Compression);
    // A declaration may follow its settings. Check the complete combination
    // only after all siblings have been visited.
    match kind {
        EncodingType::Compression if comp.is_none() => {
            return Err(Error::Missing { id: COMPRESSION });
        }
        EncodingType::Encryption if enc.is_none() => return Err(Error::Missing { id: ENCRYPTION }),
        EncodingType::Encryption if comp.is_some() => {
            return Err(Error::Unexpected { id: COMPRESSION });
        }
        _ => {}
    }
    Ok(ContentEncoding {
        order: order.unwrap_or(0),
        scope: scope.unwrap_or(EncodingScope(EncodingScope::FRAMES)),
        kind,
        compression: comp,
        encryption: enc,
    })
}

fn compression(c: &mut impl ByteCursor, context: &mut Children) -> Result<Compression> {
    let f = Compression::F;
    let (mut algo, mut settings) = (None, None);
    context.read(c, |id, r, p, child| match id {
        COMP_ALGO => once(
            &mut algo,
            id,
            CompressionAlgorithm::from(unsigned(p, f.algorithm, id)?),
        ),
        COMP_SETTINGS => {
            p.advance(f.settings, r.len())?;
            once(&mut settings, id, child.range(r.len()))
        }
        _ => child.extension(p),
    })?;
    Ok(Compression {
        algorithm: algo.unwrap_or(CompressionAlgorithm::Zlib),
        settings,
    })
}

fn encryption(c: &mut impl ByteCursor, context: &mut Children) -> Result<Encryption> {
    let f = Encryption::F;
    let (mut algo, mut key_id, mut mode) = (None, None, None);
    context.read(c, |id, r, p, child| match id {
        ENC_ALGO => once(
            &mut algo,
            id,
            EncryptionAlgorithm::from(unsigned(p, f.algorithm, id)?),
        ),
        ENC_KEY_ID => {
            p.advance(f.key_id, r.len())?;
            once(&mut key_id, id, child.range(r.len()))
        }
        AES_SETTINGS => {
            let mut cipher_mode = None;
            child.read(p, |id, _, a, setting| match id {
                CIPHER_MODE => once(
                    &mut cipher_mode,
                    id,
                    CipherMode::from(uint(a, f.cipher_mode, id, |n| n > 0)?),
                ),
                _ => setting.extension(a),
            })?;
            once(&mut mode, id, required(cipher_mode, CIPHER_MODE)?)
        }
        _ => child.extension(p),
    })?;
    let algorithm = algo.unwrap_or(EncryptionAlgorithm::Unencrypted);
    if algorithm != EncryptionAlgorithm::Aes && mode.is_some() {
        return Err(Error::Unexpected { id: AES_SETTINGS });
    }
    Ok(Encryption {
        algorithm,
        key_id,
        cipher_mode: mode,
    })
}

pub(super) fn additions(c: &mut impl ByteCursor, context: &mut Children) -> Result<Vec<Addition>> {
    let f = Addition::F;
    let mut items = Vec::new();
    context.read(c, |id, _, v, child| {
        if id != BLOCK_MORE {
            return child.extension(v);
        }
        let (mut key, mut data) = (None, None);
        child.read(v, |id, r, p, entry| match id {
            ADD_ID => once(
                &mut key,
                id,
                default_uint(p, f.id, id, Addition::CODEC_ID, |n| n != 0)?,
            ),
            ADDITIONAL => {
                p.advance(f.data, r.len())?;
                once(&mut data, id, entry.range(r.len()))
            }
            _ => entry.extension(p),
        })?;
        items.push(Addition {
            id: key.unwrap_or(Addition::CODEC_ID),
            data: required(data, ADDITIONAL)?,
        });
        Ok(())
    })?;
    if items.is_empty() {
        return Err(Error::Missing { id: BLOCK_MORE });
    }
    Ok(items)
}
