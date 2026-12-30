//! Integer psychoacoustic allocation (ETSI TS 102 366, clause 6.2).
//! These values also determine framing: a one-bit difference would change
//! the location of every subsequent audio block.

use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{
    block::{invalid, update},
    coupling::Coupling,
    plan::{AllocationPlan, Snr},
    spectrum::Spectrum,
};
use crate::{Ac3Error, config::DecoderConfig};

// Tables 6.6 through 6.11 supply fixed-point decoder parameters. The last
// floor entry is a signed 16-bit value (0xf800).
macro_rules! parameter_table {
    ($kind:ident, $id:literal, $clause:literal, $array:ident, $summary:literal, [$($value:expr),+]) => {
        crate::config::indexed_codes! {
            $kind, $id, $clause, $array: [i16; [$($value),+].len()],
            [$(($value, stringify!($value), $summary)),+]
        }
    };
}

parameter_table!(
    SlowDecay,
    "ac3.sdcycod",
    "Table 6.6",
    SLOW_DECAY,
    "Slow decay per masking band.",
    [15, 17, 19, 21]
);
parameter_table!(
    FastDecay,
    "ac3.fdcycod",
    "Table 6.7",
    FAST_DECAY,
    "Fast decay per masking band.",
    [63, 83, 103, 123]
);
parameter_table!(
    SlowGain,
    "ac3.sgaincod",
    "Table 6.8",
    SLOW_GAIN,
    "Slow excitation gain.",
    [0x540, 0x4d8, 0x478, 0x410]
);
parameter_table!(
    DbPerBit,
    "ac3.dbpbcod",
    "Table 6.9",
    DB_PER_BIT,
    "Masking curve knee.",
    [0, 0x700, 0x900, 0xb00]
);
parameter_table!(
    Floor,
    "ac3.floorcod",
    "Table 6.10",
    FLOOR,
    "Signed masking floor.",
    [0x2f0, 0x2b0, 0x270, 0x230, 0x1f0, 0x170, 0xf0, -0x800]
);
parameter_table!(
    FastGain,
    "ac3.fgaincod",
    "Table 6.11",
    FAST_GAIN,
    "Fast excitation gain.",
    [0x080, 0x100, 0x180, 0x200, 0x280, 0x300, 0x380, 0x400]
);

wire_codec::value_table! {
    DeltaMode, "ac3.deltbae", media_standards::ETSI_TS_102_366_V141, "Table 4.11",
    [
        (Exact(0), Assigned, "Reuse", "Keep the previous delta allocation."),
        (Exact(1), Assigned, "New", "Read a new list of delta segments."),
        (Exact(2), Assigned, "None", "Clear the delta allocation."),
        (Exact(3), Reserved, "Reserved", "No delta allocation mode is assigned."),
    ]
}

crate::config::indexed_codes! {
    AllocationDelta, "ac3.deltba", "Table 4.12", DELTA_STEPS: [i16; 8],
    [
        (-4, "-24 dB", "Lower the masking curve by four steps."),
        (-3, "-18 dB", "Lower the masking curve by three steps."),
        (-2, "-12 dB", "Lower the masking curve by two steps."),
        (-1, "-6 dB", "Lower the masking curve by one step."),
        (1, "+6 dB", "Raise the masking curve by one step."),
        (2, "+12 dB", "Raise the masking curve by two steps."),
        (3, "+18 dB", "Raise the masking curve by three steps."),
        (4, "+24 dB", "Raise the masking curve by four steps."),
    ]
}

