//! ISO/IEC 14496-2 §§6.2.6, 6.3.6. A transmitted CBP bit selects
//! texture. A separately coded DC still occurs in an unmarked block.
use super::{BLOCKS, ForwardMotion, LUMA, QUANT_BITS};
use crate::{
    VideoError, VideoResult,
    codepoint::codebook,
    error::invalid,
    visual::{
        DcThreshold,
        block::{Block, Coding, Component},
    },
};
use std::{borrow::Cow, fmt, num::NonZeroU8};
use wire_codec::{BitCursor, BitInspectWith, InspectLabel, SyntaxValue, VlcTable, WireSchema};

const MAX_QUANT: u8 = (1 << QUANT_BITS) - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum MacroblockType {
    Skipped,
    Inter,
    InterQuant,
    Inter4V,
    Intra,
    IntraQuant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mcbpc(MacroblockType, u8);
impl InspectLabel for Mcbpc {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(format!("{:?}, cbpc {:02b}", self.0, self.1).into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cbpy(u8);
impl InspectLabel for Cbpy {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(format!("cbpy {:04b}", self.0).into())
    }
}

// Table B.6. Stuffing is consumed at the packet level, without
// advancing the macroblock address or the running quantiser.
static INTRA: VlcTable<Mcbpc, 8> = codebook(&[
    ("1", Mcbpc(MacroblockType::Intra, 0)),
    ("001", Mcbpc(MacroblockType::Intra, 1)),
    ("010", Mcbpc(MacroblockType::Intra, 2)),
    ("011", Mcbpc(MacroblockType::Intra, 3)),
    ("0001", Mcbpc(MacroblockType::IntraQuant, 0)),
    ("000001", Mcbpc(MacroblockType::IntraQuant, 1)),
    ("000010", Mcbpc(MacroblockType::IntraQuant, 2)),
    ("000011", Mcbpc(MacroblockType::IntraQuant, 3)),
]);

// Table B.7 for P-VOPs. The not_coded bit is separate.
static PREDICTIVE: VlcTable<Mcbpc, 20> = codebook(&[
    ("1", Mcbpc(MacroblockType::Inter, 0)),
    ("0011", Mcbpc(MacroblockType::Inter, 1)),
    ("0010", Mcbpc(MacroblockType::Inter, 2)),
    ("000101", Mcbpc(MacroblockType::Inter, 3)),
    ("011", Mcbpc(MacroblockType::InterQuant, 0)),
    ("0000111", Mcbpc(MacroblockType::InterQuant, 1)),
    ("0000110", Mcbpc(MacroblockType::InterQuant, 2)),
    ("000000101", Mcbpc(MacroblockType::InterQuant, 3)),
    ("010", Mcbpc(MacroblockType::Inter4V, 0)),
    ("0000101", Mcbpc(MacroblockType::Inter4V, 1)),
    ("0000100", Mcbpc(MacroblockType::Inter4V, 2)),
    ("00000101", Mcbpc(MacroblockType::Inter4V, 3)),
    ("00011", Mcbpc(MacroblockType::Intra, 0)),
    ("00000100", Mcbpc(MacroblockType::Intra, 1)),
    ("00000011", Mcbpc(MacroblockType::Intra, 2)),
    ("0000011", Mcbpc(MacroblockType::Intra, 3)),
    ("000100", Mcbpc(MacroblockType::IntraQuant, 0)),
    ("000000100", Mcbpc(MacroblockType::IntraQuant, 1)),
    ("000000011", Mcbpc(MacroblockType::IntraQuant, 2)),
    ("000000010", Mcbpc(MacroblockType::IntraQuant, 3)),
]);

// Table B.8. For inter macroblocks the same words represent the
// complementary pattern. Give the inspector the effective label too.
const CBPY: [(&str, Cbpy); 16] = [
    ("0011", Cbpy(0)),
    ("00101", Cbpy(1)),
    ("00100", Cbpy(2)),
    ("1001", Cbpy(3)),
    ("00011", Cbpy(4)),
    ("0111", Cbpy(5)),
    ("000010", Cbpy(6)),
    ("1011", Cbpy(7)),
    ("00010", Cbpy(8)),
    ("000011", Cbpy(9)),
    ("0101", Cbpy(10)),
    ("1010", Cbpy(11)),
    ("0100", Cbpy(12)),
    ("1000", Cbpy(13)),
    ("0110", Cbpy(14)),
    ("11", Cbpy(15)),
];
static INTRA_CBPY: VlcTable<Cbpy, 16> = codebook(&CBPY);
static INTER_CBPY: VlcTable<Cbpy, 16> = {
    let mut table = CBPY;
    let mut i = 0;
    while i < table.len() {
        table[i].1 = Cbpy((CBPY.len() as u8 - 1) - table[i].1.0);
        i += 1;
    }
    codebook(&table)
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="mpeg4_visual.dquant",spec=media_standards::ISO_14496_2_2004,clause="6.3.6")]
#[repr(u8)]
pub enum Dquant {
    #[inspect(value = 0)]
    MinusOne = 0,
    #[inspect(value = 1)]
    MinusTwo = 1,
    #[inspect(value = 2)]
    PlusOne = 2,
    #[inspect(value = 3)]
    PlusTwo = 3,
}
impl TryFrom<u8> for Dquant {
    type Error = VideoError;
    fn try_from(code: u8) -> VideoResult<Self> {
        match code {
            0 => Ok(Self::MinusOne),
            1 => Ok(Self::MinusTwo),
            2 => Ok(Self::PlusOne),
            3 => Ok(Self::PlusTwo),
            _ => Err(invalid("dquant", code)),
        }
    }
}
impl From<Dquant> for u8 {
    fn from(value: Dquant) -> u8 {
        value as Self
    }
}
impl Dquant {
    fn apply(self, previous: NonZeroU8) -> NonZeroU8 {
        let delta = match self {
            Self::MinusOne => -1,
            Self::MinusTwo => -2,
            Self::PlusOne => 1,
            Self::PlusTwo => 2,
        };
        let value = previous
            .get()
            .saturating_add_signed(delta)
            .clamp(1, MAX_QUANT);
        NonZeroU8::new(value).expect("quantiser clamped to at least one")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_intra_prediction",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6",semantics="6.3.6")]
struct Intra {
    /// Enable intra AC prediction.
    ac_pred_flag: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prediction {
    Intra(Intra),
    Inter(ForwardMotion),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_coded_macroblock",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6",semantics="6.3.6")]
struct Coded {
    /// Combined macroblock type and chroma coded block pattern.
    #[wire(binary)]
    mcbpc: Mcbpc,
    /// Luma coded block pattern in raster order.
    #[wire(binary)]
    cbpy: Cbpy,
    /// Change to the quantiser for this and subsequent macroblocks.
    #[wire(values=Dquant)]
    dquant: Option<Dquant>,
    /// A field DCT is used when set. Absent for progressive pictures.
    dct_type: Option<bool>,
    #[wire(skip)]
    prediction: Prediction,
}

impl Coded {
    fn read(
        b: &mut impl BitCursor,
        forward: Option<NonZeroU8>,
        interlaced: bool,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let mcbpc = if forward.is_some() {
            b.vlc(f.mcbpc, &PREDICTIVE)?
        } else {
            b.vlc(f.mcbpc, &INTRA)?
        };
        let (intra, cbpy) = if matches!(mcbpc.0, MacroblockType::Intra | MacroblockType::IntraQuant)
        {
            let ac_pred_flag = b.bit(Intra::F.ac_pred_flag)?;
            (Some(Intra { ac_pred_flag }), b.vlc(f.cbpy, &INTRA_CBPY)?)
        } else {
            (None, b.vlc(f.cbpy, &INTER_CBPY)?)
        };
        let dquant = if matches!(
            mcbpc.0,
            MacroblockType::IntraQuant | MacroblockType::InterQuant
        ) {
            Some(b.try_map_bits(f.dquant, 2, |v| Dquant::try_from(v as u8))?)
        } else {
            None
        };
        let dct_type = (interlaced && (intra.is_some() || mcbpc.1 != 0 || cbpy.0 != 0))
            .then(|| b.bit(f.dct_type))
            .transpose()?;
        let prediction = match intra {
            Some(mode) => Prediction::Intra(mode),
            None => {
                let fcode = forward.ok_or(VideoError::Missing {
                    syntax: "vop_fcode_forward",
                })?;
                Prediction::Inter(ForwardMotion::read(
                    b,
                    fcode,
                    interlaced,
                    mcbpc.0 == MacroblockType::Inter4V,
                )?)
            }
        };
        Ok(Self {
            mcbpc,
            cbpy,
            dquant,
            dct_type,
            prediction,
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(id="visual_macroblock",spec=media_standards::ISO_14496_2_2004,syntax="6.2.6",semantics="6.3.6")]
#[wire_transient(
    not_coded,
    doc = "Omit macroblock syntax and copy the co-located prediction."
)]
#[wire_computed(
    quant,
    semantics = "6.3.6",
    doc = "Effective quantiser after differential update and clipping."
)]
#[wire_scope(
    block,
    doc = "One coded block at its spatial index, luma first, then Cb and Cr."
)]
pub struct Macroblock {
    #[wire(skip)]
    coding: Option<Coded>,
    #[wire(skip)]
    quant: NonZeroU8,
    #[wire(skip)]
    blocks: [Option<Block>; BLOCKS],
}

