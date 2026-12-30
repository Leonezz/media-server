//! Shared AVC/HEVC/VVC NAL unit framing, supplemental enhancement information and access unit delimiters.

pub mod annexb;
mod clock;
pub use clock::ClockTime;
mod user_data;
pub use user_data::UserData;
pub mod vui;
mod vvc;
pub use vvc::acquisition::{
    VvcCameraExponent, VvcExtrinsicParameters, VvcExtrinsicRow, VvcExtrinsicView,
    VvcIntrinsicParameters, VvcIntrinsicView, VvcMultiviewAcquisitionInfo, VvcRotationElement,
};
pub use vvc::ai_usage::{
    VvcAiRestriction, VvcAiUsageContext, VvcAiUsageEntry, VvcAiUsageRef,
    VvcAiUsageRestrictionsRequest, VvcAiUsageSummary,
};
pub use vvc::annotated_regions::{
    VvcAnnotatedRegions, VvcAnnotatedRegionsRef, VvcRegionBox, VvcRegionBoxUpdate,
    VvcRegionChanges, VvcRegionFormat, VvcRegionLabel, VvcRegionLabels, VvcRegionObject,
    VvcRegionSummary, VvcRegionUpdate,
};
pub use vvc::colour_transform::{
    VvcColourTransform, VvcColourTransformInfo, VvcColourTransformSignal,
};
pub use vvc::depth::{
    VvcDepthElement, VvcDepthExponent, VvcDepthParameter, VvcDepthRepresentationInfo,
    VvcDepthRepresentationType,
};
pub use vvc::encoder_optimization::{
    VvcEncoderOptimizationInfo, VvcObjectOptimization, VvcOptimizationMethod,
    VvcOptimizationPurpose, VvcPrivacyMethod, VvcProtectedInformation, VvcSpatialResampling,
};
pub use vvc::face::{
    VvcEnhancementMatrices, VvcEnhancementMatrixDelta, VvcEnhancementMatrixElement,
    VvcEnhancementMatrixLayout, VvcEnhancementMatrixSize, VvcFaceChromaKey,
    VvcFaceChromaKeyPurpose, VvcFaceKeypoint, VvcFaceKeypointDelta, VvcFaceKeypointLayout,
    VvcFaceKeypoints, VvcFaceMatrices, VvcFaceMatrixDelta, VvcFaceMatrixDescriptor,
    VvcFaceMatrixElement, VvcFaceMatrixLayout, VvcFaceMatrixType, VvcFacePointData,
    VvcFacePrediction, VvcFacePupils, VvcFaceValues, VvcFaceVideoLayout, VvcFaceVideoPredictor,
    VvcFaceVideoSignal, VvcGenerativeEnhancementFaceVideo, VvcGenerativeFaceVideo, VvcMatrixData,
};
pub use vvc::film_grain::{
    VvcFilmGrainBlending, VvcFilmGrainCharacteristics, VvcFilmGrainColour, VvcFilmGrainComponent,
    VvcFilmGrainExtension, VvcFilmGrainInterval, VvcFilmGrainModel, VvcFilmGrainSignal,
    VvcFilmGrainSize,
};
pub use vvc::image_format::{
    VvcIccSpecification, VvcIccVersion, VvcImageFormatMetadata, VvcImageFormatRef,
    VvcImageFormatSummary, VvcImageMetadataData, VvcImageMetadataPayload, VvcImageMetadataType,
};
pub use vvc::modality::{VvcModalityInfo, VvcModalityType, VvcWavelengthRange};
pub use vvc::neural::{
    VvcNeuralActivation, VvcNeuralActivationExtension, VvcNeuralBitstream, VvcNeuralColour,
    VvcNeuralColourFormat, VvcNeuralComplexity, VvcNeuralFilterActivation,
    VvcNeuralFilterCharacteristics, VvcNeuralFormat, VvcNeuralMetadata, VvcNeuralMode,
    VvcNeuralPadding, VvcNeuralProperties, VvcNeuralResampling, VvcNeuralScanType, VvcNeuralSignal,
    VvcNeuralSpatialOffsets, VvcNeuralTensor, VvcNeuralTensorFormat, VvcNeuralTensorOrder,
    VvcNeuralText,
};
pub use vvc::object_mask::{
    VvcObjectMask, VvcObjectMaskBounds, VvcObjectMaskInfo, VvcObjectMaskLabels,
    VvcObjectMaskPicture, VvcObjectMaskRect, VvcObjectMaskRef, VvcObjectMaskSummary,
    VvcObjectMasks,
};
pub use vvc::omni::{
    VvcCubemapCoefficients, VvcCubemapFace, VvcCubemapFaceIndex, VvcCubemapGuardBand,
    VvcCubemapMapping, VvcCubemapPacking, VvcCubemapRotation, VvcGeneralizedCubemapProjection,
    VvcOmniViewport, VvcOmniViewportId, VvcOmnidirectionalKind, VvcPackedRegion,
    VvcRegionGuardBand, VvcRegionTransform, VvcRegionWisePacking, VvcViewportRegion,
};
pub use vvc::packed_regions::{
    VvcPackedRegionsInfo, VvcPriOrigin, VvcPriRatio, VvcPriRectangle, VvcPriRegion, VvcPriTarget,
};
pub use vvc::prefix::{
    VvcAlphaChannel, VvcAlphaSignal, VvcAlphaUse, VvcAlternativeTransfer, VvcAmbientViewing,
    VvcConstituentFrame, VvcContentColourVolume, VvcContentPrimary, VvcDisplayOrientation,
    VvcDisplayTransform, VvcEquirectangularProjection, VvcExtendedDrap, VvcExtendedSar,
    VvcFieldInfo, VvcFrameFieldInfo, VvcFrameInfo, VvcFramePacking, VvcGuardBand, VvcGuardBandType,
    VvcPackingGrid, VvcPackingId, VvcPackingParameters, VvcPackingType, VvcParameterSetsInclusion,
    VvcPhaseIndication, VvcPictureStructure, VvcSampleAspectRatio, VvcShutterDuration,
    VvcShutterInterval, VvcShutterLayers, VvcSourceScanType, VvcSphereRotation, VvcStereoViews,
};
pub use vvc::processing::{
    VvcProcessingComplexity, VvcProcessingEntry, VvcProcessingParameterType, VvcProcessingPrefix,
    VvcProcessingSuitability, VvcProcessingType, VvcSeiProcessingOrder,
};
pub use vvc::processing_nesting::{
    VvcProcessingChild, VvcProcessingDetail, VvcProcessingMessage, VvcProcessingNeural,
    VvcProcessingOrderNesting, VvcProcessingSignal,
};
pub use vvc::signed_content::{
    VvcSignatureRange, VvcSignedContentHash, VvcSignedContentIgnore,
    VvcSignedContentInitialization, VvcSignedContentMode, VvcSignedContentSelection,
    VvcSignedContentSignal, VvcSignedContentStart, VvcSignedContentVerification,
};
pub use vvc::text_description::{
    VvcDescriptionString, VvcTextContent, VvcTextDescriptionInfo, VvcTextDescriptionRef,
    VvcTextDescriptionSignal, VvcTextOperation, VvcTextPurpose, VvcTextStrings,
};
pub use vvc::{
    VvcAuxiliaryId, VvcLayerRole, VvcMultiviewViewPosition, VvcScalabilityDimensionInfo,
    VvcSdiLayer,
};
pub use vvc::{
    VvcBufferingPeriod, VvcComponents, VvcDecodedPictureHash, VvcDecodingUnitDelays,
    VvcDecodingUnitInfo, VvcDecodingUnitLayout, VvcDecodingUnitPrefix, VvcDependentRap,
    VvcDisplayUpdate, VvcDuHrd, VvcInitialCpb, VvcLevelIdc, VvcManifestDescription,
    VvcManifestEntry, VvcNestingTargets, VvcPictureHash, VvcPictureHashes, VvcPictureTiming,
    VvcPictureTimingLayout, VvcPictureTimingPayload, VvcPtAlternative, VvcPtAlternativeCpb,
    VvcPtDecodingUnit, VvcPtDuCpb, VvcPtSublayer, VvcScalableNesting, VvcSei, VvcSeiDeclaration,
    VvcSeiIssue, VvcSeiManifest, VvcSeiMessages, VvcSeiOrigins, VvcSeiPayload, VvcSeiPrefix,
    VvcSeiPrefixIndication, VvcSeiProjection, VvcSeiTiming, VvcSeiTimingGroup,
    VvcSourceCharacteristic, VvcSourceIntervals, VvcSourcePictureTiming, VvcSourceSublayer,
    VvcSubpictureLevel, VvcSubpictureLevelInfo, VvcSubpictureLevelSummary, VvcTimingLayout,
};
pub use vvc::{VvcHashMethod, VvcHashSignal};

use std::{borrow::Cow, ops::Range};

use wire_codec::{
    BitCursor, BitRead, BitSpan, ByteReader, DEFAULT_MAX_WIRE_FRAME_LEN, FieldSpec,
    InspectBitReader, InspectLabel, InspectReport, InspectValues, RbspBitCursor, RbspByteCursor,
    RefRole, SyntaxTree, SyntaxValue, ValueInfo, ValueKey, ValueStatus, ValueTable, WireCodecError,
    WireCodecResult, WireSchema, inspect::OwnedRbspBitReader, inspect_rbsp,
};

/// Independent ID spaces in a decoder's parameter tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterKind {
    Vps,
    Sps,
    Pps,
}

/// A slot in one stream's AVC or HEVC parameter tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ParameterKey {
    pub kind: ParameterKind,
    pub id: u8,
}

impl ParameterKey {
    pub const fn new(kind: ParameterKind, id: u8) -> Self {
        Self { kind, id }
    }
}

/// One decision made by the parameter table owner. A single NAL can change
/// the usability of several dependent slots before installing its own value.
/// Only an installation establishes a new owner for the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterEffect {
    Installed(ParameterKey),
    Unchanged(ParameterKey),
    /// The declaration remains installed but cannot be used with its new dependency.
    Suspended(ParameterKey),
    /// The original declaration is usable again without a new installation.
    Resumed(ParameterKey),
    /// The slot no longer has an owner.
    Invalidated(ParameterKey),
    /// A failed check left the table unchanged. Keep the ID if already decoded.
    Rejected {
        kind: ParameterKind,
        id: Option<u8>,
    },
    /// Outside the selected layer. No parameter body was parsed.
    Ignored(ParameterKind),
}