/// AC-3 audio block parametric bit allocation parameters, SNR offsets, coupling leak values, and delta bit allocation segments.
#[derive(WireSchema)]
#[wire(
    id = "bit_allocation",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.3",
    semantics = "4.4.3",
    reference(spec = media_standards::ETSI_TS_102_366_V141, clause = "6.2", role = semantics)
)]
#[wire_transient(
    baie,
    domain = Flag,
    doc = "Bit allocation information exists flag; required in block 0.",
    constraint = "4.4.3",
    note = "Must be 1 in audblk[0]."
)]
#[wire_transient(
    sdcycod,
    values = SlowDecay,
    doc = "Selects the slow decay of the masking function.",
    table = "Table 6.6"
)]
#[wire_transient(
    fdcycod,
    values = FastDecay,
    doc = "Selects the fast decay of the masking function.",
    table = "Table 6.7"
)]
#[wire_transient(
    sgaincod,
    values = SlowGain,
    doc = "Selects the gain used for slow excitation.",
    table = "Table 6.8"
)]
#[wire_transient(
    dbpbcod,
    values = DbPerBit,
    doc = "Selects the knee of the masking curve.",
    table = "Table 6.9"
)]
#[wire_transient(
    floorcod,
    values = Floor,
    doc = "Selects the signed floor used in masking and bit allocation.",
    table = "Table 6.10"
)]
#[wire_transient(
    snroffste,
    domain = Flag,
    doc = "SNR offset exists flag; required in block 0.",
    constraint = "4.4.3",
    note = "Must be 1 in audblk[0]."
)]
#[wire_transient(
    blkfsnroffst,
    domain = Numeric,
    direct_only,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.23",
    doc = "Fine component of the signal-to-noise ratio offset shared by the channels in this block."
)]
#[wire_transient(
    fgaincode,
    domain = Flag,
    direct_only,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.24",
    doc = "Signals the presence of fast gain codes for this audio block."
)]
#[wire_scope(
    fast_gain,
    syntax = "Annex E.1.2.4",
    semantics = "4.4.3.41",
    doc = "Fast gain selection for one full-bandwidth channel in the block."
)]
#[wire_transient(
    convsnroffste,
    domain = Flag,
    direct_only,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.25",
    doc = "Signals the presence of an SNR offset for conversion to AC-3."
)]
#[wire_transient(
    convsnroffst,
    domain = Numeric,
    direct_only,
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3.26",
    doc = "Signal-to-noise ratio offset supplied for the AC-3 converter."
)]
#[wire_transient(
    csnroffst,
    domain = Numeric,
    doc = "Six-bit coarse SNR offset shared across all channels; combined offset is (csnroffst - 15) * 64 + fine * 4 in 3/64 dB units, and all-zero coarse and fine forces zero BAPs.",
    semantics = "6.2"
)]
#[wire_transient(
    cplfsnroffst,
    domain = Numeric,
    doc = "Four-bit coupling channel fine SNR offset in 3/16 dB steps.",
    semantics = "6.2"
)]
#[wire_transient(
    cplfgaincod,
    values = FastGain,
    doc = "Three-bit coupling channel fast gain code setting gain = 128 * (1 + code).",
    semantics = "6.2"
)]
#[wire_scope(
    snr,
    doc = "Per-full-bandwidth-channel fine SNR offset and fast gain pair."
)]
#[wire_transient(
    fsnroffst,
    domain = Numeric,
    doc = "Four-bit full-bandwidth channel fine SNR offset in 3/16 dB steps.",
    semantics = "6.2"
)]
#[wire_transient(
    fgaincod,
    values = FastGain,
    doc = "Three-bit full-bandwidth channel fast gain code setting gain = 128 * (1 + code).",
    semantics = "6.2"
)]
#[wire_transient(
    lfefsnroffst,
    domain = Numeric,
    doc = "Four-bit LFE channel fine SNR offset in 3/16 dB steps.",
    semantics = "6.2"
)]
#[wire_transient(
    lfefgaincod,
    values = FastGain,
    doc = "Three-bit LFE channel fast gain code setting gain = 128 * (1 + code).",
    semantics = "6.2"
)]
#[wire_transient(
    cplleake,
    domain = Flag,
    doc = "Coupling leak initialization exists flag; required when coupling newly activates.",
    constraint = "4.4.3",
    note = "Must be 1 in the first block where coupling becomes active."
)]
#[wire_transient(
    cplfleak,
    domain = Numeric,
    doc = "Three-bit coupling fast leak initialization setting fast_leak = 768 + 256 * cplfleak.",
    semantics = "6.2"
)]
#[wire_transient(
    cplsleak,
    domain = Numeric,
    doc = "Three-bit coupling slow leak initialization setting slow_leak = 768 + 256 * cplsleak.",
    semantics = "6.2"
)]
#[wire_transient(deltbaie, domain = Flag, doc = "Delta bit allocation information exists flag.")]
#[wire_transient(
    cpldeltbae,
    values = DeltaMode,
    doc = "Two-bit coupling delta bit allocation mode (0 = reuse, 1 = new segments follow, 2 = clear, 3 = reserved).",
    constraint = "4.4.3",
    note = "Value 3 is reserved; 0 (reuse) is invalid when coupling newly activates."
)]
#[wire_scope(
    delta_mode,
    doc = "Per-full-bandwidth-channel delta bit allocation mode entry."
)]
#[wire_transient(
    deltbae,
    values = DeltaMode,
    doc = "Two-bit channel delta bit allocation mode (0 = reuse, 1 = new segments follow, 2 = clear, 3 = reserved).",
    constraint = "4.4.3",
    note = "Value 3 is reserved; 0 (reuse) is invalid in block 0."
)]
#[wire_scope(
    coupling_delta,
    doc = "Coupling channel delta bit allocation segment list, present when cpldeltbae == 1."
)]
#[wire_scope(
    delta,
    doc = "Per-full-bandwidth-channel delta bit allocation segment list, present when deltbae == 1."
)]
#[wire_scope(
    segment,
    doc = "Single delta bit allocation band run (offset, length, and adjustment code)."
)]
#[wire_transient(
    cpldeltnseg,
    domain = Numeric,
    doc = "Three-bit coupling delta segment count minus one (1..=8 segments follow)."
)]
#[wire_transient(
    cpldeltoffst,
    domain = Numeric,
    doc = "Five-bit coupling delta band offset relative to the current band cursor starting at coupling's first allocation band.",
    semantics = "4.4.3.51",
    constraint = "4.4.3.51",
    note = "Cumulative band offset must not exceed 50 - band_for_bin(cpl.start)."
)]
#[wire_transient(
    cpldeltlen,
    domain = Numeric,
    doc = "Four-bit number of consecutive allocation bands receiving this coupling delta adjustment.",
    constraint = "4.4.3.51",
    note = "Segment end must not exceed 50 - band_for_bin(cpl.start)."
)]
#[wire_transient(
    cpldeltba,
    values = AllocationDelta,
    doc = "Three-bit coupling delta bit allocation adjustment code (0..=3 map to -4..-1, 4..=7 map to +1..+4; 128 internal units or 6 dB per step).",
    semantics = "6.2"
)]
#[wire_transient(
    deltnseg,
    domain = Numeric,
    doc = "Three-bit channel delta segment count minus one (1..=8 segments follow)."
)]
#[wire_transient(
    deltoffst,
    domain = Numeric,
    doc = "Five-bit channel delta band offset relative to the current band cursor.",
    semantics = "6.2",
    constraint = "6.2",
    note = "Cumulative band offset must not exceed 50 allocation bands."
)]
#[wire_transient(
    deltlen,
    domain = Numeric,
    doc = "Four-bit number of consecutive allocation bands receiving this channel delta adjustment.",
    constraint = "6.2",
    note = "Segment end must not exceed 50 allocation bands."
)]
#[wire_transient(
    deltba,
    values = AllocationDelta,
    doc = "Three-bit channel delta bit allocation adjustment code (0..=3 map to -4..-1, 4..=7 map to +1..+4; 128 internal units or 6 dB per step).",
    semantics = "6.2"
)]
struct Syntax;

