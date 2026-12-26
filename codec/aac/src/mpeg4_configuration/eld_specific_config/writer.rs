use super::{
    ADDITIONAL_ESCAPE, DownscaleInfo, ELDSpecificConfig, EldExtData, ExtensionBudget,
    ExtensionType, LENGTH_ESCAPE, LdSbr, SamplingFrequencyIndex,
};
use crate::errors::{AACCodecError, AACCodecResult};
use wire_codec::{BitEncode, BitWrite};

impl BitEncode for ELDSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> AACCodecResult<()> {
        let mut budget = ExtensionBudget::default();
        for record in &self.eld_ext_data {
            budget.check_kind(record.kind())?;
            budget.consume(record.kind(), record.byte_len())?;
        }
        writer.write_bit(self.frame_length_flag);
        writer.write_bit(self.aac_section_data_resilience_flag);
        writer.write_bit(self.aac_scalefactor_data_resilience_flag);
        writer.write_bit(self.aac_spectral_data_resilience_flag);
        writer.write_bit(self.ld_sbr.is_some());
        if let Some(ld_sbr) = self.ld_sbr.as_ref() {
            ld_sbr.encode_bits(writer)?;
        }
        for item in &self.eld_ext_data {
            item.write(writer)?;
        }
        writer.write_bits(4, u8::from(ExtensionType::End).into())?;
        Ok(())
    }
}

impl EldExtData {
    fn byte_len(&self) -> usize {
        match self {
            Self::Saoc(bytes) | Self::Reserved { data: bytes, .. } => bytes.other_byte.len(),
            Self::Surround(config) => config.byte_len(),
            Self::Downscale(info) => info.byte_len(),
        }
    }

    fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bits(4, u8::from(self.kind()).into())?;
        let len = self.byte_len();
        w.write_bits(4, len.min(LENGTH_ESCAPE) as u64)?;
        if len >= LENGTH_ESCAPE {
            let extra = len - LENGTH_ESCAPE;
            w.write_bits(8, extra.min(ADDITIONAL_ESCAPE) as u64)?;
            if extra >= ADDITIONAL_ESCAPE {
                w.write_bits(16, (extra - ADDITIONAL_ESCAPE) as u64)?;
            }
        }
        match self {
            Self::Saoc(bytes) | Self::Reserved { data: bytes, .. } => {
                w.write_bytes(&bytes.other_byte)?
            }
            Self::Surround(config) => config.write(w)?,
            Self::Downscale(info) => info.write(w)?,
        }
        Ok(())
    }
}

impl BitEncode for LdSbr {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> AACCodecResult<()> {
        writer.write_bit(self.ld_sbr_sampling_rate);
        writer.write_bit(self.ld_sbr_crc_flag);
        for header in &self.ld_sbr_header {
            header.encode_bits(writer)?;
        }
        Ok(())
    }
}

pub(super) fn write_frequency(
    w: &mut (impl BitWrite + ?Sized),
    index: SamplingFrequencyIndex,
    explicit: Option<u32>,
) -> AACCodecResult<()> {
    if (index == SamplingFrequencyIndex::Escape) != explicit.is_some()
        || index.resolve(explicit).is_none()
    {
        return Err(AACCodecError::InvalidSyntax(
            "inconsistent ELD sampling frequency",
        ));
    }
    w.write_bits(4, u8::from(index).into())?;
    if let Some(hz) = explicit {
        w.write_bits(24, hz.into())?;
    }
    Ok(())
}

impl DownscaleInfo {
    fn byte_len(&self) -> usize {
        if self.downscaled_sampling_frequency.is_some() {
            4
        } else {
            1
        }
    }

    fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        write_frequency(
            w,
            self.downscaled_sampling_frequency_index,
            self.downscaled_sampling_frequency,
        )?;
        w.write_bits(4, 0)?;
        Ok(())
    }
}
