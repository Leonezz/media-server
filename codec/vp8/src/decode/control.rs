//! RFC 6386 §§9–10. Parse into a candidate frame. Segmentation, loop
//! deltas and probabilities have different lifetimes across refreshes.
use wire_codec::ScopeSpec;

use super::{Bool, DecodeError, Reference, parameters::*, syntax::Syntax, transform::Quantizer};

#[derive(Clone, Copy)]
pub(super) struct Probabilities {
    pub coefficients: [[u8; 11]; 96],
    pub motion: [[u8; 19]; 2],
    pub luma: [u8; 4],
    pub chroma: [u8; 3],
}

impl Default for Probabilities {
    fn default() -> Self {
        Self {
            coefficients: INITIAL_COEFFICIENT,
            motion: INITIAL_MOTION,
            luma: [112, 86, 140, 37],
            chroma: [162, 101, 204],
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Features {
    absolute: bool,
    quant: [i8; 4],
    filter: [i8; 4],
}

impl Features {
    fn adjust(&self, base: u8, level: i8, max: i16) -> u8 {
        let start = if self.absolute { 0 } else { i16::from(base) };
        (start + i16::from(level)).clamp(0, max) as u8
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Context {
    pub probabilities: Probabilities,
    features: Features,
    filter_deltas: [i8; 8],
}

#[derive(Clone, Copy)]
pub(super) enum Refresh {
    Decoded,
    Previous(Reference),
}

#[derive(Clone, Copy)]
pub(super) struct Filter {
    pub simple: bool,
    pub sharpness: u8,
    pub enabled: bool,
    pub segment_levels: [u8; 4],
    pub deltas: [i8; 8],
}

pub(super) struct Control {
    pub segmentation: bool,
    pub map_update: Option<[u8; 3]>,
    pub filter: Filter,
    pub partitions: usize,
    pub quantizers: [Quantizer; 4],
    pub refresh: [Refresh; 3],
    pub bias: [bool; 3],
    pub save_probabilities: bool,
    pub skip: Option<u8>,
    pub inter: Option<[u8; 3]>,
}

fn delta(b: &mut Bool, scope: ScopeSpec, index: Option<u32>, bits: u8) -> i8 {
    let f = Syntax::F;
    b.scope(scope, index, |b| {
        if !b.bit(f.present) {
            return 0;
        }
        let n = b.literal(f.magnitude, bits) as i8;
        if b.bit(f.sign) { -n } else { n }
    })
}

impl Context {
    fn segmentation(&mut self, b: &mut Bool) -> (bool, Option<[u8; 3]>) {
        let f = Syntax::F;
        if !b.bit(f.segmentation_enabled) {
            return (false, None);
        }
        let update = b.bit(f.update_mb_segmentation_map);
        if b.bit(f.update_segment_feature_data) {
            self.features = Features {
                absolute: b.bit(f.segment_feature_mode),
                quant: std::array::from_fn(|i| {
                    delta(b, f.quantizer_update_value, Some(i as u32), 7)
                }),
                filter: std::array::from_fn(|i| {
                    delta(b, f.loop_filter_update_value, Some(i as u32), 6)
                }),
            };
        }
        let map = update.then(|| {
            std::array::from_fn(|_| {
                if b.bit(f.update_segment_prob) {
                    b.literal(f.segment_prob, 8)
                } else {
                    255
                }
            })
        });
        (true, map)
    }

    fn filter(&mut self, b: &mut Bool, features: Features) -> Filter {
        let f = Syntax::F;
        // §9.1: versions constrain the encoder. A decoder uses the
        // signalled filter type and level even for versions 1–3.
        let simple = b.bit(f.filter_type);
        let base = b.literal(f.loop_filter_level, 6);
        let sharpness = b.literal(f.sharpness_level, 3);
        let adjust = b.bit(f.mode_ref_lf_delta_enabled);
        if adjust && b.bit(f.mode_ref_lf_delta_update) {
            for (i, target) in self.filter_deltas.iter_mut().enumerate() {
                b.scope(f.filter_delta, Some(i as u32), |b| {
                    if b.bit(f.update_lf_delta) {
                        let n = b.literal(f.lf_delta_magnitude, 6) as i8;
                        *target = if b.bit(f.lf_delta_sign) { -n } else { n };
                    }
                });
            }
        }
        Filter {
            simple,
            sharpness,
            enabled: base != 0,
            segment_levels: features
                .filter
                .map(|level| features.adjust(base, level, 63)),
            deltas: if adjust { self.filter_deltas } else { [0; 8] },
        }
    }
}

fn quantization(b: &mut Bool, features: Features) -> [Quantizer; 4] {
    let f = Syntax::F;
    let base = b.literal(f.y_ac_qi, 7);
    let corrections = [
        f.y_dc_delta,
        f.y2_dc_delta,
        f.y2_ac_delta,
        f.uv_dc_delta,
        f.uv_ac_delta,
    ]
    .map(|spec| delta(b, spec, None, 4));
    features
        .quant
        .map(|delta| Quantizer::new(features.adjust(base, delta, 127), corrections))
}

fn reference_updates(
    b: &mut Bool,
    key: bool,
) -> Result<([Refresh; 3], [bool; 3], bool), DecodeError> {
    use Reference::*;
    let f = Syntax::F;
    let mut refresh = [Refresh::Decoded; 3];
    let mut bias = [false; 3];
    if !key {
        let golden = b.bit(f.refresh_golden_frame);
        let alt = b.bit(f.refresh_alternate_frame);
        for (replace, field, dest, other) in [
            (golden, f.copy_buffer_to_golden, Golden, Altref),
            (alt, f.copy_buffer_to_alternate, Altref, Golden),
        ] {
            if !replace {
                refresh[dest as usize] = Refresh::Previous(match b.literal(field, 2) {
                    0 => dest,
                    1 => Last,
                    2 => other,
                    _ if b.exhausted() => return Err(DecodeError::Truncated),
                    _ => {
                        b.invalid(field, "reserved reference copy mode");
                        return Err(DecodeError::InvalidCopy(dest));
                    }
                });
            }
        }
        // RFC 6386 §20.4 copies Altref before Golden and refreshes both
        // afterwards. Resolve the source once for pixels and provenance.
        if let Refresh::Previous(Altref) = refresh[Golden as usize]
            && let Refresh::Previous(source) = refresh[Altref as usize]
        {
            refresh[Golden as usize] = Refresh::Previous(source);
        }
        bias = [
            false,
            b.bit(f.sign_bias_golden),
            b.bit(f.sign_bias_alternate),
        ];
    }
    let save = b.bit(f.refresh_entropy_probs);
    if !key && !b.bit(f.refresh_last) {
        refresh[0] = Refresh::Previous(Last);
    }
    Ok((refresh, bias, save))
}

impl Probabilities {
    fn update_coefficients(&mut self, b: &mut Bool) {
        let f = Syntax::F;
        for (i, (entries, rates)) in self
            .coefficients
            .iter_mut()
            .zip(UPDATE_COEFFICIENT.iter())
            .enumerate()
        {
            b.scope(f.coeff_context, Some(i as u32), |b| {
                for (entry, &rate) in entries.iter_mut().zip(rates) {
                    if b.flag(f.update_coeff_prob, rate) {
                        *entry = b.literal(f.coeff_prob, 8);
                    }
                }
            });
        }
    }

    fn inter_frame(&mut self, b: &mut Bool) -> [u8; 3] {
        let f = Syntax::F;
        let prob = [f.prob_intra, f.prob_last, f.prob_gf].map(|field| b.literal(field, 8));
        if b.bit(f.update_y_mode_probs) {
            self.luma = std::array::from_fn(|_| b.literal(f.y_mode_prob, 8));
        }
        if b.bit(f.update_uv_mode_probs) {
            self.chroma = std::array::from_fn(|_| b.literal(f.uv_mode_prob, 8));
        }
        for (axis, (values, rates)) in self.motion.iter_mut().zip(UPDATE_MOTION).enumerate() {
            b.scope(f.mv_prob_updates, Some(axis as u32), |b| {
                for (v, p) in values.iter_mut().zip(rates) {
                    if b.flag(f.update_mv_prob, p) {
                        *v = (2 * b.literal(f.mv_prob, 7)).max(1);
                    }
                }
            });
        }
        prob
    }
}

impl Control {
    pub fn read(b: &mut Bool, key: bool, next: &mut Context) -> Result<Self, DecodeError> {
        let f = Syntax::F;
        let (segmentation, map_update) = b.scope(f.segmentation, None, |b| next.segmentation(b));
        let features = if segmentation {
            next.features
        } else {
            Features::default()
        };
        let filter = b.scope(f.loop_filter, None, |b| next.filter(b, features));
        let partitions = 1 << b.literal(f.log2_nbr_of_dct_partitions, 2);
        let quantizers = b.scope(f.quantization, None, |b| quantization(b, features));
        let (refresh, bias, save_probabilities) =
            b.scope(f.reference_updates, None, |b| reference_updates(b, key))?;
        if b.exhausted() {
            return Err(DecodeError::Truncated);
        }
        b.scope(f.coeff_prob_updates, None, |b| {
            next.probabilities.update_coefficients(b)
        });
        let skip = b
            .bit(f.mb_no_coeff_skip)
            .then(|| b.literal(f.prob_skip_false, 8));
        let inter = (!key).then(|| next.probabilities.inter_frame(b));
        if b.exhausted() {
            return Err(DecodeError::Truncated);
        }
        Ok(Self {
            segmentation,
            map_update,
            filter,
            partitions,
            quantizers,
            refresh,
            bias,
            save_probabilities,
            skip,
            inter,
        })
    }
}
