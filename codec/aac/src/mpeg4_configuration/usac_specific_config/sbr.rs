use super::super::sbr_header::{BsHeaderExtra1, BsHeaderExtra2};
use crate::errors::AACCodecResult;
use wire_codec::{BitCursor, BitEncode, BitWrite, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 14", semantics = "6.1.10")]
pub struct SbrConfig {
    /// Enable the harmonic transposer.
    pub harmonic_sbr: bool,
    /// Inverse temporal envelope shaping.
    pub bs_inter_tes: bool,
    /// Predictive vector coding.
    pub bs_pvc: bool,
    /// Defaults referenced by in-band SBR headers.
    pub sbr_dflt_header: DefaultHeader,
}

impl SbrConfig {
    pub(super) fn read(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        let f = &Self::F;
        Ok(Self {
            harmonic_sbr: b.bit(f.harmonic_sbr)?,
            bs_inter_tes: b.bit(f.bs_inter_tes)?,
            bs_pvc: b.bit(f.bs_pvc)?,
            sbr_dflt_header: b.scope(f.sbr_dflt_header, DefaultHeader::read)?,
        })
    }

    pub(super) fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bit(self.harmonic_sbr);
        w.write_bit(self.bs_inter_tes);
        w.write_bit(self.bs_pvc);
        self.sbr_dflt_header.write(w)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 15", semantics = "6.1.11")]
#[wire_transient(
    dflt_header_extra1,
    doc = "Explicit SBR frequency and noise defaults follow."
)]
#[wire_transient(
    dflt_header_extra2,
    doc = "Explicit SBR limiter and smoothing defaults follow."
)]
pub struct DefaultHeader {
    /// Start frequency code.
    pub dflt_start_freq: u8,
    /// Stop frequency code.
    pub dflt_stop_freq: u8,
    /// Explicit values for the first group, using the shared SBR syntax.
    pub extra1: Option<BsHeaderExtra1>,
    /// Explicit values for the second group.
    pub extra2: Option<BsHeaderExtra2>,
}

impl DefaultHeader {
    fn read(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        let f = &Self::F;
        let dflt_start_freq = b.u8_bits(f.dflt_start_freq, 4)?;
        let dflt_stop_freq = b.u8_bits(f.dflt_stop_freq, 4)?;
        let group1 = b.bit(f.dflt_header_extra1)?;
        let group2 = b.bit(f.dflt_header_extra2)?;
        Ok(Self {
            dflt_start_freq,
            dflt_stop_freq,
            extra1: group1
                .then(|| b.scope(f.extra1, BsHeaderExtra1::decode_bits_cursor))
                .transpose()?,
            extra2: group2
                .then(|| b.scope(f.extra2, BsHeaderExtra2::decode_bits_cursor))
                .transpose()?,
        })
    }

    fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bits(4, self.dflt_start_freq.into())?;
        w.write_bits(4, self.dflt_stop_freq.into())?;
        w.write_bit(self.extra1.is_some());
        w.write_bit(self.extra2.is_some());
        if let Some(value) = self.extra1 {
            value.encode_bits(w)?;
        }
        if let Some(value) = self.extra2 {
            value.encode_bits(w)?;
        }
        Ok(())
    }
}
