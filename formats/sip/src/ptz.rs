//! GB/T 28181 8-byte PTZ command (`DeviceControl` / `PTZCmd`) encoder and decoder.

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::errors::{SipFormatError, SipFormatResult};

pub const PTZ_SYNC_BYTE: u8 = 0xA5;
pub const PTZ_CMD_LEN: usize = 8;
const VERSION: u8 = 0;
const NIBBLE_MASK: u8 = 0x0f;
const ADDRESS_MAX: u16 = 0x0fff;
const VERSION_CHECK: u8 =
    ((PTZ_SYNC_BYTE >> 4) + (PTZ_SYNC_BYTE & NIBBLE_MASK) + VERSION) & NIBBLE_MASK;
const VERSION_BYTE: u8 = (VERSION << 4) | VERSION_CHECK;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GbPtzAction {
    Stop,
    PanLeft {
        speed: u8,
    },
    PanRight {
        speed: u8,
    },
    TiltUp {
        speed: u8,
    },
    TiltDown {
        speed: u8,
    },
    PanTilt {
        pan: i8,
        tilt: i8,
        pan_speed: u8,
        tilt_speed: u8,
    },
    ZoomIn {
        speed: u8,
    },
    ZoomOut {
        speed: u8,
    },
    FocusNear {
        speed: u8,
    },
    FocusFar {
        speed: u8,
    },
    IrisOpen {
        speed: u8,
    },
    IrisClose {
        speed: u8,
    },
    SetPreset {
        preset: u8,
    },
    CallPreset {
        preset: u8,
    },
    DeletePreset {
        preset: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
enum CommandCode {
    Stop = 0x00,
    PanRight = 0x01,
    PanLeft = 0x02,
    TiltDown = 0x04,
    RightDown = 0x05,
    LeftDown = 0x06,
    TiltUp = 0x08,
    RightUp = 0x09,
    LeftUp = 0x0A,
    ZoomIn = 0x10,
    ZoomOut = 0x20,
    FocusFar = 0x41,
    FocusNear = 0x42,
    IrisOpen = 0x44,
    IrisClose = 0x48,
    SetPreset = 0x81,
    CallPreset = 0x82,
    DeletePreset = 0x83,
}
impl TryFrom<u8> for CommandCode {
    type Error = SipFormatError;

    fn try_from(value: u8) -> SipFormatResult<Self> {
        match value {
            0x00 => Ok(Self::Stop),
            0x01 => Ok(Self::PanRight),
            0x02 => Ok(Self::PanLeft),
            0x04 => Ok(Self::TiltDown),
            0x05 => Ok(Self::RightDown),
            0x06 => Ok(Self::LeftDown),
            0x08 => Ok(Self::TiltUp),
            0x09 => Ok(Self::RightUp),
            0x0A => Ok(Self::LeftUp),
            0x10 => Ok(Self::ZoomIn),
            0x20 => Ok(Self::ZoomOut),
            0x41 => Ok(Self::FocusFar),
            0x42 => Ok(Self::FocusNear),
            0x44 => Ok(Self::IrisOpen),
            0x48 => Ok(Self::IrisClose),
            0x81 => Ok(Self::SetPreset),
            0x82 => Ok(Self::CallPreset),
            0x83 => Ok(Self::DeletePreset),
            _ => Err(invalid("unsupported or contradictory PTZ command code")),
        }
    }
}

fn invalid(reason: &'static str) -> SipFormatError {
    SipFormatError::InvalidPtz { reason }
}

/// Validated GB/T 28181 Table A.3 control word. Keeping the physical data
/// octets also preserves unused arguments when a received word is relayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name="gb_ptz_command", spec=media_standards::GB_T_28181_2022,syntax="Table A.3")]
#[wire_transient(sync, hex, doc = "Fixed PTZ synchronization byte 0xA5.")]
#[wire_scope(version_byte, doc = "Protocol version and its check nibble.")]
#[wire_transient(version, doc = "The supported version is always zero.")]
#[wire_transient(version_check, doc = "Check nibble of the fixed sync and version.")]
#[wire_scope(
    data_three,
    doc = "Zoom speed and high address bits in the last data octet."
)]
#[wire_transient(checksum, hex, doc = "Modulo 256 sum of the first seven bytes.")]
pub struct GbPtzCommand {
    /// Low eight bits of the addressed device number.
    address_low: u8,
    /// Direction, lens or auxiliary operation code.
    command: CommandCode,
    /// First operation argument, including horizontal speed for a pan.
    data_one: u8,
    /// Second operation argument, including vertical speed for a tilt.
    data_two: u8,
    /// Four-bit lens zoom speed.
    zoom_speed: u8,
    /// High four bits of the device address.
    address_high: u8,
}

