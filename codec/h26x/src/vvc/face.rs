//! ITU-T H.274 §8.36. Only the bitstream syntax is interpreted here.
//! The references name external formats and are never dereferenced.
use super::arc_size;
use super::neural::{
    self, NeuralCursor, TextKind, VvcNeuralBitstream, VvcNeuralMode, VvcNeuralText,
};
use std::sync::Arc;
use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, ScopeSpec, WireCodecError, WireCodecResult, WireSchema,
};

mod coordinates;
mod enhancement;
mod signals;
pub(super) use signals::Index;
pub use signals::{VvcFaceVideoLayout, VvcFaceVideoPredictor, VvcFaceVideoSignal};
pub(super) type Candidate = (VvcFaceVideoSignal, VvcFaceVideoPredictor);
mod matrices;
pub use coordinates::{
    VvcFaceKeypoint, VvcFaceKeypointDelta, VvcFaceKeypointLayout, VvcFaceKeypoints,
    VvcFacePointData,
};
pub use enhancement::{VvcFacePupils, VvcGenerativeEnhancementFaceVideo};
pub use matrices::{
    VvcEnhancementMatrices, VvcEnhancementMatrixDelta, VvcEnhancementMatrixElement,
    VvcEnhancementMatrixLayout, VvcEnhancementMatrixSize, VvcFaceMatrices, VvcFaceMatrixDelta,
    VvcFaceMatrixDescriptor, VvcFaceMatrixElement, VvcFaceMatrixLayout, VvcFaceMatrixType,
    VvcMatrixData,
};

const MAX_NUMBER: u32 = u32::MAX - 1;
const MAX_COUNT_MINUS1: u32 = 1023;
const MAX_PRECISION_MINUS1: u32 = 31;

fn reserved(id: u32) -> bool {
    matches!(id,256..=511|0x8000_0000..)
}

fn bounded(b: &mut impl BitCursor, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
    b.try_map_ue(field, |v| {
        (v <= u64::from(max))
            .then_some(v as u32)
            .ok_or(WireCodecError::InvalidData("face video value out of range"))
    })
}

fn precision(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u8> {
    bounded(b, field, MAX_PRECISION_MINUS1).map(|v| v as u8)
}

fn count(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u16> {
    bounded(b, field, MAX_COUNT_MINUS1).map(|v| v as u16)
}

fn magnitude(b: &mut impl BitCursor, field: FieldSpec, max: u64) -> WireCodecResult<u64> {
    b.try_map_ue(field, |v| {
        (v <= max).then_some(v).ok_or(WireCodecError::InvalidData(
            "face coordinate outside precision",
        ))
    })
}

fn sign(b: &mut impl BitCursor, field: FieldSpec, nonzero: bool) -> WireCodecResult<Option<bool>> {
    nonzero.then(|| b.bit(field)).transpose()
}

// Even without the earlier layout, each array has at least one item.
// A D.9 indication (size = None) may end directly on the prediction flag.
fn minimum(
    b: &mut impl BitCursor,
    size: Option<u32>,
    field: FieldSpec,
    bits: usize,
) -> WireCodecResult<()> {
    if size.is_some() && !b.has_bits(bits) {
        // A full payload with this prediction flag cannot fit even the
        // minimum syntax. Leave its actual residual bits for opaque_tail.
        return Err(b.field_error(
            field,
            WireCodecError::InvalidData("face prediction exceeds declared payload"),
        ));
    }
    Ok(())
}

/// A counted list remains fully validated when its values cannot be retained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcFaceValues<T> {
    Retained(Box<[T]>),
    Omitted { count: u32 },
}

impl<T> VvcFaceValues<T> {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Retained(values) => size_of_val(values.as_ref()),
            Self::Omitted { .. } => 0,
        }
    }
}

// A syntax element consumes at least one bit. No allocation proportional
// to a matrix product is made unless both the payload and budget permit it.
fn storage<T>(b: &impl BitCursor, count: u64, min_bits: u32, budget: usize) -> Option<Vec<T>> {
    if count > (budget / size_of::<T>()) as u64 {
        return None;
    }
    let count = count as usize;
    b.has_bits(count.checked_mul(min_bits as usize)?)
        .then(|| Vec::with_capacity(count))
}

fn finish<T>(items: Option<Vec<T>>, count: u64) -> WireCodecResult<VvcFaceValues<T>> {
    Ok(if let Some(items) = items {
        VvcFaceValues::Retained(items.into_boxed_slice())
    } else {
        VvcFaceValues::Omitted {
            count: u32::try_from(count)
                .map_err(|_| WireCodecError::InvalidData("face element count overflow"))?,
        }
    })
}

