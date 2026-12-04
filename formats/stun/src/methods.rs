//! Extensible 12-bit STUN method value type (RFC 8489 / RFC 8656).

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StunMethod(pub u16);

impl StunMethod {
    /// RFC 8489 Binding method (0x0001).
    pub const BINDING: Self = Self(0x0001);

    pub const fn new(raw: u16) -> Self {
        Self(raw & 0x0FFF)
    }

    pub const fn as_u16(self) -> u16 {
        self.0
    }
}

impl From<u16> for StunMethod {
    fn from(value: u16) -> Self {
        Self::new(value)
    }
}

impl From<StunMethod> for u16 {
    fn from(value: StunMethod) -> Self {
        value.0
    }
}

impl fmt::Display for StunMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::BINDING => write!(f, "Binding(0x0001)"),
            Self(v) => write!(f, "Method(0x{:04x})", v),
        }
    }
}
