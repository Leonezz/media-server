//! RFC 8656 TURN Error Codes.

pub const FORBIDDEN: u16 = 403;
pub const ALLOCATION_MISMATCH: u16 = 437;
pub const ADDRESS_FAMILY_NOT_SUPPORTED: u16 = 440;
pub const WRONG_CREDENTIALS: u16 = 441;
pub const UNSUPPORTED_TRANSPORT_PROTOCOL: u16 = 442;
pub const PEER_ADDRESS_FAMILY_MISMATCH: u16 = 443;
pub const CONNECTION_ALREADY_EXISTS: u16 = 446;
pub const CONNECTION_TIMEOUT_OR_FAILURE: u16 = 447;
pub const ALLOCATION_QUOTA_REACHED: u16 = 486;
pub const INSUFFICIENT_CAPACITY: u16 = 508;

pub fn default_reason_phrase(code: u16) -> &'static str {
    match code {
        FORBIDDEN => "Forbidden",
        ALLOCATION_MISMATCH => "Allocation Mismatch",
        ADDRESS_FAMILY_NOT_SUPPORTED => "Address Family not Supported",
        WRONG_CREDENTIALS => "Wrong Credentials",
        UNSUPPORTED_TRANSPORT_PROTOCOL => "Unsupported Transport Protocol",
        PEER_ADDRESS_FAMILY_MISMATCH => "Peer Address Family Mismatch",
        CONNECTION_ALREADY_EXISTS => "Connection Already Exists",
        CONNECTION_TIMEOUT_OR_FAILURE => "Connection Timeout or Failure",
        ALLOCATION_QUOTA_REACHED => "Allocation Quota Reached",
        INSUFFICIENT_CAPACITY => "Insufficient Capacity",
        _ => stun_formats::error_codes::default_reason_phrase(code),
    }
}
