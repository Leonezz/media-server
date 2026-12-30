use super::{
    Arc, InspectLabel, MAX_NUMBER, MAX_PRECISION_MINUS1, Network, NetworkFields, NeuralCursor,
    VvcEnhancementMatrices, VvcFacePrediction, VvcNeuralBitstream, VvcNeuralMode, VvcNeuralText,
    WireCodecError, WireCodecResult, WireSchema, arc_size, bounded, magnitude, precision, reserved,
    sign,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.gefv_pupil_coordinate_present_idx",spec=media_standards::H274_V4,clause="8.36.2.2")]
pub enum VvcFacePupils {
    #[inspect(value = 0)]
    Absent,
    #[inspect(value = 1)]
    Left,
    #[inspect(value = 2)]
    Right,
    #[inspect(value = 3)]
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="generative_enhancement_face_video",spec=media_standards::H274_V4,syntax="8.36.2.1",semantics="8.36.2.2",reference(spec=media_standards::H266_V4,clause="Annex D.12.19",role=semantics))]
#[wire_transient(gefv_nn_present_flag, domain = Flag, doc = "The enhancement network is signalled.")]
#[wire_transient(gefv_nn_alignment_zero_bit_a, domain = Reserved, doc = "Align the two URI strings.")]
#[wire_transient(
    gefv_nn_alignment_zero_bit_b,
    domain = Reserved,
    doc = "Align the embedded network bytes."
)]
#[wire_transient(gefv_matrix_present_flag, domain = Flag, doc = "Matrix parameters are present.")]
#[wire_scope(uri_alignment, doc = "Zero alignment bits before the two URI strings.")]
#[wire_scope(data_alignment, doc = "Zero alignment bits before the network bytes.")]
pub struct VvcGenerativeEnhancementFaceVideo {
    /// Enhancement identifier local to the current layer's CLVS.
    #[wire(domain = Identifier)]
    pub gefv_id: u32,
    /// Identifier of the corresponding face video message in the same PU.
    #[wire(domain = Identifier)]
    pub gefv_gfv_id: u32,
    /// Count of that message within the PU.
    #[wire(domain = Numeric)]
    pub gefv_gfv_cnt: u16,
    /// Explicit base picture declaration, only at count zero.
    #[wire(domain = Flag)]
    pub gefv_base_pic_flag: Option<bool>,
    /// Enhancement network transport.
    #[wire(values=VvcNeuralMode)]
    pub gefv_nn_mode_idc: Option<VvcNeuralMode>,
    /// Format identifier for external data.
    #[wire(domain = Text)]
    pub gefv_nn_tag_uri: Option<VvcNeuralText>,
    /// External data location, never accessed.
    #[wire(domain = Text)]
    pub gefv_nn_uri: Option<VvcNeuralText>,
    /// Absolute or predicted enhancement matrices.
    #[wire(domain = Structure)]
    pub matrices: Option<VvcEnhancementMatrices>,
    /// None if a missing matrix layout precludes parsing this field.
    #[wire(values=VvcFacePupils)]
    pub gefv_pupil_coordinate_present_idx: Option<VvcFacePupils>,
    /// Present only on a base message with pupil coordinates.
    #[wire(domain = Numeric)]
    pub gefv_pupil_coordinate_precision_factor_minus1: Option<u8>,
    /// Horizontal magnitude for the left pupil.
    #[wire(domain = Numeric)]
    pub gefv_pupil_left_eye_dx_coordinate_abs: Option<u64>,
    /// Horizontal sign, only for a nonzero magnitude.
    #[wire(domain = Flag)]
    pub gefv_pupil_left_eye_dx_coordinate_sign_flag: Option<bool>,
    /// Vertical magnitude for the left pupil.
    #[wire(domain = Numeric)]
    pub gefv_pupil_left_eye_dy_coordinate_abs: Option<u64>,
    /// Vertical sign, only for a nonzero magnitude.
    #[wire(domain = Flag)]
    pub gefv_pupil_left_eye_dy_coordinate_sign_flag: Option<bool>,
    /// Horizontal magnitude for the right pupil.
    #[wire(domain = Numeric)]
    pub gefv_pupil_right_eye_dx_coordinate_abs: Option<u64>,
    /// Horizontal sign, only for a nonzero magnitude.
    #[wire(domain = Flag)]
    pub gefv_pupil_right_eye_dx_coordinate_sign_flag: Option<bool>,
    /// Vertical magnitude for the right pupil.
    #[wire(domain = Numeric)]
    pub gefv_pupil_right_eye_dy_coordinate_abs: Option<u64>,
    /// Vertical sign, only for a nonzero magnitude.
    #[wire(domain = Flag)]
    pub gefv_pupil_right_eye_dy_coordinate_sign_flag: Option<bool>,
    /// Logical payload-relative range for the embedded bitstream.
    #[wire(domain = Opaque)]
    pub gefv_nn_payload_byte: Option<VvcNeuralBitstream>,
}

