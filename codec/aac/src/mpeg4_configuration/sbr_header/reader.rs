use wire_codec::{BitCursor, BitDecode, BitRead, BitReadCursor, WireCodecError};

use crate::errors::AACCodecError;

use super::{BsHeaderExtra1, BsHeaderExtra2, SbrHeader};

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
        let bs_header_extra_1 = b.bit(f.bs_header_extra_1)?;
        let bs_header_extra_2 = b.bit(f.bs_header_extra_2)?;
        let extra1 = if bs_header_extra_1 {
            Some(b.scope(f.extra1, BsHeaderExtra1::decode_bits_cursor)?)
        } else {
            None
        };
        let extra2 = if bs_header_extra_2 {
            Some(b.scope(f.extra2, BsHeaderExtra2::decode_bits_cursor)?)
        } else {
            None
        };
        Ok(Self {
            bs_amp_res,
            bs_start_freq,
            bs_stop_freq,
            bs_xover_band,
            bs_reserved,
            bs_header_extra_1,
            bs_header_extra_2,
            extra1,
            extra2,
        })
    }
}
