//! H.274 §8.28.1. Properties on an update can reduce the complexity
//! bounds. Their optional metadata has an independent bit count.
use super::{
    NeuralCursor, TextKind, VvcNeuralFilterCharacteristics as Purpose, VvcNeuralFormat,
    VvcNeuralText, align, number, string,
};
use crate::vvc::processing::{
    VvcProcessingParameterType as Parameter, VvcProcessingSuitability as Suitability,
};
use wire_codec::{BitCursor, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

const MAX_METADATA_BITS: u64 = 2048;
const LENGTH: &str = "invalid NNPFC metadata extension bit count";

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="properties",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
#[wire_transient(
    nnpfc_complexity_info_present_flag,
    domain = Flag,
    doc = "NNPF parameter and computation limits follow."
)]
pub struct VvcNeuralProperties {
    /// Picture, tensor and input-patch format.
    #[wire(domain = Structure)]
    pub format: VvcNeuralFormat,
    /// Complexity bounds, if specified.
    #[wire(domain = Structure)]
    pub complexity: Option<VvcNeuralComplexity>,
    /// Exact length of the following extension, including reserved bits.
    #[wire(domain = Numeric)]
    pub nnpfc_num_metadata_extension_bits: u16,
    /// Absent for zero extension bits.
    #[wire(domain = Structure)]
    pub metadata: Option<VvcNeuralMetadata>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="complexity",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
pub struct VvcNeuralComplexity {
    /// Allowed parameter representation.
    #[wire(values=Parameter)]
    pub nnpfc_parameter_type_idc: Parameter,
    /// Omitted for binary parameters.
    #[wire(domain = Numeric)]
    pub nnpfc_log2_parameter_bit_length_minus3: Option<u8>,
    /// Parameter bound indication. Zero means unknown.
    #[wire(domain = Numeric)]
    pub nnpfc_num_parameters_idc: u8,
    /// Thousands of multiply-accumulates per sample. Zero means unknown.
    #[wire(domain = Numeric)]
    pub nnpfc_num_kmac_operations_idc: u32,
    /// Uncompressed parameter storage in kilobytes. Zero means unknown.
    #[wire(domain = Numeric)]
    pub nnpfc_total_kilobyte_size: u32,
}

impl VvcNeuralComplexity {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let ty = Parameter::from_bits(b.u8_bits(f.nnpfc_parameter_type_idc, 2)?);
        Ok(Self {
            nnpfc_parameter_type_idc: ty,
            nnpfc_log2_parameter_bit_length_minus3: (ty != Parameter::Binary)
                .then(|| b.u8_bits(f.nnpfc_log2_parameter_bit_length_minus3, 2))
                .transpose()?,
            nnpfc_num_parameters_idc: b.u8_bits(f.nnpfc_num_parameters_idc, 6)?,
            nnpfc_num_kmac_operations_idc: b.try_map_ue(f.nnpfc_num_kmac_operations_idc, number)?,
            nnpfc_total_kilobyte_size: b.try_map_ue(f.nnpfc_total_kilobyte_size, number)?,
        })
    }

    /// Equation (104). Zero and reserved indications yield no usable bound.
    pub fn max_parameters(&self) -> Option<u64> {
        let count = self.nnpfc_num_parameters_idc;
        (1..=52).contains(&count).then(|| (2048u64 << count) - 1)
    }

    fn ignored(&self) -> bool {
        self.nnpfc_parameter_type_idc == Parameter::Reserved || self.nnpfc_num_parameters_idc > 52
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.nnpfc_scan_type_idc",spec=media_standards::H274_V4,clause="8.28.1.2")]
pub enum VvcNeuralScanType {
    #[inspect(value = 0)]
    Unknown,
    #[inspect(value = 1)]
    Overscan,
    #[inspect(value = 2)]
    NoOverscan,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="metadata",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2")]
#[wire_transient(
    nnpfc_application_purpose_tag_uri_present_flag,
    domain = Flag,
    doc = "An application purpose tag URI follows."
)]
#[wire_transient(
    nnpfc_metadata_alignment_zero_bit,
    domain = Reserved,
    doc = "Align the tag URI to an octet."
)]
#[wire_scope(alignment, doc = "Alignment bits before the application purpose URI.")]
#[wire_scope(chunks, doc = "Reserved extension data in at most 64-bit chunks.")]
pub struct VvcNeuralMetadata {
    /// Optional application-defined purpose for a zero purpose mask.
    #[wire(domain = Text)]
    pub nnpfc_application_purpose_tag_uri: Option<VvcNeuralText>,
    /// Overscan suitability for spatial changes.
    #[wire(values=VvcNeuralScanType)]
    pub nnpfc_scan_type_idc: Option<VvcNeuralScanType>,
    /// Suitability for human viewing.
    #[wire(values=Suitability)]
    pub nnpfc_for_human_viewing_idc: Suitability,
    /// Suitability for machine analysis.
    #[wire(values=Suitability)]
    pub nnpfc_for_machine_analysis_idc: Suitability,
    /// Reserved extension bits in bitstream order. Only their length is retained here.
    #[wire(domain = Reserved)]
    pub nnpfc_reserved_metadata_extension: u16,
}

