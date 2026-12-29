//! USAC complex stereo prediction. A coded prediction band covers two
//! adjacent scalefactor bands or the last unpaired one.
use wire_codec::{InspectLabel, MsbBitCursor, SyntaxValue, WireSchema};

use super::{AACCodecError, AACCodecResult, CoreContext, IcsInfo, Side, delta::prediction_delta};

const SFB_PER_PRED_BAND: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.pred_dir", spec = media_standards::ISO_23003_3_2020, clause = "Table 125")]
#[repr(u8)]
pub enum PredictionDirection {
    MidToSide = 0,
    SideToMid = 1,
}

impl From<bool> for PredictionDirection {
    fn from(side: bool) -> Self {
        if side {
            Self::SideToMid
        } else {
            Self::MidToSide
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 30", semantics = "7.7.2")]
#[wire_scope(usage, doc = "Prediction selection in one window group.")]
#[wire_scope(group, doc = "Prediction coefficients in one window group.")]
#[wire_scope(band, doc = "Pair of scalefactor bands at this starting index.")]
pub struct ComplexPrediction {
    /// Omission means all prediction bands are active.
    #[wire(rename = "cplx_pred_all")]
    pub selection: Option<Vec<PredictionUsage>>,
    /// Direction of prediction between the mid and side signals.
    #[wire(values = PredictionDirection)]
    pub pred_dir: PredictionDirection,
    /// Real and imaginary components are coded when set.
    pub complex_coef: bool,
    /// MDST estimation across frames, signalled only for dependent complex coding.
    pub use_prev_frame: Option<bool>,
    /// A set bit selects temporal differential coding, omitted on independent frames.
    pub delta_code_time: Option<bool>,
    /// Deltas for active prediction bands, in group and band order.
    #[wire(skip)]
    pub coefficients: Vec<PredictionDelta>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 30", semantics = "7.7.2")]
pub struct PredictionUsage {
    /// One flag for each pair of scalefactor bands.
    pub cplx_pred_used: Vec<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 30", semantics = "7.7.2")]
#[wire_computed(delta_re, doc = "Signed real prediction difference.")]
#[wire_computed(delta_im, doc = "Signed imaginary prediction difference.")]
pub struct PredictionDelta {
    /// Signed real difference after Huffman decoding.
    #[wire(binary)]
    pub hcod_sf_re: i16,
    /// Signed imaginary difference when complex coefficients are active.
    #[wire(binary)]
    pub hcod_sf_im: Option<i16>,
}

impl ComplexPrediction {
    pub(crate) fn band_starts(max_sfb: u8) -> impl ExactSizeIterator<Item = u8> + Clone {
        (0..max_sfb).step_by(SFB_PER_PRED_BAND.into())
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        context: CoreContext<'_>,
        info: IcsInfo,
        max_sfb: u8,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let groups = info.groups();
        let starts = Self::band_starts(max_sfb);
        let selection = if b.bit(f.selection)? {
            None
        } else {
            let mut masks = Vec::with_capacity(groups.into());
            for g in 0..groups {
                masks.push(b.scope_indexed(f.usage, g.into(), |b| {
                    let mut flags = Vec::with_capacity(starts.len());
                    for band in starts.clone() {
                        flags.push(b.scope_indexed(f.band, band.into(), |b| {
                            b.bit(PredictionUsage::F.cplx_pred_used)
                        })?);
                    }
                    Ok::<_, AACCodecError>(PredictionUsage {
                        cplx_pred_used: flags,
                    })
                })?);
            }
            Some(masks)
        };
        let pred_dir = b.try_map_bit(f.pred_dir, |v| {
            Ok::<_, AACCodecError>(PredictionDirection::from(v))
        })?;
        let complex_coef = b.bit(f.complex_coef)?;
        let use_prev_frame = (complex_coef && !independent)
            .then(|| {
                b.try_map_bit(f.use_prev_frame, |use_previous| {
                    // §7.7.2.3.1. Only a known change proves the
                    // reference illegal. Cold inspection has no such fact.
                    if use_previous
                        && [Side::First, Side::Second].into_iter().any(|side| {
                            context
                                .history(side)
                                .short_window()
                                .is_some_and(|short| short != info.is_short())
                        })
                    {
                        return Err(AACCodecError::InvalidSyntax(
                            "USAC use_prev_frame across a transform length change",
                        ));
                    }
                    Ok(use_previous)
                })
            })
            .transpose()?;
        let delta_code_time = (!independent)
            .then(|| b.bit(f.delta_code_time))
            .transpose()?;
        let mut coefficients = Vec::new();
        for g in 0..groups {
            b.scope_indexed(f.group, g.into(), |b| {
                for (i, band) in starts.clone().enumerate() {
                    if selection
                        .as_ref()
                        .is_some_and(|s| !s[g as usize].cplx_pred_used[i])
                    {
                        continue;
                    }
                    coefficients.push(b.scope_indexed(f.band, band.into(), |b| {
                        PredictionDelta::read(b, complex_coef)
                    })?);
                }
                Ok::<_, AACCodecError>(())
            })?;
        }
        Ok(Self {
            selection,
            pred_dir,
            complex_coef,
            use_prev_frame,
            delta_code_time,
            coefficients,
        })
    }
}

impl PredictionDelta {
    fn read(b: &mut impl MsbBitCursor, complex: bool) -> AACCodecResult<Self> {
        let f = &Self::F;
        let hcod_sf_re = prediction_delta(b, f.hcod_sf_re)?;
        b.computed(f.delta_re, || (SyntaxValue::Int(hcod_sf_re.into()), None));
        let hcod_sf_im = if complex {
            let im = prediction_delta(b, f.hcod_sf_im)?;
            b.computed(f.delta_im, || (SyntaxValue::Int(im.into()), None));
            Some(im)
        } else {
            None
        };
        Ok(Self {
            hcod_sf_re,
            hcod_sf_im,
        })
    }
}