impl ParameterEffect {
    pub const fn changed(self) -> bool {
        matches!(
            self,
            Self::Installed(_) | Self::Suspended(_) | Self::Resumed(_) | Self::Invalidated(_)
        )
    }
}

/// One parameter-table decision in a framed list of NAL units. The zero-based
/// ordinal counts all non-empty NALs, including ones with an invalid header.
/// The range excludes framing and is relative to the original sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterNal {
    pub ordinal: usize,
    pub range: Range<usize>,
    pub effect: ParameterEffect,
}

/// The boundary at which a parameter group is visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterPhase {
    /// Seeded from the selected decoder record.
    Description,
    /// Visible to the current picture, including a prior delayed update.
    Prefix,
    /// Follows the first picture NAL and applies to a later picture.
    Tail,
}

/// One committed decision in application order. Each layer supplies its own
/// source identity while preserving the codec decision and its positions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterCommit<S> {
    pub effect: ParameterEffect,
    pub phase: ParameterPhase,
    /// Receiver-local installation counter after this decision. Only
    /// `Installed` advances it. Zero precedes all observed installations.
    pub version: u64,
    pub source: S,
    /// NAL position only if the original input survives in this sample.
    pub sample_ordinal: Option<usize>,
    /// Flattened decoder record position of a surviving installation.
    /// The record may have been published earlier with the same bytes.
    pub config_ordinal: Option<usize>,
}

impl<S> ParameterCommit<S> {
    pub fn map_source<T>(&self, f: impl FnOnce(&S) -> T) -> ParameterCommit<T> {
        ParameterCommit {
            effect: self.effect,
            phase: self.phase,
            version: self.version,
            source: f(&self.source),
            sample_ordinal: self.sample_ordinal,
            config_ordinal: self.config_ordinal,
        }
    }
}

/// A partial parameter journal still covers every NAL preceding its first
/// missing decision. The count refers to decisions, not intervening slices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParameterOmissions {
    first: usize,
    count: usize,
}

impl ParameterOmissions {
    pub fn record(&mut self, ordinal: usize) {
        if self.count == 0 || ordinal < self.first {
            self.first = ordinal;
        }
        self.count = self.count.saturating_add(1);
    }

    pub fn first_ordinal(self) -> Option<usize> {
        (self.count != 0).then_some(self.first)
    }

    pub fn count(self) -> usize {
        self.count
    }
}

/// ITU-T H.264 §7.3.1 and H.265 §7.3.1.1 share the first NAL header bit.
pub const fn forbidden_zero_bit(first: u8) -> bool {
    first & 0x80 != 0
}

/// The active H.264 or H.265 SPS can signal the sample range without
/// supplying a colour description. Absence of the signal is distinct from
/// explicit limited range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoSignal {
    pub full_range: bool,
    pub colour: Option<ColourDescription>,
}

/// Raw H.273 values. Preserve unspecified and reserved codes for inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColourDescription {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
}

/// A length-prefixed NAL unit or the first framing error in an AVC/HEVC sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LengthPrefixedNalu {
    /// Complete NAL bytes, excluding the length prefix.
    Complete(Range<usize>),
    /// Zero length, including the exact range of the offending prefix.
    Empty(Range<usize>),
    /// Available NAL bytes, possibly empty if only the length was received.
    Truncated {
        prefix: Range<usize>,
        declared: usize,
        available: Range<usize>,
    },
    /// Remaining bytes of an incomplete length prefix.
    TruncatedPrefix(Range<usize>),
    /// The configured length width is outside 1..=4 bytes.
    InvalidWidth(u8),
}

/// Walk a sample without copying. Only a known boundary permits recovery.
pub fn length_prefixed_nalus(data: &[u8], width: u8) -> impl Iterator<Item = LengthPrefixedNalu> {
    let mut cursor = Some(ByteReader::from_slice(data));
    std::iter::from_fn(move || {
        let mut reader = cursor.take()?;
        if !matches!(width, 1..=4) {
            return Some(LengthPrefixedNalu::InvalidWidth(width));
        }
        if reader.is_empty() {
            return None;
        }
        let prefix = data.len() - reader.remaining();
        let length = wire_codec::nalu::read_nalu_length(&mut reader, width);
        let start = data.len() - reader.remaining();
        let unit = match length {
            Err(_) if prefix == start => {
                return Some(LengthPrefixedNalu::TruncatedPrefix(prefix..data.len()));
            }
            Err(_) => LengthPrefixedNalu::Empty(prefix..start),
            Ok(len) if reader.advance(len).is_err() => {
                return Some(LengthPrefixedNalu::Truncated {
                    prefix: prefix..start,
                    declared: len,
                    available: start..data.len(),
                });
            }
            Ok(len) => LengthPrefixedNalu::Complete(start..start + len),
        };
        cursor = Some(reader);
        Some(unit)
    })
}

/// Bit reader used by codec-specific SEI syntax. During payload inspection
/// its visible input ends at the declared payload boundary.
pub type SeiReader<'a> = InspectBitReader<OwnedRbspBitReader<&'a [u8]>>;
type Bits<'a> = SeiReader<'a>;

#[derive(Debug, Copy, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "aud_rbsp",
    doc = "Access unit delimiter RBSP shared carrier for AVC and HEVC.",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.4",
    semantics = "7.4.2.4",
    reference(spec = media_standards::H265_V10, clause = "7.3.2.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.3.5", role = semantics)
)]
pub enum Aud {
    Avc(AvcAud),
    Hevc(HevcAud),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.4", semantics = "7.4.2.4")]
pub struct AvcAud {
    /// Slice types permitted in the primary coded picture of this AVC access unit.
    #[wire(
        direct_only,
        values = AvcAud,
        spec = media_standards::H264_V15,
        syntax = "7.3.2.4",
        semantics = "7.4.2.4"
    )]
    pub primary_pic_type: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.2.5", semantics = "7.4.3.5")]
pub struct HevcAud {
    /// Slice types permitted in the coded pictures of this HEVC access unit.
    #[wire(
        direct_only,
        values = HevcAud,
        spec = media_standards::H265_V10,
        syntax = "7.3.2.5",
        semantics = "7.4.3.5",
        constraint = "7.4.3.5"
    )]
    pub pic_type: u8,
}

const fn permitted_slices(code: u64, label: &'static str, summary: &'static str) -> ValueInfo {
    ValueInfo {
        key: ValueKey::Exact(code),
        label,
        summary: Some(summary),
        status: ValueStatus::Assigned,
        refs: &[],
    }
}

// The first three codes permit the same slice types in both codecs.
const AUD_I: ValueInfo = permitted_slices(0, "I", "Only intra slices are permitted.");
const AUD_IP: ValueInfo = permitted_slices(1, "I, P", "Intra and predictive slices are permitted.");
const AUD_IPB: ValueInfo = permitted_slices(
    2,
    "I, P, B",
    "Intra, predictive and bi-predictive slices are permitted.",
);

impl InspectValues for AvcAud {
    const TABLE: &'static ValueTable = {
        static TABLE: ValueTable = ValueTable::new(
            "h264.primary_pic_type",
            &[media_standards::H264_V15.reference(RefRole::ValueTable, Some("Table 7-5"))],
            &[
                AUD_I,
                AUD_IP,
                AUD_IPB,
                permitted_slices(3, "SI", "Only switching intra slices are permitted."),
                permitted_slices(
                    4,
                    "SI, SP",
                    "Switching intra and switching predictive slices are permitted.",
                ),
                permitted_slices(
                    5,
                    "I, SI",
                    "Intra and switching intra slices are permitted.",
                ),
                permitted_slices(
                    6,
                    "I, SI, P, SP",
                    "All AVC slice types except bi-predictive slices are permitted.",
                ),
                permitted_slices(7, "I, SI, P, SP, B", "All AVC slice types are permitted."),
            ],
        );
        &TABLE
    };
}

impl HevcAud {
    const FIRST_RESERVED: u64 = 3;
}

