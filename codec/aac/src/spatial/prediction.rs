//! Absolute parameter indices shared by LD-MPS and USAC 2-1-2.
//! ISO/IEC 23003-1:2007 §6.1 and ISO/IEC 23003-3:2020 §6.2.13.2.
//! The caller selects the reference. No frame or set is retained here.
use super::{Kind, PairSequence, Quantizer, Single, Stride, Vector};
use wire_codec::{BitCursor, ComputedSpec, ScopeSpec, SyntaxValue, WireCodecError};

/// Fine-scale indices in increasing parameter-band order. CLD and downmix
/// gain use −15..=15 and ICC uses 0..=7. IPD wraps over 0..=15.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum BandIndices {
    #[default]
    MissingReference,
    Values {
        /// Grouping of the contributing vector, retained across held sets.
        stride: Stride,
        /// Signed fine-scale indices for the output parameter bands.
        bands: Box<[i8]>,
    },
}

impl BandIndices {
    pub fn values(&self) -> Option<&[i8]> {
        match self {
            Self::Values { bands, .. } => Some(bands),
            Self::MissingReference => None,
        }
    }

    pub(crate) fn zeros(bands: usize) -> Self {
        Self::Values {
            stride: Stride::All,
            bands: vec![0; bands].into_boxed_slice(),
        }
    }

    /// Validate externally supplied rows before retaining or using them
    /// as predictors. The public parsed tree may have been edited.
    pub(crate) fn matches(&self, kind: Kind, count: usize) -> bool {
        let q = Quantizer {
            kind,
            coarse: false,
        };
        self.values()
            .is_none_or(|row| row.len() == count && row.iter().all(|&v| q.normalize(v).is_ok()))
    }

    fn predictors(&self) -> Option<std::borrow::Cow<'_, [i8]>> {
        let Self::Values { stride, bands } = self else {
            return None;
        };
        let mut row = std::borrow::Cow::Borrowed(bands.as_ref());
        for (display, prediction) in stride.ranges(bands.len()) {
            if display != prediction {
                row.to_mut()[prediction].fill(bands[display.start]);
            }
        }
        Some(row)
    }

    pub(crate) fn trace<C: BitCursor>(
        &self,
        b: &mut C,
        band: ScopeSpec,
        index: ComputedSpec,
        missing: ComputedSpec,
    ) -> Result<(), WireCodecError> {
        if !C::TRACING {
            return Ok(());
        }
        match self {
            Self::MissingReference => b.computed(missing, || (SyntaxValue::Bool(true), None)),
            Self::Values { bands: values, .. } => {
                for (i, &v) in values.iter().enumerate() {
                    b.scope_indexed(band, i as u32, |b| {
                        b.computed(index, || (SyntaxValue::Int(v.into()), None));
                        Ok::<_, WireCodecError>(())
                    })?;
                }
            }
        }
        Ok(())
    }
}

impl Quantizer {
    fn offset(self) -> i8 {
        match self.kind {
            Kind::Cld => (self.levels() / 2) as i8,
            Kind::Icc | Kind::Ipd => 0,
        }
    }

    /// Conversion to coarse CLD truncates toward zero, including negative
    /// odd predictors. The outer coarse CLD codes represent the endpoints.
    fn predict(self, fine: i8) -> i8 {
        if self.coarse || self.has_lsb() {
            fine / 2
        } else {
            fine
        }
    }

    fn normalize(self, value: i8) -> Result<i8, i8> {
        let code = value.checked_add(self.offset()).ok_or(value)?;
        if code < 0 || code >= self.levels() as i8 {
            return Err(value);
        }
        if !self.coarse {
            return Ok(value);
        }
        Ok(if self.kind == Kind::Cld && value.abs() == self.offset() {
            value.signum() * 15
        } else {
            value * 2
        })
    }
}