impl VvcNeuralProperties {
    /// Explicit human-viewing and machine-analysis values, respectively.
    /// §8.30.1.2 tests presence, so an absent extension is not [0, 0].
    pub fn explicit_suitability(&self) -> Option<[Suitability; 2]> {
        self.metadata.as_ref().map(|m| {
            [
                m.nnpfc_for_human_viewing_idc,
                m.nnpfc_for_machine_analysis_idc,
            ]
        })
    }

    pub(super) fn ignored(&self) -> bool {
        self.format.ignored()
            || self
                .complexity
                .as_ref()
                .is_some_and(VvcNeuralComplexity::ignored)
    }
    pub(super) fn heap_bytes(&self) -> usize {
        self.format.heap_bytes()
            + self
                .metadata
                .as_ref()
                .and_then(|m| m.nnpfc_application_purpose_tag_uri.as_ref())
                .map_or(0, VvcNeuralText::heap_bytes)
    }
    pub(super) fn decode(
        b: &mut impl NeuralCursor,
        purpose: u16,
        left: &mut usize,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let format = b.scope(f.format, |b| VvcNeuralFormat::decode(b, purpose, left))?;
        let complexity = b
            .bit(f.nnpfc_complexity_info_present_flag)?
            .then(|| b.scope(f.complexity, VvcNeuralComplexity::decode))
            .transpose()?;
        let scan = purpose & (Purpose::RESOLUTION_RESAMPLING | Purpose::SPATIAL_EXTRAPOLATION) != 0;
        let fixed = if scan { 6 } else { 4 };
        let nnpfc_num_metadata_extension_bits =
            b.try_map_ue(f.nnpfc_num_metadata_extension_bits, |v| {
                let min = fixed + u64::from(purpose == 0);
                (v == 0 || (min..=MAX_METADATA_BITS).contains(&v))
                    .then_some(v as u16)
                    .ok_or(WireCodecError::InvalidData(LENGTH))
            })?;
        let metadata = if nnpfc_num_metadata_extension_bits == 0 {
            None
        } else {
            let end = b.position() + u32::from(nnpfc_num_metadata_extension_bits);
            Some(b.scope(f.metadata, |b| {
                VvcNeuralMetadata::decode(b, purpose == 0, scan, end, left)
            })?)
        };
        Ok(Self {
            format,
            complexity,
            nnpfc_num_metadata_extension_bits,
            metadata,
        })
    }
}

impl VvcNeuralMetadata {
    fn decode(
        b: &mut impl NeuralCursor,
        application: bool,
        scan: bool,
        end: u32,
        left: &mut usize,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let tag = application && b.bit(f.nnpfc_application_purpose_tag_uri_present_flag)?;
        let nnpfc_application_purpose_tag_uri = if tag {
            // Reserve the four suitability bits and the NUL before reading
            // alignment. This string may not run into an embedded model.
            let aligned = b.position().next_multiple_of(8);
            if end < aligned + 12 {
                return Err(b.field_error(
                    f.nnpfc_application_purpose_tag_uri_present_flag,
                    WireCodecError::InvalidData(LENGTH),
                ));
            }
            align(b, f.alignment, f.nnpfc_metadata_alignment_zero_bit)?;
            Some(string(
                b,
                f.nnpfc_application_purpose_tag_uri,
                TextKind::Tag,
                left,
                Some(((end - aligned - 4) / 8) as usize),
            )?)
        } else {
            None
        };
        let nnpfc_scan_type_idc = scan
            .then(|| {
                b.try_map_bits(f.nnpfc_scan_type_idc, 2, |v| match v {
                    0 => Ok(VvcNeuralScanType::Unknown),
                    1 => Ok(VvcNeuralScanType::Overscan),
                    2 => Ok(VvcNeuralScanType::NoOverscan),
                    _ => Err(WireCodecError::InvalidData("forbidden NNPFC scan type")),
                })
            })
            .transpose()?;
        let nnpfc_for_human_viewing_idc =
            Suitability::from_bits(b.bits(f.nnpfc_for_human_viewing_idc, 2)?);
        let nnpfc_for_machine_analysis_idc =
            b.try_map_bits(f.nnpfc_for_machine_analysis_idc, 2, |v| {
                let machine = Suitability::from_bits(v);
                (machine != Suitability::Unsuitable
                    || nnpfc_for_human_viewing_idc != Suitability::Unsuitable)
                    .then_some(machine)
                    .ok_or(WireCodecError::InvalidData(
                        "NNPFC unsuitable for both uses",
                    ))
            })?;
        let reserved = end - b.position();
        if reserved != 0 {
            // §8.28.1.2 explicitly permits receivers to see unknown bits.
            b.reserved(f.chunks, f.nnpfc_reserved_metadata_extension, reserved)?;
        }
        Ok(Self {
            nnpfc_application_purpose_tag_uri,
            nnpfc_scan_type_idc,
            nnpfc_for_human_viewing_idc,
            nnpfc_for_machine_analysis_idc,
            nnpfc_reserved_metadata_extension: reserved as u16,
        })
    }
}
