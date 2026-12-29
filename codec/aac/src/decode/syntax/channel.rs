//! ISO/IEC 14496-3 individual_channel_stream(), Tables 4.6, 4.12 and 4.44–4.48.

mod gain;
mod prediction;
mod tools;

pub use gain::{SsrAdjustment, SsrGainBand, SsrGainControl, SsrGainWindow, SsrLevel, SsrLocation};
pub use prediction::{
    LongTermPrediction, LtpCoefficient, LtpLag, MainPrediction, Prediction, PredictorResetGroup,
};

use std::ops::Range;

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{AacVersion, DecodeError, Element, Input, Kind};
use crate::decode::{
    BandEvidence, ChannelEvidence, StereoBand, WindowSequence, WindowShape, bands::Bands, huffman,
};
use crate::raw_data_block::{LowDelayProfile, MsMask};

const RESERVED_HCB: u8 = 12;
const NOISE_HCB: u8 = 13;
const INTENSITY_HCB2: u8 = 14;
const INTENSITY_HCB: u8 = 15;

#[derive(Clone, Copy, wire_codec::InspectLabel)]
#[inspect(table = "aac.window_shape", spec = media_standards::ISO_14496_3_2019, clause = "4.5.2")]
enum LcShape {
    #[inspect(value = 0)]
    Sine,
    #[inspect(value = 1)]
    KaiserBessel,
}