impl GbPtzCommand {
    pub fn try_new(address: u16, action: GbPtzAction) -> SipFormatResult<Self> {
        if address > ADDRESS_MAX {
            return Err(invalid("PTZ address exceeds 12 bits"));
        }
        use CommandCode as Code;
        let (command, data_one, data_two, zoom_speed) = match action {
            GbPtzAction::Stop => (Code::Stop, 0, 0, 0),
            GbPtzAction::PanLeft { speed } => (Code::PanLeft, speed, 0, 0),
            GbPtzAction::PanRight { speed } => (Code::PanRight, speed, 0, 0),
            GbPtzAction::TiltUp { speed } => (Code::TiltUp, 0, speed, 0),
            GbPtzAction::TiltDown { speed } => (Code::TiltDown, 0, speed, 0),
            GbPtzAction::PanTilt {
                pan,
                tilt,
                pan_speed,
                tilt_speed,
            } => {
                let code = match (pan, tilt) {
                    (1, 1) => Code::RightUp,
                    (1, -1) => Code::RightDown,
                    (-1, 1) => Code::LeftUp,
                    (-1, -1) => Code::LeftDown,
                    _ => {
                        return Err(invalid(
                            "combined pan and tilt require two signed unit directions",
                        ));
                    }
                };
                (code, pan_speed, tilt_speed, 0)
            }
            GbPtzAction::ZoomIn { speed } => (Code::ZoomIn, 0, 0, speed),
            GbPtzAction::ZoomOut { speed } => (Code::ZoomOut, 0, 0, speed),
            GbPtzAction::FocusFar { speed } => (Code::FocusFar, speed, 0, 0),
            GbPtzAction::FocusNear { speed } => (Code::FocusNear, speed, 0, 0),
            GbPtzAction::IrisOpen { speed } => (Code::IrisOpen, 0, speed, 0),
            GbPtzAction::IrisClose { speed } => (Code::IrisClose, 0, speed, 0),
            GbPtzAction::SetPreset { preset } => (Code::SetPreset, 0, preset, 0),
            GbPtzAction::CallPreset { preset } => (Code::CallPreset, 0, preset, 0),
            GbPtzAction::DeletePreset { preset } => (Code::DeletePreset, 0, preset, 0),
        };
        if zoom_speed > NIBBLE_MASK {
            return Err(invalid("PTZ zoom speed exceeds four bits"));
        }
        let [address_high, address_low] = address.to_be_bytes();
        Ok(Self {
            address_low,
            address_high,
            command,
            data_one,
            data_two,
            zoom_speed,
        })
    }

    pub fn address(self) -> u16 {
        u16::from_be_bytes([self.address_high, self.address_low])
    }

    pub fn action(self) -> GbPtzAction {
        use CommandCode as Code;
        match self.command {
            Code::Stop => GbPtzAction::Stop,
            Code::PanRight => GbPtzAction::PanRight {
                speed: self.data_one,
            },
            Code::PanLeft => GbPtzAction::PanLeft {
                speed: self.data_one,
            },
            Code::TiltDown => GbPtzAction::TiltDown {
                speed: self.data_two,
            },
            Code::TiltUp => GbPtzAction::TiltUp {
                speed: self.data_two,
            },
            Code::LeftUp | Code::RightUp | Code::LeftDown | Code::RightDown => {
                GbPtzAction::PanTilt {
                    pan: if matches!(self.command, Code::RightUp | Code::RightDown) {
                        1
                    } else {
                        -1
                    },
                    tilt: if matches!(self.command, Code::LeftUp | Code::RightUp) {
                        1
                    } else {
                        -1
                    },
                    pan_speed: self.data_one,
                    tilt_speed: self.data_two,
                }
            }
            Code::ZoomIn => GbPtzAction::ZoomIn {
                speed: self.zoom_speed,
            },
            Code::ZoomOut => GbPtzAction::ZoomOut {
                speed: self.zoom_speed,
            },
            Code::FocusFar => GbPtzAction::FocusFar {
                speed: self.data_one,
            },
            Code::FocusNear => GbPtzAction::FocusNear {
                speed: self.data_one,
            },
            Code::IrisOpen => GbPtzAction::IrisOpen {
                speed: self.data_two,
            },
            Code::IrisClose => GbPtzAction::IrisClose {
                speed: self.data_two,
            },
            Code::SetPreset => GbPtzAction::SetPreset {
                preset: self.data_two,
            },
            Code::CallPreset => GbPtzAction::CallPreset {
                preset: self.data_two,
            },
            Code::DeletePreset => GbPtzAction::DeletePreset {
                preset: self.data_two,
            },
        }
    }

