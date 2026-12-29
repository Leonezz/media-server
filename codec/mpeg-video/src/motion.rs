//! The signed motion code and its optional low bits are shared. Each
//! codec supplies its own alphabet, predictor and range rules.
use crate::{VideoResult, codepoint::codebook};
use std::borrow::Cow;
#[cfg(feature = "decode")]
use std::fmt;
use wire_codec::{BitCursor, FieldSpec, InspectLabel, VlcTable};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionCode(i8);

impl MotionCode {
    pub fn value(self) -> i8 {
        self.0
    }
}

impl InspectLabel for MotionCode {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(self.0.to_string().into())
    }
}

#[cfg(feature = "decode")]
impl MotionCode {
    pub(crate) fn delta(self, width: u32, residual: Option<u8>) -> VideoResult<i32> {
        let code = i32::from(self.0);
        if code == 0 || width == 0 {
            return Ok(code);
        }
        let low = residual.ok_or(crate::VideoError::Missing {
            syntax: "motion_residual",
        })?;
        Ok(code.signum() * (((code.abs() - 1) << width) + i32::from(low) + 1))
    }
}

pub(crate) enum MotionTable {
    H262,
    Visual,
}

impl MotionTable {
    pub(crate) fn read(
        self,
        b: &mut impl BitCursor,
        data: FieldSpec,
        residual: FieldSpec,
        width: u32,
    ) -> VideoResult<(MotionCode, Option<u8>)> {
        let code = match self {
            Self::H262 => b.vlc(data, &H262)?,
            Self::Visual => b.vlc(data, &VISUAL)?,
        };
        let low = (width != 0 && code.value() != 0)
            .then(|| b.u8_bits(residual, width))
            .transpose()?;
        Ok((code, low))
    }
}

// ITU-T H.262 Table B.10 is the signed -16..=16 subset of
// ISO/IEC 14496-2 Table B.12. The sign belongs to each nonzero word.
// Construct separate tries so an unassigned prefix fails immediately.
const H262_WORDS: usize = 33;
static H262: VlcTable<MotionCode, 34> = codebook(WORDS.split_at(H262_WORDS).0);
static VISUAL: VlcTable<MotionCode, 65> = codebook(&WORDS);

const WORDS: [(&str, MotionCode); 65] = [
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
    ("00000010110", MotionCode(17)),
    ("00000010111", MotionCode(-17)),
    ("00000010100", MotionCode(18)),
    ("00000010101", MotionCode(-18)),
    ("00000010010", MotionCode(19)),
    ("00000010011", MotionCode(-19)),
    ("00000010000", MotionCode(20)),
    ("00000010001", MotionCode(-20)),
    ("00000001110", MotionCode(21)),
    ("00000001111", MotionCode(-21)),
    ("00000001100", MotionCode(22)),
    ("00000001101", MotionCode(-22)),
    ("00000001010", MotionCode(23)),
    ("00000001011", MotionCode(-23)),
    ("00000001000", MotionCode(24)),
    ("00000001001", MotionCode(-24)),
    ("000000001110", MotionCode(25)),
    ("000000001111", MotionCode(-25)),
    ("000000001100", MotionCode(26)),
    ("000000001101", MotionCode(-26)),
    ("000000001010", MotionCode(27)),
    ("000000001011", MotionCode(-27)),
    ("000000001000", MotionCode(28)),
    ("000000001001", MotionCode(-28)),
    ("000000000110", MotionCode(29)),
    ("000000000111", MotionCode(-29)),
    ("000000000100", MotionCode(30)),
    ("000000000101", MotionCode(-30)),
    ("0000000000110", MotionCode(31)),
    ("0000000000111", MotionCode(-31)),
    ("0000000000100", MotionCode(32)),
    ("0000000000101", MotionCode(-32)),
];

#[cfg(feature = "decode")]
/// Relative to presentation order. In decoding order both references
/// of a B picture precede the current picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

#[cfg(feature = "decode")]
impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Backward => "backward",
        }
    }
}

#[cfg(feature = "decode")]
impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::MsbBitReader;

    #[test]
    fn visual_extension_is_not_a_valid_h262_prefix() {
        for (word, expected) in WORDS {
            let bits = u16::from_str_radix(word, 2).unwrap();
            let data = (bits << (u16::BITS as usize - word.len())).to_be_bytes();
            let full = VISUAL.read(&mut MsbBitReader::new(&data)).unwrap();
            assert_eq!(full.symbol, expected);
            assert_eq!(usize::from(full.width), word.len());
            let short = H262.read(&mut MsbBitReader::new(&data));
            if expected.value().unsigned_abs() <= 16 {
                assert_eq!(short.unwrap(), full);
            } else {
                assert!(matches!(
                    short,
                    Err(wire_codec::WireCodecError::InvalidData(_))
                ));
            }
        }
    }
}