impl Stride {
    /// The output map balances widths, putting shorter groups first.
    /// Prediction instead removes one band from each leading group and
    /// leaves the residual adjustment to the last. At seven bands with
    /// stride five this gives 3+4 for display but 4+3 for prediction.
    pub(crate) fn ranges(
        self,
        bands: usize,
    ) -> impl Iterator<Item = (std::ops::Range<usize>, std::ops::Range<usize>)> {
        let width = self.width(bands);
        let groups = self.groups(bands);
        let short = groups - bands % groups.max(1);
        let excess = width * groups - bands;
        let display = move |i: usize| i * (bands / groups) + i.saturating_sub(short);
        let predictor = move |i: usize| (i * width - i.min(excess)).min(bands);
        (0..groups).map(move |i| (display(i)..display(i + 1), predictor(i)..predictor(i + 1)))
    }
}

impl PairSequence {
    pub(crate) fn deltas(&self) -> impl Iterator<Item = [i8; 2]> + '_ {
        // Escapes follow all the pairs on the wire, in order of occurrence.
        let mut escaped = self.escape_pcm.iter();
        self.pairs.iter().map(move |pair| {
            pair.deltas().unwrap_or_else(|| {
                *escaped
                    .next()
                    .expect("one decoded escape per escape symbol")
            })
        })
    }
}

impl Vector {
    pub(crate) fn differences(&self) -> impl Iterator<Item = i8> + '_ {
        self.paired
            .deltas()
            .flatten()
            .chain(self.singles.iter().map(Single::delta))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct BandLayout {
    pub(crate) quantizer: Quantizer,
    pub(crate) stride: Stride,
    pub(crate) bands: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Prediction<'a> {
    Frequency,
    Backwards(&'a BandIndices),
    Forwards(&'a BandIndices),
}

impl BandLayout {
    pub(crate) fn pcm(self, codes: &[u8]) -> Result<BandIndices, i8> {
        let q = self.quantizer;
        let mut bands = vec![0; self.bands];
        for ((out, _), &symbol) in self.stride.ranges(self.bands).zip(codes) {
            bands[out].fill(q.normalize(symbol as i8 - q.offset())?);
        }
        Ok(BandIndices::Values {
            stride: self.stride,
            bands: bands.into_boxed_slice(),
        })
    }

    /// Mixed time pairs have an absolute first band on *both* axes. An
    /// all-band mixed pair therefore needs no history even on its time axis.
    pub(crate) fn differential(
        self,
        first: Option<u8>,
        deltas: impl Iterator<Item = i8>,
        prediction: Prediction<'_>,
        low_bits: &[bool],
    ) -> Result<BandIndices, i8> {
        let previous = match prediction {
            Prediction::Frequency => None,
            Prediction::Backwards(set) | Prediction::Forwards(set) => set.predictors(),
        };
        let q = self.quantizer;
        let mut bands = vec![0; self.bands];
        let mut sum = 0;
        let codes = first.into_iter().map(|v| v as i8).chain(deltas);
        for (i, ((out, from), delta)) in self.stride.ranges(self.bands).zip(codes).enumerate() {
            sum = if i == 0 && first.is_some() {
                delta - q.offset()
            } else if let Prediction::Frequency = prediction {
                sum + delta
            } else {
                let Some(row) = previous.as_deref().filter(|row| row.len() == self.bands) else {
                    return Ok(BandIndices::MissingReference);
                };
                let predictor = q.predict(row[from.start]);
                // ISO/IEC 23003-3:2020 §7.11.2.1 codes unsigned IPD
                // differences modulo eight in both time directions.
                if matches!(prediction, Prediction::Forwards(_)) && q.kind != Kind::Ipd {
                    predictor - delta
                } else {
                    predictor + delta
                }
            };
            // IPD differences operate on phase MSBs. Attach each low bit
            // before expanding the coded group into full-resolution bands.
            if q.kind == Kind::Ipd {
                sum = sum.rem_euclid(q.huffman_levels() as i8);
            }
            let value = if q.has_lsb() {
                sum * 2 + i8::from(low_bits[i])
            } else {
                sum
            };
            // Validate before accumulating the next difference.
            bands[out].fill(q.normalize(value)?);
        }
        Ok(BandIndices::Values {
            stride: self.stride,
            bands: bands.into_boxed_slice(),
        })
    }
}
