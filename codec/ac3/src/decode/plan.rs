//! Enhanced AC-3 audio-frame syntax (Annex E.1.2.3). Unlike AC-3, the
//! coupling and exponent strategies for all blocks precede the first block.
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{
    Span, remaining,
    spectrum::strategy,
    spx::Attenuation,
    transient::{History, Parameters},
};
use crate::{Ac3Error, Eac3StreamType, EnhancedBitStreamInfo, config::checked};

#[derive(WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.3", semantics = "Annex E.1.3.2", id = "enhanced_audio_frame")]
#[wire_transient(
    expstre,
    semantics = "Annex E.1.3.2.1",
    doc = "Selects explicit exponent strategies per block instead of a frame-wide strategy code."
)]
#[wire_transient(
    ahte,
    semantics = "Annex E.1.3.2.2",
    doc = "Enables signalling of adaptive hybrid transform use in the frame.",
    constraint = "Annex E.2.4.1",
    note = "When set, at least one eligible spectrum must select AHT."
)]
#[wire_transient(
    snroffststr,
    semantics = "Annex E.1.3.2.3",
    doc = "Selects SNR offsets shared by the frame, shared by a block or specified per channel."
)]
#[wire_transient(
    transproce,
    semantics = "Annex E.1.3.2.4",
    doc = "Enables per-channel signalling of transient pre-noise processing."
)]
#[wire_transient(
    blkswe,
    semantics = "Annex E.1.3.2.5",
    doc = "Enables block switching flags in the audio blocks."
)]
#[wire_transient(
    dithflage,
    semantics = "Annex E.1.3.2.6",
    doc = "Enables per-channel dither flags in the audio blocks."
)]
#[wire_transient(
    bamode,
    semantics = "Annex E.1.3.2.7",
    doc = "Enables explicit bit allocation model parameters in the audio blocks."
)]
#[wire_transient(
    frmfgaincode,
    semantics = "Annex E.1.3.2.8",
    doc = "Enables transmission of fast gain codes instead of the default gains."
)]
#[wire_transient(
    dbaflde,
    semantics = "Annex E.1.3.2.9",
    doc = "Enables delta bit allocation information in the audio blocks."
)]
#[wire_transient(
    skipflde,
    semantics = "Annex E.1.3.2.10",
    doc = "Enables skip field signalling in the audio blocks."
)]
#[wire_transient(
    spxattene,
    semantics = "Annex E.1.3.2.11",
    doc = "Enables signalling of attenuation for spectral extension in individual channels."
)]
#[wire_transient(
    cplstre,
    semantics = "4.4.3.7",
    doc = "Indicates a new coupling strategy for the corresponding audio block."
)]
#[wire_transient(
    cplinu,
    semantics = "4.4.3.8",
    doc = "Indicates whether channels participate in coupling in this block."
)]
#[wire_transient(
    cplexpstr,
    semantics = "4.4.3.21",
    doc = "Exponent coding or reuse strategy for the coupling channel of one block."
)]
#[wire_transient(
    chexpstr,
    semantics = "4.4.3.22",
    doc = "Exponent coding or reuse strategy for one full-bandwidth channel of a block."
)]
#[wire_transient(
    frmcplexpstr,
    semantics = "Annex E.1.3.2.12",
    doc = "Index selecting a sequence of coupling exponent strategies across the frame."
)]
#[wire_transient(
    frmchexpstr,
    semantics = "Annex E.1.3.2.13",
    doc = "Index selecting a sequence of full-bandwidth channel exponent strategies across the frame."
)]
#[wire_transient(
    lfeexpstr,
    semantics = "4.4.3.23",
    doc = "Selects new or reused exponents for the low-frequency effects channel of a block."
)]
#[wire_transient(
    convexpstre,
    semantics = "Annex E.1.3.2.14",
    doc = "Signals the presence of exponent strategies for an AC-3 converter."
)]
#[wire_transient(
    convexpstr,
    semantics = "Annex E.1.3.2.15",
    doc = "Exponent strategy index for one full-bandwidth channel during conversion to AC-3."
)]
#[wire_transient(
    cplahtinu,
    semantics = "Annex E.1.3.2.16",
    doc = "Indicates application of the adaptive hybrid transform to the coupling channel."
)]
#[wire_transient(
    chahtinu,
    semantics = "Annex E.1.3.2.17",
    doc = "Indicates application of the adaptive hybrid transform to one full-bandwidth channel."
)]
#[wire_transient(
    lfeahtinu,
    semantics = "Annex E.1.3.2.18",
    doc = "Indicates application of the adaptive hybrid transform to the low-frequency effects channel."
)]
#[wire_transient(
    frmcsnroffst,
    semantics = "Annex E.1.3.2.19",
    doc = "Coarse SNR offset common to all blocks and channels of the frame."
)]
#[wire_transient(
    frmfsnroffst,
    semantics = "Annex E.1.3.2.20",
    doc = "Fine SNR offset common to all blocks and channels of the frame."
)]
#[wire_transient(
    chintransproc,
    semantics = "Annex E.1.3.2.21",
    doc = "Indicates transient pre-noise processing for the indexed channel."
)]
#[wire_transient(
    blkstrtinfoe,
    semantics = "Annex E.1.3.2.26",
    doc = "Signals start positions of the audio blocks following the first block."
)]
#[wire_transient(
    blkstrtinfo,
    semantics = "Annex E.1.3.2.27",
    doc = "Packed location of a subsequent audio block within the syncframe."
)]
#[wire_scope(
    coupling,
    doc = "Coupling strategy and participation for one audio block."
)]
#[wire_scope(
    exponents,
    doc = "Coupling and full-bandwidth exponent strategies for one audio block."
)]
#[wire_scope(
    channel,
    doc = "Per-block exponent strategy of an indexed full-bandwidth channel."
)]
#[wire_scope(
    frame_channel,
    doc = "Frame-wide exponent strategy of an indexed full-bandwidth channel."
)]
#[wire_scope(lfe, doc = "Low-frequency effects exponent strategy for one block.")]
#[wire_scope(
    converter,
    doc = "Exponent strategy for one channel of the converted programme."
)]
#[wire_scope(
    aht,
    doc = "Transform selection for an eligible channel spanning the frame."
)]
#[wire_scope(
    transient,
    doc = "Transient pre-noise settings for one full-bandwidth channel."
)]
#[wire_scope(
    attenuation,
    doc = "Spectral extension attenuation settings for one channel."
)]
#[wire_scope(
    block_start,
    doc = "Start position of the indexed noninitial audio block."
)]
struct Syntax;

