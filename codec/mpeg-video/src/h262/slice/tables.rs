//! ITU-T H.262 (02/2012) Annex B. The scalable alphabets B.5–B.8
//! cannot be selected by the non-scalable picture context.
use super::macroblock::{
    AddressCode::{self, Escape, Increment},
    MacroblockType::{self, *},
    Pattern,
};
use super::motion::{Differential, MotionCode};
use crate::codepoint::codebook;
use wire_codec::VlcTable;

// Table B.1. Seven leading zeroes uniquely select the escape branch.
// This prefix only identifies its field. The full tree decides validity.
pub(super) const ESCAPE_PREFIX_BITS: u32 = 7;
pub(super) const ESCAPE_INCREMENT: u16 = 33;
pub(super) static ADDRESS: VlcTable<AddressCode, 38> = codebook(&[
    ("1", Increment(1)),
    ("011", Increment(2)),
    ("010", Increment(3)),
    ("0011", Increment(4)),
    ("0010", Increment(5)),
    ("00011", Increment(6)),
    ("00010", Increment(7)),
    ("0000111", Increment(8)),
    ("0000110", Increment(9)),
    ("00001011", Increment(10)),
    ("00001010", Increment(11)),
    ("00001001", Increment(12)),
    ("00001000", Increment(13)),
    ("00000111", Increment(14)),
    ("00000110", Increment(15)),
    ("0000010111", Increment(16)),
    ("0000010110", Increment(17)),
    ("0000010101", Increment(18)),
    ("0000010100", Increment(19)),
    ("0000010011", Increment(20)),
    ("0000010010", Increment(21)),
    ("00000100011", Increment(22)),
    ("00000100010", Increment(23)),
    ("00000100001", Increment(24)),
    ("00000100000", Increment(25)),
    ("00000011111", Increment(26)),
    ("00000011110", Increment(27)),
    ("00000011101", Increment(28)),
    ("00000011100", Increment(29)),
    ("00000011011", Increment(30)),
    ("00000011010", Increment(31)),
    ("00000011001", Increment(32)),
    ("00000011000", Increment(33)),
    ("00000001000", Escape),
]);

// Table B.2.
pub(super) static INTRA: VlcTable<MacroblockType, 2> =
    codebook(&[("1", Intra), ("01", IntraQuant)]);

// Table B.3.
pub(super) static PREDICTIVE: VlcTable<MacroblockType, 7> = codebook(&[
    ("1", ForwardPattern),
    ("01", PatternOnly),
    ("001", Forward),
    ("00011", Intra),
    ("00010", ForwardQuant),
    ("00001", PatternQuant),
    ("000001", IntraQuant),
]);

// Table B.4.
pub(super) static BIDIRECTIONAL: VlcTable<MacroblockType, 11> = codebook(&[
    ("10", Interpolated),
    ("11", InterpolatedPattern),
    ("010", Backward),
    ("011", BackwardPattern),
    ("0010", Forward),
    ("0011", ForwardPattern),
    ("00011", Intra),
    ("00010", InterpolatedQuant),
    ("000011", ForwardQuant),
    ("000010", BackwardQuant),
    ("000001", IntraQuant),
]);

// Table B.9, indexed by the six-bit coded block pattern.
pub(super) static PATTERN: VlcTable<Pattern, 64> = codebook(&[
    ("000000001", Pattern(0)),
    ("01011", Pattern(1)),
    ("01001", Pattern(2)),
    ("001101", Pattern(3)),
    ("1101", Pattern(4)),
    ("0010111", Pattern(5)),
    ("0010011", Pattern(6)),
    ("00011111", Pattern(7)),
    ("1100", Pattern(8)),
    ("0010110", Pattern(9)),
    ("0010010", Pattern(10)),
    ("00011110", Pattern(11)),
    ("10011", Pattern(12)),
    ("00011011", Pattern(13)),
    ("00010111", Pattern(14)),
    ("00010011", Pattern(15)),
    ("1011", Pattern(16)),
    ("0010101", Pattern(17)),
    ("0010001", Pattern(18)),
    ("00011101", Pattern(19)),
    ("10001", Pattern(20)),
    ("00011001", Pattern(21)),
    ("00010101", Pattern(22)),
    ("00010001", Pattern(23)),
    ("001111", Pattern(24)),
    ("00001111", Pattern(25)),
    ("00001101", Pattern(26)),
    ("000000011", Pattern(27)),
    ("01111", Pattern(28)),
    ("00001011", Pattern(29)),
    ("00000111", Pattern(30)),
    ("000000111", Pattern(31)),
    ("1010", Pattern(32)),
    ("0010100", Pattern(33)),
    ("0010000", Pattern(34)),
    ("00011100", Pattern(35)),
    ("001110", Pattern(36)),
    ("00001110", Pattern(37)),
    ("00001100", Pattern(38)),
    ("000000010", Pattern(39)),
    ("10000", Pattern(40)),
    ("00011000", Pattern(41)),
    ("00010100", Pattern(42)),
    ("00010000", Pattern(43)),
    ("01110", Pattern(44)),
    ("00001010", Pattern(45)),
    ("00000110", Pattern(46)),
    ("000000110", Pattern(47)),
    ("10010", Pattern(48)),
    ("00011010", Pattern(49)),
    ("00010110", Pattern(50)),
    ("00010010", Pattern(51)),
    ("01101", Pattern(52)),
    ("00001001", Pattern(53)),
    ("00000101", Pattern(54)),
    ("000000101", Pattern(55)),
    ("01100", Pattern(56)),
    ("00001000", Pattern(57)),
    ("00000100", Pattern(58)),
    ("000000100", Pattern(59)),
    ("111", Pattern(60)),
    ("01010", Pattern(61)),
    ("01000", Pattern(62)),
    ("001100", Pattern(63)),
]);

// Table B.10. The sign is part of this codeword.
pub(super) static MOTION: VlcTable<MotionCode, 34> = codebook(&[
    ("00000011001", MotionCode(-16)),
    ("00000011011", MotionCode(-15)),
    ("00000011101", MotionCode(-14)),
    ("00000011111", MotionCode(-13)),
    ("00000100001", MotionCode(-12)),
    ("00000100011", MotionCode(-11)),
    ("0000010011", MotionCode(-10)),
    ("0000010101", MotionCode(-9)),
    ("0000010111", MotionCode(-8)),
    ("00000111", MotionCode(-7)),
    ("00001001", MotionCode(-6)),
    ("00001011", MotionCode(-5)),
    ("0000111", MotionCode(-4)),
    ("00011", MotionCode(-3)),
    ("0011", MotionCode(-2)),
    ("011", MotionCode(-1)),
    ("1", MotionCode(0)),
    ("010", MotionCode(1)),
    ("0010", MotionCode(2)),
    ("00010", MotionCode(3)),
    ("0000110", MotionCode(4)),
    ("00001010", MotionCode(5)),
    ("00001000", MotionCode(6)),
    ("00000110", MotionCode(7)),
    ("0000010110", MotionCode(8)),
    ("0000010100", MotionCode(9)),
    ("0000010010", MotionCode(10)),
    ("00000100010", MotionCode(11)),
    ("00000100000", MotionCode(12)),
    ("00000011110", MotionCode(13)),
    ("00000011100", MotionCode(14)),
    ("00000011010", MotionCode(15)),
    ("00000011000", MotionCode(16)),
]);

// Table B.11.
pub(super) static DIFFERENTIAL: VlcTable<Differential, 2> = codebook(&[
    ("11", Differential::MinusOne),
    ("0", Differential::Zero),
    ("10", Differential::PlusOne),
]);
