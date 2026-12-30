use super::super::{
    BitCursor, MAX_NUMBER, VvcFaceValues, WireCodecError, WireCodecResult, WireSchema, bounded,
    finish, sign, storage,
};
use super::{
    VvcEnhancementMatrices, VvcEnhancementMatrixLayout, VvcFaceMatrices, VvcFaceMatrixLayout,
};

// GFV uses a different code for the fractional part of a difference (§8.36.1.1).
// All three other cases read a fixed-width unsigned value.
trait Element: Sized {
    const EXP_GOLOMB: bool;

    fn read(b: &mut impl BitCursor, precision: u32) -> WireCodecResult<Self>;

    fn rows(
        b: &mut impl BitCursor,
        list: &mut Option<Vec<Self>>,
        precision: u32,
        (width, height): (u16, u16),
        owner: Owner,
    ) -> WireCodecResult<()> {
        let (row, element) = match owner {
            Owner::Face => (VvcFaceMatrices::F.row, VvcFaceMatrices::F.element),
            Owner::Enhancement => (
                VvcEnhancementMatrices::F.row,
                VvcEnhancementMatrices::F.element,
            ),
        };
        for k in 0..height {
            b.scope_indexed(row, k.into(), |b| {
                for m in 0..width {
                    let value = b.scope_indexed(element, m.into(), |b| Self::read(b, precision))?;
                    if let Some(values) = list {
                        values.push(value);
                    }
                }
                Ok::<_, WireCodecError>(())
            })?;
        }
        Ok(())
    }

    fn face(
        b: &mut impl BitCursor,
        layout: &VvcFaceMatrixLayout,
        budget: usize,
    ) -> WireCodecResult<VvcFaceValues<Self>> {
        let precision = u32::from(layout.gfv_matrix_element_precision_factor_minus1) + 1;
        let total = layout
            .types
            .iter()
            .map(|t| {
                let (n, w, h) = t.dimensions();
                u64::from(n) * u64::from(w) * u64::from(h)
            })
            .sum();
        let mut list = storage(
            b,
            total,
            if Self::EXP_GOLOMB { 2 } else { 1 + precision },
            budget,
        );
        for (i, t) in layout.types.iter().enumerate() {
            b.scope_indexed(VvcFaceMatrices::F.values, i as u32, |b| {
                let (n, w, h) = t.dimensions();
                for j in 0..n {
                    b.scope_indexed(VvcFaceMatrices::F.matrix, j.into(), |b| {
                        Self::rows(b, &mut list, precision, (w, h), Owner::Face)
                    })?;
                }
                Ok::<_, WireCodecError>(())
            })?;
        }
        finish(list, total)
    }

    fn enhancement(
        b: &mut impl BitCursor,
        layout: &VvcEnhancementMatrixLayout,
        budget: usize,
    ) -> WireCodecResult<VvcFaceValues<Self>> {
        let precision = u32::from(layout.gefv_matrix_element_precision_factor_minus1) + 1;
        let total = layout
            .sizes
            .iter()
            .map(|t| {
                let (w, h) = t.dimensions();
                u64::from(w) * u64::from(h)
            })
            .sum();
        let mut list = storage(b, total, 1 + precision, budget);
        for (i, t) in layout.sizes.iter().enumerate() {
            b.scope_indexed(VvcEnhancementMatrices::F.values, i as u32, |b| {
                Self::rows(b, &mut list, precision, t.dimensions(), Owner::Enhancement)
            })?;
        }
        finish(list, total)
    }
}

enum Owner {
    Face,
    Enhancement,
}

macro_rules! elements {
    ($name:ident,$label:literal,$syntax:literal,$semantics:literal,
     $is_ue:literal,$whole:ident,$fraction:ident,$sign:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
        #[wire(name=$label,spec=media_standards::H274_V4,syntax=$syntax,semantics=$semantics)]
        pub struct $name {
            /// Integer part of the magnitude.
            #[wire(domain = Numeric)]
            pub $whole: u32,
            /// Fractional part in units of the signalled precision.
            #[wire(domain = Numeric)]
            pub $fraction: u32,
            /// The sign bit is absent for a zero magnitude.
            #[wire(domain = Flag)]
            pub $sign: Option<bool>,
        }

        impl Element for $name {
            const EXP_GOLOMB: bool = $is_ue;
            fn read(b: &mut impl BitCursor, precision: u32) -> WireCodecResult<Self> {
                let f = Self::F;
                let whole = bounded(b, f.$whole, MAX_NUMBER)?;
                let fraction = if Self::EXP_GOLOMB {
                    bounded(b, f.$fraction, ((1u64 << precision) - 1) as u32)?
                } else {
                    b.bits(f.$fraction, precision)? as u32
                };
                Ok(Self {
                    $whole: whole,
                    $fraction: fraction,
                    $sign: sign(b, f.$sign, whole != 0 || fraction != 0)?,
                })
            }
        }
    };
}

elements!(
    VvcFaceMatrixElement,
    "gfv_matrix_element",
    "8.36.1.1",
    "8.36.1.2",
    false,
    gfv_matrix_element_int,
    gfv_matrix_element_dec,
    gfv_matrix_element_sign_flag
);
elements!(
    VvcFaceMatrixDelta,
    "gfv_matrix_delta_element",
    "8.36.1.1",
    "8.36.1.2",
    true,
    gfv_matrix_delta_element_int,
    gfv_matrix_delta_element_dec,
    gfv_matrix_delta_element_sign_flag
);
elements!(
    VvcEnhancementMatrixElement,
    "gefv_matrix_element",
    "8.36.2.1",
    "8.36.2.2",
    false,
    gefv_matrix_element_int,
    gefv_matrix_element_dec,
    gefv_matrix_element_sign_flag
);
elements!(
    VvcEnhancementMatrixDelta,
    "gefv_matrix_delta_element",
    "8.36.2.1",
    "8.36.2.2",
    false,
    gefv_matrix_delta_element_int,
    gefv_matrix_delta_element_dec,
    gefv_matrix_delta_element_sign_flag
);

/// Elements are in syntax order. Group, row and column boundaries come
/// from the associated layout. Retention never changes parsing or validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcMatrixData {
    Face(VvcFaceValues<VvcFaceMatrixElement>),
    FaceDelta(VvcFaceValues<VvcFaceMatrixDelta>),
    Enhancement(VvcFaceValues<VvcEnhancementMatrixElement>),
    EnhancementDelta(VvcFaceValues<VvcEnhancementMatrixDelta>),
}

impl VvcMatrixData {
    pub(super) fn face(
        b: &mut impl BitCursor,
        layout: &VvcFaceMatrixLayout,
        pred: bool,
        budget: usize,
    ) -> WireCodecResult<Self> {
        if pred {
            VvcFaceMatrixDelta::face(b, layout, budget).map(Self::FaceDelta)
        } else {
            VvcFaceMatrixElement::face(b, layout, budget).map(Self::Face)
        }
    }

    pub(super) fn enhancement(
        b: &mut impl BitCursor,
        layout: &VvcEnhancementMatrixLayout,
        pred: bool,
        budget: usize,
    ) -> WireCodecResult<Self> {
        if pred {
            VvcEnhancementMatrixDelta::enhancement(b, layout, budget).map(Self::EnhancementDelta)
        } else {
            VvcEnhancementMatrixElement::enhancement(b, layout, budget).map(Self::Enhancement)
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Face(v) => v.heap_bytes(),
            Self::FaceDelta(v) => v.heap_bytes(),
            Self::Enhancement(v) => v.heap_bytes(),
            Self::EnhancementDelta(v) => v.heap_bytes(),
        }
    }
}
