use wire_codec::{BitCursor, BitDecode, BitRead, BitReadCursor, FieldSpec, WireCodecError};

use crate::errors::AACCodecError;

use super::{BsHeaderExtra1, BsHeaderExtra2, SbrHeader};

// The two presence bits precede both groups in AAC, USAC configuration
// and in-band USAC headers. Omitted groups reset to their specified defaults.
pub(crate) fn read_header_extras(
    b: &mut impl BitCursor,
    flag1: FieldSpec,
    flag2: FieldSpec,
    group1: FieldSpec,
    group2: FieldSpec,
) -> Result<(Option<BsHeaderExtra1>, Option<BsHeaderExtra2>), WireCodecError> {
    let first = b.bit(flag1)?;
    let second = b.bit(flag2)?;
    Ok((
        first
            .then(|| b.scope(group1, BsHeaderExtra1::decode_bits_cursor))
            .transpose()?,
        second
            .then(|| b.scope(group2, BsHeaderExtra2::decode_bits_cursor))
            .transpose()?,
    ))
}

impl BitDecode for BsHeaderExtra1 {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self::decode_bits_cursor(&mut BitReadCursor::new(reader))?)
    }
}
impl BsHeaderExtra1 {
    pub(crate) fn decode_bits_cursor(b: &mut impl BitCursor) -> Result<Self, WireCodecError> {
        let f = &Self::F;
        let bs_freq_scale = b.u8_bits(f.bs_freq_scale, 2)?;
        let bs_alter_scale = b.bit(f.bs_alter_scale)?;
        let bs_noise_bands = b.u8_bits(f.bs_noise_bands, 2)?;
        Ok(Self {
            bs_freq_scale,
            bs_alter_scale,
            bs_noise_bands,
        })
    }
}

impl BitDecode for BsHeaderExtra2 {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self::decode_bits_cursor(&mut BitReadCursor::new(reader))?)
    }
}
impl BsHeaderExtra2 {
    pub(crate) fn decode_bits_cursor(b: &mut impl BitCursor) -> Result<Self, WireCodecError> {
        let f = &Self::F;
        let bs_limiter_bands = b.u8_bits(f.bs_limiter_bands, 2)?;
        let bs_limiter_gains = b.u8_bits(f.bs_limiter_gains, 2)?;
        let bs_interpol_freq = b.bit(f.bs_interpol_freq)?;
        let bs_smoothing_mode = b.bit(f.bs_smoothing_mode)?;
        Ok(Self {
            bs_limiter_bands,
            bs_limiter_gains,
            bs_interpol_freq,
            bs_smoothing_mode,
        })
    }
}

impl BitDecode for SbrHeader {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Ok(Self::decode_bits_cursor(&mut BitReadCursor::new(reader))?)
    }
}
impl SbrHeader {
    pub(crate) fn decode_bits_cursor(b: &mut impl BitCursor) -> Result<Self, WireCodecError> {
        let f = &Self::F;
        let bs_amp_res = b.bit(f.bs_amp_res)?;
        let bs_start_freq = b.u8_bits(f.bs_start_freq, 4)?;
        let bs_stop_freq = b.u8_bits(f.bs_stop_freq, 4)?;
        let bs_xover_band = b.u8_bits(f.bs_xover_band, 3)?;
        let bs_reserved = b.u8_bits(f.bs_reserved, 2)?;
        let (extra1, extra2) = read_header_extras(
            b,
            f.bs_header_extra_1,
            f.bs_header_extra_2,
            f.extra1,
            f.extra2,
        )?;
        Ok(Self {
            bs_amp_res,
            bs_start_freq,
            bs_stop_freq,
            bs_xover_band,
            bs_reserved,
            extra1,
            extra2,
        })
    }
}
