//! MPEG-4 ADTS output for one delimited AAC access unit at a time.
//! The fixed header is a projection of ASC. Validate it before changing a
//! track, then bind the variable header to the bytes that will be written.

use std::fmt;

use bytes::Bytes;
use wire_codec::{BitEncode, BitWrite, ByteWriter, MsbBitReader, MsbBitWriter, WireEncode};

use super::{AdtsFrame, AdtsHeader};
use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::{
        audio_specific_config::{
            AudioSpecificConfig, SpecificConfig,
            sampling_frequency_index::{KnownFrequencyIndex, SamplingFrequency},
        },
        program_config_element::{ObjectType, ProgramConfigElement},
    },
    raw_data_block::{ElementKind, RawDataBlockPrefix},
};

/// Checked fixed fields and any in-band program required by ADTS.
/// ISO/IEC 14496-3 §1.A.4.3 and §4.5.1.
#[derive(Clone)]
pub struct AdtsConfig {
    profile: ObjectType,
    frequency: KnownFrequencyIndex,
    channels: Channels,
}

#[derive(Clone)]
enum Channels {
    Indexed(u8),
    Program(Bytes),
}

impl fmt::Debug for AdtsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdtsConfig")
            .field("profile", &self.profile)
            .field("frequency", &self.frequency)
            .field("channel_configuration", &self.channel_configuration())
            .finish()
    }
}

impl TryFrom<&AudioSpecificConfig> for AdtsConfig {
    type Error = AACCodecError;

    fn try_from(asc: &AudioSpecificConfig) -> AACCodecResult<Self> {
        if !RawDataBlockPrefix::matches_config(asc) {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS only supports AAC audio object types 1..=4",
            ));
        }
        let profile = ObjectType::try_from(u8::from(asc.audio_object_type) - 1)?;
        let SpecificConfig::Ga(ga) = &asc.specific_config else {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS requires a GA configuration",
            ));
        };
        // An ADTS receiver reconstructs three zero GA flags. In particular,
        // the header has no way to select a 960-sample transform.
        if ga.frame_length_flag {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS requires 1024-sample AAC blocks",
            ));
        }
        if ga.depends_on_core_coder || ga.core_coder_delay.is_some() {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS cannot signal a core coder dependency",
            ));
        }
        if ga.has_extension() || ga.layer_nr.is_some() || asc.ep_config.is_some() {
            return Err(AACCodecError::InvalidSyntax(
                "unsupported GA configuration for ADTS",
            ));
        }
        asc.sbr_frequency()?;
        let frequency = asc.sampling_frequency.as_indexed().ok_or_else(|| {
            if let SamplingFrequency::Reserved(_) = asc.sampling_frequency {
                AACCodecError::UnknownAACSamplingFrequencyIndex(
                    asc.sampling_frequency.index().into(),
                )
            } else {
                AACCodecError::InvalidSyntax("ADTS cannot represent explicit sampling frequency")
            }
        })?;
        let channels = match (asc.channel_configuration, &ga.program_config_element) {
            (1..=7, None) => Channels::Indexed(asc.channel_configuration),
            (0, Some(pce)) => {
                super::check_program(profile, frequency, pce)?;
                Channels::Program(encode_program(pce)?)
            }
            (8.., _) => {
                return Err(AACCodecError::InvalidSyntax(
                    "ADTS channel configuration exceeds 3-bit range",
                ));
            }
            _ => {
                return Err(AACCodecError::InvalidSyntax(
                    "inconsistent ADTS program configuration",
                ));
            }
        };
        Ok(Self {
            profile,
            frequency,
            channels,
        })
    }
}

fn encode_program(pce: &ProgramConfigElement) -> AACCodecResult<Bytes> {
    // The alignment inside the PCE is relative to the raw block. Copying its
    // ASC bytes would put the comment length at the wrong bit offset.
    let mut writer = MsbBitWriter::new();
    writer.write_bits(
        RawDataBlockPrefix::ID_BITS,
        ElementKind::ProgramConfig as u64,
    )?;
    pce.encode_bits(&mut writer)?;
    Ok(writer.into_bytes())
}

