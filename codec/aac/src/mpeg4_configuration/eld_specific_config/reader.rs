use super::{
    ADDITIONAL_ESCAPE, DownscaleInfo, ELDSpecificConfig, EldExtData, ExtensionBudget,
    ExtensionBytes, ExtensionType, LENGTH_ESCAPE, LdSbr, LdSpatialConfig, SamplingFrequency,
    SamplingFrequencyIndex,
};
use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::sbr_header::SbrHeader,
};
use wire_codec::{BitCursor, BitDecodeWith, BitInspectWith, BitRead, BitReadCursor};

impl BitDecodeWith<u8> for ELDSpecificConfig {
    type Error = AACCodecError;
    fn decode_bits_with<R: BitRead + ?Sized>(reader: &mut R, layout: u8) -> AACCodecResult<Self> {
        Self::decode_traced_bits_with(&mut BitReadCursor::new(reader), layout)
    }
}

impl BitInspectWith<u8> for ELDSpecificConfig {
    type Error = AACCodecError;
    fn decode_traced_bits_with<C: BitCursor>(b: &mut C, layout: u8) -> AACCodecResult<Self> {
        let f = &Self::F;
        let frame_length_flag = b.bit(f.frame_length_flag)?;
        let aac_section_data_resilience_flag = b.bit(f.aac_section_data_resilience_flag)?;
        let aac_scalefactor_data_resilience_flag = b.bit(f.aac_scalefactor_data_resilience_flag)?;
        let aac_spectral_data_resilience_flag = b.bit(f.aac_spectral_data_resilience_flag)?;
        let ld_sbr = if b.bit(f.ld_sbr_present_flag)? {
            let count =
                LdSbr::header_count(layout).map_err(|e| b.field_error(f.ld_sbr_present_flag, e))?;
            Some(b.scope(f.ld_sbr, |b| LdSbr::read(b, count))?)
        } else {
            None
        };
        let mut eld_ext_data = Vec::new();
        let mut budget = ExtensionBudget::default();
        while let Some(record) =
            b.scope_indexed(f.eld_extension, eld_ext_data.len() as u32, |b| {
                let kind =
                    b.try_map_bits(f.eld_ext_type, 4, |v| ExtensionType::try_from(v as u8))?;
                if kind == ExtensionType::End {
                    return Ok::<_, AACCodecError>(None);
                }
                budget
                    .check_kind(kind)
                    .map_err(|e| b.field_error(f.eld_ext_type, e))?;
                let mut field = f.eld_ext_len;
                let mut length = usize::from(b.u8_bits(field, 4)?);
                if length == LENGTH_ESCAPE {
                    field = f.eld_ext_len_add;
                    let extra = usize::from(b.u8_bits(field, 8)?);
                    length += extra;
                    if extra == ADDITIONAL_ESCAPE {
                        field = f.eld_ext_len_add_add;
                        length += usize::from(b.u16_bits(field, 16)?);
                    }
                }
                budget
                    .consume(kind, length)
                    .map_err(|e| b.field_error(field, e))?;
                let data = match kind {
                    ExtensionType::End => unreachable!("termination handled above"),
                    ExtensionType::Saoc => EldExtData::Saoc(ExtensionBytes::read(b, length)?),
                    ExtensionType::Surround => {
                        EldExtData::Surround(b.scope(f.ld_spatial_specific_config, |c| {
                            LdSpatialConfig::read(c, length)
                        })?)
                    }
                    ExtensionType::Downscale => EldExtData::Downscale(
                        b.scope(f.downscale_info, |c| DownscaleInfo::read(c, length))?,
                    ),
                    ExtensionType::Reserved(code) => EldExtData::Reserved {
                        code,
                        data: ExtensionBytes::read(b, length)?,
                    },
                };
                Ok(Some(data))
            })?
        {
            eld_ext_data.push(record);
        }
        Ok(Self {
            frame_length_flag,
            aac_section_data_resilience_flag,
            aac_scalefactor_data_resilience_flag,
            aac_spectral_data_resilience_flag,
            ld_sbr,
            eld_ext_data,
        })
    }
}

impl LdSbr {
    fn read(b: &mut impl BitCursor, count: usize) -> AACCodecResult<Self> {
        let f = &Self::F;
        let ld_sbr_sampling_rate = b.bit(f.ld_sbr_sampling_rate)?;
        let ld_sbr_crc_flag = b.bit(f.ld_sbr_crc_flag)?;
        let mut ld_sbr_header = Vec::with_capacity(count);
        for i in 0..count {
            ld_sbr_header.push(b.scope_indexed(
                f.ld_sbr_header,
                i as u32,
                SbrHeader::decode_bits_cursor,
            )?);
        }
        Ok(Self {
            ld_sbr_sampling_rate,
            ld_sbr_crc_flag,
            ld_sbr_header,
        })
    }
}

impl ExtensionBytes {
    pub(super) fn read(b: &mut impl BitCursor, len: usize) -> AACCodecResult<Self> {
        let f = &Self::F;
        // Unaligned octets. Never preallocate an escaped length on a
        // truncated record. Still trace the first incomplete octet.
        let mut other_byte = if b.has_bits(len * 8) {
            Vec::with_capacity(len)
        } else {
            Vec::new()
        };
        for index in 0..len {
            other_byte
                .push(b.scope_indexed(f.octet, index as u32, |b| b.u8_bits(f.other_byte, 8))?);
        }
        Ok(Self { other_byte })
    }
}

pub(super) fn frequency_index(value: u64) -> AACCodecResult<SamplingFrequencyIndex> {
    match SamplingFrequencyIndex::try_from(value as u8)? {
        SamplingFrequencyIndex::Reserved(_) => {
            Err(AACCodecError::InvalidSyntax("reserved ELD frequency index"))
        }
        index => Ok(index),
    }
}

pub(super) fn frequency_payload(
    b: &mut impl BitCursor,
    index: SamplingFrequencyIndex,
    explicit: wire_codec::FieldSpec,
) -> AACCodecResult<SamplingFrequency> {
    let rate = SamplingFrequency::read_payload(b, index, explicit)?;
    if rate.clock_hz().is_none() {
        return Err(b.field_error(
            explicit,
            AACCodecError::InvalidSyntax("zero ELD sampling frequency"),
        ));
    }
    Ok(rate)
}

impl DownscaleInfo {
    fn read(b: &mut impl BitCursor, length: usize) -> AACCodecResult<Self> {
        let f = &Self::F;
        let index = b.try_map_bits(f.downscaled_sampling_frequency_index, 4, frequency_index)?;
        if (index == SamplingFrequencyIndex::Escape) != (length == 4) {
            return Err(b.field_error(
                f.downscaled_sampling_frequency_index,
                AACCodecError::InvalidSyntax("downscale frequency does not fit extension"),
            ));
        }
        let downscaled_sampling_frequency =
            frequency_payload(b, index, f.downscaled_sampling_frequency)?;
        b.try_map_bits(f.fill_nibble, 4, |v| match v {
            0 => Ok(()),
            _ => Err(AACCodecError::InvalidSyntax(
                "nonzero ELD downscale fill bits",
            )),
        })?;
        Ok(Self {
            downscaled_sampling_frequency,
        })
    }
}