#[derive(Default)]
pub(super) struct Allocation {
    slow_decay: i16,
    fast_decay: i16,
    slow_gain: i16,
    knee: i16,
    floor: i16,
    coarse: u8,
    fast_leak: i16,
    slow_leak: i16,
}

impl Allocation {
    pub fn read(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        config: DecoderConfig,
        channels: &mut [Spectrum],
        cpl: &mut Coupling,
        plan: Option<&AllocationPlan>,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let full_band = channels.len() - usize::from(config.lfeon);
        if plan.is_some_and(|p| !p.parameters) {
            self.set_parameters([2, 1, 1, 2, 7]);
        } else if update(b, block, f.baie, block == 0)? {
            self.set_parameters([
                b.u8_bits(f.sdcycod, 2)?,
                b.u8_bits(f.fdcycod, 2)?,
                b.u8_bits(f.sgaincod, 2)?,
                b.u8_bits(f.dbpbcod, 2)?,
                b.u8_bits(f.floorcod, 3)?,
            ]);
        }
        if let Some(plan) = plan {
            self.read_enhanced(b, block, full_band, channels, cpl, plan)?;
        } else if update(b, block, f.snroffste, block == 0)? {
            self.coarse = b.u8_bits(f.csnroffst, 6)?;
            if cpl.active {
                cpl.spectrum.fine = b.u8_bits(f.cplfsnroffst, 4)?;
                cpl.spectrum.fast_gain_code = b.u8_bits(f.cplfgaincod, 3)?;
            }
            for (idx, spectrum) in channels[..full_band].iter_mut().enumerate() {
                b.scope_indexed(f.snr, idx as u32, |b| {
                    spectrum.fine = b.u8_bits(f.fsnroffst, 4)?;
                    spectrum.fast_gain_code = b.u8_bits(f.fgaincod, 3)?;
                    Ok::<_, Ac3Error>(())
                })?;
            }
            if let Some(lfe) = channels.get_mut(full_band) {
                lfe.fine = b.u8_bits(f.lfefsnroffst, 4)?;
                lfe.fast_gain_code = b.u8_bits(f.lfefgaincod, 3)?;
            }
        }
        if cpl.active
            && ((plan.is_some() && cpl.newly_active)
                || update(b, block, f.cplleake, cpl.newly_active)?)
        {
            self.fast_leak = 768 + 256 * i16::from(b.u8_bits(f.cplfleak, 3)?);
            self.slow_leak = 768 + 256 * i16::from(b.u8_bits(f.cplsleak, 3)?);
        }
        if cpl.newly_active {
            cpl.spectrum.delta.fill(0);
        }
        if plan.is_none_or(|p| p.delta) && b.bit(f.deltbaie)? {
            read_deltas(b, block, &mut channels[..full_band], cpl)?;
        }

        let silent = self.coarse == 0
            && channels.iter().all(|ch| ch.fine == 0)
            && (!cpl.active || cpl.spectrum.fine == 0);
        let hearing = &HEARING[usize::from(config.fscod)];
        for spectrum in channels
            .iter_mut()
            .chain(cpl.active.then_some(&mut cpl.spectrum))
        {
            spectrum.snr_offset = (i16::from(self.coarse) - 15) * 64 + i16::from(spectrum.fine) * 4;
            if silent {
                spectrum.bap.fill(0);
            } else {
                self.allocate(spectrum, hearing);
            }
        }
        Ok(())
    }