impl AdtsConfig {
    fn channel_configuration(&self) -> u8 {
        match self.channels {
            Channels::Indexed(index) => index,
            Channels::Program(_) => 0,
        }
    }

    pub(super) fn header(&self, raw_len: usize) -> AACCodecResult<AdtsHeader> {
        if raw_len == 0 {
            return Err(AACCodecError::InvalidSyntax("empty ADTS raw data block"));
        }
        let aac_frame_length = AdtsHeader::LEN
            .checked_add(raw_len)
            .filter(|&len| len <= AdtsHeader::MAX_FRAME_LEN)
            .ok_or(AACCodecError::InvalidSyntax(
                "ADTS frame length exceeds 13-bit limit",
            ))?;
        Ok(AdtsHeader {
            id: false,
            protection_absent: true,
            profile: self.profile.into(),
            sampling_frequency_index: self.frequency,
            private_bit: false,
            channel_configuration: self.channel_configuration(),
            original_copy: false,
            home: false,
            copyright_identification_bit: false,
            copyright_identification_start: false,
            aac_frame_length,
            adts_buffer_fullness: AdtsHeader::VBR_FULLNESS,
            number_of_raw_data_blocks_in_frame: 0,
        })
    }

    /// Write a raw AAC block, or preserve an already framed ADTS access unit
    /// only when its exact boundary and fixed fields match the active track.
    /// A syncword cannot begin a coded AAC element (its first ID is ID_END).
    pub fn encode_access_unit(&self, unit: &[u8], out: &mut ByteWriter<'_>) -> AACCodecResult<()> {
        if AdtsHeader::has_syncword(unit) {
            let frame = AdtsFrame::parse(unit)?;
            let h = frame.header;
            if h.aac_frame_length != unit.len()
                || h.profile != u8::from(self.profile)
                || h.sampling_frequency_index != self.frequency
                || h.channel_configuration != self.channel_configuration()
            {
                return Err(AACCodecError::InvalidSyntax(
                    "ADTS frame and output configuration disagree",
                ));
            }
            if let Channels::Program(pce) = &self.channels {
                let payload = &unit[h.payload_offset()..];
                let first = if h.block_count() > 1 && !h.protection_absent {
                    &payload[..frame.protected_len(0)]
                } else {
                    payload
                };
                if !first.starts_with(pce) {
                    return Err(AACCodecError::InvalidSyntax(
                        "ADTS frame lacks the configured program",
                    ));
                }
            }
            out.write_slice(unit);
            return Ok(());
        }
        let prefix = self.program_prefix(unit)?;
        let len = prefix
            .len()
            .checked_add(unit.len())
            .ok_or(AACCodecError::InvalidSyntax("ADTS frame length overflow"))?;
        let header = self.header(len)?;
        out.transaction(|w| {
            header.encode(w)?;
            w.write_slice(prefix);
            w.write_slice(unit);
            Ok(())
        })
    }