impl fmt::Debug for Macroblock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Macroblock")
            .field("coding", &self.coding)
            .field("quant", &self.quant)
            .finish_non_exhaustive()
    }
}

impl Macroblock {
    pub fn kind(&self) -> MacroblockType {
        self.coding.map_or(MacroblockType::Skipped, |c| c.mcbpc.0)
    }
    pub fn cbpc(&self) -> u8 {
        self.coding.map_or(0, |c| c.mcbpc.1)
    }
    pub fn cbpy(&self) -> u8 {
        self.coding.map_or(0, |c| c.cbpy.0)
    }
    pub fn ac_pred_flag(&self) -> bool {
        matches!(
            self.coding.map(|c| c.prediction),
            Some(Prediction::Intra(Intra { ac_pred_flag: true }))
        )
    }
    pub fn forward(&self) -> Option<&ForwardMotion> {
        match &self.coding.as_ref()?.prediction {
            Prediction::Inter(motion) => Some(motion),
            Prediction::Intra(_) => None,
        }
    }
    pub fn dquant(&self) -> Option<Dquant> {
        self.coding.and_then(|c| c.dquant)
    }
    pub fn quant(&self) -> NonZeroU8 {
        self.quant
    }
    pub fn dct_type(&self) -> Option<bool> {
        self.coding.and_then(|c| c.dct_type)
    }
    /// Includes positions with no coded DC or texture.
    pub fn blocks(&self) -> &[Option<Block>; BLOCKS] {
        &self.blocks
    }

