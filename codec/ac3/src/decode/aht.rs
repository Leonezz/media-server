//! E-AC-3 adaptive hybrid transform (TS 102 366 V1.4.1, E.2.4).
//! One spectrum owns the six blocks. The first block consumes the codes;
//! subsequent blocks take their column before coupling and rematrixing.
mod quantizer;
mod vectors;

use std::{
    array,
    f64::consts::{PI, SQRT_2},
    ops::Range,
    sync::LazyLock,
};
use wire_codec::{BitCursor, WireSchema};

use super::{
    Span,
    block::invalid,
    remaining,
    spectrum::{Dither, Spectrum},
};
use crate::Ac3Error;

/// Effective transform, relative to the packet or standalone syncframe.
/// The same two physical intervals apply to all six reconstructed blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdaptiveHybridInfo {
    pub selection: Range<usize>,
    pub payload: Range<usize>,
    pub mode: GaqMode,
    /// One entry per bin, starting at the spectrum's start_bin. None
    /// denotes a bin for which no gain word was transmitted.
    pub gains: Vec<Option<GaqGain>>,
}

/// Gain word coding and active HEBAP range, Table E.2.3.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "eac3.gaqmod", spec = media_standards::ETSI_TS_102_366_V141, clause = "Table E.2.3")]
pub enum GaqMode {
    #[inspect(label = "GAQ disabled")]
    Off = 0,
    #[inspect(label = "GAQ gains 1 or 2")]
    OneOrTwo = 1,
    #[inspect(label = "GAQ gains 1 or 4")]
    OneOrFour = 2,
    #[inspect(label = "Grouped GAQ gains 1, 2 or 4")]
    Grouped = 3,
}

impl TryFrom<u8> for GaqMode {
    type Error = Ac3Error;

    fn try_from(value: u8) -> Result<Self, Ac3Error> {
        match value {
            0 => Ok(Self::Off),
            1 => Ok(Self::OneOrTwo),
            2 => Ok(Self::OneOrFour),
            3 => Ok(Self::Grouped),
            _ => Err(Ac3Error::InvalidField {
                field: Header::F.gaqmod.descriptor().name,
                value,
                max: Self::Grouped.into(),
            }),
        }
    }
}

impl From<GaqMode> for u8 {
    fn from(mode: GaqMode) -> Self {
        mode as u8
    }
}

impl GaqMode {
    fn active(self, hebap: u8) -> bool {
        match self {
            Self::Off => false,
            Self::OneOrTwo => (8..=11).contains(&hebap),
            Self::OneOrFour | Self::Grouped => (8..=16).contains(&hebap),
        }
    }
}

/// Effective multiplier selected by a GAQ gain element, Table E.2.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GaqGain {
    One,
    Two,
    Four,
}

impl GaqGain {
    fn shift(self) -> u32 {
        match self {
            Self::One => 0,
            Self::Two => 1,
            Self::Four => 2,
        }
    }

    pub fn factor(self) -> u8 {
        1 << self.shift()
    }
}

#[derive(WireSchema)]
#[wire(id = "aht_gain", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.2.4.4.2")]
struct GainWord {
    /// One gain bit or a five-bit triplet in ascending frequency order.
    #[wire(
        table = "Table E.2.4",
        constraint = "Annex E.2.4.4.2",
        note = "Grouped words encode three base-3 digits. Codes 27 through 31 are reserved."
    )]
    gaqgain: u8,
}

impl GainWord {
    fn read(b: &mut impl BitCursor, mode: GaqMode) -> Result<Self, Ac3Error> {
        let field = Self::F.gaqgain;
        let gaqgain = if mode == GaqMode::Grouped {
            b.try_map_bits(field, 5, |code| {
                if code >= 3 * 3 * 3 {
                    Err(invalid(0, field, code as i32))
                } else {
                    Ok(code as u8)
                }
            })?
        } else {
            b.u8_bits(field, 1)?
        };
        Ok(Self { gaqgain })
    }

