pub mod writer;

use wire_codec::{BitCursor, BitRead, BitReadCursor, FieldSpec, WireSchema};

use crate::errors::{H264CodecError, H264CodecResult};

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.1", semantics = "7.4.2.1.1")]
pub struct SeqScalingMatrix {
    /// Per-slot flag indicating whether an explicit SPS scaling list follows (8 slots for non-4:4:4 or 12 slots for 4:4:4 chroma).
    #[wire(domain = Flag)]
    pub(crate) seq_scaling_list_present_flag: [bool; 12], // u(1)
    // if seq_scaling_list_present_flag[i]
    #[wire(skip)]
    pub scaling_list_4x4: [ScalingListRaw<16>; 6], // TODO-
    #[wire(skip)]
    pub scaling_list_8x8: [ScalingListRaw<64>; 6],
}

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.1.1", semantics = "7.4.2.1.1.1")]
#[wire(name = "scaling_list")]
pub struct ScalingListRaw<const C: usize> {
    /// Signed delta updating the previous scaling value modulo 256 (starting from 8). A result of 0 selects the default matrix at index 0 or repeats the last value thereafter.
    #[wire(domain = Numeric)]
    pub(crate) delta_scale: [Option<i64>; C], // for write only
    #[wire(skip)]
    pub scale: [i64; C],
}

impl<const C: usize> Default for ScalingListRaw<C> {
    fn default() -> Self {
        Self {
            scale: [0; C],
            delta_scale: [None; C],
        }
    }
}

impl<const C: usize> ScalingListRaw<C> {
    pub fn new_cursor<B: BitCursor>(
        cursor: &mut B,
        delta_field: FieldSpec,
        use_default_scaling_matrix_flag: &mut bool,
    ) -> H264CodecResult<Self> {
        let mut last_scale: i64 = 8;
        let mut next_scale: i64 = 8;
        let mut scale = [0; C];
        let mut delta_scale = [None; C];
        for (i, item) in scale.iter_mut().enumerate() {
            if next_scale != 0 {
                let delta = cursor.se(delta_field)?;
                delta_scale[i] = Some(delta);
                next_scale = last_scale
                    .checked_add(delta)
                    .and_then(|v| v.checked_add(256))
                    .map(|v| v.rem_euclid(256))
                    .ok_or_else(|| {
                        H264CodecError::SyntaxError("scaling list delta_scale overflow".into())
                    })?;
                *use_default_scaling_matrix_flag = i == 0 && next_scale == 0;
            }
            *item = if next_scale == 0 {
                last_scale
            } else {
                next_scale
            };
            last_scale = *item;
        }
        Ok(Self { scale, delta_scale })
    }

    pub fn new<R: BitRead + ?Sized>(
        reader: &mut R,
        use_default_scaling_matrix_flag: &mut bool,
    ) -> H264CodecResult<Self> {
        Self::new_cursor(
            &mut BitReadCursor::new(reader),
            Self::F.delta_scale,
            use_default_scaling_matrix_flag,
        )
    }
}
