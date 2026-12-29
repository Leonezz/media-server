//! ISO/IEC 23003-3:2020 Table 61 and 7.11.2.4. A single codeword
//! selects the transient slots. Phase codes follow in ascending slot order.
use super::{AACCodecError, AACCodecResult};
use wire_codec::{BitCursor, InspectLabel, SyntaxValue, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="aac.usac.tsd_phase",spec=media_standards::ISO_23003_3_2020,clause="Table 111")]
#[repr(u8)]
pub enum TsdPhase {
    #[inspect(label = "0")]
    Zero = 0,
    #[inspect(label = "π/4")]
    QuarterPi = 1,
    #[inspect(label = "π/2")]
    HalfPi = 2,
    #[inspect(label = "3π/4")]
    ThreeQuarterPi = 3,
    #[inspect(label = "π")]
    Pi = 4,
    #[inspect(label = "5π/4")]
    FiveQuarterPi = 5,
    #[inspect(label = "3π/2")]
    ThreeHalfPi = 6,
    #[inspect(label = "7π/4")]
    SevenQuarterPi = 7,
}

impl From<TsdPhase> for u8 {
    fn from(phase: TsdPhase) -> Self {
        phase as u8
    }
}

impl TryFrom<u8> for TsdPhase {
    type Error = AACCodecError;
    fn try_from(value: u8) -> AACCodecResult<Self> {
        match value {
            0 => Ok(Self::Zero),
            1 => Ok(Self::QuarterPi),
            2 => Ok(Self::HalfPi),
            3 => Ok(Self::ThreeQuarterPi),
            4 => Ok(Self::Pi),
            5 => Ok(Self::FiveQuarterPi),
            6 => Ok(Self::ThreeHalfPi),
            7 => Ok(Self::SevenQuarterPi),
            _ => Err(AACCodecError::InvalidSyntax("invalid TSD phase")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020,syntax="Table 61",semantics="6.2.13.2")]
#[wire_computed(time_slot, doc = "Transient slot selected by the position codeword.")]
pub struct TsdTransient {
    /// Zero-based index in this spatial frame.
    #[wire(skip)]
    pub slot: u8,
    /// Transient steering phase in units of π/4.
    #[wire(values=TsdPhase)]
    pub bs_tsd_tr_phase_data: TsdPhase,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020,syntax="Table 61",semantics="7.11.2.4",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 110",role=syntax),reference(spec=media_standards::ISO_23003_7_2022,clause="4.3.10.2.6",role=constraint))]
#[wire_transient(bs_tsd_num_tr_slots, doc = "Number of transient slots minus one.")]
pub struct TsdData {
    /// Preserve the transmitted rank even if several words map to the same slots.
    pub bs_tsd_coded_pos: u64,
    /// Selected slots and their transmitted phases in time order.
    pub transients: Vec<TsdTransient>,
}

impl TsdData {
    pub(super) fn read(b: &mut impl BitCursor, slots: u8) -> AACCodecResult<Self> {
        let f = &Self::F;
        // Table 110. FrameLength supplies 32 or 64 slots, at most half transient.
        let count = b.u8_bits(f.bs_tsd_num_tr_slots, slots.ilog2() - 1)? + 1;
        let combinations = arrangements(slots, count);
        let width = (combinations - 1).ilog2() + 1;
        let bs_tsd_coded_pos = b.bits(f.bs_tsd_coded_pos, width)?;
        let positions = transient_positions(slots, count, combinations, bs_tsd_coded_pos);
        let mut transients = Vec::with_capacity(count.into());
        for slot in 0..slots {
            if positions & (1u64 << slot) == 0 {
                continue;
            }
            transients.push(b.scope_indexed(f.transients, transients.len() as u32, |b| {
                let f = &TsdTransient::F;
                b.computed(f.time_slot, || (SyntaxValue::UInt(slot.into()), None));
                let bs_tsd_tr_phase_data =
                    b.try_map_bits(f.bs_tsd_tr_phase_data, 3, |v| TsdPhase::try_from(v as u8))?;
                Ok::<_, AACCodecError>(TsdTransient {
                    slot,
                    bs_tsd_tr_phase_data,
                })
            })?);
        }
        Ok(Self {
            bs_tsd_coded_pos,
            transients,
        })
    }
}

// C(64,32) occupies 61 bits. Its intermediate products need wider arithmetic.
fn arrangements(n: u8, p: u8) -> u128 {
    (1..=p).fold(1, |c, i| c * u128::from(n - p + i) / u128::from(i))
}

/// TsdTrPos_dec scans backwards. Of C(n,p) patterns, C(n-1,p) omit
/// the last slot. Carry either partition size into the next iteration.
/// The specified comparisons also define ranks above the last distinct
/// pattern. There is no extra range constraint in 23003-7 §4.3.10.2.6.
fn transient_positions(slots: u8, mut p: u8, mut combinations: u128, rank: u64) -> u64 {
    let mut selected = 0u64;
    let mut rank = u128::from(rank);
    for n in (1..=slots).rev() {
        let without = combinations * u128::from(n - p) / u128::from(n);
        if rank < without {
            combinations = without;
        } else {
            selected |= 1u64 << (n - 1);
            rank -= without;
            combinations -= without;
            p -= 1;
            if p == 0 {
                break;
            }
        }
    }
    selected
}
