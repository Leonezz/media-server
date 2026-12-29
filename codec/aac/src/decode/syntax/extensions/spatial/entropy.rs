//! LD-MPS always pairs adjacent frequency bands, even for time differences.
use super::{DecodeError, Direction, Input, Scheme, Vector};
use crate::spatial::Quantizer;
use wire_codec::{BitCursor, WireSchema};

/// Huffman representation of one or two parameter sets.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_differential",spec=media_standards::ISO_23003_2_2018, syntax="Annex B",semantics="Annex B")]
#[wire_scope(direction, doc = "Transmitted differential direction for one set.")]
pub struct Differential {
    /// Whether to code individual deltas or adjacent pairs.
    #[wire(values=Scheme)]
    pub coding_scheme: Scheme,
    /// Vectors in parameter-set order. Their directions precede the shared coding scheme.
    pub vectors: Vec<Vector>,
}

impl Differential {
    pub(super) fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        quantizer: Quantizer,
        bands: usize,
        paired: bool,
        allow_time: bool,
    ) -> Result<Self, DecodeError> {
        use Direction::Frequency;
        let f = &Self::F;
        let mut choose = |i| b.scope_indexed(f.direction, i, |b| Direction::read(b, r));
        let mut directions = [Frequency; 2];
        if paired || allow_time {
            directions[0] = choose(0)?;
        }
        if paired && (allow_time || directions[0] == Frequency) {
            directions[1] = choose(1)?;
        }
        let coding_scheme = Scheme::read(b, r, f.coding_scheme)?;
        let mut vectors = Vec::with_capacity(1 + usize::from(paired));
        for (i, &direction) in directions[..=usize::from(paired)].iter().enumerate() {
            vectors.push(b.scope_indexed(f.vectors, i as u32, |b| {
                Vector::read(b, r, quantizer, bands, direction, coding_scheme)
            })?);
        }
        Ok(Self {
            coding_scheme,
            vectors,
        })
    }
}
