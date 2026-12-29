//! Quantizer alphabets and direct parameter coding.
use super::{SpatialInput, books};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireSchema};

#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table = "aac.ld_mps.framing", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum Framing {
    Fixed = 0,
    Variable = 1,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum Kind {
    Cld,
    Icc,
    Ipd,
}

/// The quantizer selects both the entropy alphabet and the absolute index range.
#[derive(Clone, Copy)]
pub(crate) struct Quantizer {
    pub(crate) kind: Kind,
    pub(crate) coarse: bool,
}

impl Quantizer {
    pub(super) fn codes(self) -> &'static books::Codes {
        match self.kind {
            Kind::Cld => &books::CLD,
            Kind::Icc => &books::ICC,
            Kind::Ipd => &books::IPD,
        }
    }
    pub(super) fn lav(self, index: u8) -> u8 {
        // ISO/IEC 23003-3:2020 Table 113. IPD puts LAV 7 first.
        match self.kind {
            Kind::Cld => 3 + 2 * index,
            Kind::Icc => 1 + 2 * index,
            Kind::Ipd => [7, 1, 3, 5][usize::from(index)],
        }
    }
    pub(crate) fn has_lsb(self) -> bool {
        self.kind == Kind::Ipd && !self.coarse
    }

    /// Table 69 separates the low bit only on the Huffman path.
    pub(super) fn huffman_levels(self) -> u8 {
        self.levels() >> u8::from(self.has_lsb())
    }

    /// Table 112. Direct indices include the low bit of a fine IPD value.
    pub(crate) fn levels(self) -> u8 {
        match (self.kind, self.coarse) {
            (Kind::Cld, false) => 31,
            (Kind::Cld, true) => 15,
            (Kind::Icc, false) => 8,
            (Kind::Icc, true) => 4,
            (Kind::Ipd, false) => 16,
            (Kind::Ipd, true) => 8,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, InspectLabel)]
#[inspect(table="aac.ld_mps.data_mode",spec=media_standards::ISO_23003_1_2007,clause="5.2")]
#[repr(u8)]
pub enum DataMode {
    Default = 0,
    Keep = 1,
    Interpolate = 2,
    New = 3,
}

impl DataMode {
    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        field: FieldSpec,
    ) -> Result<Self, R::Error> {
        r.labeled(
            b,
            field,
            2,
            &[Self::Default, Self::Keep, Self::Interpolate, Self::New],
        )
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, InspectLabel)]
#[inspect(table="aac.ld_mps.stride",spec=media_standards::ISO_23003_1_2007,clause="Annex A.2")]
#[repr(u8)]
pub enum Stride {
    One = 0,
    Two = 1,
    Five = 2,
    All = 3,
}
impl Stride {
    pub(crate) fn width(self, bands: usize) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Five => 5,
            Self::All => bands.max(1),
        }
    }

    pub fn groups(self, bands: usize) -> usize {
        bands.div_ceil(self.width(bands))
    }

    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        field: FieldSpec,
    ) -> Result<Self, R::Error> {
        r.labeled(b, field, 2, &[Self::One, Self::Two, Self::Five, Self::All])
    }
}

/// Directly coded quantizer indices, deinterleaved into parameter sets.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_pcm",spec=media_standards::ISO_23003_1_2007,syntax="5.2",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 112",role=semantics),semantics="6.1")]
#[wire_scope(band, doc = "One frequency group.")]
#[wire_scope(set, doc = "Index in the first or second vector of the group.")]
pub struct Pcm {
    /// Unsigned index before subtracting the quantizer offset.
    pub pcm_value: Vec<Vec<u8>>,
}

impl Pcm {
    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        bands: usize,
        paired: bool,
        levels: u8,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let width = (levels - 1).ilog2() + 1;
        let mut pcm_value = vec![Vec::with_capacity(bands); 1 + usize::from(paired)];
        for i in 0..bands {
            b.scope_indexed(f.band, i as u32, |b| {
                for (j, out) in pcm_value.iter_mut().enumerate() {
                    let value = b.scope_indexed(f.set, j as u32, |b| {
                        let at = r.mark();
                        let value = r.bits(b, f.pcm_value, width)? as u8;
                        if value >= levels {
                            return Err(r.invalid(
                                b,
                                f.pcm_value,
                                at,
                                value,
                                "MPEG Surround PCM index exceeds quantizer range",
                            ));
                        }
                        Ok(value)
                    })?;
                    out.push(value);
                }
                Ok::<_, R::Error>(())
            })?;
        }
        Ok(Self { pcm_value })
    }
}