    fn set_parameters(&mut self, codes: [u8; 5]) {
        // Tables 6.6–6.10. The last floor code is signed.
        self.slow_decay = SLOW_DECAY[usize::from(codes[0])];
        self.fast_decay = FAST_DECAY[usize::from(codes[1])];
        self.slow_gain = SLOW_GAIN[usize::from(codes[2])];
        self.knee = DB_PER_BIT[usize::from(codes[3])];
        self.floor = FLOOR[usize::from(codes[4])];
    }

    fn read_enhanced(
        &mut self,
        b: &mut impl BitCursor,
        block: u8,
        full_band: usize,
        channels: &mut [Spectrum],
        cpl: &mut Coupling,
        plan: &AllocationPlan,
    ) -> Result<(), Ac3Error> {
        let f = Syntax::F;
        let mut common = None;
        match plan.snr {
            Snr::Frame { coarse, fine } => {
                self.coarse = coarse;
                common = Some(fine);
            }
            snr if block == 0 || b.bit(f.snroffste)? => {
                self.coarse = b.u8_bits(f.csnroffst, 6)?;
                if matches!(snr, Snr::Block) {
                    common = Some(b.u8_bits(f.blkfsnroffst, 4)?);
                } else {
                    if cpl.active {
                        cpl.spectrum.fine = b.u8_bits(f.cplfsnroffst, 4)?;
                    }
                    for (i, s) in channels[..full_band].iter_mut().enumerate() {
                        s.fine = b.scope_indexed(f.snr, i as u32, |b| b.u8_bits(f.fsnroffst, 4))?;
                    }
                    if let Some(lfe) = channels.get_mut(full_band) {
                        lfe.fine = b.u8_bits(f.lfefsnroffst, 4)?;
                    }
                }
            }
            _ => {}
        }
        if let Some(fine) = common {
            cpl.spectrum.fine = fine;
            for s in &mut *channels {
                s.fine = fine;
            }
        }
        if plan.fast_gain && b.bit(f.fgaincode)? {
            if cpl.active {
                cpl.spectrum.fast_gain_code = b.u8_bits(f.cplfgaincod, 3)?;
            }
            for (i, s) in channels[..full_band].iter_mut().enumerate() {
                s.fast_gain_code =
                    b.scope_indexed(f.fast_gain, i as u32, |b| b.u8_bits(f.fgaincod, 3))?;
            }
            if let Some(lfe) = channels.get_mut(full_band) {
                lfe.fast_gain_code = b.u8_bits(f.lfefgaincod, 3)?;
            }
        } else {
            cpl.spectrum.fast_gain_code = 4;
            for s in channels {
                s.fast_gain_code = 4;
            }
        }
        if plan.converter && b.bit(f.convsnroffste)? {
            b.u16_bits(f.convsnroffst, 10)?;
        }
        Ok(())
    }

