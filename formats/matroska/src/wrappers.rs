//! Keep codec payloads and content transformations separate. These
//! records describe the wrappers without interpreting protected data.
use std::{collections::BTreeSet, ops::Range};

use wire_codec::{ByteCursor, WireSchema};

use crate::{MatroskaError as Error, Result, fields::*};

#[derive(WireSchema)]
#[wire(name = "matroska_content_encoding")]
#[wire_transient(content_encoding_order)]
#[wire_transient(content_encoding_scope)]
#[wire_transient(content_encoding_type)]
#[wire_transient(content_comp_algo)]
#[wire_transient(content_comp_settings)]
#[wire_transient(content_enc_algo)]
#[wire_transient(content_enc_key_id)]
#[wire_transient(aes_settings_cipher_mode)]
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

#[derive(WireSchema)]
#[wire(name = "matroska_block_more")]
#[wire_transient(block_add_id)]
#[wire_transient(block_additional)]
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
                default_uint(p, f.block_add_id, id, 1, |n| n != 0)?,
            ),
            0xa5 => {
                p.advance(f.block_additional, r.len())?;
                once(&mut data, id, base + r.start..base + r.end)
            }
            _ => extension(p),
        })?;
        items.push(Addition {
            id: key.unwrap_or(1),
            data: required(data, 0xa5)?,
        });
        Ok(())
    })?;
    if items.is_empty() {
        return Err(Error::Missing { id: 0xa6 });
    }
    Ok(items)
}
