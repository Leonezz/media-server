//! GB/T 28181 8-byte PTZ command (`DeviceControl` / `PTZCmd`) encoder and decoder.

use crate::errors::{SipFormatError, SipFormatResult};

pub const PTZ_SYNC_BYTE: u8 = 0xA5;
pub const PTZ_CMD_LEN: usize = 8;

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

/// Validated GB/T 28181 Table A.3 8-byte PTZ control word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GbPtzCommand {
    pub address: u16,
    pub action: GbPtzAction,
}

impl GbPtzCommand {
    pub fn to_bytes(self) -> [u8; PTZ_CMD_LEN] {
        let mut b = [0u8; PTZ_CMD_LEN];
        b[0] = PTZ_SYNC_BYTE;
        // Version = 0, check = ((b[0] >> 4) + (b[0] & 0x0F) + (b[1] >> 4)) & 0x0F (0x0F for A5 0x).
        b[1] = 0x0F;
        b[2] = (self.address & 0xFF) as u8;
        let addr_hi = ((self.address >> 8) & 0x0F) as u8;
        match self.action {
            GbPtzAction::Stop => {
                b[3] = 0x00;
            }
            GbPtzAction::PanLeft { speed } => {
                b[3] = 0x02;
                b[4] = speed;
            }
            GbPtzAction::PanRight { speed } => {
                b[3] = 0x01;
                b[4] = speed;
            }
            GbPtzAction::TiltUp { speed } => {
                b[3] = 0x08;
                b[5] = speed;
            }
            GbPtzAction::TiltDown { speed } => {
                b[3] = 0x04;
                b[5] = speed;
            }
            GbPtzAction::PanTilt {
                pan,
                tilt,
                pan_speed,
                tilt_speed,
            } => {
                if pan > 0 {
                    b[3] |= 0x01;
                } else if pan < 0 {
                    b[3] |= 0x02;
                }
                if tilt > 0 {
                    b[3] |= 0x08;
                } else if tilt < 0 {
                    b[3] |= 0x04;
                }
                b[4] = pan_speed;
                b[5] = tilt_speed;
            }
            GbPtzAction::ZoomIn { speed } => {
                b[3] = 0x10;
                b[6] = ((speed & 0x0F) << 4) | addr_hi;
            }
            GbPtzAction::ZoomOut { speed } => {
                b[3] = 0x20;
                b[6] = ((speed & 0x0F) << 4) | addr_hi;
            }
            GbPtzAction::FocusFar { speed } => {
                b[3] = 0x41;
                b[4] = speed;
            }
            GbPtzAction::FocusNear { speed } => {
                b[3] = 0x42;
                b[4] = speed;
            }
            GbPtzAction::IrisOpen { speed } => {
                b[3] = 0x44;
                b[5] = speed;
            }
            GbPtzAction::IrisClose { speed } => {
                b[3] = 0x48;
                b[5] = speed;
            }
            GbPtzAction::SetPreset { preset } => {
                b[3] = 0x81;
                b[5] = preset;
            }
            GbPtzAction::CallPreset { preset } => {
                b[3] = 0x82;
                b[5] = preset;
            }
            GbPtzAction::DeletePreset { preset } => {
                b[3] = 0x83;
                b[5] = preset;
            }
        }
        if !matches!(
            self.action,
            GbPtzAction::ZoomIn { .. } | GbPtzAction::ZoomOut { .. }
        ) {
            b[6] = addr_hi;
        }
        b[7] = ptz_checksum(&b[..7]);
        b
    }

    pub fn to_hex(self) -> String {
        let b = self.to_bytes();
        let mut s = String::with_capacity(16);
        for byte in b {
            use std::fmt::Write;
            let _ = write!(&mut s, "{byte:02X}");
        }
        s
    }

    pub fn from_bytes(bytes: &[u8]) -> SipFormatResult<Self> {
        let b: &[u8; PTZ_CMD_LEN] = bytes.try_into().map_err(|_| SipFormatError::InvalidPtz {
            reason: "expected 8 bytes",
        })?;
        if b[0] != PTZ_SYNC_BYTE {
            return Err(SipFormatError::InvalidPtz {
                reason: "invalid sync byte (expected 0xA5)",
            });
        }
        if (b[1] >> 4) != 0 {
            return Err(SipFormatError::InvalidPtz {
                reason: "unsupported PTZ version nibble",
            });
        }
        let expected_chk = ptz_checksum(&b[..7]);
        if b[7] != expected_chk {
            return Err(SipFormatError::InvalidPtz {
                reason: "checksum mismatch",
            });
        }
        let address = u16::from(b[2]) | (u16::from(b[6] & 0x0F) << 8);
        let action = match b[3] {
            0x00 => GbPtzAction::Stop,
            0x01 => GbPtzAction::PanRight { speed: b[4] },
            0x02 => GbPtzAction::PanLeft { speed: b[4] },
            0x08 => GbPtzAction::TiltUp { speed: b[5] },
            0x04 => GbPtzAction::TiltDown { speed: b[5] },
            0x10 => GbPtzAction::ZoomIn { speed: b[6] >> 4 },
            0x20 => GbPtzAction::ZoomOut { speed: b[6] >> 4 },
            0x41 => GbPtzAction::FocusFar { speed: b[4] },
            0x42 => GbPtzAction::FocusNear { speed: b[4] },
            0x44 => GbPtzAction::IrisOpen { speed: b[5] },
            0x48 => GbPtzAction::IrisClose { speed: b[5] },
            0x81 => GbPtzAction::SetPreset { preset: b[5] },
            0x82 => GbPtzAction::CallPreset { preset: b[5] },
            0x83 => GbPtzAction::DeletePreset { preset: b[5] },
            cmd if (cmd & 0x0F) != 0 && (cmd & 0xF0) == 0 => {
                let pan = if (cmd & 0x01) != 0 {
                    1
                } else if (cmd & 0x02) != 0 {
                    -1
                } else {
                    0
                };
                let tilt = if (cmd & 0x08) != 0 {
                    1
                } else if (cmd & 0x04) != 0 {
                    -1
                } else {
                    0
                };
                GbPtzAction::PanTilt {
                    pan,
                    tilt,
                    pan_speed: b[4],
                    tilt_speed: b[5],
                }
            }
            _ => {
                return Err(SipFormatError::InvalidPtz {
                    reason: "unsupported PTZ command code",
                });
            }
        };
        Ok(Self { address, action })
    }

    pub fn from_hex(hex: &str) -> SipFormatResult<Self> {
        let s = hex.trim();
        if s.len() != 16 || !s.is_ascii() {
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
        Self::from_bytes(&bytes)
    }
}

#[inline]
pub fn ptz_checksum(first_seven: &[u8]) -> u8 {
    first_seven.iter().fold(0u8, |acc, &x| acc.wrapping_add(x))
}
