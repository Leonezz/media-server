//! RFC 8489 §14.8 STUN Error Codes.

pub const ERROR_CODE_TRY_ALTERNATE: u16 = 300;
pub const ERROR_CODE_BAD_REQUEST: u16 = 400;
pub const ERROR_CODE_UNAUTHENTICATED: u16 = 401;
pub const ERROR_CODE_FORBIDDEN: u16 = 403;
pub const ERROR_CODE_UNKNOWN_ATTRIBUTE: u16 = 420;
pub const ERROR_CODE_STALE_NONCE: u16 = 438;
pub const ERROR_CODE_ROLE_CONFLICT: u16 = 487;
pub const ERROR_CODE_SERVER_ERROR: u16 = 500;

pub fn default_reason_phrase(code: u16) -> &'static str {
    match code {
        ERROR_CODE_TRY_ALTERNATE => "Try Alternate",
        ERROR_CODE_BAD_REQUEST => "Bad Request",
        ERROR_CODE_UNAUTHENTICATED => "Unauthenticated",
        ERROR_CODE_FORBIDDEN => "Forbidden",
        ERROR_CODE_UNKNOWN_ATTRIBUTE => "Unknown Attribute",
        ERROR_CODE_STALE_NONCE => "Stale Nonce",
        ERROR_CODE_ROLE_CONFLICT => "Role Conflict",
        ERROR_CODE_SERVER_ERROR => "Server Error",
        _ => "Error",
    }
}
