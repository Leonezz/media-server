//! Extensible 12-bit STUN method value type (RFC 8489 / RFC 8656).

use std::fmt;

use crate::errors::StunMessageError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StunMethod(u16);

impl StunMethod {
    /// RFC 8489 Binding method (0x0001).
    pub const BINDING: Self = Self(0x0001);

    pub const fn try_new(raw: u16) -> Result<Self, StunMessageError> {
        if raw <= 0x0FFF {
            Ok(Self(raw))
        } else {
            Err(StunMessageError::InvalidMethod(raw))
        }
    }

    /// Protocol constants are checked at compile time.
    pub const fn from_code<const CODE: u16>() -> Self {
        const {
            assert!(CODE <= 0x0FFF);
        }
        Self(CODE)
    }

    pub(crate) const fn from_wire(bits: u16) -> Self {
        Self(bits & 0x0FFF)
    }

    pub const fn as_u16(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for StunMethod {
    type Error = StunMessageError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::try_new(value)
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
