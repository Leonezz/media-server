use wire_codec::{BitDecode, BitRead};

use crate::errors::AACCodecError;

use super::{CelpBWSenhHeader, CelpHeader, ExcitationMode, MPEExciationMode};

impl BitDecode for MPEExciationMode {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let mpe_configuration = reader.read_u8(5)?;
        let num_enh_layers = reader.read_u8(2)?;
        let bandwidth_scalability_mode = reader.read_bit()?;
        Ok(Self {
            mpe_configuration,
            num_enh_layers,
            bandwidth_scalability_mode,
        })
    }
}

impl BitDecode for CelpHeader {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let excitation_mode = ExcitationMode::from(reader.read_bit()?);
        let sample_rate_mode = reader.read_bit()?;
        let fine_rate_control = reader.read_bit()?;
        let rpe_configuration = if excitation_mode == ExcitationMode::RPE {
            Some(reader.read_u8(3)?)
        } else {
            None
        };
        let mpe_exciation_mode = if excitation_mode == ExcitationMode::MPE {
            Some(MPEExciationMode::decode_bits(reader)?)
        } else {
            None
        };
        Ok(Self {
            excitation_mode,
            sample_rate_mode: sample_rate_mode.into(),
            fine_rate_control: fine_rate_control.into(),
            rpe_configuration,
            mpe_exciation_mode,
        })
    }
}

impl BitDecode for CelpBWSenhHeader {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let bws_configuration = reader.read_u8(2)?;
        Ok(Self { bws_configuration })
    }
}
