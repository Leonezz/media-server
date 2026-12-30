//! H.266 §§C.2.3, C.3.3 and D.4.2. A clock for a continuous sequence of
//! whole AUs, measured from the first removal. No transport or wall clock.
use super::VvcHrdSublayer;
use crate::{VvcAccessUnit, VvcAssemblyPosition, VvcCodecError, VvcCodecResult};
use codec_h26x::{VvcBufferingPeriod, VvcSeiTiming};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Period {
    width: u8,
    highest: u8,
    concatenation: bool,
    alternative: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Delays {
    removal_minus1: u32,
    output: u32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Binding<T> {
    #[default]
    Absent,
    Unresolved,
    Bound(T),
}

// Retain only the chosen OLS's complete-picture evidence, never a subpicture
// layout or an unparsed payload. A present PT without a BP is not an absent PT.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(in crate::access) struct Signal {
    bp: Binding<Period>,
    pt: Binding<Delays>,
}

impl Signal {
    pub(in crate::access) fn note(
        &mut self,
        timing: VvcSeiTiming,
        bp: Option<&VvcBufferingPeriod>,
    ) {
        if timing.has_buffering_period() {
            self.bp = bp.map_or(Binding::Unresolved, |bp| {
                Binding::Bound(Period {
                    width: bp.bp_cpb_removal_delay_length_minus1 + 1,
                    highest: bp.bp_max_sublayers_minus1,
                    concatenation: bp.bp_concatenation_flag,
                    alternative: bp.bp_use_alt_cpb_params_flag == Some(true),
                })
            });
        }
        if timing.has_picture_timing() && matches!(self.pt, Binding::Absent) {
            self.pt = Binding::Unresolved;
        }
    }

    pub(in crate::access) fn bind(&mut self, removal_minus1: u32, output: u32) {
        self.pt = Binding::Bound(Delays {
            removal_minus1,
            output,
        });
    }
}

/// Nominal removal and display times in units of one HRD ClockTick.
/// The first nominal removal is the local origin. The BP's initial filling
/// delay concerns delivery before that origin, not the composition offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcHrdTime {
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub removal: u64,
    pub output: u64,
}

#[derive(Clone, Copy)]
struct Counter {
    msb: u64,
    minus1: u32,
    reset: bool,
}

impl Counter {
    // (1632) compares the new delay with the previous *minus-one*
    // syntax value. Only the preceding non-discardable AU is the predictor.
    fn next(self, minus1: u32, width: u8, reset: bool) -> VvcCodecResult<(Self, u64)> {
        let low = u64::from(minus1) + 1;
        let msb = if self.reset {
            0
        } else if low < u64::from(self.minus1) {
            self.msb + (1u64 << width)
        } else {
            self.msb
        };
        let value = msb + low;
        if value > 1u64 << 32 {
            return Err(VvcCodecError::picture("CPB removal delay exceeds 2^32"));
        }
        Ok((Self { msb, minus1, reset }, value))
    }
}

#[derive(Clone)]
struct Active {
    previous: VvcAssemblyPosition,
    time: VvcHrdTime,
    period: Period,
    base: u64,
    predictor: Counter,
}

/// Derives the AU-level timestamps of an independent layer in assembly order.
/// Use a fresh clock at an independent start. An unbound message or a schedule
/// requiring external arrival information returns an error without advancing.
/// This does not simulate buffer occupancy or validate transport arrival times.
#[derive(Clone, Default)]
pub struct VvcHrdClock(Option<Active>);

impl VvcHrdClock {
    /// Returns `None` when the input has no applicable BP or PT. The caller
    /// may then supply its own clock. Do not skip AUs between calls.
    pub fn observe<T>(&mut self, unit: &VvcAccessUnit<T>) -> VvcCodecResult<Option<VvcHrdTime>> {
        let (signal, reference) = unit.hrd_signal();
        let active = self.0.as_ref();
        let period = match signal.bp {
            Binding::Absent => active.map(|a| a.period),
            Binding::Bound(bp) => Some(bp),
            Binding::Unresolved => {
                return Err(VvcCodecError::unsupported(
                    "unresolved VVC buffering period",
                ));
            }
        };
        let pt = match signal.pt {
            Binding::Absent if period.is_none() => return Ok(None),
            Binding::Absent => {
                return Err(VvcCodecError::picture(
                    "missing PT in an active buffering period",
                ));
            }
            Binding::Unresolved => {
                return Err(VvcCodecError::unsupported("PT without an applicable BP"));
            }
            Binding::Bound(pt) => pt,
        };
        let period =
            period.ok_or_else(|| VvcCodecError::unsupported("VVC clock requires initial BP"))?;
        let start = matches!(signal.bp, Binding::Bound(_));
        let htid = unit.operating_point().highest_tid();
        let sps = unit.config().sequence();
        let hrd = sps
            .timing_hrd
            .as_ref()
            .ok_or_else(|| VvcCodecError::unsupported("no SPS clock for VVC picture timing"))?;
        let row =
            VvcHrdSublayer::for_tid(&hrd.sublayers, sps.prefix.sps_max_sublayers_minus1, htid)
                .ok_or_else(|| VvcCodecError::picture("missing VVC HRD sublayer"))?;
        // (1605), (1608), (1610), (1634). At the highest BP sublayer
        // AuDpbOutputDelta is zero. AU-level operation is also possible
        // when DU information is present. Never substitute DU sub-ticks.
        if !unit.config().is_independent_layer()
            || period.highest != htid
            || period.alternative
            || (active.is_some() && start && period.concatenation)
            || row.low_delay_hrd_flag == Some(true)
        {
            return Err(VvcCodecError::unsupported(
                "unsupported VVC AU timing operation",
            ));
        }
        let num_units_in_tick = hrd.general.num_units_in_tick;
        let time_scale = hrd.general.time_scale;
        let (removal, base, predictor) = if let Some(active) = active {
            // (1632) predicts each sublayer independently. A new BP can
            // change the selected Htid without breaking assembly order.
            if !unit.follows(&active.previous)
                || period.highest != active.period.highest
                || time_scale != active.time.time_scale
                || num_units_in_tick != active.time.num_units_in_tick
            {
                return Err(VvcCodecError::unsupported("discontinuous VVC HRD clock"));
            }
            let (counter, delay) = active
                .predictor
                .next(pt.removal_minus1, period.width, start)?;
            let removal = active.base.checked_add(delay).ok_or_else(clock_overflow)?;
            if removal <= active.time.removal {
                return Err(VvcCodecError::picture(
                    "VVC nominal removal time does not advance",
                ));
            }
            (
                removal,
                if start { removal } else { active.base },
                if reference { counter } else { active.predictor },
            )
        } else {
            if !reference {
                return Err(VvcCodecError::unsupported(
                    "VVC HRD requires a non-discardable start",
                ));
            }
            (
                0,
                0,
                Counter {
                    msb: 0,
                    minus1: pt.removal_minus1,
                    reset: true,
                },
            )
        };
        let time = VvcHrdTime {
            num_units_in_tick,
            time_scale,
            removal,
            output: removal
                .checked_add(u64::from(pt.output))
                .ok_or_else(clock_overflow)?,
        };
        self.0 = Some(Active {
            previous: unit.position(),
            time,
            period,
            base,
            predictor,
        });
        Ok(Some(time))
    }
}