    fn gain(&self, mode: GaqMode, index: usize) -> GaqGain {
        match mode {
            GaqMode::Grouped => {
                let digit = (self.gaqgain / [9, 3, 1][index]) % 3;
                [GaqGain::One, GaqGain::Two, GaqGain::Four][usize::from(digit)]
            }
            _ if self.gaqgain == 0 => GaqGain::One,
            GaqMode::OneOrFour => GaqGain::Four,
            GaqMode::OneOrTwo => GaqGain::Two,
            GaqMode::Off => unreachable!("no gains are transmitted in mode zero"),
        }
    }
}

#[derive(WireSchema)]
#[wire(id = "aht", spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.4", semantics = "Annex E.2.4")]
#[wire_scope(gain, doc = "Gain word indexed by section, before the mantissas.")]
#[wire_scope(
    bin,
    doc = "AHT vector or scalar components at an absolute transform bin."
)]
struct Header {
    /// Gain adaptive quantization mode for this spectrum.
    #[wire(table = "Table E.2.3")]
    gaqmod: GaqMode,
    #[wire(skip)]
    gains: Vec<Option<GaqGain>>,
}

impl Header {
    fn read(b: &mut impl BitCursor, allocation: &[u8]) -> Result<Self, Ac3Error> {
        let gaqmod = b.try_map_bits(Self::F.gaqmod, 2, |v| GaqMode::try_from(v as u8))?;
        // Triplets span only active bins. A short final group still takes
        // one complete word. Inactive bins never consume a gain element.
        let mut gains = vec![None; allocation.len()];
        let mut active = allocation
            .iter()
            .zip(&mut gains)
            .filter_map(|(&pointer, gain)| gaqmod.active(pointer).then_some(gain));
        let mut section = 0;
        while let Some(first) = active.next() {
            let word = b.scope_indexed(Self::F.gain, section, |b| GainWord::read(b, gaqmod))?;
            *first = Some(word.gain(gaqmod, 0));
            if gaqmod == GaqMode::Grouped {
                for (index, slot) in active.by_ref().take(2).enumerate() {
                    *slot = Some(word.gain(gaqmod, index + 1));
                }
            }
            section += 1;
        }
        Ok(Self { gaqmod, gains })
    }
}

// E.2.4.5: the DC term has unit weight. The inverse transform precedes
// the normal exponent scaling, including for unallocated bins.
fn inverse(input: [f64; 6], exponent: u8) -> [f32; 6] {
    static BASIS: LazyLock<[[f64; 6]; 6]> = LazyLock::new(|| {
        array::from_fn(|m| {
            array::from_fn(|j| {
                if j == 0 {
                    1.
                } else {
                    SQRT_2 * (PI * (j * (2 * m + 1)) as f64 / 12.).cos()
                }
            })
        })
    });
    let divisor = f64::from(1u32 << exponent);
    array::from_fn(|m| {
        let value: f64 = BASIS[m]
            .iter()
            .zip(input)
            .map(|(weight, x)| weight * x)
            .sum();
        (value / divisor) as f32
    })
}

pub(super) fn dither(noise: &mut Dither, exponent: u8) -> [f32; 6] {
    inverse(array::from_fn(|_| f64::from(noise.hybrid())), exponent)
}

pub(super) enum Hybrid {
    Selected(Span),
    Ready(Box<Reconstruction>),
}

pub(super) struct Reconstruction {
    selection: Span,
    payload: Span,
    header: Header,
    fast_gain_code: u8,
    bins: Vec<[f32; 6]>,
}