#[derive(Clone, Copy, wire_codec::InspectLabel)]
#[inspect(table = "aac.ld_window_shape", spec = media_standards::ISO_14496_3_2019, clause = "4.5.2")]
enum LdShape {
    #[inspect(value = 0)]
    Sine,
    #[inspect(value = 1)]
    LowOverlap,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.5.2")]
struct LowDelayWindow {
    /// Low-delay MDCT shape. The set bit denotes the short overlap.
    #[wire(values = LdShape)]
    window_shape: LdShape,
}

/// Syntax elements of individual_channel_stream(), ics_info(), section_data(), scale_factor_data(), and spectral_data().
#[derive(WireSchema)]
#[wire(
    id = "individual_channel",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2",
    semantics = "4.5.2"
)]
#[wire_scope(
    ics_info,
    doc = "Window sequence, window shape, max_sfb, and grouping metadata (ics_info())."
)]
#[wire_transient(
    ics_reserved_bit,
    constraint = "4.5.2",
    note = "Must be 0.",
    doc = "1-bit reserved flag at the start of ics_info()."
)]
#[wire_transient(
    window_sequence,
    values = WindowSequence,
    doc = "2-bit transform block sequence selector (ONLY_LONG, LONG_START, EIGHT_SHORT, LONG_STOP)."
)]
#[wire_transient(
    window_shape,
    values = LcShape,
    doc = "1-bit MDCT window shape selector (Sine or Kaiser-Bessel derived)."
)]
#[wire_transient(
    max_sfb,
    constraint = "4.5.2",
    note = "4 bits for EIGHT_SHORT, 6 bits otherwise; must not exceed the band table count.",
    doc = "Number of active scalefactor bands coded in each window group."
)]
#[wire_transient(
    scale_factor_grouping,
    binary,
    clause = "4.5.2.3",
    doc = "7-bit mask for EIGHT_SHORT grouping consecutive short windows into shared-scalefactor groups (1 merges with prior window)."
)]
#[wire_transient(
    predictor_data_present,
    constraint = "4.5.2",
    note = "Forbidden for AAC-LC, AAC SSR and LFE. AAC-LD long-term prediction is unsupported.",
    doc = "Presence of the long-window prediction controls for this profile."
)]
#[wire_scope(
    predictor_data,
    clause = "4.6.6",
    doc = "AAC Main reset and prediction mask."
)]
#[wire_scope(
    ltp_channel,
    clause = "4.6.7",
    doc = "Long-term prediction signalling for one channel of this window."
)]
#[wire_transient(
    ms_mask_present,
    values = MsMask,
    clause = "4.6.8",
    constraint = "4.6.8",
    note = "0=none, 1=per-band mask follows, 2=all bands use M/S, 3=reserved.",
    doc = "2-bit Mid/Side stereo signalling mode in a common-window CPE."
)]
#[wire_scope(
    ms_mask,
    clause = "4.6.8",
    doc = "One (group, sfb) Mid/Side enable flag when ms_mask_present is 1."
)]
#[wire_transient(
    ms_used,
    clause = "4.6.8",
    doc = "1-bit flag enabling Mid/Side stereo decoding for this (group, sfb) band."
)]
#[wire_transient(
    global_gain,
    doc = "8-bit initial scalefactor baseline (also initializes PNS noise energy at global_gain - 90)."
)]
#[wire_scope(
    section_data,
    clause = "4.6.3",
    doc = "Huffman codebook assignment per contiguous section of scalefactor bands (section_data())."
)]
#[wire_scope(
    group,
    doc = "One window group within section_data, scale_factor_data, or spectral_data."
)]
#[wire_scope(
    section,
    clause = "4.6.3",
    doc = "One contiguous codebook section within a window group."
)]
#[wire_transient(
    sect_cb,
    clause = "4.6.3",
    constraint = "4.6.3",
    note = "0=ZERO, 1..=11=spectral books, 12=reserved, 13=NOISE (reserved in MPEG-2), 14..=15=INTENSITY (right common-window CPE only).",
    doc = "4-bit Huffman codebook or pseudo-codebook selector for this section."
)]
#[wire_scope(
    length_part,
    clause = "4.6.3",
    doc = "One sect_len_incr escape chunk in a section length."
)]
#[wire_transient(
    sect_len_incr,
    clause = "4.6.3",
    unit = "bands",
    note = "3 bits for EIGHT_SHORT (escape 7), 5 bits otherwise (escape 31); summed until a non-escape chunk.",
    doc = "Incremental band count added to the current section length."
)]
#[wire_computed(
    sect_start,
    clause = "4.6.3",
    unit = "bands",
    doc = "Starting scalefactor band index of this section, equal to the previous section's sect_end (0 for the first section in a group)."
)]
#[wire_computed(
    sect_end,
    clause = "4.6.3",
    unit = "bands",
    doc = "Exclusive ending scalefactor band index of this section, computed as sect_start plus the sum of its sect_len_incr values."
)]
#[wire_scope(
    scale_factor_data,
    clause = "4.6.3",
    doc = "Differentially coded scalefactors, intensity stereo positions, and PNS noise energies (scale_factor_data())."
)]
#[wire_scope(sfb, doc = "One scalefactor band within a window group.")]
#[wire_transient(
    hcod_sf,
    binary,
    clause = "4.6.3",
    doc = "Huffman codeword from codebook 0 encoding a signed scalefactor delta (symbol index minus 60)."
)]
#[wire_transient(
    hcod_is_position,
    binary,
    clause = "4.6.8",
    doc = "Huffman codeword from codebook 0 encoding a signed intensity stereo position delta (symbol index minus 60)."
)]
#[wire_transient(
    dpcm_noise_nrg,
    clause = "4.6.13",
    doc = "9-bit signed initial PNS noise energy offset (raw value minus 256) added to global_gain - 90 for the first noise band."
)]
#[wire_transient(
    hcod_noise_nrg,
    binary,
    clause = "4.6.13",
    doc = "Huffman codeword from codebook 0 encoding a signed PNS noise energy delta (symbol index minus 60) for subsequent noise bands."
)]
#[wire_computed(
    scalefactor,
    clause = "4.6.3",
    doc = "Reconstructed band scalefactor initialized from global_gain and accumulated by adding each hcod_sf delta (valid range 0..=256)."
)]
#[wire_computed(
    is_position,
    clause = "4.6.8",
    doc = "Reconstructed intensity stereo position initialized to 0 and accumulated by adding each hcod_is_position delta."
)]
#[wire_computed(
    noise_nrg,
    clause = "4.6.13",
    doc = "Reconstructed PNS noise energy initialized to global_gain - 90, offset by dpcm_noise_nrg - 256 on the first noise band, then accumulated with hcod_noise_nrg deltas."
)]
#[wire_transient(
    pulse_data_present,
    clause = "4.6.3",
    constraint = "4.6.3",
    note = "Forbidden for EIGHT_SHORT windows.",
    doc = "1-bit flag indicating pulse_data() follows."
)]
#[wire_scope(
    pulse_data,
    clause = "4.6.3",
    doc = "Pulse escape coding tool (pulse_data()) adding large-amplitude corrections to long-window spectral lines."
)]
#[wire_transient(
    tns_data_present,
    clause = "4.6.9",
    doc = "1-bit flag indicating Temporal Noise Shaping filter parameters (tns_data()) follow."
)]
#[wire_scope(
    tns_data,
    clause = "4.6.9",
    doc = "Temporal Noise Shaping filter parameters (tns_data())."
)]
#[wire_transient(
    gain_control_data_present,
    constraint = "4.5.2",
    note = "Only AAC SSR may signal gain controls.",
    doc = "1-bit flag indicating SSR gain_control_data() follows."
)]
#[wire_scope(
    gain_control_data,
    clause = "4.6.12",
    doc = "SSR gain changes in the upper PQF bands."
)]
#[wire_scope(
    spectral_data,
    clause = "4.6.3",
    doc = "Huffman-coded quantized MDCT spectral coefficients (spectral_data())."
)]
#[wire_scope(
    window,
    doc = "One transform window within a scalefactor band of spectral_data()."
)]
#[wire_computed(
    codebook,
    clause = "4.6.3",
    doc = "Effective section codebook (sect_cb) looked up from section_data for this (group, sfb) band."
)]
#[wire_computed(
    first_line,
    local,
    unit = "lines",
    doc = "Zero-based index in the deinterleaved channel buffer, computed as window * window_lines + sfb_offset."
)]
struct Fields;

