//! RFC 8656 TURN STUN Methods.

use stun_formats::methods::StunMethod;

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