impl Reconstruction {
    fn read(
        b: &mut impl BitCursor,
        selection: Span,
        spectrum: &Spectrum,
        noise: &mut Dither,
    ) -> Result<Self, Ac3Error> {
        let before = remaining(b);
        let range = spectrum.start..spectrum.end;
        let header = Header::read(b, &spectrum.bap[range.clone()])?;
        let mut bins = Vec::with_capacity(range.len());
        for (bin, gain) in range.zip(&header.gains) {
            let pointer = spectrum.bap[bin];
            let exponent = spectrum.exponents[bin];
            let values = if pointer != 0 {
                let input = b.scope_indexed(Header::F.bin, bin as u32, |b| {
                    quantizer::read(b, pointer, gain.unwrap_or(GaqGain::One))
                })?;
                inverse(input, exponent)
            } else if spectrum.start == 0 {
                dither(noise, exponent)
            } else {
                // Coupling reconstructs a distinct noise vector for each participant.
                [0.; 6]
            };
            bins.push(values);
        }
        Ok(Self {
            selection,
            payload: Span {
                before,
                after: remaining(b),
            },
            header,
            fast_gain_code: spectrum.fast_gain_code,
            bins,
        })
    }
}

impl Hybrid {
    fn ready(&self) -> &Reconstruction {
        match self {
            Self::Ready(data) => data,
            Self::Selected(_) => unreachable!("a spectrum is observed after its first block"),
        }
    }

    pub(super) fn reconstruct(
        b: &mut impl BitCursor,
        block: u8,
        spectrum: &mut Spectrum,
        noise: &mut Dither,
    ) -> Result<(), Ac3Error> {
        if let Some(Self::Selected(selection)) = spectrum.hybrid {
            let data = Reconstruction::read(b, selection, spectrum, noise)?;
            spectrum.hybrid = Some(Self::Ready(Box::new(data)));
        }
        let data = spectrum
            .hybrid
            .as_ref()
            .expect("selected hybrid spectrum")
            .ready();
        // The allocation is frame-wide, but dithflag is a decision for
        // the current block (4.4.3.2 and 6.3.4). LFE has no dither flag.
        for (bin, values) in (spectrum.start..spectrum.end).zip(&data.bins) {
            if spectrum.bap[bin] != 0 || spectrum.dither {
                spectrum.coefficients[bin] = values[usize::from(block)];
            }
        }
        Ok(())
    }

    pub(super) fn fast_gain_code(&self) -> u8 {
        self.ready().fast_gain_code
    }

    pub(super) fn sources(&self, frame_end: usize) -> [Range<usize>; 2] {
        let data = self.ready();
        [data.selection.bits(frame_end), data.payload.bits(frame_end)]
    }

    pub(super) fn info(&self, frame_end: usize) -> AdaptiveHybridInfo {
        let data = self.ready();
        let [selection, payload] = self.sources(frame_end);
        AdaptiveHybridInfo {
            selection,
            payload,
            mode: data.header.gaqmod,
            gains: data.header.gains.clone(),
        }
    }
}

#[test]
fn gain_triplets_skip_inactive_bins_and_consume_the_two_digit_tail() {
    use GaqGain::{Four, One, Two};
    use wire_codec::MsbBitReader;
    let pointers = [7, 8, 11, 12, 0, 16, 17, 8, 18, 19];
    for (bytes, consumed, active) in [
        ([0b0110_1000, 0], 5, vec![(1, Two), (2, One), (7, Two)]),
        (
            [0b1010_1010, 0],
            7,
            vec![(1, Four), (2, One), (3, Four), (5, One), (7, Four)],
        ),
        // 00 01 10 in base three is 5. The final group (2,0,pad) is 18.
        (
            [0b1100_1011, 0b0010_0000],
            12,
            vec![(1, One), (2, Two), (3, Four), (5, Four), (7, One)],
        ),
    ] {
        let mut bits = MsbBitReader::new(&bytes);
        let header = Header::read(&mut bits, &pointers).unwrap();
        assert_eq!(remaining(&bits), 16 - consumed);
        assert_eq!(
            header
                .gains
                .into_iter()
                .enumerate()
                .filter_map(|(i, g)| g.map(|v| (i, v)))
                .collect::<Vec<_>>(),
            active
        );
    }
}