    fn program_prefix(&self, raw: &[u8]) -> AACCodecResult<&[u8]> {
        let Channels::Program(pce) = &self.channels else {
            return Ok(&[]);
        };
        if raw.starts_with(pce) {
            return Ok(&[]);
        }
        if RawDataBlockPrefix::read_kind(&mut MsbBitReader::new(raw))? == ElementKind::ProgramConfig
        {
            return Err(AACCodecError::InvalidSyntax(
                "AAC block and configured program disagree",
            ));
        }
        Ok(pce)
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::*;

    fn encode(config: &AdtsConfig, raw: &[u8]) -> Vec<u8> {
        let mut out = BytesMut::new();
        config
            .encode_access_unit(raw, &mut ByteWriter::new(&mut out))
            .unwrap();
        out.to_vec()
    }

    fn rejected(config: &AdtsConfig, raw: &[u8]) {
        let mut out = BytesMut::from(&b"prior"[..]);
        assert!(
            config
                .encode_access_unit(raw, &mut ByteWriter::new(&mut out))
                .is_err()
        );
        assert_eq!(out.as_ref(), b"prior");
    }

    #[test]
    fn the_fixed_header_cannot_drop_ga_flags() {
        for bytes in [[0x09, 0x94], [0x11, 0x94], [0x21, 0x94]] {
            let asc = AudioSpecificConfig::parse(&bytes).unwrap();
            assert_eq!(asc.core_samples_per_frame(), Some(960));
            assert!(AdtsConfig::try_from(&asc).is_err());
            assert!(AdtsHeader::from_asc(&asc, 3).is_err());
        }
        for raw in [&[0x11, 0x92, 0, 0][..], &[0x11, 0x91, 0]] {
            let asc = AudioSpecificConfig::parse(raw).unwrap();
            assert!(AdtsConfig::try_from(&asc).is_err());
        }
        for bytes in [[0x09, 0x90], [0x11, 0x90], [0x19, 0x90], [0x21, 0x90]] {
            let asc = AudioSpecificConfig::parse(&bytes).unwrap();
            let config = AdtsConfig::try_from(&asc).unwrap();
            assert!(config.header(0).is_err());
            assert!(config.header(usize::MAX).is_err());
            let framed = encode(&config, &[0xe0]);
            let h = AdtsFrame::parse(&framed).unwrap().header;
            assert_eq!(h.audio_specific_config(), Some(bytes));
            assert_eq!(encode(&config, &framed), framed);
        }
    }

    // 48 kHz, one SCE. The ASC PCE starts at bit 16, while in a raw block
    // it follows a three-bit ID. The two comment bytes check both alignments.
    const ASC: &[u8] = &[0x19, 0x80, 8, 0xc4, 0, 0, 0, 2, b'x', b'y'];
    const PROGRAM: &[u8] = &[0xa1, 0x18, 0x80, 0, 0, 0, 2, b'x', b'y'];
    const BLOCK: &[u8] = &[0x01, 0x68, 0x20, 0x07];

    #[test]
    fn signals_the_asc_program_once_and_counts_it_in_the_frame_length() {
        let asc = AudioSpecificConfig::parse(ASC).unwrap();
        let config = AdtsConfig::try_from(&asc).unwrap();
        let raw = [PROGRAM, BLOCK].concat();
        let expected = [&[0xff, 0xf1, 0x8c, 0, 2, 0x9f, 0xfc][..], &raw].concat();
        for input in [BLOCK, &raw, &expected] {
            let bytes = encode(&config, input);
            assert_eq!(bytes, expected);
            let parsed = AdtsFrame::parse(&bytes).unwrap();
            let h = parsed.header;
            assert_eq!(
                h.audio_specific_config_with_pce(&bytes[h.payload_offset()..])
                    .unwrap()
                    .as_deref(),
                Some(ASC)
            );
        }
        assert!(!format!("{config:?}").contains("xy"));
        let max = AdtsHeader::MAX_FRAME_LEN - AdtsHeader::LEN - PROGRAM.len();
        assert_eq!(
            encode(&config, &vec![0; max]).len(),
            AdtsHeader::MAX_FRAME_LEN
        );
        rejected(&config, &vec![0; max + 1]);
        let mut wrong = raw;
        wrong[0] ^= 2; // a different element_instance_tag
        rejected(&config, &wrong);
        rejected(&config, &expected[..expected.len() - 1]);
        rejected(&config, &[]);
        let mut incompatible = asc;
        incompatible.channel_configuration = 1;
        assert!(AdtsConfig::try_from(&incompatible).is_err());
        incompatible.channel_configuration = 0;
        incompatible.audio_object_type = crate::mpeg4_configuration::audio_specific_config::audio_object_type::AudioObjectType::AACLC;
        assert!(AdtsConfig::try_from(&incompatible).is_err());
    }

    #[test]
    fn a_framed_unit_must_match_the_plan_and_end_at_the_declared_boundary() {
        let asc = AudioSpecificConfig::parse(&[0x19, 0x88]).unwrap();
        let config = AdtsConfig::try_from(&asc).unwrap();
        let framed = encode(&config, BLOCK);
        for (index, mask) in [(2, 0x40), (2, 0x04), (3, 0xc0)] {
            let mut wrong = framed.clone();
            wrong[index] ^= mask;
            rejected(&config, &wrong);
        }
        rejected(&config, &[0xff, 0xf1]);
        rejected(&config, &[framed.as_slice(), BLOCK].concat());
        rejected(&config, &[]);
    }
}
