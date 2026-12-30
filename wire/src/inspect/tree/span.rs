//! Coordinates and encodings in the original wire buffer.
use std::{fmt, ops::Range};

/// Bit consumption ordering within each byte.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitOrder {
    /// Most-significant bit first (`bit 0` = `0x80`): ITU-T H.264/HEVC, AV1, VP9, AAC, IETF/RTP.
    #[default]
    Msb0,
    /// Least-significant bit first (`bit 0` = `0x01`): RFC 6386 VP8 frame tags & LE bitfields.
    Lsb0,
}

/// Exact physical bit coordinate relative to the inspected root wire buffer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BitPos {
    /// 0-based byte index in the physical wire buffer.
    pub byte: u32,
    /// Bit index within `byte` (`0..=7`) in the reader's [`BitOrder`].
    pub bit: u8,
}

impl BitPos {
    #[inline]
    pub const fn new(byte: u32, bit: u8) -> Self {
        Self { byte, bit }
    }

    #[inline]
    pub const fn from_byte(byte: usize) -> Self {
        Self {
            byte: byte as u32,
            bit: 0,
        }
    }

    #[inline]
    pub const fn from_total_bits(base_byte: u32, total_bits: usize) -> Self {
        Self {
            byte: base_byte + ((total_bits >> 3) as u32),
            bit: (total_bits & 7) as u8,
        }
    }

    #[inline]
    pub const fn to_wire_bits(self) -> u64 {
        (self.byte as u64) * 8 + (self.bit as u64)
    }

    #[inline]
    pub const fn shifted_bytes(self, delta: u32) -> Self {
        Self {
            byte: self.byte + delta,
            bit: self.bit,
        }
    }
}

impl fmt::Display for BitPos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.byte, self.bit)
    }
}

/// Half-open `[start, end)` physical wire bit interval paired with logical syntax bit count.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BitSpan {
    /// Inclusive physical start position (after skipping any preceding `0x03` escape byte).
    pub start: BitPos,
    /// Exclusive physical end position.
    pub end: BitPos,
    /// Logical syntax bits consumed (equals `wire_bits() - 8 * skipped_ebsp_escapes`).
    pub effective_bits: u32,
    pub bit_order: BitOrder,
}

impl BitSpan {
    #[inline]
    pub const fn empty(pos: BitPos, bit_order: BitOrder) -> Self {
        Self {
            start: pos,
            end: pos,
            effective_bits: 0,
            bit_order,
        }
    }

    #[inline]
    pub const fn from_byte_range(start_byte: usize, end_byte: usize) -> Self {
        let len_bytes = end_byte.saturating_sub(start_byte);
        let eff_bits = len_bytes.saturating_mul(8);
        let effective_bits = if eff_bits > u32::MAX as usize {
            u32::MAX
        } else {
            eff_bits as u32
        };
        Self {
            start: BitPos::from_byte(start_byte),
            end: BitPos::from_byte(end_byte),
            effective_bits,
            bit_order: BitOrder::Msb0,
        }
    }

    /// Express the same physical bits in another reader's coordinates. Only
    /// the partial bytes at the two ends can move. The interior stays whole.
    pub(super) fn ranges_in(self, order: BitOrder) -> impl Iterator<Item = Range<u64>> {
        let start = self.start.to_wire_bits();
        let end = self.end.to_wire_bits();
        let parts = if self.bit_order == order || (self.start.bit == 0 && self.end.bit == 0) {
            [start..end, 0..0, 0..0]
        } else {
            let first = u64::from(self.start.byte) * 8;
            let last = u64::from(self.end.byte) * 8;
            let reflected_start = first + 8 - u64::from(self.start.bit);
            let reflected_end = last + 8 - u64::from(self.end.bit);
            if first == last {
                [reflected_end..reflected_start, 0..0, 0..0]
            } else {
                [
                    first..reflected_start,
                    first + 8..last,
                    reflected_end..last + 8,
                ]
            }
        };
        parts.into_iter().filter(|part| !part.is_empty())
    }

