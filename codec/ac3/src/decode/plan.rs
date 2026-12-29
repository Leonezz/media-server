//! Enhanced AC-3 audio-frame syntax (Annex E.1.2.3). Unlike AC-3, the
//! coupling and exponent strategies for all blocks precede the first block.
use wire_codec::{BitCursor, WireSchema};

use super::{enhanced::unsupported_if_set, spectrum::strategy};
use crate::{Ac3Error, Eac3Feature, Eac3StreamType, EnhancedBitStreamInfo, config::checked};

wire_codec::value_table! {
    SnrStrategy, "eac3.snroffststr", media_standards::ETSI_TS_102_366_V141, "Table E.1.8",
    [
        (Exact(0), Assigned, "Frame", "One coarse and one fine offset for every channel and block."),
        (Exact(1), Assigned, "Block", "Each block can update coarse and fine offsets shared by all channels."),
        (Exact(2), Assigned, "Channel", "Each block can update the coarse offset and separate fine offsets per channel."),
        (Exact(3), Reserved, "Reserved", "No SNR offset strategy is assigned."),
    ]
}

wire_codec::value_table! {
    SpxAttenuation, "eac3.spxattencod", media_standards::ETSI_TS_102_366_V141, "Table E.2.12",
    [
        (Exact(0), Assigned, "0.954841604, 0.911722489, 0.870550563", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(1), Assigned, "0.911722489, 0.831237896, 0.757858283", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(2), Assigned, "0.870550563, 0.757858283, 0.659753955", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(3), Assigned, "0.831237896, 0.690956440, 0.574349177", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(4), Assigned, "0.793700526, 0.629960525, 0.500000000", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(5), Assigned, "0.757858283, 0.574349177, 0.435275282", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(6), Assigned, "0.723634619, 0.523647061, 0.378929142", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(7), Assigned, "0.690956440, 0.477420802, 0.329876978", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(8), Assigned, "0.659753955, 0.435275282, 0.287174589", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(9), Assigned, "0.629960525, 0.396850263, 0.250000000", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(10), Assigned, "0.601512518, 0.361817309, 0.217637641", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(11), Assigned, "0.574349177, 0.329876978, 0.189464571", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(12), Assigned, "0.548412490, 0.300756259, 0.164938489", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(13), Assigned, "0.523647061, 0.274206245, 0.143587294", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(14), Assigned, "0.500000000, 0.250000000, 0.125000000", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(15), Assigned, "0.477420802, 0.227930622, 0.108818820", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(16), Assigned, "0.455861244, 0.207809474, 0.094732285", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(17), Assigned, "0.435275282, 0.189464571, 0.082469244", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(18), Assigned, "0.415618948, 0.172739110, 0.071793647", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(19), Assigned, "0.396850263, 0.157490131, 0.062500000", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(20), Assigned, "0.378929142, 0.143587294, 0.054409410", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(21), Assigned, "0.361817309, 0.130911765, 0.047366143", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(22), Assigned, "0.345478220, 0.119355200, 0.041234622", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(23), Assigned, "0.329876978, 0.108818820, 0.035896824", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(24), Assigned, "0.314980262, 0.099212566, 0.031250000", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(25), Assigned, "0.300756259, 0.090454327, 0.027204705", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(26), Assigned, "0.287174589, 0.082469244, 0.023683071", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(27), Assigned, "0.274206245, 0.075189065, 0.020617311", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(28), Assigned, "0.261823531, 0.068551561, 0.017948412", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(29), Assigned, "0.250000000, 0.062500000, 0.015625000", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(30), Assigned, "0.238710401, 0.056982656, 0.013602353", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
        (Exact(31), Assigned, "0.227930622, 0.051952369, 0.011841536", "Outer, adjacent and centre gains of the symmetric five-bin notch."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.3", semantics = "Annex E.1.3.2", id = "enhanced_audio_frame")]
#[wire_transient(
    expstre,
    domain = Flag,
    semantics = "Annex E.1.3.2.1",
    doc = "Selects explicit exponent strategies per block instead of a frame-wide strategy code."
)]
#[wire_transient(
    ahte,
    domain = Flag,
    semantics = "Annex E.1.3.2.2",
    doc = "Enables signalling of adaptive hybrid transform use in the frame."
)]
#[wire_transient(
    snroffststr,
    values = SnrStrategy,
    semantics = "Annex E.1.3.2.3",
    doc = "Selects SNR offsets shared by the frame, shared by a block or specified per channel."
)]
#[wire_transient(
    transproce,
    domain = Flag,
    semantics = "Annex E.1.3.2.4",
    doc = "Enables per-channel signalling of transient pre-noise processing."
)]
#[wire_transient(
    blkswe,
    domain = Flag,
    semantics = "Annex E.1.3.2.5",
    doc = "Enables block switching flags in the audio blocks."
)]
#[wire_transient(
    dithflage,
    domain = Flag,
    semantics = "Annex E.1.3.2.6",
    doc = "Enables per-channel dither flags in the audio blocks."
)]
#[wire_transient(
    bamode,
    domain = Flag,
    semantics = "Annex E.1.3.2.7",
    doc = "Enables explicit bit allocation model parameters in the audio blocks."
)]
#[wire_transient(
    frmfgaincode,
    domain = Flag,
    semantics = "Annex E.1.3.2.8",
    doc = "Enables transmission of fast gain codes instead of the default gains."
)]
#[wire_transient(
    dbaflde,
    domain = Flag,
    semantics = "Annex E.1.3.2.9",
    doc = "Enables delta bit allocation information in the audio blocks."
)]
#[wire_transient(
    skipflde,
    domain = Flag,
    semantics = "Annex E.1.3.2.10",
    doc = "Enables skip field signalling in the audio blocks."
)]
#[wire_transient(
    spxattene,
    domain = Flag,
    semantics = "Annex E.1.3.2.11",
    doc = "Enables signalling of attenuation for spectral extension in individual channels."
)]
#[wire_transient(
    cplstre,
    domain = Flag,
    semantics = "4.4.3.7",
    doc = "Indicates a new coupling strategy for the corresponding audio block."
)]
#[wire_transient(
    cplinu,
    domain = Flag,
    semantics = "4.4.3.8",
    doc = "Indicates whether channels participate in coupling in this block."
)]
#[wire_transient(
    cplexpstr,
    values = super::spectrum::ExponentStrategy,
    semantics = "4.4.3.21",
    doc = "Exponent coding or reuse strategy for the coupling channel of one block."
)]
#[wire_transient(
    chexpstr,
    values = super::spectrum::ExponentStrategy,
    semantics = "4.4.3.22",
    doc = "Exponent coding or reuse strategy for one full-bandwidth channel of a block."
)]
#[wire_transient(
    frmcplexpstr,
    values = FrameExponentStrategy,
    semantics = "Annex E.1.3.2.12",
    doc = "Index selecting a sequence of coupling exponent strategies across the frame."
)]
#[wire_transient(
    frmchexpstr,
    values = FrameExponentStrategy,
    semantics = "Annex E.1.3.2.13",
    doc = "Index selecting a sequence of full-bandwidth channel exponent strategies across the frame."
)]
#[wire_transient(
    lfeexpstr,
    values = super::spectrum::LfeExponentStrategy,
    semantics = "4.4.3.23",
    doc = "Selects new or reused exponents for the low-frequency effects channel of a block."
)]
#[wire_transient(
    convexpstre,
    domain = Flag,
    semantics = "Annex E.1.3.2.14",
    doc = "Signals the presence of exponent strategies for an AC-3 converter."
)]
#[wire_transient(
    convexpstr,
    values = FrameExponentStrategy,
    semantics = "Annex E.1.3.2.15",
    doc = "Exponent strategy index for one full-bandwidth channel during conversion to AC-3."
)]
#[wire_transient(
    cplahtinu,
    domain = Flag,
    semantics = "Annex E.1.3.2.16",
    doc = "Indicates application of the adaptive hybrid transform to the coupling channel."
)]
#[wire_transient(
    chahtinu,
    domain = Flag,
    semantics = "Annex E.1.3.2.17",
    doc = "Indicates application of the adaptive hybrid transform to one full-bandwidth channel."
)]
#[wire_transient(
    lfeahtinu,
    domain = Flag,
    semantics = "Annex E.1.3.2.18",
    doc = "Indicates application of the adaptive hybrid transform to the low-frequency effects channel."
)]
#[wire_transient(
    frmcsnroffst,
    domain = Numeric,
    semantics = "Annex E.1.3.2.19",
    doc = "Coarse SNR offset common to all blocks and channels of the frame."
)]
#[wire_transient(
    frmfsnroffst,
    domain = Numeric,
    semantics = "Annex E.1.3.2.20",
    doc = "Fine SNR offset common to all blocks and channels of the frame."
)]
#[wire_transient(
    chintransproc,
    domain = Flag,
    semantics = "Annex E.1.3.2.21",
    doc = "Indicates transient pre-noise processing for the indexed channel."
)]
#[wire_transient(
    chinspxatten,
    domain = Flag,
    semantics = "Annex E.1.3.2.24",
    doc = "Indicates spectral extension attenuation for the indexed channel."
)]
#[wire_transient(
    spxattencod,
    values = SpxAttenuation,
    semantics = "Annex E.1.3.2.25",
    doc = "Attenuation code for the high-frequency components synthesized by spectral extension."
)]
#[wire_transient(
    blkstrtinfoe,
    domain = Flag,
    semantics = "Annex E.1.3.2.26",
    doc = "Signals start positions of the audio blocks following the first block."
)]
#[wire_transient(
    blkstrtinfo,
    domain = Numeric,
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

