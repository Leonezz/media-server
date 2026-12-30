use wire_codec::WireSchema;

use crate::errors::{AACCodecError, AACCodecResult};

pub mod reader;
pub mod writer;

wire_codec::value_table! {
    InterleaveType, "aac.ep.interleave_type", media_standards::ISO_14496_3_2019, "1.8.3.1",
    [
        (Exact(0), Assigned, "Off", "No interleaving."),
        (Exact(1), Assigned, "Intra-frame", "Interleave within the frame."),
        (Exact(2), Assigned, "Per class", "Each class signals its own interleaving mode."),
        (Exact(3), Reserved, "Reserved", "Reserved interleaving mode."),
    ]
}

wire_codec::value_table! {
    BitStuffing, "aac.ep.bit_stuffing", media_standards::ISO_14496_3_2019, "1.8.3.1",
    [
        (Exact(0), Assigned, "Off", "The configuration already guarantees byte-aligned EP frames."),
        (Exact(1), Assigned, "On", "Use in-band stuffing to byte-align the EP frame."),
    ]
}

wire_codec::value_table! {
    ConcatenatedFrames, "aac.ep.number_of_concatenated_frame", media_standards::ISO_14496_3_2019, "Table 1.61",
    [
        (Exact(0), Reserved, "Reserved", "Zero cannot form an error-protected frame."),
        (Range(1, 7), Assigned, "Frame count", "The code is the number of source frames in one error-protected frame."),
    ]
}

const SRCPC: u8 = 0;
const REED_SOLOMON: u8 = 1;
const JOINT_REED_SOLOMON: u8 = 2;

wire_codec::value_table! {
    ForwardErrorCorrection, "aac.ep.fec_type", media_standards::ISO_14496_3_2019, "1.8.3.1",
    [
        (Exact(SRCPC as u64), Assigned, "SRCPC", "Use the rate-compatible punctured convolutional code."),
        (Exact(REED_SOLOMON as u64), Assigned, "Reed-Solomon", "End a Reed-Solomon group or encode this class independently."),
        (Exact(JOINT_REED_SOLOMON as u64), Assigned, "Joint Reed-Solomon", "Combine this class with the next one for Reed-Solomon coding."),
    ]
}

wire_codec::value_table! {
    SrcpcInterleaving, "aac.ep.interleave_switch", media_standards::ISO_14496_3_2019, "1.8.3.1",
    [
        (Exact(0), Assigned, "Off", "Leave this class out of interleaving."),
        (Exact(1), Assigned, "Whole class", "Use the SRCPC class size in bits as the width."),
        (Exact(2), Assigned, "Intraclass", "Use a width of 28 bits for SRCPC."),
        (Exact(3), Assigned, "Concatenated", "Concatenate the class for interleaving."),
    ]
}

wire_codec::value_table! {
    ReedSolomonInterleaving, "aac.ep.interleave_switch.reed_solomon", media_standards::ISO_14496_3_2019, "1.8.3.1",
    [
        (Exact(0), Assigned, "Off", "Leave this class out of interleaving."),
        (Exact(1), Assigned, "Whole class", "Use the Reed-Solomon class size in bytes as the width."),
        (Exact(2), Reserved, "Reserved", "A width of 28 bits is not permitted for Reed-Solomon classes."),
        (Exact(3), Assigned, "Concatenated", "Concatenate the class for interleaving."),
    ]
}

wire_codec::value_table! {
    SrcpcRate, "aac.ep.srcpc_rate", media_standards::ISO_14496_3_2019, "1.8.3.1",
    [
        (Exact(0), Assigned, "8/8", "No redundancy from the convolutional code."),
        (Range(1, 24), Assigned, "SRCPC rate", "The code rate is 8 / (8 + the encoded index), down to 8/32."),
    ]
}

wire_codec::value_table! {
    CrcLength, "aac.ep.crc_length", media_standards::ISO_14496_3_2019, "1.8.3.1",
    [
        (Exact(0), Assigned, "No CRC", "Omit the CRC."),
        (Range(1, 16), Assigned, "CRC length", "The code equals the CRC length in bits."),
        (Exact(17), Assigned, "24 bits", "Use a 24-bit CRC."),
        (Exact(18), Assigned, "32 bits", "Use a 32-bit CRC."),
    ]
}

