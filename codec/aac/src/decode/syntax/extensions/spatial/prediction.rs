//! ISO/IEC 23003-1 §6.1, ISO/IEC 23003-2 Annex B. LD-MPS uses
//! frequency pairs and backward prediction, including the second set of
//! a data pair. Retain only the full-resolution, fine-scale predictors.
use super::{
    DecodeError, Direction, Encoding, ExtensionPayload, Group, ParameterData, Single, Stride,
    Vector,
};
use crate::spatial::{Kind, Quantizer};
use wire_codec::{BitCursor, SyntaxValue};

/// Fine-scale indices in increasing parameter-band order. CLD and downmix
/// gain use −15..=15 and ICC uses 0..=7. These are not linear gains.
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

    pub(super) fn trace<C: BitCursor>(&self, b: &mut C) -> Result<(), DecodeError> {
        if !C::TRACING {
            return Ok(());
        }
        let f = &ParameterData::F;
        match self {
            Self::MissingReference => {
                b.computed(f.missing_reference, || (SyntaxValue::Bool(true), None))
            }
            Self::Values { bands: values, .. } => {
                for (i, &v) in values.iter().enumerate() {
                    b.scope_indexed(f.band, i as u32, |b| {
                        b.computed(f.index, || (SyntaxValue::Int(v.into()), None));
                        Ok::<_, DecodeError>(())
                    })?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::decode) struct History {
    pub cld: BandIndices,
    pub icc: BandIndices,
    pub gain: BandIndices,
}

impl History {
    /// A fragment or replacement header breaks prediction. A missing tail
    /// invalidates only the downmix gain, after both OTT vectors have ended.
    pub(in crate::decode) fn last(extensions: &[ExtensionPayload]) -> Option<Self> {
        let spatial = extensions
            .iter()
            .rev()
            .find_map(|e| e.ld_spatial.as_deref())?;
        let Some(frame) = &spatial.spatial_frame else {
            return Some(Self::default());
        };
        let last = |data: &ParameterData| data.indices.last().cloned().unwrap_or_default();
        Some(Self {
            cld: last(&frame.ott_cld),
            icc: last(&frame.ott_icc),
            gain: frame
                .tail
                .as_ref()
                .ok()
                .and_then(|tail| tail.arbitrary_downmix.as_ref())
                .map(last)
                .unwrap_or_default(),
        })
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
        if self.coarse { fine / 2 } else { fine }
    }

    fn normalize(self, value: i8) -> Result<i8, i8> {
        let code = value + self.offset();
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
    pub(in crate::decode) fn ranges(
        self,
        bands: usize,
    ) -> impl Iterator<Item = (std::ops::Range<usize>, std::ops::Range<usize>)> {
        let width = self.width(bands);
        let groups = self.groups(bands);
        let short = groups - bands % groups;
        let excess = width * groups - bands;
        let display = move |i: usize| i * (bands / groups) + i.saturating_sub(short);
        let predictor = move |i: usize| (i * width - i.min(excess)).min(bands);
        (0..groups).map(move |i| (display(i)..display(i + 1), predictor(i)..predictor(i + 1)))
    }
}

impl Vector {
    fn differences(&self) -> impl Iterator<Item = i8> + '_ {
        // Escapes follow all the pairs on the wire, in order of occurrence.
        let mut escaped = self.paired.escape_pcm.iter();
        self.paired
            .pairs
            .iter()
            .flat_map(move |pair| {
                pair.deltas().unwrap_or_else(|| {
                    *escaped
                        .next()
                        .expect("one decoded escape per escape symbol")
                })
            })
            .chain(self.singles.iter().map(Single::delta))
    }
}

impl Group {
    pub(super) fn resolve(
        &self,
        kind: Kind,
        bands: usize,
        initial: &BandIndices,
        sets: &mut Vec<BandIndices>,
    ) -> Result<(), i8> {
        let q = Quantizer {
            kind,
            coarse: self.bs_quant_coarse,
        };
        let stride = self.bs_freq_res_stride;
        let ranges = || stride.ranges(bands);
        match &self.encoding {
            Encoding::Pcm(pcm) => {
                for vector in &pcm.pcm_value {
                    let mut values = vec![0; bands];
                    for ((range, _), &symbol) in ranges().zip(vector) {
                        values[range].fill(q.normalize(symbol as i8 - q.offset())?);
                    }
                    sets.push(BandIndices::Values {
                        stride,
                        bands: values.into_boxed_slice(),
                    });
                }
            }
            Encoding::Huffman(data) => {
                for v in &data.vectors {
                    let mut values = vec![0; bands];
                    match v.diff_type {
                        Direction::Frequency => {
                            let mut sum = -q.offset();
                            let first = v.huff_part0.into_iter().map(|x| x as i8);
                            for ((range, _), delta) in ranges().zip(first.chain(v.differences())) {
                                // Validate before accumulating the next delta.
                                sum += delta;
                                values[range].fill(q.normalize(sum)?);
                            }
                        }
                        Direction::Time => {
                            let Some(previous) = sets.last().unwrap_or(initial).predictors() else {
                                sets.push(BandIndices::MissingReference);
                                continue;
                            };
                            for ((range, prediction), delta) in ranges().zip(v.differences()) {
                                let value = q.predict(previous[prediction.start]) + delta;
                                values[range].fill(q.normalize(value)?);
                            }
                        }
                    }
                    sets.push(BandIndices::Values {
                        stride,
                        bands: values.into_boxed_slice(),
                    });
                }
            }
        }
        Ok(())
    }
}
