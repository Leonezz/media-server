//! VP9 Bitstream Specification §6.2 Uncompressed Header parser & header writer.

use std::num::NonZeroU32;

use codec_vp8::vpcc::{VpBitDepth, VpChromaSubsampling, VpProfile};
use wire_codec::{
    BitRead, BitWrite, MsbBitReader, MsbBitWriter,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use crate::errors::{Vp9CodecError, Vp9CodecResult};

/// Normative 2-bit `frame_marker` at the start of every VP9 frame (`0b10` = `2`, §6.2).
pub const VP9_FRAME_MARKER: u8 = 0b10;

/// Normative 3-byte `frame_sync_code` in VP9 keyframe and intra-only headers (`0x49 0x83 0x42`, §6.2.1).
pub const VP9_FRAME_SYNC_CODE: [u8; 3] = [0x49, 0x83, 0x42];

/// Normative VP9 coding profile (`0..=3`, §6.2).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Vp9Profile {
    /// Profile 0: `8-bit` sample depth, `4:2:0` chroma subsampling only.
    #[default]
    Profile0 = 0,
    /// Profile 1: `8-bit` sample depth, `4:2:2` / `4:4:4` / `4:4:0`.
    Profile1 = 1,
    /// Profile 2: `10-bit` or `12-bit` sample depth, `4:2:0` chroma subsampling only.
    Profile2 = 2,
    /// Profile 3: `10-bit` or `12-bit` sample depth, `4:2:2` / `4:4:4` / `4:4:0`.
    Profile3 = 3,
}