/// Out-of-band configuration for error protection in an MPEG-4 Audio stream.
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_error_protection_specific_config", spec = media_standards::ISO_14496_3_2019, syntax = "1.8.2.1", semantics = "1.8.3.1")]
#[wire_transient(
    number_of_predefined_set,
    domain = Numeric,
    doc = "Number of predefined class sets described in this configuration."
)]
pub struct ErrorProtectionSpecificConfig {
    /// Interleaving mode. Zero disables it, one applies it within a frame and two selects it per class.
    #[wire(values = InterleaveType)]
    pub interleave_type: u8,
    /// Signals whether the in-band information uses stuffing bits for byte alignment.
    #[wire(values = BitStuffing)]
    pub bit_stuffing: u8,
    /// Number of source frames forming one error-protected frame, from one to seven.
    #[wire(values = ConcatenatedFrames, table = "Table 1.61")]
    pub number_of_concatenated_frame: u8,
    /// Alternative sets of protection classes selected by the in-band configuration.
    #[wire(domain = Structure)]
    pub predefined_sets: Vec<PredefinedSet>,
    /// One signals extended header protection for headers longer than 16 bits. Zero selects basic protection.
    #[wire(domain = Flag)]
    pub header_protection: bool,
    /// SRCPC rate index for extended header protection.
    #[wire(values = SrcpcRate)]
    pub header_rate: Option<u8>,
    /// CRC length code for the protected frame header.
    #[wire(values = CrcLength)]
    pub header_crclen: Option<u8>,
}

/// Protection classes and their output order for a predefined set.
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_ep_predefined_set", spec = media_standards::ISO_14496_3_2019, syntax = "1.8.2.1", semantics = "1.8.3.1")]
#[wire_transient(number_of_class, domain = Numeric, doc = "Number of protection classes in this set.")]
#[wire_transient(
    class_reordered_output,
    domain = Flag,
    doc = "Indicates an explicit class order for the output of the error protection decoder."
)]
#[wire_transient(
    class_index,
    domain = Numeric,
    doc = "Six-bit output position of the corresponding protection class after reordering."
)]
pub struct PredefinedSet {
    /// Coding parameters for each class in this set.
    #[wire(domain = Structure)]
    pub class: Vec<PredefinedSetClass>,
    /// Output position of each class in declaration order when class_reordered_output is set.
    #[wire(domain = Structure)]
    pub class_output_order: Option<Vec<u8>>,
}

/// Error correction, size and CRC information for one protection class.
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "aac_ep_predefined_class", spec = media_standards::ISO_14496_3_2019, syntax = "1.8.2.1", semantics = "1.8.3.1")]
pub struct PredefinedSetClass {
    /// Signals a variable class length in place of a fixed class length.
    #[wire(domain = Flag)]
    pub length_escape: bool,
    /// Signals that the code rate is specified in-band.
    #[wire(domain = Flag)]
    pub rate_escape: bool,
    /// Signals that the CRC length is specified in-band.
    #[wire(domain = Flag)]
    pub crclen_escape: bool,
    /// Selects concatenation of this class across multiple source frames.
    #[wire(domain = Flag)]
    pub concatenate_flag: Option<bool>,
    /// Forward error correction method for this class.
    #[wire(values = ForwardErrorCorrection)]
    pub fec_type: u8,
    /// Indicates termination of the convolutional code when fec_type is zero.
    #[wire(domain = Flag)]
    pub termination_switch: Option<bool>,
    /// Class interleaving mode. Mode 2 requires SRCPC and is reserved for Reed-Solomon.
    #[wire(
        contextual_values = SrcpcInterleaving,
        fallback_values = ReedSolomonInterleaving,
        table = "Table 1.71"
    )]
    pub interleave_switch: Option<u8>,
    /// Signals that this class can be omitted from an error-protected frame.
    #[wire(domain = Flag)]
    pub class_optional: bool,
    /// Width of the in-band length field. Zero extends the class to the end.
    #[wire(domain = Numeric)]
    pub number_of_bits_for_length: Option<u8>,
    /// Fixed class length in bits when length_escape is clear.
    #[wire(domain = Numeric)]
    pub class_length: Option<u16>,
    /// Number of erroneous bytes correctable by the Reed-Solomon code for fec_type one or two.
    #[wire(domain = Numeric)]
    pub class_rate_7bits: Option<u8>,
    /// SRCPC rate index for fec_type zero. Values 0 through 24 represent rates 8/8 through 8/32.
    #[wire(values = SrcpcRate)]
    pub class_rate_5bits: Option<u8>,
    /// Fixed CRC length code when crclen_escape is clear.
    #[wire(values = CrcLength)]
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
                    || class.termination_switch.is_some() != (class.fec_type == SRCPC)
                    || class.interleave_switch.is_some() != (self.interleave_type == 2)
                    || class.number_of_bits_for_length.is_some() != class.length_escape
                    || class.class_length.is_some() == class.length_escape
                    || class.class_rate_7bits.is_some()
                        != (!class.rate_escape && class.fec_type != SRCPC)
                    || class.class_rate_5bits.is_some()
                        != (!class.rate_escape && class.fec_type == SRCPC)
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
