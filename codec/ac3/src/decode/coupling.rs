use wire_codec::{BitCursor, WireSchema};

use super::{
    CouplingInfo,
    block::{invalid, update},
    enhanced::unsupported_if_set,
    plan::BlockPlan,
    spectrum::{Dither, Spectrum},
};
use crate::{Ac3Error, Eac3Feature};

#[derive(WireSchema)]
#[wire_transient(cplstre)]
#[wire_transient(cplinu)]
#[wire_transient(ecplinu)]
#[wire_transient(cplbndstrce)]
#[wire_scope(participant)]
#[wire_transient(chincpl)]
#[wire_transient(phsflginu)]
#[wire_transient(cplbegf)]
#[wire_transient(cplendf)]
#[wire_scope(subband)]
#[wire_transient(cplbndstrc)]
#[wire_scope(coordinates)]
#[wire_transient(cplcoe)]
#[wire_transient(mstrcplco)]
#[wire_scope(band)]
#[wire_transient(cplcoexp)]
#[wire_transient(cplcomant)]
#[wire_scope(phase)]
#[wire_transient(phsflg)]
struct Syntax;

// Up to 18 twelve-bin subbands and five full-bandwidth channels (6.4.2).
pub(super) struct Coupling {
    pub active: bool,
    pub newly_active: bool,
    pub start: usize,
    pub end: usize,
    pub spectrum: Spectrum,
    participants: [bool; 5],
    band_ends: Vec<u16>,
    merge: [bool; 18],
    phase_signalled: bool,
    inverted: [bool; 18],
    scales: [[f32; 18]; 5],
}

impl Coupling {
    pub fn new() -> Self {
        Self {
            active: false,
            newly_active: false,
            start: 0,
            end: 0,
            spectrum: Spectrum::new(),
            participants: [false; 5],
            band_ends: Vec::with_capacity(18),
            // Table E.1.12, indexed by the absolute subband number.
            merge: [
                false, false, false, false, false, false, false, false, true, false, true, true,
                false, true, true, true, true, true,
            ],
            phase_signalled: false,
            inverted: [false; 18],
            scales: [[0.; 18]; 5],
        }
    }

    pub fn includes(&self, ch: usize) -> bool {
        self.active && self.participants.get(ch) == Some(&true)
    }

    pub fn info(&self) -> Option<CouplingInfo> {
        self.active.then(|| CouplingInfo {
            band_ends: self.band_ends.clone(),
            phase_flags: self.inverted[..self.band_ends.len()].to_vec(),
            spectrum: self.spectrum.info(),
        })
    }

    pub fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full_band: usize,
        stereo: bool,
        plan: Option<&BlockPlan>,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let was_active = self.active;
        let previous = self.participants;
        let old_count = self.band_ends.len();
        let changed = match plan {
            Some(s) => s.update_coupling,
            None => update(b, block, f.cplstre, block == 0)?,
        };
        if changed {
            self.active = match plan {
                Some(s) => s.coupled,
                None => b.bit(f.cplinu)?,
            };
            if self.active {
                if plan.is_some() {
                    unsupported_if_set(b, f.ecplinu, Eac3Feature::EnhancedCoupling)?;
                }
                self.read_bands(b, block, full_band, stereo, plan.is_some())?;
            }
        }
        self.newly_active = self.active && !was_active;
        if !self.active {
            self.participants.fill(false);
            return Ok(());
        }

        let mut refreshed = false;
        for (ch, &was_coupled) in previous[..full_band].iter().enumerate() {
            if !self.participants[ch] {
                continue;
            }
            b.scope_indexed(f.coordinates, ch as u32, |b| {
                if (plan.is_some() && !was_coupled)
                    || update(
                        b,
                        block,
                        f.cplcoe,
                        !was_coupled || old_count < self.band_ends.len(),
                    )?
                {
                    refreshed = true;
                    let master = b.u8_bits(f.mstrcplco, 2)?;
                    for (band, scale) in self.scales[ch][..self.band_ends.len()]
                        .iter_mut()
                        .enumerate()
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
            for (band, flag) in self.inverted[..self.band_ends.len()].iter_mut().enumerate() {
                *flag = b.scope_indexed(f.phase, band as u32, |b| b.bit(f.phsflg))?;
            }
        }
        Ok(())
    }

    fn read_bands(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full_band: usize,
        stereo: bool,
        enhanced: bool,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        for (ch, participates) in self.participants[..full_band].iter_mut().enumerate() {
            *participates = (enhanced && stereo)
                || b.scope_indexed(f.participant, ch as u32, |b| b.bit(f.chincpl))?;
        }
        let count = self.participants.iter().filter(|&&v| v).count();
        if count < 2 {
            return Err(b.field_error(f.cplinu, invalid(block, f.cplinu, count as i32)));
        }
        self.phase_signalled = stereo && b.bit(f.phsflginu)?;
        let begin = b.u8_bits(f.cplbegf, 4)?;
        let end = b.try_map_bits(f.cplendf, 4, |v| {
            if begin > v as u8 + 2 {
                Err(invalid(block, f.cplendf, v as i32))
            } else {
                Ok(v as u8)
            }
        })?;
        self.start = 37 + 12 * usize::from(begin);
        self.end = 37 + 12 * usize::from(end + 3);
        self.band_ends.clear();
        let signalled = !enhanced || b.bit(f.cplbndstrce)?;
        for index in 1..u32::from(end + 3 - begin) {
            let merge = &mut self.merge[usize::from(begin) + index as usize];
            if signalled {
                *merge = b.scope_indexed(f.subband, index, |b| b.bit(f.cplbndstrc))?;
            }
            if !*merge {
                self.band_ends.push(self.start as u16 + 12 * index as u16);
            }
        }
        self.band_ends.push(self.end as u16);
        Ok(())
    }

    pub fn expand(&self, channels: &mut [Spectrum], noise: &mut Dither) {
        for (ch, spectrum) in channels.iter_mut().enumerate() {
            if !self.participants[ch] {
                continue;
            }
            let mut start = self.start;
            for (band, &end) in self.band_ends.iter().enumerate() {
                let mut scale = self.scales[ch][band];
                if ch == 1 && self.inverted[band] {
                    scale = -scale;
                }
                for bin in start..usize::from(end) {
                    // Clause 6.3.4 requires uncorrelated dither *per*
                    // participant, not a single noise sample shared in phase.
                    let value = if self.spectrum.bap[bin] == 0 && spectrum.dither {
                        noise.value(self.spectrum.exponents[bin])
                    } else {
                        self.spectrum.coefficients[bin]
                    };
                    spectrum.coefficients[bin] = scale * value;
                }
                start = usize::from(end);
            }
        }
    }
}
