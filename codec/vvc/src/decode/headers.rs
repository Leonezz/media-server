//! Private header views for the pinned oxideav-h266 decoder. The access-unit
//! parser owns all syntax and supplies logical RBSP boundaries. Apply
//! only required inference fixes in source order, before either decoder.
//! Coded subsets and wire inspection always use the original NALs.
use std::borrow::Cow;

use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitRead, BitWrite, MsbBitWriter, RbspBitCursor, RbspByteCursor, WireEncode,
    ebsp::{escape_rbsp_to_ebsp_into, unescape_ebsp_to_rbsp},
    inspect::{OwnedRbspBitReader, TracedBitSource},
};

use super::{CodedPicture, deblocking};
use crate::{VvcCodecError, VvcCodecResult, VvcNalUnit, VvcNaluType};

pub(super) fn encode<T>(
    au: &CodedPicture<'_, T>,
    nal: &VvcNalUnit,
    slice: usize,
) -> VvcCodecResult<Bytes> {
    let Some((header, data)) = rewrite(au, nal, slice)? else {
        return nal.encode_to_bytes();
    };
    let mut out = BytesMut::with_capacity(nal.encoded_len());
    out.extend_from_slice(&nal.header().to_bytes()?);
    escape_rbsp_to_ebsp_into(&header, &mut out);
    out.extend_from_slice(data);
    Ok(out.freeze())
}

pub(super) fn rbsp<'a, T>(
    au: &CodedPicture<'_, T>,
    nal: &'a VvcNalUnit,
    slice: usize,
) -> VvcCodecResult<Cow<'a, [u8]>> {
    let Some((mut header, data)) = rewrite(au, nal, slice)? else {
        return Ok(unescape_ebsp_to_rbsp(nal.payload()));
    };
    header.extend_from_slice(&unescape_ebsp_to_rbsp(data));
    Ok(Cow::Owned(header))
}

// Both fixes can apply to the same PPS. Positions and lengths are
// measured in the source RBSP even after an earlier insertion.
fn rewrite<'a, T>(
    au: &CodedPicture<'_, T>,
    nal: &'a VvcNalUnit,
    index: usize,
) -> VvcCodecResult<Option<(Vec<u8>, &'a [u8])>> {
    let pps = au.config().picture();
    let ty = nal.header().nal_unit_type;
    let delta = if ty == VvcNaluType::PpsNut {
        pps.grid
            .as_ref()
            .and_then(|grid| grid.tile_delta_suffix_bits)
    } else {
        None
    };
    if pps.dbf_suffix_bits.is_none() && delta.is_none() {
        return Ok(None);
    }
    let (suffix, data_bits, current) = match ty {
        VvcNaluType::PpsNut => (pps.dbf_suffix_bits, 0, None),
        VvcNaluType::PhNut => (au.picture_header().dbf_suffix_bits, 0, None),
        _ if ty.is_vcl() => {
            let slice = au.slices().get(index).ok_or_else(inconsistent)?;
            (
                slice.controls.dbf_suffix_bits,
                slice.unparsed_rbsp_bits,
                Some(slice),
            )
        }
        _ => return Ok(None),
    };
    let dbf = suffix.zip(deblocking::replacement(au, current));
    if dbf.is_none() && delta.is_none() {
        return Ok(None);
    }
    let mut source = OwnedRbspBitReader::new(nal.payload().as_ref());
    let total = source.remaining_rbsp_bits()?;
    let head = total.checked_sub(data_bits).ok_or_else(inconsistent)?;
    let mut out = MsbBitWriter::new();
    source.with_rbsp_bytes((head / 8) as usize, |source| -> VvcCodecResult<()> {
        // §7.3.2.5 signals pps_tile_idx_delta_present_flag only for
        // more than two slices. The backend also reads it for two.
        if let Some(delta) = delta {
            copy(
                source,
                &mut out,
                total.checked_sub(delta.get()).ok_or_else(inconsistent)?,
            )?;
            out.write_bit(false);
        }
        // Move common offsets into this picture's injected PPS and
        // let each PH or SH inherit them, including chroma inference.
        if let Some((suffix, values)) = dbf {
            let disabled = pps.pps_deblocking_filter_disabled_flag == Some(true);
            let info =
                u32::from(ty == VvcNaluType::PpsNut && pps.pps_dbf_info_in_ph_flag.is_some());
            let values = if pps.pps_chroma_tool_offsets_present_flag {
                &values[..]
            } else {
                &values[..2]
            };
            let prefix = total
                .checked_sub(suffix.get() + 1 + info)
                .and_then(|n| n.checked_sub(source.logical_bits_read()))
                .ok_or_else(inconsistent)?;
            copy(source, &mut out, prefix)?;
            if source.read_bit()? != (ty != VvcNaluType::PpsNut || disabled) {
                return Err(inconsistent());
            }
            out.write_bit(false);
            if ty == VvcNaluType::PpsNut {
                copy(source, &mut out, info)?;
                if !disabled {
                    skip_offsets(
                        source,
                        &[
                            pps.pps_luma_beta_offset_div2.unwrap_or(0),
                            pps.pps_luma_tc_offset_div2.unwrap_or(0),
                        ],
                    )?;
                }
                for &value in values {
                    out.write_se(value.into())?;
                }
            } else {
                // Only an enabled PPS carries an explicit PH disabled bit.
                source.skip_bits(u32::from(!disabled))?;
                skip_offsets(source, values)?;
            }
        }
        let tail = source.rbsp_data_bits()?.ok_or_else(inconsistent)?;
        copy(source, &mut out, tail)?;
        source.skip_bits(source.remaining_rbsp_bits()?)?;
        out.write_rbsp_trailing_bits();
        Ok(())
    })?;
    // Both alignment markers end in a nonzero byte. No escape crosses
    // this boundary, so all entry offsets still address the very same
    // original EBSP subsets, including terminal cabac_zero_word escapes.
    let data = &nal.payload()[source.wire_pos(0).byte as usize..];
    Ok(Some((out.into_vec(), data)))
}

fn inconsistent() -> VvcCodecError {
    VvcCodecError::picture("inconsistent backend header boundary")
}

fn skip_offsets(source: &mut impl BitRead, values: &[i32]) -> VvcCodecResult<()> {
    let mut coded = MsbBitWriter::new();
    for &value in values {
        coded.write_se(value.into())?;
    }
    Ok(source.skip_bits(coded.bits_written() as u32)?)
}

fn copy(b: &mut impl BitRead, out: &mut MsbBitWriter, mut n: u32) -> VvcCodecResult<()> {
    while n != 0 {
        let width = n.min(u64::BITS);
        out.write_bits(width, b.read_bits(width)?)?;
        n -= width;
    }
    Ok(())
}
