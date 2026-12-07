//! ITU-T H.265 §7.3.3 `profile_tier_level()` and ISO/IEC 14496-15 Annex E.3 RFC 6381 codec suffix formatting.

use wire_codec::{BitRead, BitWrite, MsbBitReader, MsbBitWriter};

use crate::errors::{HevcCodecError, HevcCodecResult};

/// ITU-T H.265 `general_tier_flag` (`0` = Main tier, `1` = High tier).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HevcTier {
    #[default]
    Main = 0,
    High = 1,
}

impl HevcTier {
    #[inline]
    pub const fn from_bool(high: bool) -> Self {
        if high { Self::High } else { Self::Main }
    }

    #[inline]
    pub const fn is_high(self) -> bool {
        matches!(self, Self::High)
    }
}

/// Parsed ITU-T H.265 §7.3.3 `profile_tier_level(1, maxNumSubLayersMinus1)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HevcProfileTierLevel {
    /// 2-bit `general_profile_space` (`0..=3`).
    pub general_profile_space: u8,
    pub general_tier_flag: HevcTier,
    /// 5-bit `general_profile_idc` (`0..=31`, e.g. `1` = Main, `2` = Main 10).
    pub general_profile_idc: u8,
    pub general_profile_compatibility_flags: u32,
    /// 48-bit `general_constraint_indicator_flags`.
    pub general_constraint_indicator_flags: u64,
    /// `general_level_idc` (`30 * level`, e.g. `93` = Level 3.1, `120` = Level 4.0).
    pub general_level_idc: u8,
}

impl Default for HevcProfileTierLevel {
    fn default() -> Self {
        Self {
            general_profile_space: 0,
            general_tier_flag: HevcTier::Main,
            general_profile_idc: 1, // Main Profile
            general_profile_compatibility_flags: 0x6000_0000,
            general_constraint_indicator_flags: 0xB000_0000_0000,
            general_level_idc: 120, // Level 4.0
        }
    }
}

impl HevcProfileTierLevel {
    pub const fn profile_name(&self) -> &'static str {
        match self.general_profile_idc {
            1 => "Main",
            2 => "Main 10",
            3 => "Main Still Picture",
            4 => "Format Range Extensions",
            5 => "High Throughput",
            6 => "Multiview Main",
            7 => "Scalable Main",
            8 => "3D Main",
            9 => "Screen Content Coding",
            10 => "Scalable Format Range Extensions",
            11 => "High Throughput Screen Content Coding",
            _ => "Other",
        }
    }

    /// Format the canonical ISO/IEC 14496-15 Annex E.3 RFC 6381 codec parameter suffix
    /// (after `"hvc1."` or `"hev1."`, e.g. `"1.6.L120.B0"`).
    pub fn rfc6381_suffix(&self) -> String {
        let space_prefix = match self.general_profile_space {
            1 => "A",
            2 => "B",
            3 => "C",
            _ => "",
        };
        // ISO/IEC 14496-15 Annex E.3: `general_profile_compatibility_flags` has its 32 bits reversed
        // and formatted as hexadecimal without leading zeros.
        let reversed_compat = self.general_profile_compatibility_flags.reverse_bits();
        let tier_char = if self.general_tier_flag.is_high() {
            'H'
        } else {
            'L'
        };

        let mut out = format!(
            "{space_prefix}{}.{reversed_compat:X}.{tier_char}{}",
            self.general_profile_idc, self.general_level_idc
        );

        // Append up to 6 constraint bytes (MSB-first), omitting trailing zero bytes.
        let c = self.general_constraint_indicator_flags & 0xFFFF_FFFF_FFFF;
        let bytes = [
            ((c >> 40) & 0xFF) as u8,
            ((c >> 32) & 0xFF) as u8,
            ((c >> 24) & 0xFF) as u8,
            ((c >> 16) & 0xFF) as u8,
            ((c >> 8) & 0xFF) as u8,
            (c & 0xFF) as u8,
        ];
        if let Some(last_nz) = bytes.iter().rposition(|&b| b != 0) {
            for &b in &bytes[..=last_nz] {
                out.push_str(&format!(".{b:X}"));
            }
        }
        out
    }

    pub fn parse_rbsp(
        br: &mut MsbBitReader<'_>,
        max_num_sub_layers_minus1: u8,
    ) -> HevcCodecResult<Self> {
        if max_num_sub_layers_minus1 > 6 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "profile_tier_level",
                reason: format!("max_num_sub_layers_minus1 ({max_num_sub_layers_minus1}) > 6"),
            });
        }
        let general_profile_space = br.read_u8(2)?;
        let general_tier_flag = HevcTier::from_bool(br.read_bit()?);
        let general_profile_idc = br.read_u8(5)?;
        let general_profile_compatibility_flags = br.read_u32(32)?;
        let general_constraint_indicator_flags = br.read_bits(48)?;
        let general_level_idc = br.read_u8(8)?;

        let mut sub_profile_present = [false; 7];
        let mut sub_level_present = [false; 7];
        let sub_cnt = max_num_sub_layers_minus1 as usize;
        for i in 0..sub_cnt {
            sub_profile_present[i] = br.read_bit()?;
            sub_level_present[i] = br.read_bit()?;
        }
        if sub_cnt > 0 {
            for _ in sub_cnt..8 {
                let _reserved_zero_2bits = br.read_u8(2)?;
            }
        }
        for i in 0..sub_cnt {
            if sub_profile_present[i] {
                // 88 bits of sub_layer profile syntax
                let _ = br.read_bits(40)?;
                let _ = br.read_bits(48)?;
            }
            if sub_level_present[i] {
                let _ = br.read_u8(8)?;
            }
        }

        Ok(Self {
            general_profile_space,
            general_tier_flag,
            general_profile_idc,
            general_profile_compatibility_flags,
            general_constraint_indicator_flags,
            general_level_idc,
        })
    }

    pub fn write_rbsp(
        &self,
        bw: &mut MsbBitWriter,
        max_num_sub_layers_minus1: u8,
    ) -> HevcCodecResult<()> {
        bw.write_bits(2, u64::from(self.general_profile_space & 0x03))?;
        bw.write_bit(self.general_tier_flag.is_high());
        bw.write_bits(5, u64::from(self.general_profile_idc & 0x1F))?;
        bw.write_bits(32, u64::from(self.general_profile_compatibility_flags))?;
        bw.write_bits(
            48,
            self.general_constraint_indicator_flags & 0xFFFF_FFFF_FFFF,
        )?;
        bw.write_bits(8, u64::from(self.general_level_idc))?;

        let sub_cnt = max_num_sub_layers_minus1 as usize;
        for _ in 0..sub_cnt {
            bw.write_bit(false);
            bw.write_bit(false);
        }
        if sub_cnt > 0 {
            for _ in sub_cnt..8 {
                bw.write_bits(2, 0)?;
            }
        }
        Ok(())
    }
}