#[derive(Clone, Copy)]
pub(super) enum Snr {
    Frame { coarse: u8, fine: u8 },
    Block,
    Channel,
}

pub(super) struct AllocationPlan {
    pub snr: Snr,
    pub parameters: bool,
    pub fast_gain: bool,
    pub delta: bool,
    pub converter: bool,
}

#[derive(Default)]
pub(super) struct BlockPlan {
    pub update_coupling: bool,
    pub coupled: bool,
    pub coupling_exponents: u8,
    pub exponents: [u8; 5],
    pub lfe: u8,
}

#[derive(Default)]
pub(super) struct HybridPlan {
    pub coupling: Option<Span>,
    // Coded order, including the optional LFE slot last.
    pub channels: [Option<Span>; 6],
}

pub(super) struct FramePlan {
    pub hybrid: HybridPlan,
    pub transients: [Option<Parameters>; 5],
    pub blocks: Vec<BlockPlan>,
    pub switches: bool,
    pub dither: bool,
    pub skip: bool,
    pub spx_attenuation: [Option<Attenuation>; 5],
    pub allocation: AllocationPlan,
}

impl FramePlan {
    pub fn read(
        b: &mut impl BitCursor,
        info: &EnhancedBitStreamInfo,
        kind: Eac3StreamType,
        size: usize,
        history: Option<&History>,
    ) -> Result<Self, Ac3Error> {
        let f = Syntax::F;
        let n = usize::from(info.blocks());
        let nf = usize::from(info.channels()) - usize::from(info.lfeon);
        let individual = n != 6 || b.bit(f.expstre)?;
        let aht = n == 6 && b.bit(f.ahte)?;
        let strategy = b.try_map_bits(f.snroffststr, 2, |v| checked("snroffststr", v as u8, 2))?;
        let transient = b.bit(f.transproce)?;
        let switches = b.bit(f.blkswe)?;
        let dither = b.bit(f.dithflage)?;
        let parameters = b.bit(f.bamode)?;
        let fast_gain = b.bit(f.frmfgaincode)?;
        let delta = b.bit(f.dbaflde)?;
        let skip = b.bit(f.skipflde)?;
        let attenuation = b.bit(f.spxattene)?;
        let converter = kind == Eac3StreamType::Independent;

        let mut blocks: Vec<_> = (0..n).map(|_| BlockPlan::default()).collect();
        if info.acmod() > 1 {
            let mut coupled = false;
            for (i, block) in blocks.iter_mut().enumerate() {
                b.scope_indexed(f.coupling, i as u32, |b| {
                    block.update_coupling = i == 0 || b.bit(f.cplstre)?;
                    if block.update_coupling {
                        coupled = b.bit(f.cplinu)?;
                    }
                    block.coupled = coupled;
                    Ok::<_, Ac3Error>(())
                })?;
            }
        }
        read_strategies(b, &mut blocks, nf, individual, info.lfeon)?;
        if converter && (n == 6 || b.bit(f.convexpstre)?) {
            for ch in 0..nf {
                b.scope_indexed(f.converter, ch as u32, |b| b.u8_bits(f.convexpstr, 5))?;
            }
        }
        let hybrid = if aht {
            read_aht(b, &blocks, nf, info.lfeon)?
        } else {
            HybridPlan::default()
        };
        let snr = match strategy {
            0 => Snr::Frame {
                coarse: b.u8_bits(f.frmcsnroffst, 6)?,
                fine: b.u8_bits(f.frmfsnroffst, 4)?,
            },
            1 => Snr::Block,
            _ => Snr::Channel,
        };
        let mut transients = [None; 5];
        if transient {
            for (ch, entry) in transients[..nf].iter_mut().enumerate() {
                *entry = b.scope_indexed(f.transient, ch as u32, |b| {
                    let before = remaining(b);
                    if !b.bit(f.chintransproc)? {
                        return Ok(None);
                    }
                    Parameters::read(b, before, ch, history).map(Some)
                })?;
            }
        }
        let mut spx_attenuation = [None; 5];
        if attenuation {
            for (ch, setting) in spx_attenuation[..nf].iter_mut().enumerate() {
                *setting = b.scope_indexed(f.attenuation, ch as u32, Attenuation::read)?;
            }
        }
        if n > 1 && b.bit(f.blkstrtinfoe)? {
            // E.1.3.2.27, four bits plus ceil(log2(words)) for each
            // block after the first. Decode in order regardless of hints.
            let width = 4 + (size / 2 - 1).ilog2() + 1;
            for i in 1..n {
                b.scope_indexed(f.block_start, i as u32, |b| b.bits(f.blkstrtinfo, width))?;
            }
        }
        Ok(Self {
            hybrid,
            transients,
            blocks,
            switches,
            dither,
            skip,
            spx_attenuation,
            allocation: AllocationPlan {
                snr,
                parameters,
                fast_gain,
                delta,
                converter,
            },
        })
    }
}