#[derive(Clone, Copy)]
enum WindowSource {
    Individual(Kind),
    SharedPair,
}

enum WindowPrediction {
    Uniform(Prediction),
    StereoLtp([Option<LongTermPrediction>; 2]),
}

impl WindowPrediction {
    fn channel(&self, right: bool) -> Prediction {
        match self {
            Self::Uniform(p) => p.clone(),
            Self::StereoLtp(pair) => Prediction::LongTerm(pair[usize::from(right)].clone()),
        }
    }
}

pub(super) struct WindowInfo {
    sequence: WindowSequence,
    shape: WindowShape,
    window_bits: Option<Range<usize>>,
    bands: Bands,
    max_sfb: usize,
    prediction: WindowPrediction,
    groups: Vec<u8>,
    ms_mode: MsMask,
    mask: Vec<bool>,
}

impl WindowInfo {
    fn read(
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        source: WindowSource,
    ) -> Result<Self, DecodeError> {
        use WindowSequence::{EightShort, LongStart, LongStop, OnlyLong};
        let config = input.config;
        let f = &Fields::F;
        b.scope(f.ics_info, |b| {
            let (sequence, shape, window_bits) = if config.low_delay() == Some(LowDelayProfile::Eld)
            {
                (OnlyLong, WindowShape::Eld, None)
            } else {
                let start = input.pos;
                if input.flag(b, f.ics_reserved_bit)? {
                    return Err(input.invalid(b, f.ics_reserved_bit, start, 1));
                }
                let sequence_start = input.pos;
                let sequence = input.labeled(
                    b,
                    f.window_sequence,
                    2,
                    &[OnlyLong, LongStart, EightShort, LongStop],
                )?;
                let shape = if config.low_delay() == Some(LowDelayProfile::Ld) {
                    if sequence != OnlyLong {
                        return Err(input.invalid(b, f.window_sequence, start + 1, sequence as u8));
                    }
                    let window = LowDelayWindow {
                        window_shape: input.labeled(
                            b,
                            LowDelayWindow::F.window_shape,
                            1,
                            &[LdShape::Sine, LdShape::LowOverlap],
                        )?,
                    };
                    match window.window_shape {
                        LdShape::Sine => WindowShape::Sine,
                        LdShape::LowOverlap => WindowShape::LowOverlap,
                    }
                } else {
                    match input.labeled(
                        b,
                        f.window_shape,
                        1,
                        &[LcShape::Sine, LcShape::KaiserBessel],
                    )? {
                        LcShape::Sine => WindowShape::Sine,
                        LcShape::KaiserBessel => WindowShape::KaiserBessel,
                    }
                };
                (sequence, shape, Some(sequence_start..input.pos))
            };
            let short = sequence == EightShort;
            let bands = Bands::new(config, short);
            let start = input.pos;
            let max_sfb = input.read(b, f.max_sfb, if short { 4 } else { 6 })?;
            if usize::from(max_sfb) > bands.count() {
                return Err(input.invalid(b, f.max_sfb, start, max_sfb));
            }
            let mut groups = vec![1];
            let mut prediction = WindowPrediction::Uniform(Prediction::Absent);
            if short {
                let mask = input.read(b, f.scale_factor_grouping, 7)?;
                for shift in (0..7).rev() {
                    if mask & (1 << shift) == 0 {
                        groups.push(1);
                    } else {
                        *groups.last_mut().expect("first group") += 1;
                    }
                }
            } else if config.low_delay() != Some(LowDelayProfile::Eld)
                && input.flag(b, f.predictor_data_present)?
            {
                // §4.5.2.1.3 prohibits prediction in an LFE.
                let field = f.predictor_data_present;
                if matches!(source, WindowSource::Individual(Kind::LowFrequency)) {
                    return Err(input.invalid(b, field, input.pos - 1, 1));
                }
                if config.is_main() {
                    let main = b.scope(f.predictor_data, |b| {
                        MainPrediction::read(b, input, usize::from(max_sfb))
                    })?;
                    prediction = WindowPrediction::Uniform(Prediction::Main(main));
                } else if config.is_ltp() {
                    let mut read = |index| {
                        b.scope_indexed(f.ltp_channel, index, |b| {
                            LongTermPrediction::read(b, input, usize::from(max_sfb))
                        })
                    };
                    prediction = match source {
                        WindowSource::Individual(_) => {
                            WindowPrediction::Uniform(Prediction::LongTerm(read(0)?))
                        }
                        // In a common window, the second presence bit comes
                        // *after* the first channel's optional ltp_data().
                        WindowSource::SharedPair => {
                            WindowPrediction::StereoLtp([read(0)?, read(1)?])
                        }
                    };
                } else if config.low_delay() == Some(LowDelayProfile::Ld) {
                    return Err(b.field_error(
                        f.predictor_data_present,
                        DecodeError::Unsupported {
                            tool: "low-delay long-term prediction",
                            bit: input.pos - 1,
                        },
                    ));
                } else {
                    return Err(input.invalid(b, f.predictor_data_present, input.pos - 1, 1));
                }
            }
            Ok(Self {
                sequence,
                shape,
                window_bits,
                bands,
                max_sfb: usize::from(max_sfb),
                prediction,
                groups,
                ms_mode: MsMask::None,
                mask: Vec::new(),
            })
        })
    }