impl Vp9Profile {
    pub fn try_from_u8(val: u8) -> Vp9CodecResult<Self> {
        match val {
            0 => Ok(Self::Profile0),
            1 => Ok(Self::Profile1),
            2 => Ok(Self::Profile2),
            3 => Ok(Self::Profile3),
            other => Err(Vp9CodecError::InvalidProfile(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn is_high_bit_depth(self) -> bool {
        matches!(self, Self::Profile2 | Self::Profile3)
    }

    #[inline]
    pub const fn allows_non_420(self) -> bool {
        matches!(self, Self::Profile1 | Self::Profile3)
    }
}

impl TryFrom<u8> for Vp9Profile {
    type Error = Vp9CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Vp9Profile> for u8 {
    #[inline]
    fn from(profile: Vp9Profile) -> Self {
        profile.as_u8()
    }
}

impl From<VpProfile> for Vp9Profile {
    #[inline]
    fn from(p: VpProfile) -> Self {
        match p {
            VpProfile::Profile0 => Self::Profile0,
            VpProfile::Profile1 => Self::Profile1,
            VpProfile::Profile2 => Self::Profile2,
            VpProfile::Profile3 => Self::Profile3,
        }
    }
}

impl From<Vp9Profile> for VpProfile {
    #[inline]
    fn from(p: Vp9Profile) -> Self {
        match p {
            Vp9Profile::Profile0 => Self::Profile0,
            Vp9Profile::Profile1 => Self::Profile1,
            Vp9Profile::Profile2 => Self::Profile2,
            Vp9Profile::Profile3 => Self::Profile3,
        }
    }
}

/// VP9 coded frame prediction type (`0` = `KeyFrame`, `1` = `NonKeyFrame`, §6.2).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9FrameType {
    KeyFrame = 0,
    NonKeyFrame = 1,
}

impl Vp9FrameType {
    #[inline]
    pub const fn is_keyframe(self) -> bool {
        matches!(self, Self::KeyFrame)
    }
}

/// VP9 §6.2.2 `color_space` 3-bit enumeration.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9ColorSpace {
    #[default]
    Unknown = 0,
    Bt601 = 1,
    Bt709 = 2,
    Smpte170 = 3,
    Smpte240 = 4,
    Bt2020 = 5,
    Reserved = 6,
    Srgb = 7,
}

impl Vp9ColorSpace {
    #[inline]
    pub const fn from_3bits(bits: u8) -> Self {
        match bits & 0x07 {
            0 => Self::Unknown,
            1 => Self::Bt601,
            2 => Self::Bt709,
            3 => Self::Smpte170,
            4 => Self::Smpte240,
            5 => Self::Bt2020,
            6 => Self::Reserved,
            _ => Self::Srgb,
        }
    }

    pub const fn try_from_u8(val: u8) -> Vp9CodecResult<Self> {
        match val {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Bt601),
            2 => Ok(Self::Bt709),
            3 => Ok(Self::Smpte170),
            4 => Ok(Self::Smpte240),
            5 => Ok(Self::Bt2020),
            6 => Ok(Self::Reserved),
            7 => Ok(Self::Srgb),
            other => Err(Vp9CodecError::InvalidColorSpace(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Map VP9 `color_space` to ISO/IEC 23091-2 CICP `(colour_primaries, transfer_characteristics, matrix_coefficients)`.
    pub const fn to_cicp_triplet(
        self,
    ) -> (
        CicpColorPrimaries,
        CicpTransferCharacteristics,
        CicpMatrixCoefficients,
    ) {
        match self {
            Self::Bt601 | Self::Smpte170 => (
                CicpColorPrimaries::Bt601,
                CicpTransferCharacteristics::Bt601,
                CicpMatrixCoefficients::Bt601,
            ),
            Self::Bt709 => (
                CicpColorPrimaries::Bt709,
                CicpTransferCharacteristics::Bt709,
                CicpMatrixCoefficients::Bt709,
            ),
            Self::Smpte240 => (
                CicpColorPrimaries::Smpte240,
                CicpTransferCharacteristics::Smpte240,
                CicpMatrixCoefficients::Smpte240,
            ),
            Self::Bt2020 => (
                CicpColorPrimaries::Bt2020,
                CicpTransferCharacteristics::Bt2020_10Bit,
                CicpMatrixCoefficients::Bt2020Ncl,
            ),
            Self::Srgb => (
                CicpColorPrimaries::Bt709,
                CicpTransferCharacteristics::Srgb,
                CicpMatrixCoefficients::Identity,
            ),
            Self::Unknown | Self::Reserved => (
                CicpColorPrimaries::Unspecified,
                CicpTransferCharacteristics::Unspecified,
                CicpMatrixCoefficients::Unspecified,
            ),
        }
    }
}

impl TryFrom<u8> for Vp9ColorSpace {
    type Error = Vp9CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Vp9ColorSpace> for u8 {
    #[inline]
    fn from(cs: Vp9ColorSpace) -> Self {
        cs.as_u8()
    }
}

/// VP9 §6.2.2 `color_range` flag (`0` = Studio swing, `1` = Full swing).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9ColorRange {
    #[default]
    StudioSwing = 0,
    FullSwing = 1,
}

impl Vp9ColorRange {
    #[inline]
    pub const fn from_bool(full: bool) -> Self {
        if full {
            Self::FullSwing
        } else {
            Self::StudioSwing
        }
    }

    #[inline]
    pub const fn is_full_range(self) -> bool {
        matches!(self, Self::FullSwing)
    }
}

/// Parsed VP9 §6.2.2 `color_config()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9ColorConfig {
    pub bit_depth: VpBitDepth,
    pub color_space: Vp9ColorSpace,
    pub color_range: Vp9ColorRange,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
}

impl Default for Vp9ColorConfig {
    fn default() -> Self {
        Self {
            bit_depth: VpBitDepth::Bit8,
            color_space: Vp9ColorSpace::Unknown,
            color_range: Vp9ColorRange::StudioSwing,
            subsampling_x: true,
            subsampling_y: true,
        }
    }
}

impl Vp9ColorConfig {
    /// Map `(subsampling_x, subsampling_y)` to `VPCodecConfigurationRecord` [`VpChromaSubsampling`].
    #[inline]
    pub const fn vpcc_chroma_subsampling(&self) -> VpChromaSubsampling {
        match (self.subsampling_x, self.subsampling_y) {
            (true, true) => VpChromaSubsampling::Yuv420Vertical,
            (true, false) => VpChromaSubsampling::Yuv422,
            (false, false) => VpChromaSubsampling::Yuv444,
            // 4:4:0 has no distinct 3-bit code in WebM vpcC v1; map to 4:2:2
            (false, true) => VpChromaSubsampling::Yuv422,
        }
    }
}

/// Resolution and color metadata carried by a VP9 keyframe or intra-only frame (§6.2.1–§6.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9IntraFrameInfo {
    pub color_config: Vp9ColorConfig,
    /// Coded width in pixels (`1..=65536`).
    pub width: NonZeroU32,
    /// Coded height in pixels (`1..=65536`).
    pub height: NonZeroU32,
    /// Display render width in pixels (`1..=65536`).
    pub render_width: NonZeroU32,
    /// Display render height in pixels (`1..=65536`).
    pub render_height: NonZeroU32,
}

/// Concrete VP9 uncompressed header variants (§6.2), making invalid field combinations unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9FrameHeaderKind {
    /// `show_existing_frame == 1`: outputs reference buffer `frame_to_show_map_idx` (`0..=7`) directly.
    ShowExistingFrame { frame_to_show_map_idx: u8 },
    /// `frame_type == KEY_FRAME` (`0`): independent sync point carrying `color_config` and dimensions.
    KeyFrame {
        show_frame: bool,
        error_resilient_mode: bool,
        info: Vp9IntraFrameInfo,
    },
    /// `frame_type == NON_KEY_FRAME` (`1`) with `intra_only == 1` (`show_frame == 0`).
    IntraOnly {
        error_resilient_mode: bool,
        refresh_frame_flags: u8,
        info: Vp9IntraFrameInfo,
    },
    /// `frame_type == NON_KEY_FRAME` (`1`) with `intra_only == 0` (predicted interframe).
    InterFrame {
        show_frame: bool,
        error_resilient_mode: bool,
    },
}

/// Parsed VP9 §6.2 uncompressed frame header summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9FrameHeader {
    pub profile: Vp9Profile,
    pub kind: Vp9FrameHeaderKind,
}

impl Vp9FrameHeader {
    /// Inspect the leading uncompressed header of a single VP9 raw frame in O(1) without allocating.
    pub fn inspect(raw: &[u8]) -> Vp9CodecResult<Self> {
        if raw.is_empty() {
            return Err(Vp9CodecError::EmptyFrame);
        }
        let mut br = MsbBitReader::new(raw);
        let marker = br.read_u8(2)?;
        if marker != VP9_FRAME_MARKER {
            return Err(Vp9CodecError::InvalidFrameMarker(marker));
        }
        let profile_low = u8::from(br.read_bit()?);
        let profile_high = u8::from(br.read_bit()?);
        let profile = Vp9Profile::try_from_u8((profile_high << 1) | profile_low)?;
        if profile == Vp9Profile::Profile3 && br.read_bit()? {
            return Err(Vp9CodecError::NonZeroReservedBit {
                context: "profile 3 reserved_zero",
            });
        }

        if br.read_bit()? {
            let idx = br.read_u8(3)?;
            return Ok(Self {
                profile,
                kind: Vp9FrameHeaderKind::ShowExistingFrame {
                    frame_to_show_map_idx: idx,
                },
            });
        }

        let is_non_key = br.read_bit()?;
        let show_frame = br.read_bit()?;
        let error_resilient_mode = br.read_bit()?;

        if !is_non_key {
            verify_sync_code(&mut br)?;
            let color_config = read_color_config(&mut br, profile)?;
            let (width, height, render_width, render_height) = read_frame_and_render_size(&mut br)?;
            return Ok(Self {
                profile,
                kind: Vp9FrameHeaderKind::KeyFrame {
                    show_frame,
                    error_resilient_mode,
                    info: Vp9IntraFrameInfo {
                        color_config,
                        width,
                        height,
                        render_width,
                        render_height,
                    },
                },
            });
        }

        let intra_only = if !show_frame { br.read_bit()? } else { false };
        if !error_resilient_mode {
            let _reset_frame_context = br.read_u8(2)?;
        }

        if intra_only {
            verify_sync_code(&mut br)?;
            let color_config = if profile != Vp9Profile::Profile0 {
                read_color_config(&mut br, profile)?
            } else {
                Vp9ColorConfig {
                    bit_depth: VpBitDepth::Bit8,
                    color_space: Vp9ColorSpace::Bt601,
                    color_range: Vp9ColorRange::StudioSwing,
                    subsampling_x: true,
                    subsampling_y: true,
                }
            };
            let refresh_frame_flags = br.read_u8(8)?;
            let (width, height, render_width, render_height) = read_frame_and_render_size(&mut br)?;
            return Ok(Self {
                profile,
                kind: Vp9FrameHeaderKind::IntraOnly {
                    error_resilient_mode,
                    refresh_frame_flags,
                    info: Vp9IntraFrameInfo {
                        color_config,
                        width,
                        height,
                        render_width,
                        render_height,
                    },
                },
            });
        }

        Ok(Self {
            profile,
            kind: Vp9FrameHeaderKind::InterFrame {
                show_frame,
                error_resilient_mode,
            },
        })
    }

    #[inline]
    pub const fn is_keyframe(&self) -> bool {
        matches!(self.kind, Vp9FrameHeaderKind::KeyFrame { .. })
    }

    #[inline]
    pub const fn intra_info(&self) -> Option<&Vp9IntraFrameInfo> {
        match &self.kind {
            Vp9FrameHeaderKind::KeyFrame { info, .. }
            | Vp9FrameHeaderKind::IntraOnly { info, .. } => Some(info),
            _ => None,
        }
    }

    /// Encode this header prefix into bytes (padded to byte alignment with `payload_tail`),
    /// useful for constructing normative VP9 bitstream test vectors.
    pub fn encode_prefix_with_tail(&self, payload_tail: &[u8]) -> Vp9CodecResult<Vec<u8>> {
        let mut bw = MsbBitWriter::with_capacity(16 + payload_tail.len());
        bw.write_bits(2, u64::from(VP9_FRAME_MARKER))?;
        let p = self.profile.as_u8();
        bw.write_bit((p & 0x01) != 0);
        bw.write_bit(((p >> 1) & 0x01) != 0);
        if self.profile == Vp9Profile::Profile3 {
            bw.write_bit(false);
        }
        match &self.kind {
            Vp9FrameHeaderKind::ShowExistingFrame {
                frame_to_show_map_idx,
            } => {
                bw.write_bit(true);
                bw.write_bits(3, u64::from(*frame_to_show_map_idx & 0x07))?;
            }
            Vp9FrameHeaderKind::KeyFrame {
                show_frame,
                error_resilient_mode,
                info,
            } => {
                bw.write_bit(false);
                bw.write_bit(false); // KEY_FRAME = 0
                bw.write_bit(*show_frame);
                bw.write_bit(*error_resilient_mode);
                write_sync_code(&mut bw)?;
                write_color_config(&mut bw, self.profile, &info.color_config)?;
                write_frame_and_render_size(&mut bw, info)?;
            }
            Vp9FrameHeaderKind::IntraOnly {
                error_resilient_mode,
                refresh_frame_flags,
                info,
            } => {
                bw.write_bit(false);
                bw.write_bit(true); // NON_KEY_FRAME = 1
                bw.write_bit(false); // show_frame = 0 (required for intra_only)
                bw.write_bit(*error_resilient_mode);
                bw.write_bit(true); // intra_only = 1
                if !*error_resilient_mode {
                    bw.write_bits(2, 0)?;
                }
                write_sync_code(&mut bw)?;
                if self.profile != Vp9Profile::Profile0 {
                    write_color_config(&mut bw, self.profile, &info.color_config)?;
                }
                bw.write_bits(8, u64::from(*refresh_frame_flags))?;
                write_frame_and_render_size(&mut bw, info)?;
            }
            Vp9FrameHeaderKind::InterFrame {
                show_frame,
                error_resilient_mode,
            } => {
                bw.write_bit(false);
                bw.write_bit(true); // NON_KEY_FRAME = 1
                bw.write_bit(*show_frame);
                bw.write_bit(*error_resilient_mode);
                if !*show_frame {
                    bw.write_bit(false); // intra_only = 0
                }
                if !*error_resilient_mode {
                    bw.write_bits(2, 0)?;
                }
            }
        }
        let mut out = bw.into_vec();
        out.extend_from_slice(payload_tail);
        Ok(out)
    }
}

fn verify_sync_code(br: &mut MsbBitReader<'_>) -> Vp9CodecResult<()> {
    let s0 = br.read_u8(8)?;
    let s1 = br.read_u8(8)?;
    let s2 = br.read_u8(8)?;
    if [s0, s1, s2] != VP9_FRAME_SYNC_CODE {
        return Err(Vp9CodecError::InvalidSyncCode(s0, s1, s2));
    }
    Ok(())
}

fn write_sync_code(bw: &mut MsbBitWriter) -> Vp9CodecResult<()> {
    bw.write_bytes(&VP9_FRAME_SYNC_CODE)?;
    Ok(())
}

fn read_color_config(
    br: &mut MsbBitReader<'_>,
    profile: Vp9Profile,
) -> Vp9CodecResult<Vp9ColorConfig> {
    let bit_depth = if profile.is_high_bit_depth() {
        if br.read_bit()? {
            VpBitDepth::Bit12
        } else {
            VpBitDepth::Bit10
        }
    } else {
        VpBitDepth::Bit8
    };
    let color_space = Vp9ColorSpace::from_3bits(br.read_u8(3)?);
    if color_space != Vp9ColorSpace::Srgb {
        let color_range = Vp9ColorRange::from_bool(br.read_bit()?);
        let (subsampling_x, subsampling_y) = if profile.allows_non_420() {
            let sx = br.read_bit()?;
            let sy = br.read_bit()?;
            if br.read_bit()? {
                return Err(Vp9CodecError::NonZeroReservedBit {
                    context: "color_config non-sRGB reserved_zero",
                });
            }
            (sx, sy)
        } else {
            (true, true)
        };
        Ok(Vp9ColorConfig {
            bit_depth,
            color_space,
            color_range,
            subsampling_x,
            subsampling_y,
        })
    } else {
        if !profile.allows_non_420() {
            return Err(Vp9CodecError::InvalidSrgbProfile(profile.as_u8()));
        }
        if br.read_bit()? {
            return Err(Vp9CodecError::NonZeroReservedBit {
                context: "color_config sRGB reserved_zero",
            });
        }
        Ok(Vp9ColorConfig {
            bit_depth,
            color_space,
            color_range: Vp9ColorRange::FullSwing,
            subsampling_x: false,
            subsampling_y: false,
        })
    }
}

fn write_color_config(
    bw: &mut MsbBitWriter,
    profile: Vp9Profile,
    cc: &Vp9ColorConfig,
) -> Vp9CodecResult<()> {
    if profile.is_high_bit_depth() {
        bw.write_bit(cc.bit_depth == VpBitDepth::Bit12);
    }
    bw.write_bits(3, u64::from(cc.color_space.as_u8()))?;
    if cc.color_space != Vp9ColorSpace::Srgb {
        bw.write_bit(cc.color_range.is_full_range());
        if profile.allows_non_420() {
            bw.write_bit(cc.subsampling_x);
            bw.write_bit(cc.subsampling_y);
            bw.write_bit(false);
        }
    } else {
        if !profile.allows_non_420() {
            return Err(Vp9CodecError::InvalidSrgbProfile(profile.as_u8()));
        }
        bw.write_bit(false);
    }
    Ok(())
}

fn read_frame_and_render_size(
    br: &mut MsbBitReader<'_>,
) -> Vp9CodecResult<(NonZeroU32, NonZeroU32, NonZeroU32, NonZeroU32)> {
    let w = NonZeroU32::new(u32::from(br.read_u16(16)?) + 1).unwrap();
    let h = NonZeroU32::new(u32::from(br.read_u16(16)?) + 1).unwrap();
    let (rw, rh) = if br.read_bit()? {
        let rw = NonZeroU32::new(u32::from(br.read_u16(16)?) + 1).unwrap();
        let rh = NonZeroU32::new(u32::from(br.read_u16(16)?) + 1).unwrap();
        (rw, rh)
    } else {
        (w, h)
    };
    Ok((w, h, rw, rh))
}

fn write_frame_and_render_size(
    bw: &mut MsbBitWriter,
    info: &Vp9IntraFrameInfo,
) -> Vp9CodecResult<()> {
    bw.write_bits(16, u64::from((info.width.get() - 1) as u16))?;
    bw.write_bits(16, u64::from((info.height.get() - 1) as u16))?;
    let diff = info.render_width != info.width || info.render_height != info.height;
    bw.write_bit(diff);
    if diff {
        bw.write_bits(16, u64::from((info.render_width.get() - 1) as u16))?;
        bw.write_bits(16, u64::from((info.render_height.get() - 1) as u16))?;
    }
    Ok(())
}
