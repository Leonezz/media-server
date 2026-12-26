//! Keep codec payloads and content transformations separate. These
//! records describe the wrappers without interpreting protected data.
use std::{collections::BTreeSet, ops::Range};

use wire_codec::{ByteCursor, WireSchema};

use crate::{MatroskaError as Error, Result, fields::*};

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.4.1.31")]
#[wire(name = "matroska_content_encoding")]
#[wire_transient(
    content_encoding_order,
    semantics = "5.1.4.1.31.2",
    doc = "Position in the encoding chain, undone in descending order during decoding."
)]
#[wire_transient(
    content_encoding_scope,
    semantics = "5.1.4.1.31.3",
    doc = "Bit mask specifying whether the encoding covers frame data, codec initialization data or another encoding."
)]
#[wire_transient(
    content_encoding_type,
    semantics = "5.1.4.1.31.4",
    doc = "Selects compression or encryption for this transformation."
)]
#[wire_transient(
    content_comp_algo,
    semantics = "5.1.4.1.31.6",
    doc = "Compression method applied to the selected data."
)]
#[wire_transient(
    content_comp_settings,
    semantics = "5.1.4.1.31.7",
    doc = "Method-specific compression parameters, including stripped header bytes when applicable."
)]
#[wire_transient(
    content_enc_algo,
    semantics = "5.1.4.1.31.9",
    doc = "Encryption algorithm used for the selected data."
)]
#[wire_transient(
    content_enc_key_id,
    semantics = "5.1.4.1.31.10",
    doc = "Opaque identifier of the key associated with this encryption."
)]
#[wire_transient(
    aes_settings_cipher_mode,
    semantics = "5.1.4.1.31.12",
    doc = "Block cipher mode used for AES encryption."
)]
struct Encoding;

pub(super) fn encodings(c: &mut impl ByteCursor, max: u8) -> Result<()> {
    let mut orders = BTreeSet::new();
    children(c, max, |id, _, v| {
        if id != 0x6240 {
            return extension(v);
        }
        let order = encoding(v, max)?;
        if !orders.insert(order) {
            return Err(Error::Duplicate { id: 0x5031 });
        }
        Ok(())
    })?;
    if orders.is_empty() {
        return Err(Error::Missing { id: 0x6240 });
    }
    Ok(())
}

fn encoding(c: &mut impl ByteCursor, max: u8) -> Result<u64> {
    let f = Encoding::F;
    let (mut order, mut scope, mut kind, mut comp, mut enc) = (None, None, None, None, None);
    children(c, max, |id, _, v| match id {
        0x5031 => once(&mut order, id, unsigned(v, f.content_encoding_order, id)?),
        0x5032 => once(
            &mut scope,
            id,
            default_uint(v, f.content_encoding_scope, id, 1, |n| n > 0)?,
        ),
        0x5033 => once(&mut kind, id, unsigned(v, f.content_encoding_type, id)?),
        0x5034 => {
            once(&mut comp, id, ())?;
            children(v, max, |id, _, p| {
                match id {
                    0x4254 => {
                        unsigned(p, f.content_comp_algo, id)?;
                    }
                    0x4255 => p.advance(f.content_comp_settings, p.remaining())?,
                    _ => extension(p)?,
                }
                Ok(())
            })
        }
        0x5035 => {
            once(&mut enc, id, ())?;
            children(v, max, |id, _, p| {
                match id {
                    0x47e1 => {
                        unsigned(p, f.content_enc_algo, id)?;
                    }
                    0x47e2 => p.advance(f.content_enc_key_id, p.remaining())?,
                    0x47e7 => children(p, max, |id, _, a| {
                        if id != 0x47e8 {
                            return extension(a);
                        }
                        uint(a, f.aes_settings_cipher_mode, id, |n| n > 0)?;
                        Ok(())
                    })?,
                    _ => extension(p)?,
                }
                Ok(())
            })
        }
        _ => extension(v),
    })?;
    Ok(order.unwrap_or(0))
}

/// The byte range refers to the enclosing BlockGroup body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addition {
    pub id: u64,
    pub data: Range<usize>,
}

impl Addition {
    /// RFC 9559 §5.1.3.5.2.3. The default ID is reserved for the codec.
    pub const CODEC_ID: u64 = 1;
}

#[derive(WireSchema)]
#[wire(spec = media_standards::RFC9559, syntax = "5.1.3.5.2.1")]
#[wire(name = "matroska_block_more")]
#[wire_transient(
    block_add_id,
    semantics = "5.1.3.5.2.3",
    doc = "Identifies the mapping that defines the interpretation of the additional block data."
)]
#[wire_transient(
    block_additional,
    semantics = "5.1.3.5.2.2",
    doc = "Supplementary bytes associated with the block and identified by BlockAddID."
)]
struct More;

pub(super) fn additions(c: &mut impl ByteCursor, max: u8, offset: usize) -> Result<Vec<Addition>> {
    let f = More::F;
    let mut items = Vec::new();
    children(c, max, |id, range, v| {
        if id != 0xa6 {
            return extension(v);
        }
        let base = offset + range.start;
        let (mut key, mut data) = (None, None);
        children(v, max, |id, r, p| match id {
            0xee => once(
                &mut key,
                id,
                default_uint(p, f.block_add_id, id, Addition::CODEC_ID, |n| n != 0)?,
            ),
            0xa5 => {
                p.advance(f.block_additional, r.len())?;
                once(&mut data, id, base + r.start..base + r.end)
            }
            _ => extension(p),
        })?;
        items.push(Addition {
            id: key.unwrap_or(Addition::CODEC_ID),
            data: required(data, 0xa5)?,
        });
        Ok(())
    })?;
    if items.is_empty() {
        return Err(Error::Missing { id: 0xa6 });
    }
    Ok(items)
}