/// A prediction flag is known but its dimensions must come from a previous
/// base message in decoding order. The SEI payload extends past this point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcFacePrediction {
    Keypoints,
    Matrices,
    EnhancementMatrices,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.gfv_chroma_key_purpose_idc",spec=media_standards::H274_V4,clause="8.36.1.2")]
pub enum VvcFaceChromaKeyPurpose {
    #[inspect(value = 0)]
    Unspecified,
    #[inspect(value = 1)]
    ReplaceBackground,
    #[inspect(value = 2)]
    OptimizeSeparately,
    #[inspect(range=3..=255,status=reserved)]
    Reserved(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="chroma_key",spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2")]
#[wire_transient(
    gfv_chroma_key_value_present_flag,
    domain = Flag,
    doc = "An explicit value for this component follows."
)]
#[wire_transient(
    gfv_chroma_key_thr_present_flag,
    domain = Flag,
    doc = "The thresholds are present as a pair."
)]
#[wire_scope(component, doc = "One of the three colour components.")]
pub struct VvcFaceChromaKey {
    /// A reserved purpose is ignored independently of the key.
    #[wire(values=VvcFaceChromaKeyPurpose)]
    pub gfv_chroma_key_purpose_idc: VvcFaceChromaKeyPurpose,
    /// Original component values, prior to applying defaults.
    #[wire(domain = Numeric)]
    pub gfv_chroma_key_value: [Option<u8>; 3],
    /// Lower threshold if explicitly signalled.
    #[wire(domain = Numeric)]
    pub gfv_chroma_key_thr_lower: Option<u8>,
    /// Difference between the two thresholds minus one.
    #[wire(domain = Numeric)]
    pub gfv_chroma_key_thr_upper_delta_minus1: Option<u8>,
}

impl VvcFaceChromaKey {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let purpose = match bounded(b, f.gfv_chroma_key_purpose_idc, 255)? {
            0 => VvcFaceChromaKeyPurpose::Unspecified,
            1 => VvcFaceChromaKeyPurpose::ReplaceBackground,
            2 => VvcFaceChromaKeyPurpose::OptimizeSeparately,
            v => VvcFaceChromaKeyPurpose::Reserved(v as u8),
        };
        let mut values = [None; 3];
        for (i, value) in values.iter_mut().enumerate() {
            *value = b.scope_indexed(f.component, i as u32, |b| {
                b.bit(f.gfv_chroma_key_value_present_flag)?
                    .then(|| b.bits(f.gfv_chroma_key_value, 8).map(|v| v as u8))
                    .transpose()
            })?;
        }
        let (lower, delta) = if b.bit(f.gfv_chroma_key_thr_present_flag)? {
            (
                Some(b.bits(f.gfv_chroma_key_thr_lower, 8)? as u8),
                Some(bounded(b, f.gfv_chroma_key_thr_upper_delta_minus1, 255)? as u8),
            )
        } else {
            (None, None)
        };
        Ok(Self {
            gfv_chroma_key_purpose_idc: purpose,
            gfv_chroma_key_value: values,
            gfv_chroma_key_thr_lower: lower,
            gfv_chroma_key_thr_upper_delta_minus1: delta,
        })
    }

    pub fn component_values(&self) -> [Option<u8>; 3] {
        if self.gfv_chroma_key_value == [None; 3] {
            [Some(50), Some(220), Some(100)]
        } else {
            self.gfv_chroma_key_value
        }
    }
}

struct NetworkFields {
    present: FieldSpec,
    mode: FieldSpec,
    uri_alignment: ScopeSpec,
    alignment_bit: FieldSpec,
    tag: FieldSpec,
    uri: FieldSpec,
}
#[derive(Default)]
struct Network {
    mode: Option<VvcNeuralMode>,
    tag: Option<VvcNeuralText>,
    uri: Option<VvcNeuralText>,
}

impl Network {
    fn read(
        b: &mut impl NeuralCursor,
        base: bool,
        f: NetworkFields,
        budget: &mut usize,
    ) -> WireCodecResult<Self> {
        if !base || !b.bit(f.present)? {
            return Ok(Self::default());
        }
        let mode = VvcNeuralMode::from(bounded(b, f.mode, 255)? as u8);
        let mut network = Self {
            mode: Some(mode),
            ..Self::default()
        };
        if mode == VvcNeuralMode::Uri {
            neural::align(b, f.uri_alignment, f.alignment_bit)?;
            network.tag = Some(neural::string(b, f.tag, TextKind::Tag, budget, None)?);
            network.uri = Some(neural::string(b, f.uri, TextKind::Uri, budget, None)?);
        }
        Ok(network)
    }