    fn allocate(&self, spectrum: &mut Spectrum, hearing: &[i16; 50]) {
        let first = band_for_bin(spectrum.start);
        let end = EDGES.partition_point(|&edge| edge < spectrum.end);
        let mut power = [0i16; 50];
        let psd = |bin: usize| 3072 - 128 * i16::from(spectrum.exponents[bin]);
        for band in first..end {
            let start = EDGES[band].max(spectrum.start);
            let limit = EDGES[band + 1].min(spectrum.end);
            power[band] = (start + 1..limit).fold(psd(start), |sum, bin| {
                let value = psd(bin);
                let index = (sum.abs_diff(value) >> 1).min(255);
                sum.max(value) + LOG_ADD[usize::from(index)]
            });
        }

        let gain = FAST_GAIN[usize::from(spectrum.fast_gain_code)];
        let mut fast = self.fast_leak;
        let mut slow = self.slow_leak;
        let mut low = 0;
        // Until the first non-decreasing pair in bands 2..=6, the low
        // frequencies use a direct estimate instead of decaying peaks.
        let mut direct = first == 0;
        for band in first..end {
            let energy = power[band];
            if band < 20 && band + 1 < end {
                if power[band + 1] == energy + 256 {
                    low = if band < 7 { 384 } else { 320 };
                } else if power[band + 1] < energy {
                    low = (low - 64).max(0);
                }
            } else if band >= 20 {
                low = (low - 128).max(0);
            }
            let mut excitation = if direct {
                fast = energy - gain;
                slow = energy - self.slow_gain;
                if band == 6 || (band >= 2 && energy <= power[band + 1]) {
                    direct = false;
                }
                fast - low
            } else {
                fast = (fast - self.fast_decay).max(energy - gain);
                slow = (slow - self.slow_decay).max(energy - self.slow_gain);
                (fast - low).max(slow)
            };

            excitation += (self.knee - energy).max(0) >> 2;
            // Delta segment offsets are relative to the channel's first
            // allocation band (4.4.3.51). The coupling spectrum starts
            // above DC, so its first segment can affect a high band.
            let mask = excitation.max(hearing[band]) + spectrum.delta[band - first];
            let threshold =
                ((mask - spectrum.snr_offset - self.floor).max(0) & 0x1fe0) + self.floor;
            for bin in EDGES[band].max(spectrum.start)..EDGES[band + 1].min(spectrum.end) {
                let index = ((psd(bin) - threshold) >> 5).clamp(0, 63);
                spectrum.bap[bin] = BAP[index as usize];
            }
        }
    }
}