impl VvcGenerativeEnhancementFaceVideo {
    pub const PAYLOAD_TYPE: u32 = 224;

    pub fn ignored(&self) -> bool {
        reserved(self.gefv_id) || matches!(self.gefv_nn_mode_idc, Some(VvcNeuralMode::Reserved(_)))
    }
    pub fn needs_prediction(&self) -> Option<VvcFacePrediction> {
        self.matrices
            .as_ref()
            .is_some_and(|m| m.layout.is_none())
            .then_some(VvcFacePrediction::EnhancementMatrices)
    }
    pub(in crate::vvc) fn detail_bytes(&self) -> usize {
        arc_size::<Self>()
            + self
                .gefv_nn_tag_uri
                .as_ref()
                .map_or(0, VvcNeuralText::heap_bytes)
            + self
                .gefv_nn_uri
                .as_ref()
                .map_or(0, VvcNeuralText::heap_bytes)
            + self
                .matrices
                .as_ref()
                .map_or(0, VvcEnhancementMatrices::heap_bytes)
    }
    pub(in crate::vvc) fn decode(
        b: &mut impl NeuralCursor,
        size: Option<u32>,
        budget: usize,
        candidate: Option<super::Candidate>,
    ) -> WireCodecResult<Arc<Self>> {
        let start = b.position();
        let f = Self::F;
        let mut left = budget.saturating_sub(arc_size::<Self>());
        let gefv_id = bounded(b, f.gefv_id, MAX_NUMBER)?;
        let gefv_gfv_id = bounded(b, f.gefv_gfv_id, MAX_NUMBER)?;
        let gefv_gfv_cnt = bounded(b, f.gefv_gfv_cnt, u16::MAX.into())? as u16;
        let gefv_base_pic_flag = (gefv_gfv_cnt == 0)
            .then(|| b.bit(f.gefv_base_pic_flag))
            .transpose()?;
        let base = gefv_base_pic_flag == Some(true);
        let inherited = match &candidate {
            Some((
                super::VvcFaceVideoSignal::Enhancement {
                    id,
                    face_id,
                    count,
                    base: false,
                    ..
                },
                p,
            )) if !base && (*id, *face_id, *count) == (gefv_id, gefv_gfv_id, gefv_gfv_cnt) => {
                Some(p.layout())
            }
            _ => None,
        };
        let (inherited_matrices, inherited_precision) = match inherited {
            Some(super::VvcFaceVideoLayout::Enhancement {
                matrices,
                pupil_precision_minus1,
            }) => (matrices.as_ref(), *pupil_precision_minus1),
            _ => (None, None),
        };
        let nn = Network::read(
            b,
            base,
            NetworkFields {
                present: f.gefv_nn_present_flag,
                mode: f.gefv_nn_mode_idc,
                uri_alignment: f.uri_alignment,
                alignment_bit: f.gefv_nn_alignment_zero_bit_a,
                tag: f.gefv_nn_tag_uri,
                uri: f.gefv_nn_uri,
            },
            &mut left,
        )?;
        let matrices = if b.bit(f.gefv_matrix_present_flag)? {
            Some(b.scope(f.matrices, |b| {
                let matrices = VvcEnhancementMatrices::decode(b, base, inherited_matrices, left)?;
                if matrices.layout.is_none() {
                    // One integer, at least one fractional bit and the pupil index.
                    super::minimum(b, size, VvcEnhancementMatrices::F.gefv_matrix_pred_flag, 4)?;
                }
                Ok::<_, WireCodecError>(matrices)
            })?)
        } else {
            None
        };
        let pupils = if matrices.as_ref().is_some_and(|m| m.layout.is_none()) {
            None
        } else {
            Some(b.try_map_bits(f.gefv_pupil_coordinate_present_idx, 2, |v| {
                Ok(match v {
                    0 if matrices.is_none() => {
                        return Err(WireCodecError::InvalidData(
                            "GEFV requires matrices or pupil coordinates",
                        ));
                    }
                    0 => VvcFacePupils::Absent,
                    1 => VvcFacePupils::Left,
                    2 => VvcFacePupils::Right,
                    _ => VvcFacePupils::Both,
                })
            })?)
        };
        let bits = if base && pupils.is_some_and(|v| v != VvcFacePupils::Absent) {
            Some(precision(
                b,
                f.gefv_pupil_coordinate_precision_factor_minus1,
            )?)
        } else {
            None
        };
        // A non-base magnitude is still self-delimiting. Without the base
        // precision, only the unconditional maximum can be checked here.
        let maximum = 1u64
            << (u32::from(
                bits.or(inherited_precision)
                    .unwrap_or(MAX_PRECISION_MINUS1 as u8),
            ) + 2);
        let left = matches!(pupils, Some(VvcFacePupils::Left | VvcFacePupils::Both));
        let right = matches!(pupils, Some(VvcFacePupils::Right | VvcFacePupils::Both));
        let mut coordinate = |present: bool, abs, neg| -> WireCodecResult<_> {
            if present {
                let v = magnitude(b, abs, maximum)?;
                Ok((Some(v), sign(b, neg, v != 0)?))
            } else {
                Ok((None, None))
            }
        };
        let (lx, lxs) = coordinate(
            left,
            f.gefv_pupil_left_eye_dx_coordinate_abs,
            f.gefv_pupil_left_eye_dx_coordinate_sign_flag,
        )?;
        let (ly, lys) = coordinate(
            left,
            f.gefv_pupil_left_eye_dy_coordinate_abs,
            f.gefv_pupil_left_eye_dy_coordinate_sign_flag,
        )?;
        let (rx, rxs) = coordinate(
            right,
            f.gefv_pupil_right_eye_dx_coordinate_abs,
            f.gefv_pupil_right_eye_dx_coordinate_sign_flag,
        )?;
        let (ry, rys) = coordinate(
            right,
            f.gefv_pupil_right_eye_dy_coordinate_abs,
            f.gefv_pupil_right_eye_dy_coordinate_sign_flag,
        )?;
        let gefv_nn_payload_byte = nn.inline(
            b,
            start,
            size,
            f.data_alignment,
            f.gefv_nn_alignment_zero_bit_b,
            f.gefv_nn_payload_byte,
        )?;
        Ok(Arc::new(Self {
            gefv_id,
            gefv_gfv_id,
            gefv_gfv_cnt,
            gefv_base_pic_flag,
            gefv_nn_mode_idc: nn.mode,
            gefv_nn_tag_uri: nn.tag,
            gefv_nn_uri: nn.uri,
            matrices,
            gefv_pupil_coordinate_present_idx: pupils,
            gefv_pupil_coordinate_precision_factor_minus1: bits,
            gefv_pupil_left_eye_dx_coordinate_abs: lx,
            gefv_pupil_left_eye_dx_coordinate_sign_flag: lxs,
            gefv_pupil_left_eye_dy_coordinate_abs: ly,
            gefv_pupil_left_eye_dy_coordinate_sign_flag: lys,
            gefv_pupil_right_eye_dx_coordinate_abs: rx,
            gefv_pupil_right_eye_dx_coordinate_sign_flag: rxs,
            gefv_pupil_right_eye_dy_coordinate_abs: ry,
            gefv_pupil_right_eye_dy_coordinate_sign_flag: rys,
            gefv_nn_payload_byte,
        }))
    }
}
