//! MPEG Surround entropy and shaping shared by LD-MPS and USAC 2-1-2.
//! Frame layout and predictor state remain with their respective readers.
mod books;
mod entropy;
mod parameters;
mod prediction;
pub use prediction::BandIndices;
pub(crate) use prediction::{BandLayout, Prediction};
mod temporal;

pub use entropy::{Direction, Pair, PairSequence, PairSymbol, Scheme, Single, TimePairs, Vector};
pub use parameters::{DataMode, Framing, Pcm, Stride};
pub(crate) use parameters::{Kind, Quantizer};
pub(crate) use temporal::ShapeData;
pub use temporal::{ShapeRun, SmoothMode, Smoothing, TemporalData};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError};

/// LD-MPS is bounded by an AAC extension and maintains its own offsets.
/// USAC is bounded by the AU cursor. Only a committed read produces evidence.
pub(crate) trait SpatialInput<B: BitCursor> {
    type Error: From<WireCodecError> + std::fmt::Display;
    type Mark;

    fn mark(&self) -> Self::Mark;
    fn lookahead(&self, b: &B) -> Result<u32, Self::Error>;
    fn bits(&mut self, b: &mut B, field: FieldSpec, width: u32) -> Result<u64, Self::Error>;
    fn flag(&mut self, b: &mut B, field: FieldSpec) -> Result<bool, Self::Error>;
    fn labeled<T: InspectLabel + Copy>(
        &mut self,
        b: &mut B,
        field: FieldSpec,
        width: u32,
        labels: &[T],
    ) -> Result<T, Self::Error>;
    fn invalid(
        &self,
        b: &mut B,
        field: FieldSpec,
        at: Self::Mark,
        value: impl Into<i64>,
        reason: &'static str,
    ) -> Self::Error;
}