impl InspectValues for HevcAud {
    const TABLE: &'static ValueTable = {
        static TABLE: ValueTable = ValueTable::new(
            "hevc.pic_type",
            &[media_standards::H265_V10.reference(RefRole::ValueTable, Some("Table 7-2"))],
            &[
                AUD_I,
                AUD_IP,
                AUD_IPB,
                ValueInfo {
                    key: ValueKey::Range(HevcAud::FIRST_RESERVED, 7),
                    label: "Reserved",
                    summary: Some("Reserved for future use. HEVC decoders ignore these values."),
                    status: ValueStatus::Reserved,
                    refs: &[
                        media_standards::H265_V10.reference(RefRole::Constraint, Some("7.4.3.5"))
                    ],
                },
            ],
        );
        &TABLE
    };
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "sei_rbsp",
    doc = "Supplemental enhancement information RBSP containing one or more SEI messages.",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.3",
    semantics = "7.4.2.3",
    reference(spec = media_standards::H265_V10, clause = "7.3.2.4", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.3.4", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.2.9", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.9", role = semantics)
)]
#[wire_scope(
    payload,
    doc = "Bounded SEI message payload dispatched by payload_type.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = semantics)
)]
#[wire_opaque(
    payload_bytes,
    doc = "Unparsed byte-aligned remainder of an SEI payload.",
    syntax = "Annex D.1",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax)
)]
#[wire_opaque(
    payload_bits,
    doc = "Unparsed sub-byte bits remaining before byte alignment inside an SEI payload.",
    syntax = "Annex D.1",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax)
)]
#[wire_opaque(
    reserved_payload_extension_data,
    doc = "Forward-compatible reserved extension bits trailing a recognized SEI payload.",
    note = "Consumes all extra payload bits before the final alignment 1-bit.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = semantics)
)]
#[wire_transient(
    payload_bit_equal_to_one,
    domain = Fixed,
    doc = "Mandatory 1-bit separating SEI payload or extension data from byte-alignment zero bits.",
    note = "Must be equal to 1 (bit_equal_to_one in AVC Annex D.1; payload_bit_equal_to_one in HEVC Annex D.2).",
    syntax = "Annex D.1",
    constraint = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = constraint)
)]
#[wire_transient(
    payload_bit_equal_to_zero,
    domain = Reserved,
    doc = "Zero padding bits aligning a non-byte-aligned SEI payload to a byte boundary.",
    note = "Each bit must be equal to 0 (bit_equal_to_zero in AVC Annex D.1; payload_bit_equal_to_zero in HEVC Annex D.2).",
    syntax = "Annex D.1",
    constraint = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.2", role = constraint)
)]
#[wire_computed(
    timing_context,
    local,
    doc = "Missing SPS timing context for buffering_period (type 0) or pic_timing (type 1).",
    note = "Derived from payload_type and caller-supplied active SPS VUI/HRD parameters; occupies zero wire bits."
)]
#[wire_opaque(
    user_data_payload_byte,
    doc = "Opaque payload bytes remaining in a registered T.35 (type 4) or unregistered (type 5) user-data SEI message.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.3.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.2", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.4.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.4.2", role = semantics)
)]
pub struct Sei<T> {
    #[wire(domain = Structure, rename = "message", doc = "Single SEI message with extended payload type, byte size, and bounded payload.",
    syntax = "7.3.2.3.1",
    semantics = "7.4.2.3.1",
    reference(spec = media_standards::H265_V10, clause = "7.3.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.6", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.6", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.7", role = semantics)
)]
    pub messages: Vec<SeiMessage<T>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeiMessage<T> {
    pub header: SeiPayload,
    /// Logical byte offset from the start of the unescaped RBSP. Use the
    /// inspection tree for physical EBSP ranges, including any escapes.
    pub rbsp_offset: u32,
    /// Known syntax only. The rest of the bounded payload is extension
    /// data, alignment or an uninterpreted suffix.
    pub interpreted_bits: u32,
    pub data: SeiData<T>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeiData<T> {
    Registered(Box<codec_video_metadata::RegisteredData>),
    Unregistered(UserData),
    MasteringDisplay(MasteringDisplay),
    ContentLight(ContentLight),
    Codec(T),
    Opaque,
}

/// Result of interpreting a codec-specific message within its payload.
pub enum SeiSyntax<T> {
    /// Complete syntax followed by optional extension and alignment.
    Known(T),
    /// Preserve the readable prefix when external context is missing.
    Prefix(T),
    /// Leave the whole payload uninterpreted.
    Opaque,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2",reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics))]
pub struct DisplayPrimary {
    #[wire(domain = Numeric, unit = "0.00002",
    doc = "Normalized CIE 1931 x chromaticity coordinate of mastering display primary c.",
    note = "H.274 specifies x only for code values 5..=37000.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
    pub display_primaries_x: u16,
    #[wire(domain = Numeric, unit = "0.00002",
    doc = "Normalized CIE 1931 y chromaticity coordinate of mastering display primary c.",
    note = "H.274 specifies y only for code values 5..=42000.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
    pub display_primaries_y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2",reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics))]
pub struct MasteringDisplay {
    #[wire(domain = Structure, doc = "Mastering display CIE 1931 chromaticity primary pair (index 0=green, 1=blue, 2=red for RGB displays).",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
    pub display_primaries: [DisplayPrimary; 3],
    #[wire(domain = Numeric, unit = "0.00002",
    doc = "Normalized CIE 1931 x chromaticity coordinate of the mastering display white point.",
    note = "H.274 specifies x only for code values 5..=37000.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
    pub white_point_x: u16,
    #[wire(domain = Numeric, unit = "0.00002",
    doc = "Normalized CIE 1931 y chromaticity coordinate of the mastering display white point.",
    note = "H.274 specifies y only for code values 5..=42000.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
    pub white_point_y: u16,
    #[wire(domain = Numeric, unit = "0.0001 cd/m^2",
    doc = "Nominal maximum luminance of the mastering display.",
    note = "H.274 specifies the maximum only for code values 50000..=100000000.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
    pub max_display_mastering_luminance: u32,
    #[wire(domain = Numeric, unit = "0.0001 cd/m^2",
    doc = "Nominal minimum luminance of the mastering display.",
    note = "H.274 specifies the minimum only for codes 1..=50000. Both bounds cannot be 50000.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.9.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.9.2", role = semantics)
)]
    pub min_display_mastering_luminance: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex D.1", semantics = "Annex D.2",reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics))]
pub struct ContentLight {
    #[wire(domain = Numeric, unit = "cd/m^2",
    doc = "Upper bound for the maximum light level of any single sample in the video sequence (MaxCLL).",
    note = "16-bit unsigned value in cd/m^2; 0 indicates that no maximum is signaled.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.10.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.10.2", role = semantics)
)]
    pub max_content_light_level: u16,
    #[wire(domain = Numeric, unit = "cd/m^2",
    doc = "Upper bound for the maximum frame-average light level across the video sequence (MaxFALL).",
    note = "16-bit unsigned value in cd/m^2; 0 indicates that no maximum is signaled.",
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H274_V4, clause = "8.10.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.10.2", role = semantics)
)]
    pub max_pic_average_light_level: u16,
}

fn h274_xy(x: u16, y: u16) -> (Option<u16>, Option<u16>) {
    (
        (5..=37_000).contains(&x).then_some(x),
        (5..=42_000).contains(&y).then_some(y),
    )
}

impl DisplayPrimary {
    /// H.274 §8.9.2 CIE 1931 (x, y) in units of 1/50000, independently specified.
    pub fn h274_xy(&self) -> (Option<u16>, Option<u16>) {
        h274_xy(self.display_primaries_x, self.display_primaries_y)
    }
}

impl MasteringDisplay {
    /// H.274 §8.9.2 white point (x, y) in units of 1/50000.
    pub fn h274_white_point(&self) -> (Option<u16>, Option<u16>) {
        h274_xy(self.white_point_x, self.white_point_y)
    }

    /// H.274 §8.9.2 (minimum, maximum) in units of 1/10000 cd/m².
    /// Each absent bound is unspecified by this message.
    pub fn h274_luminance(&self) -> (Option<u32>, Option<u32>) {
        let min = self.min_display_mastering_luminance;
        let max = self.max_display_mastering_luminance;
        (
            (1..=50_000).contains(&min).then_some(min),
            (50_000..=100_000_000).contains(&max).then_some(max),
        )
    }
}

impl ContentLight {
    /// H.274 §8.10.2 (MaxCLL, MaxFALL) bounds in cd/m². Zero omits only that bound.
    pub fn upper_bounds(&self) -> (Option<u16>, Option<u16>) {
        let max = self.max_content_light_level;
        let average = self.max_pic_average_light_level;
        ((max != 0).then_some(max), (average != 0).then_some(average))
    }
}

#[derive(WireSchema)]
#[wire(
    name = "rbsp_trailing_bits",
    doc = "RBSP termination stop bit and byte-alignment zero padding.",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.11",
    semantics = "7.4.2.11",
    reference(spec = media_standards::H265_V10, clause = "7.3.2.11", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.3.11", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.2.16", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.16", role = semantics)
)]
#[wire_transient(
    rbsp_stop_one_bit,
    domain = Fixed,
    doc = "Final 1-bit terminating the RBSP string of data bits.",
    note = "Must be equal to 1.",
    constraint = "7.4.2.11",
    reference(spec = media_standards::H265_V10, clause = "7.4.3.11", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.16", role = constraint)
)]
#[wire_transient(
    rbsp_alignment_zero_bit,
    domain = Reserved,
    doc = "Zero padding bits appended after rbsp_stop_one_bit to reach the next byte boundary.",
    note = "Each bit must be equal to 0.",
    constraint = "7.4.2.11",
    reference(spec = media_standards::H265_V10, clause = "7.4.3.11", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "7.4.3.16", role = constraint)
)]
#[wire_transient(
    trailing_zero_8bits,
    domain = Reserved,
    direct_only,
    doc = "Annex B zero padding bytes following rbsp_trailing_bits() outside the RBSP syntax.",
    note = "Each byte must be 0x00.",
    syntax = "Annex B.1.1",
    semantics = "Annex B.1.2",
    constraint = "Annex B.1.2",
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.1", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = semantics),
    reference(spec = media_standards::H265_V10, clause = "Annex B.2.2", role = constraint),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.1", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.2", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex B.2.2", role = constraint)
)]
struct Trailing;

impl InspectLabel for Aud {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        match self {
            Self::Avc(avc) => AvcAud::TABLE.lookup(avc.primary_pic_type.into()),
            Self::Hevc(hevc) => HevcAud::TABLE.lookup(hevc.pic_type.into()),
        }
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|entry| Cow::Borrowed(entry.label))
    }
}

/// Inspect the escaped AUD body following the one- or two-byte NAL header.
pub fn inspect_aud(ebsp: &[u8], is_hevc: bool) -> InspectReport<Aud, WireCodecError> {
    inspect_rbsp(Aud::SCHEMA.root, ebsp, |c| read_aud(c, ebsp.len(), is_hevc))
}

pub fn decode_aud(ebsp: &[u8], is_hevc: bool) -> WireCodecResult<Aud> {
    wire_codec::decode_rbsp(ebsp, |c| read_aud(c, ebsp.len(), is_hevc))
}

fn read_aud(c: &mut Bits<'_>, len: usize, is_hevc: bool) -> WireCodecResult<Aud> {
    check_ebsp_len(len)?;
    let field = if is_hevc {
        HevcAud::F.pic_type
    } else {
        AvcAud::F.primary_pic_type
    };
    let picture = c.try_map_bits(field, 3, |value| {
        if is_hevc {
            if value >= HevcAud::FIRST_RESERVED {
                return Err(WireCodecError::InvalidData("reserved HEVC pic_type"));
            }
            Ok(Aud::Hevc(HevcAud {
                pic_type: value as u8,
            }))
        } else {
            Ok(Aud::Avc(AvcAud {
                primary_pic_type: value as u8,
            }))
        }
    });
    if matches!(picture, Err(WireCodecError::UnexpectedEof { .. })) {
        return picture;
    }
    let trailing = trailing_bits(c, 4);
    picture.and_then(|value| trailing.map(|()| value))
}