    pub(super) fn read_shared(
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
    ) -> Result<Self, DecodeError> {
        let mut info = Self::read(b, input, WindowSource::SharedPair)?;
        let f = &Fields::F;
        input.reserve(b, f.ms_mask_present, 2)?;
        info.ms_mode = b.try_map_bits(f.ms_mask_present, 2, |value| {
            MsMask::try_from(value as u8).map_err(|_| DecodeError::Invalid {
                field: f.ms_mask_present.descriptor().name,
                bit: input.pos,
                value: value as i64,
            })
        })?;
        input.pos += 2;
        if info.ms_mode == MsMask::PerBand {
            for i in 0..info.groups.len() * info.max_sfb {
                let flag = b.scope_indexed(f.ms_mask, i as u32, |b| input.flag(b, f.ms_used))?;
                info.mask.push(flag);
            }
        }
        Ok(info)
    }

    fn ms_used(&self, index: usize) -> bool {
        self.ms_mode == MsMask::All || (self.ms_mode == MsMask::PerBand && self.mask[index])
    }

    fn sections(
        &self,
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        allow_intensity: bool,
    ) -> Result<Vec<Scale>, DecodeError> {
        let width = if self.sequence == WindowSequence::EightShort {
            3
        } else {
            5
        };
        let escape = (1 << width) - 1;
        let f = &Fields::F;
        let mut scales = Vec::with_capacity(self.max_sfb * self.groups.len());
        for group in 0..self.groups.len() {
            b.scope_indexed(f.group, group as u32, |b| {
                let mut start = 0;
                let mut section = 0;
                while start < self.max_sfb {
                    b.scope_indexed(f.section, section, |b| {
                        let cb = input.read(b, f.sect_cb, 4)?;
                        if cb == RESERVED_HCB
                            || (cb == NOISE_HCB && input.version == AacVersion::Mpeg2)
                            || (cb >= INTENSITY_HCB2 && !allow_intensity)
                        {
                            return Err(input.invalid(b, f.sect_cb, input.pos - 4, cb));
                        }
                        let mut end = start;
                        let mut part = 0;
                        loop {
                            let increment = b.scope_indexed(f.length_part, part, |b| {
                                let offset = input.pos;
                                let inc = input.read(b, f.sect_len_incr, width)?;
                                end += usize::from(inc);
                                if end > self.max_sfb || end == start {
                                    return Err(input.invalid(b, f.sect_len_incr, offset, inc));
                                }
                                Ok(inc)
                            })?;
                            if increment != escape {
                                break;
                            }
                            part += 1;
                        }
                        b.computed(f.sect_start, || (SyntaxValue::UInt(start as u64), None));
                        b.computed(f.sect_end, || (SyntaxValue::UInt(end as u64), None));
                        scales.extend((start..end).map(|_| Scale {
                            cb,
                            value: 0,
                            bits: 0..0,
                        }));
                        start = end;
                        Ok::<_, DecodeError>(())
                    })?;
                    section += 1;
                }
                Ok::<_, DecodeError>(())
            })?;
        }
        Ok(scales)
    }

