mod enhanced;

pub use enhanced::{Amplitude, EnhancedCouplingInfo};
use enhanced::{Enhanced, Joins, Strategy};

use wire_codec::{BitCursor, WireSchema};

use super::{
    ChannelCoupling, CouplingInfo, Span, aht,
    block::{invalid, update},
    plan::BlockPlan,
    remaining,
    spectrum::{Dither, Spectrum},
};
use crate::Ac3Error;

/// AC-3 audio block channel coupling strategy, band structure, coupling coordinates, and phase flags.
#[derive(WireSchema)]
#[wire(
    id = "coupling",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.3",
    semantics = "4.4.3",
    reference(spec = media_standards::ETSI_TS_102_366_V141, clause = "6.4", role = semantics)
)]
#[wire_transient(
    cplstre,
    doc = "Coupling strategy exists flag; required in block 0.",
    constraint = "4.4.3",
    note = "Must be 1 in audblk[0]."
)]
#[wire_transient(
    cplinu,
    doc = "Coupling in use flag enabling high-frequency channel coupling.",
    constraint = "6.4.2",
    note = "When 1, at least two full-bandwidth channels must have chincpl set."
)]
#[wire_transient(
    ecplinu,
    direct_only,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.14",
    doc = "Selects enhanced coupling in place of standard coupling for this block."
)]
#[wire_transient(
    cplbndstrce,
    direct_only,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.15",
    doc = "Signals an explicit coupling band structure for grouping adjacent coupling sub-bands."
)]
#[wire_scope(
    participant,
    doc = "Per-full-bandwidth-channel coupling participation entry."
)]
#[wire_transient(
    chincpl,
    doc = "Channel in coupling flag indicating this full-bandwidth channel shares coupled high-frequency mantissas.",
    constraint = "6.4.2",
    note = "At least two full-bandwidth channels must participate. The last explicit flag completes the mask."
)]
#[wire_transient(
    phsflginu,
    doc = "Phase flags in use indicator, present only in 2/0 stereo mode (acmod == 2) when coupling is active."
)]
#[wire_transient(
    cplbegf,
    doc = "Four-bit coupling begin frequency code; coupling starts at transform bin 37 + 12 * cplbegf.",
    semantics = "6.4.2"
)]
#[wire_transient(
    cplendf,
    doc = "Four-bit coupling end frequency code; coupling ends at exclusive bin 37 + 12 * (cplendf + 3).",
    semantics = "6.4.2",
    constraint = "6.4.2",
    note = "Must satisfy cplbegf <= cplendf + 2."
)]
#[wire_scope(
    subband,
    doc = "Per-subband merge decision entry across the 12-bin coupling subbands after the first.",
    semantics = "6.4.2"
)]
#[wire_transient(
    cplbndstrc,
    doc = "Coupling band structure bit; 1 merges this 12-bin subband with the preceding coupling band, 0 starts a new band.",
    semantics = "6.4.2"
)]
#[wire_scope(
    coordinates,
    doc = "Per-participating-channel coupling coordinate update block.",
    semantics = "6.4.3"
)]
#[wire_transient(
    cplcoe,
    doc = "Coupling coordinates exist flag for this channel; required when the channel newly enters coupling or band count increases.",
    constraint = "4.4.3",
    note = "Must be 1 when the channel was not coupled in the previous block or new coupling bands were added."
)]
#[wire_transient(
    mstrcplco,
    doc = "Two-bit master coupling coordinate scaling exponent shifting all band coordinates for this channel by 3 * mstrcplco bits.",
    semantics = "6.4.3"
)]
#[wire_scope(
    band,
    doc = "Per-merged-coupling-band exponent and mantissa pair.",
    semantics = "6.4.3"
)]
#[wire_transient(
    cplcoexp,
    doc = "Four-bit coupling coordinate exponent; value 15 uses denormalized mantissa scaling without an implicit leading bit.",
    semantics = "6.4.3"
)]
#[wire_transient(
    cplcomant,
    doc = "Four-bit coupling coordinate mantissa combined with cplcoexp and mstrcplco to scale coupled coefficients.",
    semantics = "6.4.3"
)]
#[wire_scope(
    phase,
    doc = "Per-coupling-band phase flag entry, present when phsflginu is set and any channel refreshed coordinates.",
    semantics = "6.4.2"
)]
#[wire_transient(
    phsflg,
    doc = "Phase flag inverting the sign of the right channel (channel 1) coupled coefficients in this band when set.",
    semantics = "6.4.2"
)]
struct Syntax;