/// Validated SEI message envelope. The callback can only read the
/// declared number of logical payload bytes, even across EBSP escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "sei_message_header",
    doc = "Payload type and byte length of one SEI message.",
    spec = media_standards::H264_V15,
    syntax = "7.3.2.3",
    semantics = "7.4.2.3",
    reference(spec = media_standards::H265_V10, clause = "7.3.2.4", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.3.4", role = semantics)
)]
pub struct SeiPayload {
    #[wire(domain = Contextual, rename = "payload_type", doc = "SEI syntax selector interpreted by codec and, for HEVC and VVC, by prefix or suffix NAL type.",
    note = "Each 0xFF adds 255 to the final byte. For example, 6 selects recovery_point in AVC but is reserved in VVC.",
    syntax = "7.3.2.3.1",
    semantics = "7.4.2.3.1",
    reference(spec = media_standards::H265_V10, clause = "7.3.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.6", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.6", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.7", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax)
)]
    pub kind: u32,
    #[wire(domain = Numeric, rename = "payload_size", unit = "bytes",
    doc = "Declared RBSP byte length of sei_payload(), excluding emulation-prevention bytes.",
    note = "Encoded as zero or more 0xFF bytes summed with a final byte below 0xFF.",
    syntax = "7.3.2.3.1",
    semantics = "7.4.2.3.1",
    reference(spec = media_standards::H265_V10, clause = "7.3.5", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "7.4.6", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "7.3.6", role = syntax),
    reference(spec = media_standards::H266_V4, clause = "7.4.7", role = semantics)
)]
    pub size: u32,
}

/// How to finish the current bounded payload after its selected syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeiRemainder {
    /// Interpret extension and alignment bits after a complete message.
    Extension,
    /// Keep unknown or context-dependent fields unparsed.
    Opaque,
}