    fn inline(
        &self,
        b: &mut impl NeuralCursor,
        start: u32,
        size: Option<u32>,
        scope: ScopeSpec,
        alignment: FieldSpec,
        payload: FieldSpec,
    ) -> WireCodecResult<Option<VvcNeuralBitstream>> {
        if self.mode != Some(VvcNeuralMode::Inline) {
            return Ok(None);
        }
        neural::align(b, scope, alignment)?;
        let offset = (b.position() - start) / 8;
        let len = b.bitstream(payload, size.map(|bytes| bytes - offset))?;
        Ok(Some(VvcNeuralBitstream { offset, len }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="generative_face_video",spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2",reference(spec=media_standards::H266_V4,clause="Annex D.12.18",role=semantics))]
#[wire_transient(gfv_nn_present_flag, domain = Flag, doc = "The translator network is signalled.")]
#[wire_transient(gfv_nn_alignment_zero_bit_a, domain = Reserved, doc = "Align the two URI strings.")]
#[wire_transient(gfv_nn_alignment_zero_bit_b, domain = Reserved, doc = "Align the embedded network bytes.")]
#[wire_transient(
    gfv_chroma_key_info_present_flag,
    domain = Flag,
    doc = "Chroma key information is present."
)]
#[wire_transient(gfv_coordinate_present_flag, domain = Flag, doc = "Facial keypoints are present.")]
#[wire_transient(gfv_matrix_present_flag, domain = Flag, doc = "Matrix parameters are present.")]
#[wire_scope(uri_alignment, doc = "Zero alignment bits before the two URI strings.")]
#[wire_scope(data_alignment, doc = "Zero alignment bits before the network bytes.")]
pub struct VvcGenerativeFaceVideo {
    /// Identifier local to this layer's CLVS.
    #[wire(domain = Identifier)]
    pub gfv_id: u32,
    /// Instance of this identifier in the picture unit.
    #[wire(domain = Numeric)]
    pub gfv_cnt: u16,
    /// Explicit base picture declaration, only at count zero.
    #[wire(domain = Flag)]
    pub gfv_base_pic_flag: Option<bool>,
    /// Fusion picture flag for a non-base instance at count zero.
    #[wire(domain = Flag)]
    pub gfv_fusion_pic_flag: Option<bool>,
    /// Translator network transport. No network is accessed.
    #[wire(values=VvcNeuralMode)]
    pub gfv_nn_mode_idc: Option<VvcNeuralMode>,
    /// Format identifier for external data.
    #[wire(domain = Text)]
    pub gfv_nn_tag_uri: Option<VvcNeuralText>,
    /// Location of external data.
    #[wire(domain = Text)]
    pub gfv_nn_uri: Option<VvcNeuralText>,
    /// Chroma key information in the base picture.
    #[wire(domain = Structure)]
    pub chroma_key: Option<VvcFaceChromaKey>,
    /// Low confidence in the signalled parameters.
    #[wire(domain = Flag)]
    pub gfv_low_confidence_face_parameter_flag: bool,
    /// Absolute or predicted coordinates.
    #[wire(domain = Structure)]
    pub keypoints: Option<VvcFaceKeypoints>,
    /// Unread if keypoint prediction requires an unknown layout.
    #[wire(domain = Structure)]
    pub matrices: Option<VvcFaceMatrices>,
    /// Logical payload-relative range for the embedded bitstream.
    #[wire(domain = Opaque)]
    pub gfv_nn_payload_byte: Option<VvcNeuralBitstream>,
}

impl VvcGenerativeFaceVideo {
    pub const PAYLOAD_TYPE: u32 = 223;

    pub fn ignored(&self) -> bool {
        reserved(self.gfv_id) || matches!(self.gfv_nn_mode_idc, Some(VvcNeuralMode::Reserved(_)))
    }
    pub fn needs_prediction(&self) -> Option<VvcFacePrediction> {
        if self.keypoints.as_ref().is_some_and(|k| k.layout.is_none()) {
            Some(VvcFacePrediction::Keypoints)
        } else if self.matrices.as_ref().is_some_and(|m| m.layout.is_none()) {
            Some(VvcFacePrediction::Matrices)
        } else {
            None
        }
    }
    pub(super) fn detail_bytes(&self) -> usize {
        arc_size::<Self>()
            + self
                .gfv_nn_tag_uri
                .as_ref()
                .map_or(0, VvcNeuralText::heap_bytes)
            + self
                .gfv_nn_uri
                .as_ref()
                .map_or(0, VvcNeuralText::heap_bytes)
            + self
                .keypoints
                .as_ref()
                .map_or(0, VvcFaceKeypoints::heap_bytes)
            + self
                .matrices
                .as_ref()
                .map_or(0, VvcFaceMatrices::heap_bytes)
    }
    pub(super) fn decode(
        b: &mut impl NeuralCursor,
        size: Option<u32>,
        budget: usize,
        candidate: Option<Candidate>,
    ) -> WireCodecResult<Arc<Self>> {
        let start = b.position();
        let f = Self::F;
        let mut left = budget.saturating_sub(arc_size::<Self>());
        let gfv_id = bounded(b, f.gfv_id, MAX_NUMBER)?;
        let gfv_cnt = bounded(b, f.gfv_cnt, u16::MAX.into())? as u16;
        let gfv_base_pic_flag = (gfv_cnt == 0)
            .then(|| b.bit(f.gfv_base_pic_flag))
            .transpose()?;
        let base = gfv_base_pic_flag == Some(true);
        let inherited = match &candidate {
            Some((
                VvcFaceVideoSignal::Face {
                    id,
                    count,
                    base: false,
                    ..
                },
                p,
            )) if !base && (*id, *count) == (gfv_id, gfv_cnt) => Some(p.layout()),
            _ => None,
        };
        let (inherited_points, inherited_matrices) = match inherited {
            Some(VvcFaceVideoLayout::Face {
                keypoints,
                matrices,
            }) => (*keypoints, matrices.as_ref()),
            _ => (None, None),
        };
        let nn = Network::read(
            b,
            base,
            NetworkFields {
                present: f.gfv_nn_present_flag,
                mode: f.gfv_nn_mode_idc,
                uri_alignment: f.uri_alignment,
                alignment_bit: f.gfv_nn_alignment_zero_bit_a,
                tag: f.gfv_nn_tag_uri,
                uri: f.gfv_nn_uri,
            },
            &mut left,
        )?;
        let chroma_key = if base && b.bit(f.gfv_chroma_key_info_present_flag)? {
            Some(b.scope(f.chroma_key, VvcFaceChromaKey::decode)?)
        } else {
            None
        };
        let gfv_fusion_pic_flag = (gfv_base_pic_flag == Some(false))
            .then(|| b.bit(f.gfv_fusion_pic_flag))
            .transpose()?;
        let gfv_low_confidence_face_parameter_flag =
            b.bit(f.gfv_low_confidence_face_parameter_flag)?;
        let keypoints = if b.bit(f.gfv_coordinate_present_flag)? {
            Some(b.scope(f.keypoints, |b| {
                let points = VvcFaceKeypoints::decode(b, base, inherited_points, left)?;
                if points.layout.is_none() {
                    // dx, dy and matrix_present_flag.
                    minimum(b, size, VvcFaceKeypoints::F.gfv_kps_pred_flag, 3)?;
                }
                Ok::<_, WireCodecError>(points)
            })?)
        } else {
            None
        };
        left = left.saturating_sub(keypoints.as_ref().map_or(0, VvcFaceKeypoints::heap_bytes));
        let mut matrices = None;
        if !keypoints.as_ref().is_some_and(|k| k.layout.is_none()) {
            let present = b.try_map_bit(f.gfv_matrix_present_flag, |v| {
                (v || keypoints.is_some())
                    .then_some(v)
                    .ok_or(WireCodecError::InvalidData(
                        "GFV requires coordinates or matrices",
                    ))
            })?;
            if present {
                let points = keypoints.as_ref().and_then(|k| k.layout);
                matrices = Some(b.scope(f.matrices, |b| {
                    let matrices =
                        VvcFaceMatrices::decode(b, base, points, inherited_matrices, left)?;
                    if matrices.layout.is_none() {
                        // At least two ue(v) codes for one difference.
                        minimum(b, size, VvcFaceMatrices::F.gfv_matrix_pred_flag, 2)?;
                    }
                    Ok::<_, WireCodecError>(matrices)
                })?);
            }
        }
        let gfv_nn_payload_byte = nn.inline(
            b,
            start,
            size,
            f.data_alignment,
            f.gfv_nn_alignment_zero_bit_b,
            f.gfv_nn_payload_byte,
        )?;
        Ok(Arc::new(Self {
            gfv_id,
            gfv_cnt,
            gfv_base_pic_flag,
            gfv_fusion_pic_flag,
            gfv_nn_mode_idc: nn.mode,
            gfv_nn_tag_uri: nn.tag,
            gfv_nn_uri: nn.uri,
            chroma_key,
            gfv_low_confidence_face_parameter_flag,
            keypoints,
            matrices,
            gfv_nn_payload_byte,
        }))
    }
}
