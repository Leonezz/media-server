//! Enhanced AC-3 audio-frame syntax (Annex E.1.2.3). Unlike AC-3, the
//! coupling and exponent strategies for all blocks precede the first block.
use wire_codec::{BitCursor, WireSchema};

use super::{enhanced::unsupported_if_set, spectrum::strategy};
use crate::{Ac3Error, Eac3Feature, Eac3StreamType, EnhancedBitStreamInfo, config::checked};

#[derive(WireSchema)]
#[wire_transient(expstre)]
#[wire_transient(ahte)]
#[wire_transient(snroffststr)]
#[wire_transient(transproce)]
#[wire_transient(blkswe)]
#[wire_transient(dithflage)]
#[wire_transient(bamode)]
#[wire_transient(frmfgaincode)]
#[wire_transient(dbaflde)]
#[wire_transient(skipflde)]
#[wire_transient(spxattene)]
#[wire_transient(cplstre)]
#[wire_transient(cplinu)]
#[wire_transient(cplexpstr)]
#[wire_transient(chexpstr)]
#[wire_transient(frmcplexpstr)]
#[wire_transient(frmchexpstr)]
#[wire_transient(lfeexpstr)]
#[wire_transient(convexpstre)]
#[wire_transient(convexpstr)]
#[wire_transient(cplahtinu)]
#[wire_transient(chahtinu)]
#[wire_transient(lfeahtinu)]
#[wire_transient(frmcsnroffst)]
#[wire_transient(frmfsnroffst)]
#[wire_transient(chintransproc)]
#[wire_transient(chinspxatten)]
#[wire_transient(spxattencod)]
#[wire_transient(blkstrtinfoe)]
#[wire_transient(blkstrtinfo)]
#[wire_scope(coupling)]
#[wire_scope(exponents)]
#[wire_scope(channel)]
#[wire_scope(frame_channel)]
#[wire_scope(lfe)]
#[wire_scope(converter)]
#[wire_scope(aht)]
#[wire_scope(transient)]
#[wire_scope(attenuation)]
#[wire_scope(block_start)]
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

pub(super) struct FramePlan {
    pub blocks: Vec<BlockPlan>,
    pub switches: bool,
    pub dither: bool,
    pub skip: bool,
    pub allocation: AllocationPlan,
}

impl FramePlan {
    pub fn read(
        b: &mut impl BitCursor,
        info: &EnhancedBitStreamInfo,
        kind: Eac3StreamType,
        size: usize,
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
        if aht {
            read_aht(b, &blocks, nf, info.lfeon)?;
        }
        let snr = match strategy {
            0 => Snr::Frame {
                coarse: b.u8_bits(f.frmcsnroffst, 6)?,
                fine: b.u8_bits(f.frmfsnroffst, 4)?,
            },
            1 => Snr::Block,
            _ => Snr::Channel,
        };
        if transient {
            for ch in 0..nf {
                b.scope_indexed(f.transient, ch as u32, |b| {
                    unsupported_if_set(b, f.chintransproc, Eac3Feature::TransientProcessing)
                })?;
            }
        }
        if attenuation {
            for ch in 0..nf {
                b.scope_indexed(f.attenuation, ch as u32, |b| {
                    if b.bit(f.chinspxatten)? {
                        b.u8_bits(f.spxattencod, 5)?;
                    }
                    Ok::<_, Ac3Error>(())
                })?;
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
            blocks,
            switches,
            dither,
            skip,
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

fn read_aht(
    b: &mut impl BitCursor,
    blocks: &[BlockPlan],
    nf: usize,
    lfe: bool,
) -> Result<(), Ac3Error> {
    let f = Syntax::F;
    let tool = Eac3Feature::AdaptiveHybridTransform;
    if blocks.iter().all(|p| p.coupled) && blocks[1..].iter().all(|p| p.coupling_exponents == 0) {
        unsupported_if_set(b, f.cplahtinu, tool)?;
    }
    for ch in 0..nf {
        if blocks[1..].iter().all(|p| p.exponents[ch] == 0) {
            b.scope_indexed(f.aht, ch as u32, |b| {
                unsupported_if_set(b, f.chahtinu, tool)
            })?;
        }
    }
    if lfe && blocks[1..].iter().all(|p| p.lfe == 0) {
        unsupported_if_set(b, f.lfeahtinu, tool)?;
    }
    Ok(())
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