fn clock_overflow() -> VvcCodecError {
    VvcCodecError::unsupported("VVC HRD timeline exceeds u64 ticks")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcAccessUnitAssembler, VvcAnnexB};
    use wire_codec::WireDecode;

    #[test]
    fn previous_minus_one_comparison_reset_and_inclusive_32_bit_bound() {
        let prev = Counter {
            msb: 64,
            minus1: 7,
            reset: false,
        };
        // (1632) uses a strict comparison against 7, not 8.
        assert_eq!(prev.next(6, 6, false).unwrap().1, 71);
        let (bp, ticks) = prev.next(5, 6, true).unwrap();
        assert_eq!(ticks, 134);
        assert_eq!(bp.next(0, 6, false).unwrap().1, 1);
        let init = Counter {
            msb: 0,
            minus1: 0,
            reset: true,
        };
        let (max, ticks) = init.next(u32::MAX, 32, false).unwrap();
        assert_eq!(ticks, 1_u64 << 32);
        assert!(max.next(0, 32, false).is_err());
    }

    fn sample(skip: Option<usize>) -> Vec<VvcAccessUnit<()>> {
        let data = include_bytes!("../../../tests/vtm-hrd-6.vvc");
        let units = assemble(data, skip);
        assert_eq!(units.len(), 6);
        units
    }

    fn assemble(data: &[u8], skip: Option<usize>) -> Vec<VvcAccessUnit<()>> {
        let annex = VvcAnnexB::decode_exact(data).unwrap();
        let mut parser = VvcAccessUnitAssembler::default();
        let mut units = Vec::new();
        for item in annex.units() {
            if Some(item.nal_range.start) != skip {
                units.extend(parser.push(item.nal.clone(), ()).unwrap());
            }
        }
        units.extend(parser.finish().unwrap());
        units
    }

    #[test]
    fn new_buffering_period_cannot_reuse_a_different_sublayer_counter() {
        let mut data = include_bytes!("../../../tests/vtm-hrd-6.vvc").to_vec();
        // A legal six-tick interval across the second IDR.
        assert_eq!(&data[255..258], &[1, 7, 2]);
        data[257] |= 5 << 2;
        let units = assemble(&data.repeat(2), None);
        let mut clock = VvcHrdClock::default();
        for unit in &units[..6] {
            clock.observe(unit).unwrap().unwrap();
        }
        // Model an earlier selection at another Htid. A fresh BP can
        // supply this AU's syntax, but cannot recover the old predictor i.
        let previous = clock.0.as_ref().unwrap().period.highest;
        clock.0.as_mut().unwrap().period.highest = if previous == 0 { 1 } else { 0 };
        assert!(clock.observe(&units[6]).is_err());
        clock.0.as_mut().unwrap().period.highest = previous;
        assert_eq!(clock.observe(&units[6]).unwrap().unwrap().removal, 6);
    }

    #[test]
    fn assembly_order_and_active_period_are_required_without_consuming_a_failed_au() {
        let pictures = sample(None);
        let mut clock = VvcHrdClock::default();
        assert!(clock.observe(&pictures[1]).is_err());
        for (i, output) in [4, 8, 6, 5, 7, 9].into_iter().enumerate() {
            if i == 1 {
                assert!(clock.observe(&pictures[2]).is_err());
                assert!(clock.observe(&sample(None)[1]).is_err());
            }
            assert_eq!(
                clock.observe(&pictures[i]).unwrap(),
                Some(VvcHrdTime {
                    num_units_in_tick: 900_000,
                    time_scale: 27_000_000,
                    removal: i as u64,
                    output,
                })
            );
        }
        // Remove the final complete prefix PT, leaving all VCL NALs intact.
        let last_missing = sample(Some(1159));
        let mut clock = VvcHrdClock::default();
        for unit in &last_missing[..5] {
            assert!(clock.observe(unit).unwrap().is_some());
        }
        assert!(clock.observe(&last_missing[5]).is_err());
    }
}