    pub(super) fn read(
        b: &mut impl BitCursor,
        running: NonZeroU8,
        threshold: DcThreshold,
        interlaced: bool,
        forward: Option<NonZeroU8>,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let coding = if forward.is_some() && b.bit(f.not_coded)? {
            None
        } else {
            Some(Coded::read(b, forward, interlaced)?)
        };
        let quant = coding
            .and_then(|c| c.dquant)
            .map_or(running, |d| d.apply(running));
        b.computed(f.quant, || (SyntaxValue::UInt(quant.get().into()), None));
        let intra = coding.is_some_and(|c| matches!(c.prediction, Prediction::Intra(_)));
        let separate = intra && threshold.separate_dc(running);
        let pattern = coding.map_or(0, |c| (c.cbpy.0 << (BLOCKS - LUMA)) | c.mcbpc.1);
        let mut blocks = std::array::from_fn(|_| None);
        for (i, slot) in blocks.iter_mut().enumerate() {
            let coded = pattern & (1 << (BLOCKS - 1 - i)) != 0;
            let coding = if separate {
                let component = if i < LUMA {
                    Component::Luma
                } else {
                    Component::Chroma
                };
                Coding::IntraDc {
                    component,
                    ac_coded: coded,
                }
            } else if !coded {
                continue;
            } else if intra {
                Coding::IntraTexture
            } else {
                Coding::Inter
            };
            *slot = Some(b.scope_indexed(f.block, i as u32, |b| {
                Block::decode_traced_bits_with(b, coding)
            })?);
        }
        Ok(Self {
            coding,
            quant,
            blocks,
        })
    }
}