fn read_deltas(
    b: &mut impl BitCursor,
    block: u8,
    full: &mut [Spectrum],
    cpl: &mut Coupling,
) -> Result<(), Ac3Error> {
    let f = Syntax::F;
    let mut cpl_mode = 0;
    if cpl.active {
        cpl_mode = mode(b, block, f.cpldeltbae, cpl.newly_active)?;
    }
    let mut modes = [0; 5];
    for (idx, value) in modes[..full.len()].iter_mut().enumerate() {
        *value = b.scope_indexed(f.delta_mode, idx as u32, |b| {
            mode(b, block, f.deltbae, block == 0)
        })?;
    }
    if cpl_mode == 1 {
        b.scope(f.coupling_delta, |b| {
            segments(b, block, &mut cpl.spectrum, true)
        })?;
    } else if cpl_mode == 2 {
        cpl.spectrum.delta.fill(0);
    }
    for (idx, spectrum) in full.iter_mut().enumerate() {
        match modes[idx] {
            1 => b.scope_indexed(f.delta, idx as u32, |b| segments(b, block, spectrum, false))?,
            2 => spectrum.delta.fill(0),
            _ => {} // validated reuse of the previous block's array
        }
    }
    Ok(())
}

fn mode(
    b: &mut impl BitCursor,
    block: u8,
    field: FieldSpec,
    required: bool,
) -> Result<u8, Ac3Error> {
    b.try_map_bits(field, 2, |v| {
        if v == 3 || (required && v == 0) {
            Err(invalid(block, field, v as i32))
        } else {
            Ok(v as u8)
        }
    })
}

fn segments(
    b: &mut impl BitCursor,
    block: u8,
    spectrum: &mut Spectrum,
    coupled: bool,
) -> Result<(), Ac3Error> {
    let f = Syntax::F;
    let (count, offset, length, delta) = if coupled {
        (f.cpldeltnseg, f.cpldeltoffst, f.cpldeltlen, f.cpldeltba)
    } else {
        (f.deltnseg, f.deltoffst, f.deltlen, f.deltba)
    };
    spectrum.delta.fill(0);
    let mut band = 0;
    let limit = 50 - band_for_bin(spectrum.start);
    for idx in 0..=b.u32_bits(count, 3)? {
        b.scope_indexed(f.segment, idx, |b| {
            let skip = b.try_map_bits(offset, 5, |v| {
                if band + v as usize > limit {
                    Err(invalid(block, offset, v as i32))
                } else {
                    Ok(v as u8)
                }
            })?;
            band += usize::from(skip);
            let end = b.try_map_bits(length, 4, |v| {
                let end = band + v as usize;
                if end > limit {
                    Err(invalid(block, length, end as i32))
                } else {
                    Ok(end as u8)
                }
            })?;
            let code = b.u8_bits(delta, 3)?;
            let adjustment = DELTA_STEPS[usize::from(code)];
            spectrum.delta[band..usize::from(end)].fill(adjustment * 128);
            band = usize::from(end);
            Ok::<_, Ac3Error>(())
        })?;
    }
    Ok(())
}

fn band_for_bin(bin: usize) -> usize {
    EDGES.partition_point(|&edge| edge <= bin) - 1
}

// Table 6.12, with the exclusive upper edge added.
const EDGES: [usize; 51] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 31, 34, 37, 40, 43, 46, 49, 55, 61, 67, 73, 79, 85, 97, 109, 121, 133, 157, 181,
    205, 229, 253,
];