const CHANNELS: usize = 5;
const STANDARD_BANDS: usize = 18;

enum Mode {
    Off,
    Standard(Standard),
    Enhanced(Enhanced),
}

#[derive(Default)]
struct Standard {
    phase_signalled: bool,
    inverted: [bool; STANDARD_BANDS],
    scales: [[f32; STANDARD_BANDS]; CHANNELS],
}

enum Scales<'a> {
    Standard(&'a Standard, usize),
    Enhanced(&'a [Amplitude]),
}

impl Mode {
    fn scales(&self, ch: usize, participates: bool) -> Option<Scales<'_>> {
        match self {
            Mode::Off => None,
            Mode::Standard(state) => participates.then_some(Scales::Standard(state, ch)),
            Mode::Enhanced(state) => state.amplitudes(ch).map(Scales::Enhanced),
        }
    }
}

impl Scales<'_> {
    fn gain(&self, band: usize) -> f32 {
        match self {
            Self::Standard(standard, ch) => {
                let gain = standard.scales[*ch][band];
                if *ch == 1 && standard.inverted[band] {
                    -gain
                } else {
                    gain
                }
            }
            Self::Enhanced(values) => values[band].gain(),
        }
    }
}

// Syntax presence follows participation. Reuse additionally requires a
// compatible coordinate format and enough bands from the previous block.
struct Participation<'a> {
    current: &'a [bool; CHANNELS],
    previous: &'a [bool; CHANNELS],
    count: usize,
    previous_count: usize,
}

impl Participation<'_> {
    fn needs_update(&self) -> bool {
        self.count > self.previous_count
    }
}

impl Standard {
    fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        participants: Participation<'_>,
        eac3: bool,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let mut refreshed = false;
        for (ch, &was_coupled) in participants.previous.iter().enumerate() {
            if !participants.current[ch] {
                continue;
            }
            b.scope_indexed(f.coordinates, ch as u32, |b| {
                if (eac3 && !was_coupled)
                    || update(
                        b,
                        block,
                        f.cplcoe,
                        !was_coupled || participants.needs_update(),
                    )?
                {
                    refreshed = true;
                    let master = b.u8_bits(f.mstrcplco, 2)?;
                    for (band, scale) in
                        self.scales[ch][..participants.count].iter_mut().enumerate()
                    {
                        *scale = b.scope_indexed(f.band, band as u32, |b| {
                            let exponent = b.u8_bits(f.cplcoexp, 4)?;
                            let fraction = f32::from(b.u8_bits(f.cplcomant, 4)?);
                            // 6.4.3: the leading bit is implicit except at
                            // exponent 15. Include the 8x decoupling gain.
                            let base = if exponent == 15 {
                                fraction / 2.
                            } else {
                                (16. + fraction) / 4.
                            };
                            Ok::<_, Ac3Error>(base / (1u32 << (exponent + 3 * master)) as f32)
                        })?;
                    }
                }
                Ok::<_, Ac3Error>(())
            })?;
        }
        if !self.phase_signalled {
            self.inverted.fill(false);
        } else if refreshed {
            for (band, flag) in self.inverted[..participants.count].iter_mut().enumerate() {
                *flag = b.scope_indexed(f.phase, band as u32, |b| b.bit(f.phsflg))?;
            }
        }
        Ok(())
    }
}

pub(super) struct Coupling {
    mode: Mode,
    pub newly_active: bool,
    pub start: usize,
    pub end: usize,
    pub spectrum: Spectrum,
    participants: [bool; CHANNELS],
    // Only unallocated bins need a separate six-block vector per participant.
    hybrid_noise: [Vec<[f32; 6]>; CHANNELS],
    band_ends: Vec<u16>,
    merge: [bool; STANDARD_BANDS],
    enhanced_joins: Joins,
}