// Use the same six choices from Table E.1.9 for both decoding and the
// inspection label. R denotes reuse of the previous block's exponents.
macro_rules! frame_strategies {
    ($([$($strategy:ident),+]),+ $(,)?) => {
        use super::spectrum::ExponentStrategy::{D15, D25, D45, Reuse as R};
        crate::config::indexed_codes! {
            FrameExponentStrategy, "eac3.frame_exponent_strategy", "Table E.1.9", STRATEGIES: [[u8; 6]; 32],
            [$(([$($strategy as u8),+], stringify!($($strategy) +), "Strategies for blocks 0 through 5. R reuses the preceding block.")),+]
        }
    };
}

frame_strategies! {
    [D15, R, R, R, R, R],
    [D15, R, R, R, R, D45],
    [D15, R, R, R, D25, R],
    [D15, R, R, R, D45, D45],
    [D25, R, R, D25, R, R],
    [D25, R, R, D25, R, D45],
    [D25, R, R, D45, D25, R],
    [D25, R, R, D45, D45, D45],
    [D25, R, D15, R, R, R],
    [D25, R, D25, R, R, D45],
    [D25, R, D25, R, D25, R],
    [D25, R, D25, R, D45, D45],
    [D25, R, D45, D25, R, R],
    [D25, R, D45, D25, R, D45],
    [D25, R, D45, D45, D25, R],
    [D25, R, D45, D45, D45, D45],
    [D45, D15, R, R, R, R],
    [D45, D15, R, R, R, D45],
    [D45, D25, R, R, D25, R],
    [D45, D25, R, R, D45, D45],
    [D45, D25, R, D25, R, R],
    [D45, D25, R, D25, R, D45],
    [D45, D25, R, D45, D25, R],
    [D45, D25, R, D45, D45, D45],
    [D45, D45, D15, R, R, R],
    [D45, D45, D25, R, R, D45],
    [D45, D45, D25, R, D25, R],
    [D45, D45, D25, R, D45, D45],
    [D45, D45, D45, D25, R, R],
    [D45, D45, D45, D25, R, D45],
    [D45, D45, D45, D45, D25, R],
    [D45, D45, D45, D45, D45, D45],
}