/// Only a decoded payload type can attribute a failure to a message.
/// The SEI envelope and the optional tree have independent limits.
#[derive(Debug, thiserror::Error)]
pub enum SeiError {
    #[error("{0}")]
    Framing(#[from] WireCodecError),
    #[error("SEI message {index}, payload type {kind}: {source}")]
    Message {
        index: u32,
        kind: u32,
        #[source]
        source: WireCodecError,
    },
    #[error("SEI byte budget exceeded")]
    Limit(#[source] WireCodecError),
    #[error("SEI scan cancelled")]
    Cancelled,
}

const MAX_SEI_MESSAGES: usize = 4096;

enum SeiMode<'a> {
    Vvc(VvcSei),
    Collect,
    Visit(&'a mut dyn FnMut() -> bool),
}

/// Visit selected messages without building a tree or interpreting unrelated
/// payloads. The envelope always consumes the rest of the bounded message.
/// Commit collected values only after the entire RBSP has been accepted.
pub fn visit_sei(
    ebsp: &[u8],
    cancelled: &mut dyn FnMut() -> bool,
    mut visit: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiRemainder>,
) -> Result<(), SeiError> {
    wire_codec::decode_rbsp(ebsp, |c| {
        read_sei(c, ebsp, &[], SeiMode::Visit(cancelled), |c, h| {
            payload(c, h, true, &mut visit)
        })
    })
}

/// Inspect common messages without assuming a codec-specific SPS context.
pub fn inspect_sei(ebsp: &[u8]) -> SyntaxTree {
    inspect_sei_with(ebsp, &[], |_, _| Ok(SeiSyntax::<()>::Opaque)).tree
}

/// Decode a complete escaped SEI NAL body (excluding its NAL header).
pub fn decode_sei_with<T>(
    ebsp: &[u8],
    decode: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiSyntax<T>>,
) -> Result<Sei<T>, SeiError> {
    wire_codec::decode_rbsp(ebsp, |c| collect_sei(c, ebsp, &[], decode))
}

/// Decode and trace the same bounded grammar. Extra names affect only the
/// displayed labels for codec-specific payload types.
pub fn inspect_sei_with<T>(
    ebsp: &[u8],
    extra_names: &[(u32, &'static str)],
    decode: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiSyntax<T>>,
) -> InspectReport<Sei<T>, SeiError> {
    inspect_rbsp(Sei::<T>::SCHEMA.root, ebsp, |c| {
        collect_sei(c, ebsp, extra_names, decode)
    })
}

fn collect_sei<T>(
    c: &mut SeiReader<'_>,
    ebsp: &[u8],
    extra_names: &[(u32, &'static str)],
    mut decode: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiSyntax<T>>,
) -> Result<Sei<T>, SeiError> {
    let mut messages = Vec::new();
    let mut collect = |c: &mut SeiReader<'_>, header: SeiPayload| {
        let start = c.logical_bits_read();
        let mut remainder = SeiRemainder::Opaque;
        let data = match header.kind {
            4 => SeiData::Registered(Box::new(codec_video_metadata::registered(c)?)),
            5 => SeiData::Unregistered(user_data::unregistered(c, header.size)?),
            137 => SeiData::MasteringDisplay(mastering_display(c)?),
            144 => SeiData::ContentLight(content_light(c)?),
            _ => match decode(c, header)? {
                SeiSyntax::Known(value) => {
                    remainder = SeiRemainder::Extension;
                    SeiData::Codec(value)
                }
                SeiSyntax::Prefix(value) => SeiData::Codec(value),
                SeiSyntax::Opaque => SeiData::Opaque,
            },
        };
        messages.push(SeiMessage {
            header,
            rbsp_offset: start / 8,
            interpreted_bits: c.logical_bits_read() - start,
            data,
        });
        Ok(remainder)
    };
    read_sei(c, ebsp, extra_names, SeiMode::Collect, |c, h| {
        payload(c, h, true, &mut collect)
    })?;
    Ok(Sei { messages })
}

fn read_sei(
    c: &mut SeiReader<'_>,
    ebsp: &[u8],
    extra_names: &[(u32, &'static str)],
    mut mode: SeiMode<'_>,
    mut read_payload: impl FnMut(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<()>,
) -> Result<(), SeiError> {
    check_ebsp_len(ebsp.len()).map_err(SeiError::Limit)?;
    // A byte-aligned message cannot start at the final stop bit. Find the
    // last nonzero octet once, avoiding quadratic scans on empty messages.
    // Validate the stop and alignment bits separately, even if malformed.
    let last_nonzero = ebsp
        .iter()
        .enumerate()
        .rposition(|(i, &b)| {
            // A capture may have escaped the zero padding as well. Keep the
            // original offset, but never treat its EPB as another message.
            b != 0 && !(b == 3 && i >= 2 && ebsp[i - 2..].starts_with(&[0, 0, 3, 0]))
        })
        .unwrap_or(0);
    let mut index = 0;
    let mut invalid = None;
    while (c.current_pos().byte as usize) < last_nonzero || (index == 0 && c.more_rbsp_data()) {
        // The optional tree may run out of nodes before the grammar runs
        // out of input. Continue validating and collecting the same values.
        // Visiting uses constant space. Each message consumes at least two
        // bytes of the bounded RBSP, even for an empty payload.
        match &mut mode {
            SeiMode::Collect if index as usize == MAX_SEI_MESSAGES => {
                return Err(
                    WireCodecError::InvalidData("SEI message inspection limit exceeded").into(),
                );
            }
            SeiMode::Visit(cancelled) if index % 256 == 0 => {
                if cancelled() {
                    return Err(SeiError::Cancelled);
                }
            }
            _ => {}
        }
        let mut at_boundary = false;
        let mut payload_type = None;
        let result = c.scope_indexed(Sei::<()>::F.messages, index, |c| {
            let vvc = match mode {
                SeiMode::Vvc(placement) => Some(placement),
                _ => None,
            };
            let kind = extended_value(c, SeiPayload::F.kind, extra_names, vvc)?;
            payload_type = Some(kind);
            let size = extended_value(c, SeiPayload::F.size, &[], None)?;
            let start = c.logical_bits_read();
            let result = c.with_rbsp_bytes(size as usize, |c| {
                c.scope(Sei::<()>::F.payload, |c| {
                    read_payload(c, SeiPayload { kind, size })
                })
            });
            at_boundary = c.is_byte_aligned() && (c.logical_bits_read() - start) / 8 == size;
            result
        });
        if let Err(err) = result {
            let err = match payload_type {
                Some(kind) => SeiError::Message {
                    index,
                    kind,
                    source: err,
                },
                None => SeiError::Framing(err),
            };
            if !at_boundary || matches!(mode, SeiMode::Visit(_)) {
                return Err(err);
            }
            if matches!(mode, SeiMode::Collect) {
                invalid.get_or_insert(err);
            }
        }
        index += 1;
    }
    trailing_bits(c, 7)?;
    if index == 0 {
        return Err(WireCodecError::InvalidData("missing SEI message").into());
    }
    invalid.map_or(Ok(()), Err)
}

fn payload(
    c: &mut SeiReader<'_>,
    header: SeiPayload,
    sps_timing: bool,
    decode: impl FnOnce(&mut SeiReader<'_>, SeiPayload) -> WireCodecResult<SeiRemainder>,
) -> WireCodecResult<()> {
    let start = c.logical_bits_read();
    let SeiPayload { kind, size } = header;
    let parsed = decode(c, header);
    // The streaming reader has already consumed all available bits and
    // attached the diagnostic to the field that ran out of data. Do not
    // synthesize an extra empty tail for the declared-but-missing bytes.
    if let Err(err @ WireCodecError::UnexpectedEof { .. }) = parsed {
        return Err(err);
    }
    let used = c.logical_bits_read() - start;
    let remaining = size - used / 8;
    if matches!(parsed, Ok(SeiRemainder::Extension)) {
        return payload_extension(c, remaining);
    }
    if sps_timing && matches!(kind, 0 | 1) && parsed.is_ok() {
        c.computed(Sei::<()>::F.timing_context, || {
            (
                SyntaxValue::Text("No unambiguous SPS timing layout".into()),
                None,
            )
        });
    }
    // Keep even a malformed field inside this message. Do not
    // lose later messages when their boundaries are known.
    opaque_tail(c, remaining, kind)?;
    parsed.map(|_| ())
}

/// Check the physical NAL body size before materializing fragmented bytes.
pub fn check_ebsp_len(bytes: usize) -> WireCodecResult<()> {
    if bytes > DEFAULT_MAX_WIRE_FRAME_LEN {
        return Err(WireCodecError::LengthOverflow {
            value: bytes,
            max: DEFAULT_MAX_WIRE_FRAME_LEN,
        });
    }
    Ok(())
}

/// At a known RBSP end, consume a complete stop bit and its alignment only.
/// A prefix-tolerant reader leaves any other suffix available for inspection.
pub fn read_optional_rbsp_trailing_bits(c: &mut impl RbspBitCursor) -> WireCodecResult<()> {
    const MAX_TRAILING_BITS: usize = u8::BITS as usize;
    let bits = c.available_bits_up_to(MAX_TRAILING_BITS + 1);
    if (1..=MAX_TRAILING_BITS).contains(&bits) && c.has_rbsp_stop_bit() && !c.more_rbsp_data() {
        read_rbsp_trailing_bits(c, bits as u32 - 1)?;
    }
    Ok(())
}

fn read_rbsp_trailing_bits(c: &mut impl BitCursor, alignment: u32) -> WireCodecResult<()> {
    let f = Trailing::F;
    c.scope(Trailing::SCHEMA.root, |c| {
        c.try_map_bit(f.rbsp_stop_one_bit, |v| {
            v.then_some(())
                .ok_or(WireCodecError::InvalidData("expected rbsp_stop_one_bit"))
        })?;
        if alignment != 0 {
            c.try_map_bits(f.rbsp_alignment_zero_bit, alignment, |v| {
                (v == 0)
                    .then_some(())
                    .ok_or(WireCodecError::InvalidData("nonzero RBSP alignment bits"))
            })?;
        }
        Ok(())
    })
}

fn trailing_bits(c: &mut Bits<'_>, alignment: u32) -> WireCodecResult<()> {
    read_rbsp_trailing_bits(c, alignment)?;
    // Annex-B trailing_zero_8bits are outside the RBSP stop/alignment syntax.
    if c.has_bits(8) {
        c.byte_field(
            Trailing::F.trailing_zero_8bits,
            |source| {
                while source.has_bits(8) {
                    if source.read_bits(8)? != 0 {
                        return Err(WireCodecError::InvalidData(
                            "nonzero bytes after RBSP trailing bits",
                        ));
                    }
                }
                Ok(())
            },
            byte_range,
        )?;
    }
    Ok(())
}

// Each 0xff extends the type or size by 255. Keep one field even for very
// long runs and never allocate a buffer proportional to a declared size.
fn read_extended_value(source: &mut impl BitRead) -> WireCodecResult<u32> {
    let mut sum = 0u32;
    loop {
        let byte = source.read_u8(8)?;
        sum = sum
            .checked_add(u32::from(byte))
            .ok_or(WireCodecError::VarIntOverflow("SEI"))?;
        if byte != 0xff {
            return Ok(sum);
        }
    }
}

fn extended_value(
    c: &mut Bits<'_>,
    field: FieldSpec,
    extra_names: &[(u32, &'static str)],
    vvc: Option<VvcSei>,
) -> WireCodecResult<u32> {
    c.byte_field(
        field,
        |source| read_extended_value(source),
        |&value, _| {
            let label = if let Some(vvc) = vvc {
                Some(vvc.label(value))
            } else if field == SeiPayload::F.kind {
                match value {
                    0 => Some("buffering_period"),
                    1 => Some("pic_timing"),
                    4 => Some("user_data_registered_itu_t_t35"),
                    5 => Some("user_data_unregistered"),
                    6 => Some("recovery_point"),
                    137 => Some("mastering_display_colour_volume"),
                    144 => Some("content_light_level_info"),
                    _ => extra_names
                        .iter()
                        .find_map(|&(id, name)| (id == value).then_some(name)),
                }
            } else {
                None
            };
            (SyntaxValue::UInt(value.into()), label.map(Cow::Borrowed))
        },
    )
}

fn byte_range(_: &(), span: BitSpan) -> (SyntaxValue, Option<Cow<'static, str>>) {
    // BytesRange always references the original escaped buffer. The logical
    // length (excluding any internal EPBs) lives in span.effective_bits.
    (
        SyntaxValue::BytesRange {
            start: span.start.byte,
            len: span.end.byte - span.start.byte,
        },
        None,
    )
}

fn skip_bytes(source: &mut impl BitRead, mut len: u32) -> WireCodecResult<()> {
    // A hostile declared size can overflow when converted to a bit count.
    while len > 0 {
        let bytes = len.min(8);
        source.read_bits(bytes * 8)?;
        len -= bytes;
    }
    Ok(())
}

fn blob(c: &mut Bits<'_>, field: FieldSpec, len: u32) -> WireCodecResult<()> {
    c.byte_field(field, |source| skip_bytes(source, len), byte_range)
}

// Includes the current partially consumed byte, if any.
fn opaque_tail(c: &mut Bits<'_>, mut remaining: u32, kind: u32) -> WireCodecResult<()> {
    if !c.is_byte_aligned() {
        c.bits(
            Sei::<()>::F.payload_bits,
            8 - u32::from(c.current_pos().bit),
        )?;
        remaining -= 1;
    }
    if remaining > 0 {
        let field = if matches!(kind, 4 | 5) {
            Sei::<()>::F.user_data_payload_byte
        } else {
            Sei::<()>::F.payload_bytes
        };
        blob(c, field, remaining)?;
    }
    Ok(())
}

// Annex D: the last one bit of a nonempty tail separates reserved
// extension data from byte alignment. Keep large extensions as one range.
fn payload_extension(c: &mut Bits<'_>, mut remaining: u32) -> WireCodecResult<()> {
    if remaining == 0 {
        return Ok(());
    }
    let f = Sei::<()>::F;
    if remaining > 1 && !c.is_byte_aligned() {
        c.bits(
            f.reserved_payload_extension_data,
            8 - u32::from(c.current_pos().bit),
        )?;
        remaining -= 1;
    }
    if remaining > 1 {
        blob(c, f.reserved_payload_extension_data, remaining - 1)?;
    }
    // Only the final byte remains, so probing never scans a large payload.
    while c.more_rbsp_data() {
        c.bit(f.reserved_payload_extension_data)?;
    }
    let marker = c.try_map_bit(f.payload_bit_equal_to_one, |bit| {
        bit.then_some(()).ok_or(WireCodecError::InvalidData(
            "missing SEI payload alignment bit",
        ))
    });
    // Consume the padding even if the marker was invalid, so subsequent
    // messages still start at their declared byte boundary.
    if !c.is_byte_aligned() {
        c.try_map_bits(
            f.payload_bit_equal_to_zero,
            8 - u32::from(c.current_pos().bit),
            |v| {
                (v == 0).then_some(()).ok_or(WireCodecError::InvalidData(
                    "nonzero SEI payload alignment bits",
                ))
            },
        )?;
    }
    marker
}

fn mastering_display<C: BitCursor>(c: &mut C) -> WireCodecResult<MasteringDisplay> {
    let f = MasteringDisplay::F;
    let primary = |c: &mut C, index| {
        c.scope_indexed(f.display_primaries, index, |c| -> WireCodecResult<_> {
            Ok(DisplayPrimary {
                display_primaries_x: c.u16_bits(DisplayPrimary::F.display_primaries_x, 16)?,
                display_primaries_y: c.u16_bits(DisplayPrimary::F.display_primaries_y, 16)?,
            })
        })
    };
    Ok(MasteringDisplay {
        display_primaries: [primary(c, 0)?, primary(c, 1)?, primary(c, 2)?],
        white_point_x: c.u16_bits(f.white_point_x, 16)?,
        white_point_y: c.u16_bits(f.white_point_y, 16)?,
        max_display_mastering_luminance: c.u32_bits(f.max_display_mastering_luminance, 32)?,
        min_display_mastering_luminance: c.u32_bits(f.min_display_mastering_luminance, 32)?,
    })
}

fn content_light(c: &mut impl BitCursor) -> WireCodecResult<ContentLight> {
    let f = ContentLight::F;
    Ok(ContentLight {
        max_content_light_level: c.u16_bits(f.max_content_light_level, 16)?,
        max_pic_average_light_level: c.u16_bits(f.max_pic_average_light_level, 16)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxNode, ebsp::rbsp_vec_to_ebsp_bytes};

    fn node<'a>(tree: &'a SyntaxTree, path: &str) -> &'a SyntaxNode {
        tree.find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in {tree}"))
    }

    #[test]
    fn length_prefixes_diagnose_empty_nalus_and_preserve_relative_offsets() {
        use LengthPrefixedNalu::{Complete, Empty};

        for width in 1..=4usize {
            let mut data = vec![0; width];
            data.extend(&2u32.to_be_bytes()[4 - width..]);
            data.extend([0x65, 0x88]);
            data.extend(&1u32.to_be_bytes()[4 - width..]);
            data.push(0x41);
            let first = 2 * width;
            let second = first + 2 + width;
            assert!(length_prefixed_nalus(&data, width as u8).eq([
                Empty(0..width),
                Complete(first..first + 2),
                Complete(second..second + 1)
            ]));
        }
        assert!(length_prefixed_nalus(&[], 4).next().is_none());
        assert!(length_prefixed_nalus(&[0; 8], 4).eq([Empty(0..4), Empty(4..8)]));
    }

    #[test]
    fn length_prefix_errors_distinguish_missing_payload_and_partial_prefix() {
        use LengthPrefixedNalu::{Complete, InvalidWidth, Truncated, TruncatedPrefix};

        assert!(
            length_prefixed_nalus(&[0, 1, 0x65, 0], 2).eq([Complete(2..3), TruncatedPrefix(3..4)])
        );
        assert!(length_prefixed_nalus(&[1, 0x65, 2], 1).eq([
            Complete(1..2),
            Truncated {
                prefix: 2..3,
                declared: 2,
                available: 3..3
            }
        ]));
        assert!(
            length_prefixed_nalus(&[0xff, 0xff, 0xff, 0xff, 0x41], 4).eq([Truncated {
                prefix: 0..4,
                declared: u32::MAX as usize,
                available: 4..5
            }])
        );
        for width in [0, 5, u8::MAX] {
            assert!(length_prefixed_nalus(&[0, 1], width).eq([InvalidWidth(width)]));
        }
    }

    #[test]
    fn aud_picture_type_tables_match_all_three_bit_codes() {
        let labels = [
            "I",
            "I, P",
            "I, P, B",
            "SI",
            "SI, SP",
            "I, SI",
            "I, SI, P, SP",
            "I, SI, P, SP, B",
        ];
        for (hevc, name, table) in [
            (false, "primary_pic_type", AvcAud::TABLE),
            (true, "pic_type", HevcAud::TABLE),
        ] {
            assert!(table.lookup(8).is_none());
            for code in 0..=7u8 {
                let bytes = [code << 5 | 0x10];
                let plain = decode_aud(&bytes, hevc);
                let report = inspect_aud(&bytes, hevc);
                let field = node(&report.tree, name);
                assert_eq!(field.value, SyntaxValue::UInt(code.into()));
                assert_eq!(field.span.start, BitPos::new(0, 0));
                assert_eq!(field.span.end, BitPos::new(0, 3));
                assert_eq!(field.span.effective_bits, 3);
                for bit in 0..3 {
                    assert_eq!(
                        report.tree.node_at_bit(BitPos::new(0, bit)),
                        BitHit::Node(field.id)
                    );
                }
                let entry = table.lookup(code.into()).unwrap();
                assert!(std::ptr::eq(field.value_info().unwrap(), entry));
                assert!(entry.summary.is_some());
                if hevc && code >= 3 {
                    assert_eq!(entry.key, ValueKey::Range(3, 7));
                    assert_eq!(entry.status, ValueStatus::Reserved);
                    assert_eq!(entry.label, "Reserved");
                    for result in [plain, report.parsed] {
                        assert!(matches!(
                            result,
                            Err(WireCodecError::InvalidData("reserved HEVC pic_type"))
                        ));
                    }
                    assert_eq!(field.status, NodeStatus::Invalid);
                    assert_eq!(report.tree.diagnostics.len(), 1);
                    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
                    assert_eq!(report.tree.diagnostics[0].span, field.span);
                } else {
                    let value = plain.unwrap();
                    assert_eq!(report.parsed.unwrap(), value);
                    assert_eq!(field.status, NodeStatus::Ok);
                    assert!(report.tree.diagnostics.is_empty());
                    assert_eq!(entry.key, ValueKey::Exact(code.into()));
                    assert_eq!(entry.status, ValueStatus::Assigned);
                    assert_eq!(entry.label, labels[usize::from(code)]);
                    assert!(std::ptr::eq(value.value_info().unwrap(), entry));
                    assert_eq!(value.inspect_label().as_deref(), Some(entry.label));
                    assert_eq!(field.meaning.as_deref(), Some(entry.label));
                }
            }
            let report = inspect_aud(&[], hevc);
            for result in [decode_aud(&[], hevc), report.parsed] {
                assert!(matches!(result, Err(WireCodecError::UnexpectedEof { .. })));
            }
            let field = node(&report.tree, name);
            assert_eq!(field.status, NodeStatus::Truncated);
            assert_eq!(field.span.start, BitPos::new(0, 0));
            assert_eq!(field.span.end, field.span.start);
            assert!(field.value_info().is_none());
            assert_eq!(report.tree.diagnostics[0].node_id, field.id);
            assert_eq!(report.tree.diagnostics[0].span, field.span);
        }
    }

    #[test]
    fn optional_rbsp_end_consumes_only_a_stop_bit_followed_by_zeroes() {
        for width in 1..=8 {
            for suffix in 0..(1u16 << width) {
                let mut cursor = OwnedRbspBitReader::new([suffix as u8]);
                cursor.read_bits(8 - width).unwrap();
                read_optional_rbsp_trailing_bits(&mut cursor).unwrap();
                let consumed = suffix == 1 << (width - 1);
                let expected = if consumed { 0 } else { width as usize };
                assert_eq!(
                    cursor.available_bits_up_to(9),
                    expected,
                    "{width} bits, {suffix:#x}"
                );
            }
        }
    }

    #[test]
    fn aud_validates_stop_alignment_and_annex_b_padding() {
        let report = inspect_aud(&[0xf0, 0, 0], false);
        let expected = Aud::Avc(AvcAud {
            primary_pic_type: 7,
        });
        assert_eq!(report.parsed.unwrap(), expected);
        assert_eq!(decode_aud(&[0xf0, 0, 0], false).unwrap(), expected);
        let avc = report.tree;
        assert!(avc.diagnostics.is_empty());
        assert_eq!(node(&avc, "primary_pic_type").value, SyntaxValue::UInt(7));
        assert_eq!(
            node(&avc, "rbsp_stop_one_bit").span.start,
            BitPos::new(0, 3)
        );
        assert_eq!(node(&avc, "rbsp_alignment_zero_bit").span.effective_bits, 4);
        assert_eq!(node(&avc, "trailing_zero_8bits").span.byte_range(), 1..3);
        let hevc = inspect_aud(&[0x50], true).tree;
        assert!(hevc.diagnostics.is_empty());
        assert_eq!(node(&hevc, "pic_type").value, SyntaxValue::UInt(2));
        for (bytes, name) in [
            (&[0x40][..], "rbsp_stop_one_bit"),
            (&[0x51][..], "rbsp_alignment_zero_bit"),
            (&[0x50, 1][..], "trailing_zero_8bits"),
        ] {
            let report = inspect_aud(bytes, true);
            assert_eq!(
                report.parsed.unwrap_err().to_string(),
                decode_aud(bytes, true).unwrap_err().to_string()
            );
            let tree = report.tree;
            assert_eq!(node(&tree, name).status, NodeStatus::Invalid);
            assert_eq!(tree.diagnostics[0].node_id, node(&tree, name).id);
            assert_eq!(tree.diagnostics[0].span, node(&tree, name).span);
        }
    }

    #[test]
    fn escaped_zero_padding_does_not_create_an_extra_sei_message() {
        let tree = inspect_sei(&[42, 1, 7, 0x80, 0, 0, 3, 0, 0, 3, 0]);
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert!(tree.find_by_path("message[1]").is_none());
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(3)
        );
        assert_eq!(node(&tree, "trailing_zero_8bits").span.byte_range(), 4..11);
        assert_eq!(tree.ebsp_escapes, [6, 9]);
    }

    #[test]
    fn sei_spans_exclude_leading_escapes_and_include_internal_escapes() {
        // The next type starts after an EPB caused by the PREVIOUS message.
        let raw = [42, 5, 0, 0, 3, 1, 0, 0, 3, 1, 1, 0x80, 0x80, 0, 0];
        let report = inspect_sei_with(&raw, &[], |_, _| Ok(SeiSyntax::<()>::Opaque));
        let values = report.parsed.unwrap();
        assert_eq!(values.messages[1].rbsp_offset, 9);
        assert_eq!(values.messages[0].interpreted_bits, 0);
        assert_eq!(
            values,
            decode_sei_with(&raw, |_, _| Ok(SeiSyntax::<()>::Opaque)).unwrap()
        );
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(tree.ebsp_escapes, [4, 8]);
        let blob = node(&tree, "message[0].payload.payload_bytes");
        assert_eq!(blob.value, SyntaxValue::BytesRange { start: 2, len: 6 });
        assert_eq!(blob.span.effective_bits, 40);
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(4)),
            BitHit::EmulationPreventionByte {
                byte: 4,
                enclosing_node: Some(blob.id),
            }
        );
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 9..12);
        assert_eq!(
            node(&tree, "message[1].payload_type").span.byte_range(),
            9..10
        );
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(12)
        );
        assert_eq!(node(&tree, "trailing_zero_8bits").span.byte_range(), 13..15);
    }

    #[test]
    fn sei_user_data_has_uuid_t35_extension_and_logical_boundaries() {
        let mut rbsp = vec![5, 18];
        rbsp.extend(0..16);
        rbsp.extend([0xaa, 0xbb, 4, 3, 0xff, 0x45, 0xde, 0x80]);
        let parsed = decode_sei_with(&rbsp, |_, _| Ok(SeiSyntax::<()>::Opaque)).unwrap();
        let SeiData::Unregistered(uuid) = &parsed.messages[0].data else {
            panic!()
        };
        assert_eq!(
            uuid.uuid_iso_iec_11578,
            0x00010203_0405_0607_0809_0a0b0c0d0e0f
        );
        assert_eq!(parsed.messages[0].interpreted_bits, 128);
        assert!(matches!(parsed.messages[1].data, SeiData::Registered(_)));
        let tree = inspect_sei(&rbsp);
        assert!(tree.diagnostics.is_empty());
        assert_eq!(
            node(&tree, "uuid_iso_iec_11578").value,
            SyntaxValue::Text("00010203-0405-0607-0809-0a0b0c0d0e0f".into())
        );
        assert_eq!(
            node(&tree, "message[0].payload.user_data_payload_byte")
                .span
                .byte_range(),
            18..20
        );
        assert_eq!(
            node(&tree, "itu_t_t35_country_code_extension_byte").value,
            SyntaxValue::UInt(0x45)
        );
        assert_eq!(
            node(&tree, "message[1].payload.user_data_payload_byte")
                .span
                .byte_range(),
            24..25
        );
    }

    #[test]
    fn sei_hdr_fields_and_extended_lengths_are_traced_without_per_byte_nodes() {
        let mut rbsp = vec![137, 24];
        for xy in 1u16..=8 {
            rbsp.extend(xy.to_be_bytes());
        }
        rbsp.extend(10_000_000u32.to_be_bytes());
        rbsp.extend(1u32.to_be_bytes());
        rbsp.extend([144, 4, 3, 0xe8, 1, 0x90, 0xff, 0xff, 1, 0xff, 2]);
        rbsp.extend([0x55; 257]);
        rbsp.push(0x80);
        let bytes = rbsp_vec_to_ebsp_bytes(rbsp);
        let report = inspect_sei_with(&bytes, &[], |_, _| Ok(SeiSyntax::<()>::Opaque));
        let parsed = report.parsed.unwrap();
        assert_eq!(
            parsed,
            decode_sei_with(&bytes, |_, _| Ok(SeiSyntax::<()>::Opaque)).unwrap()
        );
        let SeiData::MasteringDisplay(display) = &parsed.messages[0].data else {
            panic!()
        };
        assert_eq!(display.display_primaries[2].display_primaries_y, 6);
        assert_eq!(display.min_display_mastering_luminance, 1);
        assert_eq!(
            parsed.messages[1].data,
            SeiData::ContentLight(ContentLight {
                max_content_light_level: 1000,
                max_pic_average_light_level: 400,
            })
        );
        assert_eq!(
            parsed.messages[2].header,
            SeiPayload {
                kind: 511,
                size: 257
            }
        );
        assert_eq!(parsed.messages[2].data, SeiData::Opaque);
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty());
        assert_eq!(
            node(&tree, "display_primaries[2].display_primaries_y").value,
            SyntaxValue::UInt(6)
        );
        assert_eq!(
            node(&tree, "min_display_mastering_luminance").value,
            SyntaxValue::UInt(1)
        );
        assert_eq!(
            node(&tree, "max_content_light_level").value,
            SyntaxValue::UInt(1000)
        );
        assert_eq!(
            node(&tree, "max_pic_average_light_level").value,
            SyntaxValue::UInt(400)
        );
        assert_eq!(
            node(&tree, "message[2].payload_type").value,
            SyntaxValue::UInt(511)
        );
        assert_eq!(
            node(&tree, "message[2].payload_size").value,
            SyntaxValue::UInt(257)
        );
        assert_eq!(node(&tree, "payload_bytes").span.effective_bits, 257 * 8);
        assert!(tree.nodes.len() < 50);
    }

    #[test]
    fn bounded_payload_stops_at_logical_end_and_resumes_after_an_escape() {
        let raw = [6, 3, 0, 0, 3, 0, 1, 2, 0x12, 0x34, 0x80];
        let tree = inspect_sei_with(&raw, &[], |b, message| {
            let kind = message.kind;
            if kind == 6 {
                assert!(b.has_bits(24));
                assert!(!b.has_bits(25));
                assert!(!b.more_rbsp_data());
                b.ue(Sei::<()>::F.payload_bits)?;
            }
            Ok(SeiSyntax::<()>::Opaque)
        })
        .tree;
        let first = node(&tree, "message[0]");
        assert_eq!(first.status, NodeStatus::Truncated);
        assert_eq!(first.span.byte_range(), 0..6);
        assert_eq!(first.span.effective_bits, 40);
        assert_eq!(
            node(&tree, "message[0].payload.payload_bits")
                .span
                .byte_range(),
            2..6
        );
        assert_eq!(tree.ebsp_escapes, [4]);
        assert_eq!(
            node(&tree, "message[1].payload.payload_bytes")
                .span
                .byte_range(),
            8..10
        );
        assert_eq!(node(&tree, "message[1]").status, NodeStatus::Ok);
    }

    #[test]
    fn extensions_invalid_alignment_and_partial_context_preserve_later_messages() {
        let raw = [
            6, 3, 0xf5, 0x11, 0x20, 6, 1, 0x80, 0, 2, 0xda, 0xff, 42, 1, 0x55, 0x80,
        ];
        let tree = inspect_sei_with(&raw, &[], |b, message| {
            let kind = message.kind;
            if kind == 6 || kind == 0 {
                b.bit(Sei::<()>::F.reserved_payload_extension_data)?;
            }
            Ok(if kind == 6 {
                SeiSyntax::Known(())
            } else {
                SeiSyntax::Prefix(())
            })
        })
        .tree;
        let marker = node(&tree, "message[0].payload.payload_bit_equal_to_one");
        assert_eq!(marker.span.start, BitPos::new(4, 2));
        assert_eq!(node(&tree, "message[1]").status, NodeStatus::Invalid);
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 5..8);
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(
            node(&tree, "message[2].payload.payload_bits")
                .span
                .effective_bits,
            7
        );
        assert_eq!(
            node(&tree, "message[2].payload.payload_bytes")
                .span
                .byte_range(),
            11..12
        );
        assert!(
            tree.find_by_path("message[2].payload.timing_context")
                .is_some()
        );
        assert_eq!(node(&tree, "message[3]").span.byte_range(), 12..15);
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(15)
        );
    }

    pub(super) const HDR10_PLUS: &[u8] = &[
        0xb5, 0, 0x3c, 0, 1, 4, 1, 0x40, 0, 0x1f, 0x41, 0x86, 0xa0, 0x9c, 0x40, 0x3a, 0x98, 0x13,
        0x88, 8, 0x28, 0x2e, 0xe2, 0xfa, 0x71, 0, 0x40, 0x4c, 0x80, 0xe1, 8, 0xc8, 0x96, 0x24, 0,
    ];

    #[test]
    fn truncated_dynamic_hdr_stops_before_the_next_sei_even_if_the_next_byte_fits() {
        let data = HDR10_PLUS;
        for end in 6..=data.len() {
            let mut raw = vec![4, end as u8];
            raw.extend_from_slice(&data[..end]);
            raw.extend([144, 4, 3, 0xe8, 1, 0x90, 0x80]);
            let tree = inspect_sei(&raw);
            let message = node(&tree, "message[0]");
            assert_eq!(message.span.end, BitPos::from_byte(2 + end));
            if end == data.len() {
                assert!(tree.diagnostics.is_empty() && !tree.is_partial());
                let knee = node(
                    &tree,
                    "message[0].payload.hdr10_plus.mapping[0].knee_point_x",
                );
                assert_eq!(knee.value, SyntaxValue::UInt(800));
                assert_eq!(knee.span.start, BitPos::new(29, 2));
                assert!(
                    matches!(tree.node_at_bit(knee.span.start),BitHit::Node(id) if id == knee.id)
                );
            } else {
                assert_eq!(message.status, NodeStatus::Truncated, "{end}");
                assert!(
                    tree.diagnostics
                        .iter()
                        .all(|d| d.span.end <= message.span.end)
                );
            }
            assert_eq!(
                node(&tree, "message[1].payload.max_content_light_level").value,
                SyntaxValue::UInt(1000)
            );
            assert_eq!(node(&tree, "message[1]").status, NodeStatus::Ok);
        }
    }

    #[test]
    fn registered_captions_are_identified_and_bound_to_their_own_message() {
        let mut rbsp = vec![];
        for (provider, count) in [(0x31, 1), (0x31, 2), (0x3c, 1)] {
            rbsp.extend([4, 14, 0xb5, 0, provider]);
            rbsp.extend(b"GA94");
            rbsp.extend([3, 0xc0 | count, 0xff, 0xfc, 0x94, 0x2c, 0xff]);
        }
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp);
        assert_eq!(node(&tree, "cc_count").value, SyntaxValue::UInt(1));
        assert_eq!(
            node(&tree, "cc_construct[0].cc_valid").value,
            SyntaxValue::Bool(true)
        );
        assert_eq!(
            node(&tree, "cc_construct[0].cc_data_1").span.byte_range(),
            13..14
        );
        assert_eq!(
            node(&tree, "cc_construct[0].cc_data_2").value,
            SyntaxValue::UInt(0x2c)
        );
        assert_eq!(node(&tree, "message[1]").status, NodeStatus::Truncated);
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 16..32);
        assert_eq!(node(&tree, "message[2]").status, NodeStatus::Ok);
        assert!(
            tree.find_by_path("message[2].payload.user_identifier")
                .is_none()
        );
        assert_eq!(
            node(&tree, "message[2].payload.provider_oriented_code").value,
            SyntaxValue::UInt(u16::from_be_bytes(*b"GA").into())
        );
        assert_eq!(
            node(&tree, "message[2].payload.user_data_payload_byte")
                .span
                .byte_range(),
            39..48
        );
    }