impl Coupling {
    pub fn new(selection: Option<Span>) -> Self {
        Self {
            mode: Mode::Off,
            newly_active: false,
            start: 0,
            end: 0,
            spectrum: Spectrum::new(selection),
            hybrid_noise: Default::default(),
            participants: [false; CHANNELS],
            band_ends: Vec::with_capacity(STANDARD_BANDS),
            // Table E.1.12, indexed by the absolute subband number.
            merge: [
                false, false, false, false, false, false, false, false, true, false, true, true,
                false, true, true, true, true, true,
            ],
            enhanced_joins: Joins::default(),
        }
    }

    pub fn active(&self) -> bool {
        !matches!(self.mode, Mode::Off)
    }

    pub fn includes(&self, ch: usize) -> bool {
        self.participants.get(ch) == Some(&true)
    }

    pub fn info(&self, frame_end: usize) -> Option<CouplingInfo> {
        let phase_flags = match &self.mode {
            Mode::Off => return None,
            Mode::Standard(s) => s.inverted[..self.band_ends.len()].to_vec(),
            Mode::Enhanced(_) => Vec::new(),
        };
        Some(CouplingInfo {
            band_ends: self.band_ends.clone(),
            phase_flags,
            spectrum: self.spectrum.info(frame_end),
        })
    }

    pub fn channel(&self, ch: usize, frame_end: usize) -> Option<ChannelCoupling> {
        if !self.includes(ch) {
            return None;
        }
        match &self.mode {
            Mode::Off => None,
            Mode::Standard(_) => Some(ChannelCoupling::Standard),
            Mode::Enhanced(e) => {
                let count = self.band_ends.len();
                Some(ChannelCoupling::Enhanced(EnhancedCouplingInfo {
                    amplitudes: e.amplitudes(ch)?[..count].to_vec(),
                    sources: e.sources(ch, count, frame_end),
                }))
            }
        }
    }

    pub fn enhanced(&self) -> bool {
        matches!(self.mode, Mode::Enhanced(_))
    }

    pub fn inherited(&self, ch: usize, frame_end: usize) -> Vec<std::ops::Range<usize>> {
        match &self.mode {
            Mode::Enhanced(e) => e.sources(ch, self.band_ends.len(), frame_end),
            _ => Vec::new(),
        }
    }

