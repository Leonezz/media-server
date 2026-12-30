//! USAC LPC filter parameters in bitstream order, Tables 36, 38 and 148.
//! Filter numbering follows the superframe boundary rather than transmission order.
use super::{AACCodecError, AACCodecResult, Division, LineSpectrum, LpcSpectra};
use crate::usac_frame::{AvqIndex, avq::NumberCoding};
use wire_codec::{BitCursor, InspectLabel, SyntaxValue, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LpcSet {
    Lpc0 = 0,
    Lpc1 = 1,
    Lpc2 = 2,
    Lpc3 = 3,
    Lpc4 = 4,
}

/// The predictor for a relative code depends on the filter position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="aac.usac.mode_lpc",spec=media_standards::ISO_23003_3_2020,clause="Table 148")]
#[repr(u8)]
pub enum LpcMode {
    Absolute = 0,
    Relative1 = 1,
    Relative2 = 2,
    Relative3 = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020,syntax="Table 36",semantics="7.13.7")]
#[wire_scope(lpc_set, doc = "Index of this filter in the superframe.")]
#[wire_scope(line, doc = "Reconstructed line in frequency order.")]
#[wire_computed(
    lsf_hz,
    semantics = "7.13.8",
    unit = "Hz",
    doc = "Ordered line spectral frequency in the 12.8 kHz reference domain."
)]
#[wire_computed(
    previous_lpc4_missing,
    local,
    doc = "LPC1 interpolation requires LPC4 from the previous superframe."
)]
#[wire_computed(
    mode_lpc,
    doc = "Quantization mode after applying the set-specific prefix code."
)]
pub struct LpcFilter {
    /// LPC4, optionally LPC0, then LPC2, LPC1 and LPC3 when required.
    #[wire(skip)]
    pub set: LpcSet,
    /// LPC4 is always absolute and carries no prefix.
    #[wire(rename="binary_code",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 38",role=syntax))]
    pub mode: LpcMode,
    /// Eight-bit approximation for absolute quantization.
    pub lpc_first_approximation_index: Option<u8>,
    /// Two eight-dimensional indices, absent for interpolated LPC1.
    pub code_book_indices: Option<[AvqIndex; 2]>,
}

impl LpcSet {
    fn present(self, first: bool, divisions: [Division; 4]) -> bool {
        use Division::{Acelp, TcxLong, TcxShort};
        match self {
            Self::Lpc4 => true,
            Self::Lpc0 => first,
            Self::Lpc2 => divisions[0] != TcxLong,
            Self::Lpc1 => matches!(divisions[0], Acelp | TcxShort),
            Self::Lpc3 => matches!(divisions[2], Acelp | TcxShort),
        }
    }

    fn mode(self, b: &mut impl BitCursor) -> AACCodecResult<LpcMode> {
        use LpcMode::*;
        let f = LpcFilter::F.mode;
        // Table 38 is a truncated unary code. The last leaf has no
        // terminating zero. Commit only through the selected leaf.
        Ok(match self {
            Self::Lpc4 => Absolute,
            Self::Lpc0 | Self::Lpc2 => {
                if b.bit(f)? {
                    Relative1
                } else {
                    Absolute
                }
            }
            Self::Lpc1 => match b.truncated_unary(f, 2)? {
                0 => Relative2,
                1 => Absolute,
                _ => Relative1,
            },
            Self::Lpc3 => match b.truncated_unary(f, 3)? {
                0 => Relative1,
                1 => Absolute,
                2 => Relative2,
                _ => Relative3,
            },
        })
    }

    fn refinement(self, mode: LpcMode) -> Option<NumberCoding> {
        // LPC1 mode 1 uses the mean of LPC0 and LPC2 without AVQ.
        match (self, mode) {
            (Self::Lpc1, LpcMode::Relative1) => None,
            (Self::Lpc3, LpcMode::Relative1) => Some(NumberCoding::Unary),
            (_, LpcMode::Relative2 | LpcMode::Relative3) => Some(NumberCoding::ZeroFirst),
            _ => Some(NumberCoding::Extended),
        }
    }
}

/// Complete, dependency-ordered parameters of one LPD superframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LpcData {
    filters: Vec<LpcFilter>,
}

impl LpcData {
    /// Signalled filters in transmission order, starting with LPC4.
    pub fn filters(&self) -> &[LpcFilter] {
        &self.filters
    }

    /// Use the preceding LPC4 from the same channel when continuous.
    /// A transmitted LPC0 supersedes it on a transition from FD.
    pub fn line_spectra(&self, previous: Option<LineSpectrum>) -> LpcSpectra {
        let mut spectra = LpcSpectra::new(previous);
        for filter in &self.filters {
            spectra.push(filter);
        }
        spectra
    }

    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        first: bool,
        divisions: [Division; 4],
        previous: Option<&LpcFilter>,
    ) -> AACCodecResult<Self> {
        use LpcSet::*;
        let order = [Lpc4, Lpc0, Lpc2, Lpc1, Lpc3];
        let mut filters = Vec::with_capacity(order.len());
        let mut spectra =
            C::TRACING.then(|| LpcSpectra::new(previous.and_then(LineSpectrum::absolute)));
        for set in order {
            if set.present(first, divisions) {
                filters.push(b.scope_indexed(LpcFilter::F.lpc_set, set as u32, |b| {
                    let filter = LpcFilter::read(b, set)?;
                    if let Some(spectra) = &mut spectra {
                        filter.inspect_lines(b, spectra)?;
                    }
                    Ok::<_, AACCodecError>(filter)
                })?);
            }
        }
        Ok(Self { filters })
    }
}

impl LpcFilter {
    fn inspect_lines(
        &self,
        b: &mut impl BitCursor,
        spectra: &mut LpcSpectra,
    ) -> AACCodecResult<()> {
        let f = &Self::F;
        let Some(spectrum) = spectra.push(self) else {
            b.computed(f.previous_lpc4_missing, || (SyntaxValue::Bool(true), None));
            return Ok(());
        };
        for (i, &hz) in spectrum.hz().iter().enumerate() {
            b.scope_indexed(f.line, i as u32, |b| {
                b.computed(f.lsf_hz, || (SyntaxValue::Float(f64::from(hz)), None));
                Ok::<_, AACCodecError>(())
            })?;
        }
        Ok(())
    }

    fn read(b: &mut impl BitCursor, set: LpcSet) -> AACCodecResult<Self> {
        let f = &Self::F;
        let mode = set.mode(b)?;
        b.computed(f.mode_lpc, || {
            (SyntaxValue::UInt(mode as u64), mode.inspect_label())
        });
        let lpc_first_approximation_index = (mode == LpcMode::Absolute)
            .then(|| b.u8_bits(f.lpc_first_approximation_index, 8))
            .transpose()?;
        let code_book_indices = set
            .refinement(mode)
            .map(|coding| b.scope(f.code_book_indices, |b| AvqIndex::read_pair(b, coding)))
            .transpose()?;
        Ok(Self {
            set,
            mode,
            lpc_first_approximation_index,
            code_book_indices,
        })
    }
}
