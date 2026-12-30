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

/// TURN assignments in the shared STUN method registry (RFC 8656 and RFC 6062).
pub mod turn {
    use super::StunMethod;

    pub const ALLOCATE: StunMethod = StunMethod::from_code::<0x0003>();
    pub const REFRESH: StunMethod = StunMethod::from_code::<0x0004>();
    pub const SEND: StunMethod = StunMethod::from_code::<0x0006>();
    pub const DATA: StunMethod = StunMethod::from_code::<0x0007>();
    pub const CREATE_PERMISSION: StunMethod = StunMethod::from_code::<0x0008>();
    pub const CHANNEL_BIND: StunMethod = StunMethod::from_code::<0x0009>();
    // RFC 6062 TCP relay methods.
    pub const CONNECT: StunMethod = StunMethod::from_code::<0x000A>();
    pub const CONNECTION_BIND: StunMethod = StunMethod::from_code::<0x000B>();
    pub const CONNECTION_ATTEMPT: StunMethod = StunMethod::from_code::<0x000C>();
}