    pub fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full_band: usize,
        stereo: bool,
        plan: Option<&BlockPlan>,
        extension_start: Option<super::spx::Start>,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let was_active = self.active();
        let previous = self.participants;
        let previous_count = self.band_ends.len();
        let previous_mode = std::mem::discriminant(&self.mode);
        let change = match plan {
            Some(s) => s.update_coupling.then_some(s.coupled),
            None if update(b, block, f.cplstre, block == 0)? => Some(b.bit(f.cplinu)?),
            None => None,
        };
        match change {
            Some(true) => {
                self.read_strategy(b, block, full_band, stereo, plan.is_some(), extension_start)?
            }
            Some(false) => {
                self.mode = Mode::Off;
                self.participants.fill(false);
            }
            None => {}
        }
        self.newly_active = self.active() && !was_active;
        let participants = Participation {
            current: &self.participants,
            previous: &previous,
            count: self.band_ends.len(),
            previous_count: if std::mem::discriminant(&self.mode) == previous_mode {
                previous_count
            } else {
                0
            },
        };
        match &mut self.mode {
            Mode::Off => Ok(()),
            Mode::Standard(state) => state.read(b, block, participants, plan.is_some()),
            Mode::Enhanced(state) => state.read(b, block, participants),
        }
    }

    fn read_strategy(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full_band: usize,
        stereo: bool,
        eac3: bool,
        extension_start: Option<super::spx::Start>,
    ) -> Result<(), Ac3Error> {
        let before = remaining(b);
        let enhanced = eac3 && b.bit(Syntax::F.ecplinu)?;
        if eac3 && stereo {
            self.participants[..full_band].fill(true);
        } else {
            self.read_participants(b, block, full_band)?;
        }
        if enhanced {
            let strategy = Strategy::read(
                b,
                block,
                before,
                extension_start,
                &mut self.enhanced_joins,
                &mut self.band_ends,
            )?;
            self.start = strategy.start();
            self.end = strategy.end();
            if let Mode::Enhanced(state) = &mut self.mode {
                state.strategy = strategy;
            } else {
                self.mode = Mode::Enhanced(Enhanced::new(strategy));
            }
        } else {
            let phase_signalled =
                self.read_standard_bands(b, block, stereo, eac3, extension_start.map(|s| s.bin))?;
            if let Mode::Standard(state) = &mut self.mode {
                state.phase_signalled = phase_signalled;
            } else {
                self.mode = Mode::Standard(Standard {
                    phase_signalled,
                    ..Default::default()
                });
            }
        }
        Ok(())
    }

    fn read_participants(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full_band: usize,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let mut count = 0;
        for (ch, participates) in self.participants[..full_band].iter_mut().enumerate() {
            *participates = b.scope_indexed(f.participant, ch as u32, |b| {
                b.try_map_bit(f.chincpl, |in_use| {
                    count += i32::from(in_use);
                    // The last explicit flag completes the participation
                    // mask. E-AC-3 signals cplinu in a different record.
                    if ch + 1 == full_band && count < 2 {
                        return Err(invalid(block, f.chincpl, count));
                    }
                    Ok(in_use)
                })
            })?;
        }
        Ok(())
    }

    fn read_standard_bands(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        stereo: bool,
        eac3: bool,
        extension_start: Option<usize>,
    ) -> Result<bool, Ac3Error> {
        let f = Syntax::F;
        let phase_signalled = stereo && b.bit(f.phsflginu)?;
        let begin = b.try_map_bits(f.cplbegf, 4, |v| {
            if extension_start.is_some_and(|end| 37 + 12 * v as usize >= end) {
                return Err(invalid(block, f.cplbegf, v as i32));
            }
            Ok(v as usize)
        })?;
        self.start = 37 + 12 * begin;
        // E.1.2.4 omits cplendf in SPX blocks. Work in bins since
        // the corresponding virtual four-bit code can be negative.
        self.end = match extension_start {
            Some(end) => end,
            None => b.try_map_bits(f.cplendf, 4, |v| {
                let end = 37 + 12 * (v as usize + 3);
                if self.start >= end {
                    return Err(invalid(block, f.cplendf, v as i32));
                }
                Ok(end)
            })?,
        };
        self.band_ends.clear();
        let signalled = !eac3 || b.bit(f.cplbndstrce)?;
        for index in 1..((self.end - self.start) / 12) as u32 {
            let merge = &mut self.merge[begin + index as usize];
            if signalled {
                *merge = b.scope_indexed(f.subband, index, |b| b.bit(f.cplbndstrc))?;
            }
            if !*merge {
                self.band_ends.push(self.start as u16 + 12 * index as u16);
            }
        }
        self.band_ends.push(self.end as u16);
        Ok(phase_signalled)
    }

    pub fn expand(&mut self, block: u8, channels: &mut [Spectrum], noise: &mut Dither) {
        for (ch, spectrum) in channels.iter_mut().enumerate() {
            let Some(scales) = self.mode.scales(ch, self.includes(ch)) else {
                continue;
            };
            let mut start = self.start;
            let mut uncoded = 0;
            for (band, &end) in self.band_ends.iter().enumerate() {
                let scale = scales.gain(band);
                for bin in start..usize::from(end) {
                    // Clause 6.3.4 requires uncorrelated dither *per*
                    // participant, not a single noise sample shared in phase.
                    let value = if self.spectrum.bap[bin] != 0 {
                        self.spectrum.coefficients[bin]
                    } else if self.spectrum.hybrid.is_some() {
                        // A new coupling strategy would preclude AHT. The
                        // participants and bin order therefore stay fixed.
                        let vectors = &mut self.hybrid_noise[ch];
                        if block == 0 {
                            vectors.push(aht::dither(noise, self.spectrum.exponents[bin]));
                        }
                        let value = vectors[uncoded][usize::from(block)];
                        uncoded += 1;
                        if spectrum.dither { value } else { 0. }
                    } else if spectrum.dither {
                        noise.value(self.spectrum.exponents[bin])
                    } else {
                        0.
                    };
                    spectrum.coefficients[bin] = scale * value;
                }
                start = usize::from(end);
            }
        }
    }
}