    pub fn to_bytes(self) -> [u8; PTZ_CMD_LEN] {
        let mut b = [
            PTZ_SYNC_BYTE,
            VERSION_BYTE,
            self.address_low,
            self.command as u8,
            self.data_one,
            self.data_two,
            (self.zoom_speed << 4) | self.address_high,
            0,
        ];
        b[PTZ_CMD_LEN - 1] = ptz_checksum(&b[..PTZ_CMD_LEN - 1]);
        b
    }

    pub fn to_hex(self) -> String {
        let b = self.to_bytes();
        let mut s = String::with_capacity(PTZ_CMD_LEN * 2);
        for byte in b {
            use std::fmt::Write;
            let _ = write!(&mut s, "{byte:02X}");
        }
        s
    }

    pub fn from_bytes(bytes: &[u8]) -> SipFormatResult<Self> {
        Self::decode_exact(bytes)
    }

    pub fn from_hex(hex: &str) -> SipFormatResult<Self> {
        Self::from_bytes(&Self::hex_bytes(hex)?)
    }

    pub(super) fn hex_bytes(hex: &str) -> SipFormatResult<[u8; PTZ_CMD_LEN]> {
        let s = hex.trim();
        if s.len() != PTZ_CMD_LEN * 2 || !s.is_ascii() {
            return Err(SipFormatError::InvalidPtz {
                reason: "expected 16 hex characters",
            });
        }
        let mut bytes = [0u8; PTZ_CMD_LEN];
        for (i, slot) in bytes.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| {
                SipFormatError::InvalidPtz {
                    reason: "invalid hex digit",
                }
            })?;
        }
        Ok(bytes)
    }
}

impl WireInspect for GbPtzCommand {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        c.try_map_u8(f.sync, |v| {
            (v == PTZ_SYNC_BYTE)
                .then_some(())
                .ok_or(invalid("invalid PTZ sync byte"))
        })?;
        c.msb_fields::<1, _, _, _, _>(f.version_byte, |b| {
            b.try_map_bits(f.version, 4, |v| {
                (v == u64::from(VERSION))
                    .then_some(())
                    .ok_or(invalid("unsupported PTZ version nibble"))
            })?;
            b.try_map_bits(f.version_check, 4, |v| {
                (v == u64::from(VERSION_CHECK))
                    .then_some(())
                    .ok_or(invalid("invalid PTZ version check nibble"))
            })
        })?;
        let address_low = c.u8(f.address_low)?;
        let command = c.try_map_u8(f.command, CommandCode::try_from)?;
        let data_one = c.u8(f.data_one)?;
        let data_two = c.u8(f.data_two)?;
        let (zoom_speed, address_high) = c.msb_fields::<1, _, _, _, _>(f.data_three, |b| {
            Ok::<_, SipFormatError>((b.u8_bits(f.zoom_speed, 4)?, b.u8_bits(f.address_high, 4)?))
        })?;
        let word = Self {
            address_low,
            command,
            data_one,
            data_two,
            zoom_speed,
            address_high,
        };
        let expected = word.to_bytes()[PTZ_CMD_LEN - 1];
        c.try_map_u8(f.checksum, |v| {
            (v == expected)
                .then_some(())
                .ok_or(invalid("checksum mismatch"))
        })?;
        Ok(word)
    }
}

impl WireDecode for GbPtzCommand {
    type Error = SipFormatError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> SipFormatResult<Self> {
        Self::decode_wire(c)
    }
}

impl WireEncode for GbPtzCommand {
    type Error = SipFormatError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> SipFormatResult<()> {
        w.write_slice(&self.to_bytes());
        Ok(())
    }
    fn encoded_size_hint(&self) -> usize {
        PTZ_CMD_LEN
    }
}

#[inline]
pub fn ptz_checksum(first_seven: &[u8]) -> u8 {
    first_seven.iter().fold(0u8, |acc, &x| acc.wrapping_add(x))
}
