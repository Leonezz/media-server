//! RFC 8489 Session Traversal Utilities for NAT (STUN) & RFC 8445 (ICE) attributes.

pub mod attributes;
pub mod builder;
pub mod error_codes;
pub mod errors;
pub mod header;
pub mod message;
pub mod methods;

pub const STUN_URI_SCHEMA: &str = "stun";
pub const STUN_URI_SCHEMA_SECURE: &str = "stuns";