    #[test]
    fn repeated_caption_lists_keep_parsing_after_the_tree_budget() {
        let mut message = vec![4, 104, 0xb5, 0, 0x31];
        message.extend(b"GA94");
        message.extend([3, 0xdf, 0xff]);
        for _ in 0..31 {
            message.extend([0xfc, 1, 2]);
        }
        message.push(0xff);
        // Each of the 31 caption constructs contributes five fields.
        // Leave at least one more message after the budget is exhausted.
        let mut rbsp = message.repeat(SyntaxTree::MAX_NODES / (31 * 5) + 2);
        rbsp.push(0x80);
        let common = |_: &mut SeiReader<'_>, _: SeiPayload| Ok(SeiSyntax::<()>::Opaque);
        let report = inspect_sei_with(&rbsp, &[], common);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.messages.len(), (rbsp.len() - 1) / message.len());
        assert_eq!(parsed, decode_sei_with(&rbsp, common).unwrap());
        let tree = report.tree;
        let root = tree.root().unwrap();
        assert!(tree.output_budget_exhausted);
        assert_eq!(tree.nodes.len(), SyntaxTree::MAX_NODES);
        assert_eq!(tree.diagnostics.len(), 1);
        assert!(tree.diagnostics[0].message.contains("budget"));
        assert_eq!(tree.diagnostics[0].node_id, root.id);
        assert_eq!(tree.diagnostics[0].span.start, root.span.end);
        assert_eq!(root.status, NodeStatus::Ok);
        assert_eq!(root.span.end, BitPos::from_byte(rbsp.len()));
        // The omitted suffix still participates in validation.
        *rbsp.last_mut().unwrap() = 0x81;
        assert!(inspect_sei_with(&rbsp, &[], common).parsed.is_err());
        assert!(decode_sei_with(&rbsp, common).is_err());
    }

    #[test]
    fn small_sei_messages_still_obey_the_count_limit() {
        let mut rbsp = [42, 1, 0x55].repeat(4097);
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp);
        assert_eq!(tree.diagnostics.len(), 1);
        assert!(tree.diagnostics[0].message.contains("inspection limit"));
        assert_eq!(tree.root().unwrap().span.end, BitPos::from_byte(4096 * 3));
    }

    #[test]
    fn encoder_uuid_controls_text_preview_without_replacing_raw_bytes() {
        let mut rbsp = Vec::new();
        for (id, name) in [
            (0xdc45e9bd_e6d9_48b7_962c_d820d923eeefu128, "x264"),
            (0x2ca2de09_b517_47db_bb55_a4fe7fc2fc4eu128, "x265"),
            (1, "x265"),
        ] {
            rbsp.extend([5, 21]);
            rbsp.extend(id.to_be_bytes());
            rbsp.extend(name.as_bytes());
            rbsp.push(0);
        }
        rbsp.push(0x80);
        let tree = inspect_sei(&rbsp_vec_to_ebsp_bytes(rbsp));
        assert!(tree.diagnostics.is_empty(), "{tree}");
        for (i, name) in ["x264", "x265"].iter().enumerate() {
            let field = node(&tree, &format!("message[{i}].payload.encoder_info"));
            assert_eq!(field.meaning.as_deref(), Some(*name));
            assert_eq!(field.span.effective_bits, 40);
            assert!(matches!(
                field.value,
                SyntaxValue::BytesRange { len: 5, .. }
            ));
        }
        assert!(
            tree.find_by_path("message[2].payload.encoder_info")
                .is_none()
        );
        assert_eq!(
            node(&tree, "message[2].payload.user_data_payload_byte")
                .span
                .effective_bits,
            40
        );
    }

    #[test]
    fn short_declared_payload_does_not_read_the_next_message() {
        let tree = inspect_sei(&[5, 2, 1, 2, 4, 1, 0xff, 144, 4, 0x03, 0xe8, 1, 0x90, 0x80]);
        assert_eq!(tree.diagnostics.len(), 2);
        assert_eq!(node(&tree, "message[0]").span.byte_range(), 0..4);
        assert_eq!(node(&tree, "message[1]").span.byte_range(), 4..7);
        assert_eq!(node(&tree, "message[2]").status, NodeStatus::Ok);
        assert_eq!(
            node(&tree, "max_content_light_level").value,
            SyntaxValue::UInt(1000)
        );
        assert_eq!(
            node(&tree, "rbsp_stop_one_bit").span.start,
            BitPos::from_byte(13)
        );
    }

    #[test]
    fn truncated_or_hostile_sei_preserves_available_wire_spans_and_diagnostics() {
        let mut ebsp = vec![42];
        ebsp.extend([0xff; 4096]);
        ebsp.extend([0, 0, 0, 3, 1]);
        let tree = inspect_sei(&ebsp);
        let payload = node(&tree, "payload_bytes");
        assert_eq!(payload.status, NodeStatus::Truncated);
        assert_eq!(payload.span.byte_range(), 4098..4102);
        assert_eq!(payload.span.effective_bits, 24);
        assert_eq!(tree.ebsp_escapes, [4100]);
        assert!(tree.nodes.len() < 10);
        assert_eq!(tree.diagnostics[0].span, payload.span);
        for (bytes, field) in [
            (&[0xff, 0xff][..], "payload_type"),
            (&[42, 0xff][..], "payload_size"),
            (&[5, 16, 1, 2][..], "uuid_iso_iec_11578"),
            (&[42, 1, 0x80][..], "rbsp_stop_one_bit"),
        ] {
            let truncated = inspect_sei(bytes);
            assert_eq!(node(&truncated, field).status, NodeStatus::Truncated);
            assert_eq!(truncated.diagnostics.len(), 1, "{truncated}");
            assert_eq!(truncated.diagnostics[0].node_id, node(&truncated, field).id);
        }
        assert_eq!(
            node(&inspect_sei(&[42, 1, 1, 0x81]), "rbsp_alignment_zero_bit").status,
            NodeStatus::Invalid
        );
        assert!(!inspect_sei(&[]).diagnostics.is_empty());
        assert!(!inspect_sei(&[0x80]).diagnostics.is_empty());
    }

    #[test]
    fn annex_b_framing_reports_both_byte_stream_definitions() {
        use crate::annexb::AnnexB;
        use wire_codec::WireInspectWith;

        // Annex B framing cites both AVC and HEVC byte-stream clauses.
        let annexb = AnnexB::inspect_slice_with(&[0, 0, 0, 1, 0x09, 0xf0, 0], 4..6);
        assert!(annexb.parsed.is_ok());
        let payload = node(&annexb.tree, "payload");
        assert_eq!(payload.span.byte_range(), 4..6);
        assert!(annexb.tree.coverage_map().is_opaque(payload.id));
        assert_eq!(annexb.tree.coverage().opaque_ranges, 1);
        assert!(annexb.tree.is_partial());
        let sc_refs: Vec<_> = node(&annexb.tree, "start_code")
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert!(sc_refs.iter().any(|c| c == "ITU-T H.264 Annex B.1.1"));
        assert!(sc_refs.iter().any(|c| c == "ITU-T H.265 Annex B.2.1"));
        assert!(
            node(&annexb.tree, "trailing_zero_8bits")
                .semantics()
                .field
                .semantics
                .note
                .is_some()
        );
    }

    #[test]
    fn delimiters_keep_picture_types_separate_from_annex_b_padding() {
        use wire_codec::CitationPolicy;

        let avc_aud = inspect_aud(&[0xf0, 0], false).tree;
        let avc_pic = node(&avc_aud, "primary_pic_type").semantics();
        assert_eq!(
            avc_pic.field.semantics.citation_policy,
            CitationPolicy::DirectOnly
        );
        let avc_refs: Vec<_> = avc_pic.refs().map(|r| r.citation()).collect();
        assert!(avc_refs.iter().all(|c| c.starts_with("ITU-T H.264")));
        assert!(avc_refs.iter().any(|c| c == "ITU-T H.264 Table 7-5"));
        let tz_refs: Vec<_> = node(&avc_aud, "trailing_zero_8bits")
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert!(tz_refs.iter().any(|c| c == "ITU-T H.264 Annex B.1.1"));
        assert!(tz_refs.iter().any(|c| c == "ITU-T H.265 Annex B.2.1"));
        assert!(!tz_refs.iter().any(|c| c.contains("7.3.2.11")));

        let hevc_aud = inspect_aud(&[0x50], true).tree;
        let hevc_pic = node(&hevc_aud, "pic_type").semantics();
        assert_eq!(
            hevc_pic.field.semantics.citation_policy,
            CitationPolicy::DirectOnly
        );
        let hevc_refs: Vec<_> = hevc_pic.refs().map(|r| r.citation()).collect();
        assert!(hevc_refs.iter().all(|c| c.starts_with("ITU-T H.265")));
        assert!(hevc_refs.iter().any(|c| c == "ITU-T H.265 Table 7-2"));
    }

    #[test]
    fn sei_timing_diagnostic_is_local_but_hdr_values_cite_annex_d() {
        use wire_codec::CitationPolicy;

        let timing_tree = inspect_sei(&[1, 1, 0x00, 0x80]);
        let timing_sem = node(&timing_tree, "message[0].payload.timing_context").semantics();
        assert_eq!(
            timing_sem.field.semantics.citation_policy,
            CitationPolicy::Local
        );
        assert_eq!(timing_sem.refs().count(), 0);

        // HDR SEI units and Annex D citations.
        let mut hdr_rbsp = vec![137, 24];
        for xy in 1u16..=8 {
            hdr_rbsp.extend(xy.to_be_bytes());
        }
        hdr_rbsp.extend(10_000_000u32.to_be_bytes());
        hdr_rbsp.extend(1u32.to_be_bytes());
        hdr_rbsp.extend([144, 4, 3, 0xe8, 1, 0x90, 0x80]);
        let hdr_tree = inspect_sei(&rbsp_vec_to_ebsp_bytes(hdr_rbsp));
        let px = node(&hdr_tree, "display_primaries[0].display_primaries_x");
        assert_eq!(px.desc.unit, Some("0.00002"));
        assert_eq!(
            px.semantics().refs().next().unwrap().citation(),
            "ITU-T H.264 Annex D.1"
        );
        assert_eq!(
            node(&hdr_tree, "max_display_mastering_luminance").desc.unit,
            Some("0.0001 cd/m^2")
        );
        assert_eq!(
            node(&hdr_tree, "max_content_light_level").desc.unit,
            Some("cd/m^2")
        );
    }

    #[test]
    fn registered_captions_cite_their_external_sources_and_encoder_text_is_local() {
        use wire_codec::CitationPolicy;

        let mut user_rbsp = vec![4, 14, 0xb5, 0, 0x31];
        user_rbsp.extend(b"GA94");
        user_rbsp.extend([3, 0xc1, 0xff, 0xfc, 0x94, 0x2c, 0xff]);
        user_rbsp.extend([5, 21]);
        user_rbsp.extend(0xdc45e9bd_e6d9_48b7_962c_d820d923eeefu128.to_be_bytes());
        user_rbsp.extend(b"x264\0");
        user_rbsp.push(0x80);
        let user_tree = inspect_sei(&rbsp_vec_to_ebsp_bytes(user_rbsp));
        for cited in ["itu_t_t35_country_code", "uuid_iso_iec_11578"] {
            let refs: Vec<_> = node(&user_tree, cited)
                .semantics()
                .refs()
                .map(|r| r.citation())
                .collect();
            assert!(refs.iter().any(|c| c == "ITU-T H.264 Annex D.1"), "{cited}");
            assert!(refs.iter().any(|c| c == "ITU-T H.265 Annex D.2"), "{cited}");
        }
        assert_eq!(
            node(&user_tree, "encoder_info")
                .semantics()
                .field
                .semantics
                .citation_policy,
            CitationPolicy::Local
        );
        assert!(
            node(&user_tree, "encoder_info")
                .semantics()
                .refs()
                .next()
                .is_none()
        );
        for (external, spec, clause) in [
            (
                "itu_t_t35_country_code",
                &media_standards::T35_2000,
                "Annex A",
            ),
            ("itu_t_t35_provider_code", &media_standards::T35_2000, "3.2"),
            (
                "itu_t_t35_provider_code",
                &media_standards::SCTE_128_1_2013,
                "8.1",
            ),
            (
                "user_identifier",
                &media_standards::ATSC_A53_4_2007,
                "6.2.3",
            ),
            ("cc_data", &media_standards::ATSC_A53_4_2007, "Table 6.7"),
            ("cc_count", &media_standards::ATSC_A53_4_2007, "6.2.3.1"),
            (
                "cc_construct[0].cc_valid",
                &media_standards::ATSC_A53_4_2007,
                "6.2.3.1",
            ),
        ] {
            let sem = node(&user_tree, external).semantics();
            assert!(sem.field.semantics.summary.is_some(), "{external}");
            assert!(
                sem.refs()
                    .any(|r| r.spec == spec && r.clause == Some(clause)),
                "{external}"
            );
            assert!(
                !sem.sources()
                    .any(|(origin, _)| origin == wire_codec::RefOrigin::Schema)
            );
        }
    }
}