    /// Physical wire bits spanned between `start` and `end` (including any crossed `0x03` bytes).
    #[inline]
    pub const fn wire_bits(&self) -> u64 {
        self.end
            .to_wire_bits()
            .saturating_sub(self.start.to_wire_bits())
    }

    /// Returns `true` when this field crossed at least one `0x00 0x00 0x03` escape byte.
    #[inline]
    pub const fn has_emulation_prevention(&self) -> bool {
        self.wire_bits() > (self.effective_bits as u64)
    }

    /// Half-open byte slice range `[start_byte..end_byte)` touched by this span in a Hex viewer.
    #[inline]
    pub const fn byte_range(&self) -> Range<usize> {
        let s = self.start.byte as usize;
        if self.start.byte == self.end.byte && self.start.bit == self.end.bit {
            return s..s;
        }
        let e = if self.end.bit == 0 {
            self.end.byte as usize
        } else {
            (self.end.byte as usize) + 1
        };
        s..e
    }

    #[inline]
    pub fn contains_bit(&self, pos: BitPos) -> bool {
        pos >= self.start && pos < self.end
    }

    #[inline]
    pub const fn shifted_bytes(self, delta: u32) -> Self {
        Self {
            start: self.start.shifted_bytes(delta),
            end: self.end.shifted_bytes(delta),
            effective_bits: self.effective_bits,
            bit_order: self.bit_order,
        }
    }
}

/// Normative syntax coding descriptor automatically recorded by cursor primitives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitCoding {
    /// Bits retired by a range coder, not an independently decodable codeword.
    Arithmetic,
    Flag,
    Bits(u8),
    SignedBits(u8),
    BytesBe(u8),
    BytesLe(u8),
    Ue,
    Se,
    Te(u64),
    Uvlc,
    Ns(u32),
    Leb128,
    QuicVarInt,
    Vi64,
    Blob,
    Text,
    Group,
    Computed,
}

impl fmt::Display for BitCoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arithmetic => f.write_str("arithmetic"),
            Self::Flag => f.write_str("f(1)"),
            Self::Bits(n) => write!(f, "u({n})"),
            Self::SignedBits(n) => write!(f, "i({n})"),
            Self::BytesBe(1) | Self::BytesLe(1) => f.write_str("u8"),
            Self::BytesBe(n) => write!(f, "u{}be", u16::from(*n) * 8),
            Self::BytesLe(n) => write!(f, "u{}le", u16::from(*n) * 8),
            Self::Ue => f.write_str("ue(v)"),
            Self::Se => f.write_str("se(v)"),
            Self::Te(max) => write!(f, "te({max})"),
            Self::Uvlc => f.write_str("uvlc()"),
            Self::Ns(n) => write!(f, "ns({n})"),
            Self::Leb128 => f.write_str("leb128()"),
            Self::Vi64 => f.write_str("vi64"),
            Self::QuicVarInt => f.write_str("varint"),
            Self::Blob => f.write_str("bytes"),
            Self::Text => f.write_str("text"),
            Self::Group => f.write_str("group"),
            Self::Computed => f.write_str("computed"),
        }
    }
}

/// Compute the zero-copy byte range `[start..end)` of `sub` inside `root` in O(1) via pointer bounds.
#[inline]
pub fn subslice_byte_range(root: &[u8], sub: &[u8]) -> Option<Range<usize>> {
    let root_start = root.as_ptr() as usize;
    let root_end = root_start.checked_add(root.len())?;
    let sub_start = sub.as_ptr() as usize;
    let sub_end = sub_start.checked_add(sub.len())?;
    if sub_start >= root_start && sub_end <= root_end {
        Some((sub_start - root_start)..(sub_end - root_start))
    } else {
        None
    }
}