fn read_strategies(
    b: &mut impl BitCursor,
    blocks: &mut [BlockPlan],
    nf: usize,
    individual: bool,
    lfe: bool,
) -> Result<(), Ac3Error> {
    let f = Syntax::F;
    if individual {
        let mut previous_coupling = false;
        for (i, block) in blocks.iter_mut().enumerate() {
            b.scope_indexed(f.exponents, i as u32, |b| {
                if block.coupled {
                    block.coupling_exponents =
                        strategy(b, i as u8, f.cplexpstr, 2, !previous_coupling)?;
                }
                previous_coupling = block.coupled;
                for (ch, value) in block.exponents[..nf].iter_mut().enumerate() {
                    *value = b.scope_indexed(f.channel, ch as u32, |b| {
                        strategy(b, i as u8, f.chexpstr, 2, i == 0)
                    })?;
                }
                Ok::<_, Ac3Error>(())
            })?;
        }
    } else {
        if blocks.iter().any(|p| p.coupled) {
            let index = b.u8_bits(f.frmcplexpstr, 5)?;
            for (block, code) in blocks.iter_mut().zip(STRATEGIES[index as usize]) {
                block.coupling_exponents = code;
            }
        }
        for ch in 0..nf {
            let index =
                b.scope_indexed(f.frame_channel, ch as u32, |b| b.u8_bits(f.frmchexpstr, 5))?;
            for (block, code) in blocks.iter_mut().zip(STRATEGIES[index as usize]) {
                block.exponents[ch] = code;
            }
        }
    }
    if lfe {
        for (i, block) in blocks.iter_mut().enumerate() {
            block.lfe = b.scope_indexed(f.lfe, i as u32, |b| {
                strategy(b, i as u8, f.lfeexpstr, 1, i == 0)
            })?;
        }
    }
    Ok(())
}

