//! H.266 V4 §§7.4.3.8 and 7.4.8. An override of a disabled PPS
//! infers an enabled filter, with no disabled bit in the PH or SH.
//! oxideav-h266 0.0.14 infers the opposite, omits the offsets and
//! unconditionally disables the filter if the PPS disabled it.
//! It also leaves PH chroma offsets at zero when they should inherit
//! the signalled luma offsets. The PPS inheritance path handles both.
use super::DecodeError;
use crate::{VvcAccessUnit, access::VvcSliceHeader};

type Offsets = [Option<i32>; 6];

fn offsets<T>(au: &VvcAccessUnit<T>, slice: &VvcSliceHeader) -> Option<Offsets> {
    let ph = au.picture_header();
    if ph.ph_deblocking_params_present_flag == Some(true) {
        if ph.ph_deblocking_filter_disabled_flag == Some(true)
            || (ph.ph_deblocking_filter_disabled_flag == Some(false)
                && ph.ph_luma_beta_offset_div2 == Some(0)
                && ph.ph_luma_tc_offset_div2 == Some(0))
        {
            return None;
        }
        return Some([
            ph.ph_luma_beta_offset_div2,
            ph.ph_luma_tc_offset_div2,
            ph.ph_cb_beta_offset_div2,
            ph.ph_cb_tc_offset_div2,
            ph.ph_cr_beta_offset_div2,
            ph.ph_cr_tc_offset_div2,
        ]);
    }
    let sh = &slice.controls;
    (sh.sh_deblocking_params_present_flag == Some(true)).then_some([
        sh.sh_luma_beta_offset_div2,
        sh.sh_luma_tc_offset_div2,
        sh.sh_cb_beta_offset_div2,
        sh.sh_cb_tc_offset_div2,
        sh.sh_cr_beta_offset_div2,
        sh.sh_cr_tc_offset_div2,
    ])
}

pub(super) fn check<T>(au: &VvcAccessUnit<T>) -> Result<(), DecodeError> {
    if au.config().picture().dbf_suffix_bits.is_some()
        && au
            .slices()
            .windows(2)
            .any(|pair| offsets(au, &pair[0]) != offsets(au, &pair[1]))
    {
        return Err(DecodeError::Unsupported("per-slice deblocking overrides"));
    }
    Ok(())
}

#[cfg(feature = "decode")]
pub(super) use view::{encode, rbsp};

#[cfg(feature = "decode")]
mod view {
    use std::borrow::Cow;

    use bytes::{Bytes, BytesMut};
    use wire_codec::{
        BitRead, BitWrite, MsbBitWriter, RbspBitCursor, RbspByteCursor, WireEncode,
        ebsp::{escape_rbsp_to_ebsp_into, unescape_ebsp_to_rbsp},
        inspect::{OwnedRbspBitReader, TracedBitSource},
    };

    use super::{VvcAccessUnit, offsets};
    use crate::{VvcCodecError, VvcCodecResult, VvcNalUnit, VvcNaluType};

    pub(in crate::decode) fn encode<T>(
        au: &VvcAccessUnit<T>,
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

    pub(in crate::decode) fn rbsp<'a, T>(
        au: &VvcAccessUnit<T>,
        nal: &'a VvcNalUnit,
        slice: usize,
    ) -> VvcCodecResult<Cow<'a, [u8]>> {
        let Some((mut header, data)) = rewrite(au, nal, slice)? else {
            return Ok(unescape_ebsp_to_rbsp(nal.payload()));
        };
        header.extend_from_slice(&unescape_ebsp_to_rbsp(data));
        Ok(Cow::Owned(header))
    }

    // Move the common override into the PPS injected for this picture.
    // The backend then inherits the exact signalled offsets, including
    // inferred chroma values. No original NAL or Wire position is changed.
    fn rewrite<'a, T>(
        au: &VvcAccessUnit<T>,
        nal: &'a VvcNalUnit,
        index: usize,
    ) -> VvcCodecResult<Option<(Vec<u8>, &'a [u8])>> {
        let pps = au.config().picture();
        let Some(pps_suffix) = pps.dbf_suffix_bits else {
            return Ok(None);
        };
        let ty = nal.header().nal_unit_type;
        let (suffix, data_bits) = match ty {
            VvcNaluType::PpsNut => (Some(pps_suffix), 0),
            VvcNaluType::PhNut => (au.picture_header().dbf_suffix_bits, 0),
            _ if ty.is_vcl() => {
                let slice = au.slices().get(index).ok_or_else(inconsistent)?;
                (slice.controls.dbf_suffix_bits, slice.unparsed_rbsp_bits)
            }
            _ => return Ok(None),
        };
        let (Some(suffix), Some(values)) = (suffix, offsets(au, &au.slices()[0])) else {
            return Ok(None);
        };
        let disabled = pps.pps_deblocking_filter_disabled_flag == Some(true);
        let mut source = OwnedRbspBitReader::new(nal.payload().as_ref());
        let total = source.remaining_rbsp_bits()?;
        let head = total.checked_sub(data_bits).ok_or_else(inconsistent)?;
        let info = u32::from(ty == VvcNaluType::PpsNut && pps.pps_dbf_info_in_ph_flag.is_some());
        let prefix = total
            .checked_sub(suffix.get() + 1 + info)
            .ok_or_else(inconsistent)?;
        let mut out = MsbBitWriter::new();
        source.with_rbsp_bytes((head / 8) as usize, |source| -> VvcCodecResult<()> {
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
                        [pps.pps_luma_beta_offset_div2, pps.pps_luma_tc_offset_div2],
                    )?;
                }
                for value in values.into_iter().flatten() {
                    out.write_se(value.into())?;
                }
            } else {
                // Only an enabled PPS carries an explicit PH disabled bit.
                source.skip_bits(u32::from(!disabled))?;
                skip_offsets(source, values)?;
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
        VvcCodecError::picture("inconsistent deblocking header boundary")
    }

    fn skip_offsets<const N: usize>(
        source: &mut impl BitRead,
        values: [Option<i32>; N],
    ) -> VvcCodecResult<()> {
        let mut coded = MsbBitWriter::new();
        for value in values.into_iter().flatten() {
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
}