    fn coefficients(
        &self,
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        scales: &[Scale],
        output: &mut [i16],
    ) -> Result<Vec<BandEvidence>, DecodeError> {
        let f = &Fields::F;
        let mut result = Vec::with_capacity(self.max_sfb * output.len() / self.bands.lines);
        let mut first = 0;
        // A group sends all windows of a band before the next band. Write
        // directly into the corresponding non-interleaved transform lines.
        for (group, &len) in self.groups.iter().enumerate() {
            b.scope_indexed(f.group, group as u32, |b| {
                for band in 0..self.max_sfb {
                    let index = group * self.max_sfb + band;
                    let scale = &scales[index];
                    b.scope_indexed(f.sfb, band as u32, |b| {
                        b.computed(f.codebook, || (SyntaxValue::UInt(scale.cb.into()), None));
                        for w in first..first + len {
                            let base = usize::from(w) * self.bands.lines;
                            let lines =
                                base + self.bands.offset(band)..base + self.bands.offset(band + 1);
                            let start = input.pos;
                            if matches!(scale.cb, 1..=11) {
                                b.scope_indexed(f.window, w.into(), |b| {
                                    b.computed(f.first_line, || {
                                        (SyntaxValue::UInt(lines.start as u64), None)
                                    });
                                    huffman::spectral(
                                        b,
                                        input,
                                        scale.cb,
                                        &mut output[lines.clone()],
                                    )
                                })?;
                            }
                            result.push(BandEvidence {
                                window: w,
                                band: band as u8,
                                lines,
                                codebook: scale.cb,
                                scalefactor: scale.value,
                                gain: 0.,
                                energy: 0.,
                                ms_used: self.ms_used(index),
                                stereo: StereoBand::Independent,
                                noise: scale.cb == NOISE_HCB,
                                bits: start..input.pos,
                                scale_bits: scale.bits.clone(),
                            });
                        }
                        Ok::<_, DecodeError>(())
                    })?;
                }
                first += len;
                Ok::<_, DecodeError>(())
            })?;
        }
        Ok(result)
    }
}

struct Scale {
    cb: u8,
    value: i16,
    bits: Range<usize>,
}