// ETSI TS 102 366 tables 6.14–6.16. Values are integer log-power units.
const LOG_ADD: [i16; 256] = [
    64, 63, 62, 61, 60, 59, 58, 57, 56, 55, 54, 53, 52, 52, 51, 50, 49, 48, 47, 47, 46, 45, 44, 44,
    43, 42, 41, 41, 40, 39, 38, 38, 37, 36, 36, 35, 35, 34, 33, 33, 32, 32, 31, 30, 30, 29, 29, 28,
    28, 27, 27, 26, 26, 25, 25, 24, 24, 23, 23, 22, 22, 21, 21, 21, 20, 20, 19, 19, 19, 18, 18, 18,
    17, 17, 17, 16, 16, 16, 15, 15, 15, 14, 14, 14, 13, 13, 13, 13, 12, 12, 12, 12, 11, 11, 11, 11,
    10, 10, 10, 10, 10, 9, 9, 9, 9, 9, 8, 8, 8, 8, 8, 8, 7, 7, 7, 7, 7, 7, 6, 6, 6, 6, 6, 6, 6, 6,
    5, 5, 5, 5, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0,
];
const HEARING: [[i16; 50]; 3] = [
    [
        0x4d0, 0x4d0, 0x440, 0x400, 0x3e0, 0x3c0, 0x3b0, 0x3b0, 0x3a0, 0x3a0, 0x3a0, 0x3a0, 0x3a0,
        0x390, 0x390, 0x390, 0x380, 0x380, 0x370, 0x370, 0x360, 0x360, 0x350, 0x350, 0x340, 0x340,
        0x330, 0x320, 0x310, 0x300, 0x2f0, 0x2f0, 0x2f0, 0x2f0, 0x300, 0x310, 0x340, 0x390, 0x3e0,
        0x420, 0x460, 0x490, 0x4a0, 0x460, 0x440, 0x440, 0x520, 0x800, 0x840, 0x840,
    ],
    [
        0x4f0, 0x4f0, 0x460, 0x410, 0x3e0, 0x3d0, 0x3c0, 0x3b0, 0x3b0, 0x3a0, 0x3a0, 0x3a0, 0x3a0,
        0x3a0, 0x390, 0x390, 0x390, 0x380, 0x380, 0x380, 0x370, 0x370, 0x360, 0x360, 0x350, 0x350,
        0x340, 0x340, 0x320, 0x310, 0x300, 0x2f0, 0x2f0, 0x2f0, 0x2f0, 0x300, 0x320, 0x350, 0x390,
        0x3e0, 0x420, 0x450, 0x4a0, 0x490, 0x460, 0x440, 0x480, 0x630, 0x840, 0x840,
    ],
    [
        0x580, 0x580, 0x4b0, 0x450, 0x420, 0x3f0, 0x3e0, 0x3d0, 0x3c0, 0x3b0, 0x3b0, 0x3b0, 0x3a0,
        0x3a0, 0x3a0, 0x3a0, 0x3a0, 0x3a0, 0x3a0, 0x3a0, 0x390, 0x390, 0x390, 0x390, 0x380, 0x380,
        0x380, 0x370, 0x360, 0x350, 0x340, 0x330, 0x320, 0x310, 0x300, 0x2f0, 0x2f0, 0x2f0, 0x300,
        0x310, 0x330, 0x350, 0x3c0, 0x410, 0x470, 0x4a0, 0x460, 0x440, 0x450, 0x4e0,
    ],
];
const BAP: [u8; 64] = [
    0, 1, 1, 1, 1, 1, 2, 2, 3, 3, 3, 4, 4, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7, 8, 8, 8, 8, 9, 9, 9, 9,
    10, 10, 10, 10, 11, 11, 11, 11, 12, 12, 12, 12, 13, 13, 13, 13, 14, 14, 14, 14, 14, 14, 14, 14,
    15, 15, 15, 15, 15, 15, 15, 15, 15,
];
