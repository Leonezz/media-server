use wire_codec::WireSchema;

use crate::errors::{AACCodecError, AACCodecResult};

pub mod reader;
pub mod writer;

/// Out-of-band configuration for error protection in an MPEG-4 Audio stream.
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_error_protection_specific_config", spec = media_standards::ISO_14496_3_2019, syntax = "1.8.2.1", semantics = "1.8.3.1")]
#[wire_transient(
    number_of_predefined_set,
    doc = "Number of predefined class sets described in this configuration."
)]
pub struct ErrorProtectionSpecificConfig {
    /// Interleaving mode. Zero disables it, one applies it within a frame and two selects it per class.
    pub interleave_type: u8,
    /// Signals whether the in-band information uses stuffing bits for byte alignment.
    pub bit_stuffing: u8,
    /// Number of source frames forming one error-protected frame, from one to seven.
    #[wire(table = "Table 1.61")]
    pub number_of_concatenated_frame: u8,
    /// Alternative sets of protection classes selected by the in-band configuration.
    pub predefined_sets: Vec<PredefinedSet>,
    /// Signals forward error correction and CRC parameters for the frame header.
    pub header_protection: bool,
    /// Fixed protection rate for the frame header when header protection is enabled.
    pub header_rate: Option<u8>,
    /// CRC length code for the protected frame header.
    pub header_crclen: Option<u8>,
}

/// Protection classes and their output order for a predefined set.
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_ep_predefined_set", spec = media_standards::ISO_14496_3_2019, syntax = "1.8.2.1", semantics = "1.8.3.1")]
#[wire_transient(number_of_class, doc = "Number of protection classes in this set.")]
#[wire_transient(
    class_reordered_output,
    doc = "Indicates an explicit class order for the output of the error protection decoder."
)]
#[wire_transient(
    class_index,
    doc = "Six-bit index of the protection class at this output position."
)]
pub struct PredefinedSet {
    /// Coding parameters for each class in this set.
    pub class: Vec<PredefinedSetClass>,
    /// Class indices in output order when class_reordered_output is set.
    pub class_output_order: Option<Vec<u8>>,
}

/// Error correction, size and CRC information for one protection class.
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_ep_predefined_class", spec = media_standards::ISO_14496_3_2019, syntax = "1.8.2.1", semantics = "1.8.3.1")]
pub struct PredefinedSetClass {
    /// Signals a variable class length in place of a fixed class length.
    pub length_escape: bool,
    /// Signals that the code rate is specified in-band.
    pub rate_escape: bool,
    /// Signals that the CRC length is specified in-band.
    pub crclen_escape: bool,
    /// Selects concatenation of this class across multiple source frames.
    pub concatenate_flag: Option<bool>,
    /// Forward error correction method for this class.
    pub fec_type: u8,
    /// Indicates termination of the convolutional code when fec_type is zero.
    pub termination_switch: Option<bool>,
    /// Class-specific interleaving selection for interleave_type two.
    pub interleave_switch: Option<u8>,
    /// Signals that this class can be omitted from an error-protected frame.
    pub class_optional: bool,
    /// Width of the in-band length field. Zero extends the class to the end.
    pub number_of_bits_for_length: Option<u8>,
    /// Fixed class length in bits when length_escape is clear.
    pub class_length: Option<u16>,
    /// Number of erroneous bytes correctable by the Reed-Solomon code for fec_type one or two.
    pub class_rate_7bits: Option<u8>,
    /// SRCPC rate index for fec_type zero. Values 0 through 24 represent rates 8/8 through 8/32.
    pub class_rate_5bits: Option<u8>,
    /// Fixed CRC length code when crclen_escape is clear.
    pub class_crclen: Option<u8>,
}

impl ErrorProtectionSpecificConfig {
    fn check_interleave(value: u8) -> AACCodecResult<u8> {
        if value > 2 {
            return Err(AACCodecError::InvalidSyntax("reserved interleave_type"));
        }
        Ok(value)
    }

    fn check_frame_count(value: u8) -> AACCodecResult<u8> {
        if !(1..=7).contains(&value) {
            return Err(AACCodecError::InvalidSyntax(
                "invalid number_of_concatenated_frame",
            ));
        }
        Ok(value)
    }

    pub(super) fn validate(&self) -> AACCodecResult<()> {
        Self::check_interleave(self.interleave_type)?;
        Self::check_frame_count(self.number_of_concatenated_frame)?;
        if self.predefined_sets.len() > 255
            || self.header_rate.is_some() != self.header_protection
            || self.header_crclen.is_some() != self.header_protection
        {
            return Err(AACCodecError::InvalidSyntax(
                "invalid error protection header",
            ));
        }
        for set in &self.predefined_sets {
            if set.class.len() > 63
                || set.class_output_order.as_ref().is_some_and(|order| {
                    order.len() != set.class.len()
                        || order.iter().any(|&i| usize::from(i) >= set.class.len())
                })
            {
                return Err(AACCodecError::InvalidSyntax(
                    "invalid protection class order or count",
                ));
            }
            for class in &set.class {
                if class.concatenate_flag.is_some() != (self.number_of_concatenated_frame != 1)
                    || class.termination_switch.is_some() != (class.fec_type == 0)
                    || class.interleave_switch.is_some() != (self.interleave_type == 2)
                    || class.number_of_bits_for_length.is_some() != class.length_escape
                    || class.class_length.is_some() == class.length_escape
                    || class.class_rate_7bits.is_some()
                        != (!class.rate_escape && class.fec_type != 0)
                    || class.class_rate_5bits.is_some()
                        != (!class.rate_escape && class.fec_type == 0)
                    || class.class_crclen.is_some() == class.crclen_escape
                {
                    return Err(AACCodecError::InvalidSyntax(
                        "inconsistent protection class fields",
                    ));
                }
            }
        }
        Ok(())
    }
}