fn scalefactors(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    global_gain: u8,
    scales: &mut [Scale],
    max_sfb: usize,
) -> Result<(), DecodeError> {
    let f = &Fields::F;
    let mut sf = i16::from(global_gain);
    let mut intensity = 0i16;
    let mut noise = sf - 90;
    let mut absolute = true;
    for (group, row) in scales.chunks_mut(max_sfb.max(1)).enumerate() {
        b.scope_indexed(f.group, group as u32, |b| {
            for (band, scale) in row.iter_mut().enumerate() {
                let start = input.pos;
                if scale.cb == 0 {
                    scale.bits = start..start;
                    continue;
                }
                b.scope_indexed(f.sfb, band as u32, |b| {
                    let (field, value) = match scale.cb {
                        NOISE_HCB => {
                            noise += if absolute {
                                absolute = false;
                                input.bits(b, f.dpcm_noise_nrg, 9)? as i16 - 256
                            } else {
                                huffman::delta(b, input, f.hcod_noise_nrg)?
                            };
                            (f.noise_nrg, noise)
                        }
                        INTENSITY_HCB2 | INTENSITY_HCB => {
                            intensity += huffman::delta(b, input, f.hcod_is_position)?;
                            (f.is_position, intensity)
                        }
                        _ => {
                            sf += huffman::delta(b, input, f.hcod_sf)?;
                            if !(0..=256).contains(&sf) {
                                return Err(input.invalid(b, f.hcod_sf, start, sf));
                            }
                            (f.scalefactor, sf)
                        }
                    };
                    b.computed(field, || (SyntaxValue::Int(value.into()), None));
                    scale.value = value;
                    scale.bits = start..input.pos;
                    Ok(())
                })?;
            }
            Ok::<_, DecodeError>(())
        })?;
    }
    Ok(())
}

pub(super) fn decode(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    element: &Element,
    channel: u8,
    right: bool,
) -> Result<ChannelEvidence, DecodeError> {
    let config = input.config;
    let f = &Fields::F;
    let start = input.pos;
    let global_gain = input.read(b, f.global_gain, 8)?;
    let own;
    let info = if let Some(shared) = &element.shared {
        shared
    } else {
        own = WindowInfo::read(b, input, WindowSource::Individual(element.kind))?;
        &own
    };
    let mut scales = b.scope(f.section_data, |b| {
        info.sections(b, input, right && element.shared.is_some())
    })?;
    b.scope(f.scale_factor_data, |b| {
        scalefactors(b, input, global_gain, &mut scales, info.max_sfb)
    })?;
    let pulses = if config.low_delay() != Some(LowDelayProfile::Eld)
        && input.flag(b, f.pulse_data_present)?
    {
        if info.sequence == WindowSequence::EightShort {
            return Err(input.invalid(b, f.pulse_data_present, input.pos - 1, 1));
        }
        b.scope(f.pulse_data, |b| tools::pulses(b, input, info))?
    } else {
        Vec::new()
    };
    let tns_present = input.flag(b, f.tns_data_present)?;
    // In an error-resilient stream the presence flags are grouped
    // together before the TNS payload (individual_channel_stream()).
    if config.low_delay() == Some(LowDelayProfile::Ld)
        && input.flag(b, f.gain_control_data_present)?
    {
        return Err(input.invalid(b, f.gain_control_data_present, input.pos - 1, 1));
    }
    let tns_filters = if tns_present {
        b.scope(f.tns_data, |b| tools::tns(b, input, info))?
    } else {
        Vec::new()
    };
    let gain_control =
        if config.low_delay().is_none() && input.flag(b, f.gain_control_data_present)? {
            if !config.is_ssr() {
                return Err(input.invalid(b, f.gain_control_data_present, input.pos - 1, 1));
            }
            Some(b.scope(f.gain_control_data, |b| {
                SsrGainControl::read(b, input, info.sequence)
            })?)
        } else {
            None
        };
    let mut quantized = vec![0; config.samples_per_frame()];
    let bands = b.scope(f.spectral_data, |b| {
        info.coefficients(b, input, &scales, &mut quantized)
    })?;
    for pulse in &pulses {
        pulse.apply(&mut quantized)?;
    }
    Ok(ChannelEvidence {
        channel,
        element: element.kind.name(),
        tag: element.tag,
        header_bits: element.header.clone(),
        bits: start..input.pos,
        common_window: element.shared.is_some(),
        ms_mask_present: info.ms_mode,
        global_gain,
        window_sequence: info.sequence,
        window_shape: info.shape,
        window_bits: info.window_bits.clone(),
        stereo_peer: None,
        max_sfb: info.max_sfb as u8,
        prediction: info.prediction.channel(right),
        window_groups: info.groups.clone(),
        tns_filters,
        gain_control,
        pulses: pulses.len() as u8,
        bands,
        quantized,
        spectrum: Vec::new(),
        imdct: Vec::new(),
        windowed: Vec::new(),
        overlap: Vec::new(),
        windows: Vec::new(),
    })
}
