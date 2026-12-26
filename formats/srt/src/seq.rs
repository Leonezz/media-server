//! 31-bit SRT packet sequence numbers and 26-bit message numbers with modular ordering.

use std::cmp::Ordering;

use crate::errors::{SrtFormatError, SrtFormatResult};

pub const SEQ_MASK: u32 = 0x7FFF_FFFF;
pub const SEQ_HALF: i32 = 0x4000_0000;
pub const MSG_MASK: u32 = 0x03FF_FFFF;

/// 31-bit wrapping SRT packet sequence number (`0..=0x7FFF_FFFF`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SeqNumber(u32);

impl SeqNumber {
    #[inline]
    pub const fn new(raw: u32) -> SrtFormatResult<Self> {
        if raw <= SEQ_MASK {
            Ok(Self(raw))
        } else {
            Err(SrtFormatError::FieldOutOfRange {
                field: "sequence_number",
                value: raw,
            })
        }
    }

    #[inline]
    pub const fn from_masked(raw: u32) -> Self {
        Self(raw & SEQ_MASK)
    }

    #[inline]
    pub const fn get(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1) & SEQ_MASK)
    }

    #[inline]
    pub const fn prev(self) -> Self {
        Self(self.0.wrapping_sub(1) & SEQ_MASK)
    }

    #[inline]
    pub const fn wrapping_add(self, offset: u32) -> Self {
        Self(self.0.wrapping_add(offset) & SEQ_MASK)
    }

    #[inline]
    pub const fn wrapping_sub(self, offset: u32) -> Self {
        Self(self.0.wrapping_sub(offset) & SEQ_MASK)
    }

    /// Signed modular difference `self - other` in `[-2^30, 2^30 - 1]`.
    #[inline]
    pub const fn diff(self, other: Self) -> i32 {
        // Shift 31-bit value into top bits of i32 so two's complement wraps mod 2^31.
        let a = (self.0 << 1) as i32;
        let b = (other.0 << 1) as i32;
        a.wrapping_sub(b) >> 1
    }

    #[inline]
    pub const fn cmp_mod(self, other: Self) -> Ordering {
        let d = self.diff(other);
        if d < 0 {
            Ordering::Less
        } else if d > 0 {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }

    #[inline]
    pub const fn is_before(self, other: Self) -> bool {
        self.diff(other) < 0
    }

    #[inline]
    pub const fn is_after(self, other: Self) -> bool {
        self.diff(other) > 0
    }
}

#[inline]
pub const fn seq_cmp(a: SeqNumber, b: SeqNumber) -> Ordering {
    a.cmp_mod(b)
}

#[inline]
pub const fn seq_diff(a: SeqNumber, b: SeqNumber) -> i32 {
    a.diff(b)
}

/// 26-bit wrapping SRT message number (`1..=0x03FF_FFFF`; `0` is reserved in live mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MsgNumber(u32);

impl Default for MsgNumber {
    fn default() -> Self {
        Self(1)
    }
}

impl MsgNumber {
    #[inline]
    pub const fn new(raw: u32) -> SrtFormatResult<Self> {
        if raw <= MSG_MASK {
            Ok(Self(raw))
        } else {
            Err(SrtFormatError::FieldOutOfRange {
                field: "message_number",
                value: raw,
            })
        }
    }

    #[inline]
    pub const fn from_masked(raw: u32) -> Self {
        Self(raw & MSG_MASK)
    }

    #[inline]
    pub const fn get(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn next_nonzero(self) -> Self {
        let next = self.0.wrapping_add(1) & MSG_MASK;
        Self(if next == 0 { 1 } else { next })
    }
}