// E.2.4.2 counts exponent regions. In coupling, a strategy update
// starts another region even when it reuses the previous exponents.
fn read_aht(
    b: &mut impl BitCursor,
    blocks: &[BlockPlan],
    nf: usize,
    lfe: bool,
) -> Result<HybridPlan, Ac3Error> {
    fn selection(b: &mut impl BitCursor, field: FieldSpec) -> Result<Option<Span>, Ac3Error> {
        let before = remaining(b);
        Ok(b.bit(field)?.then(|| Span {
            before,
            after: remaining(b),
        }))
    }
    let f = Syntax::F;
    let mut plan = HybridPlan::default();
    let subsequent = &blocks[1..];
    if blocks[0].coupled
        && subsequent
            .iter()
            .all(|p| !p.update_coupling && p.coupling_exponents == 0)
    {
        plan.coupling = selection(b, f.cplahtinu)?;
    }
    for ch in 0..nf {
        if subsequent.iter().all(|p| p.exponents[ch] == 0) {
            plan.channels[ch] = b.scope_indexed(f.aht, ch as u32, |b| selection(b, f.chahtinu))?;
        }
    }
    if lfe && subsequent.iter().all(|p| p.lfe == 0) {
        plan.channels[nf] = selection(b, f.lfeahtinu)?;
    }
    if plan.coupling.is_none() && plan.channels.iter().all(Option::is_none) {
        // E.2.4.1: ahte asserts that at least one channel uses AHT.
        return Err(b.field_error(
            f.ahte,
            Ac3Error::InvalidField {
                field: f.ahte.descriptor().name,
                value: 1,
                max: 0,
            },
        ));
    }
    Ok(plan)
}

// Table E.1.9. The six entries are the ordinary D15, D25, D45 or
// reuse code for the corresponding audio block.
#[rustfmt::skip]
const STRATEGIES:[[u8;6];32]=[
    [1,0,0,0,0,0], [1,0,0,0,0,3], [1,0,0,0,2,0], [1,0,0,0,3,3],
    [2,0,0,2,0,0], [2,0,0,2,0,3], [2,0,0,3,2,0], [2,0,0,3,3,3],
    [2,0,1,0,0,0], [2,0,2,0,0,3], [2,0,2,0,2,0], [2,0,2,0,3,3],
    [2,0,3,2,0,0], [2,0,3,2,0,3], [2,0,3,3,2,0], [2,0,3,3,3,3],
    [3,1,0,0,0,0], [3,1,0,0,0,3], [3,2,0,0,2,0], [3,2,0,0,3,3],
    [3,2,0,2,0,0], [3,2,0,2,0,3], [3,2,0,3,2,0], [3,2,0,3,3,3],
    [3,3,1,0,0,0], [3,3,2,0,0,3], [3,3,2,0,2,0], [3,3,2,0,3,3],
    [3,3,3,2,0,0], [3,3,3,2,0,3], [3,3,3,3,2,0], [3,3,3,3,3,3],
];
