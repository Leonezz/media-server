//! VTM 24.0 H.274 §8.28, ID 7. SEI payload type and size included.
//! These two strings are evidence only. No network or model access.
pub const BASE:&[u8]=b"\xd2\x39\x00\x01\x11\x40tag:example.org,2026:nn\0urn:example:filter\0\xcb\x6a\xd8\x40\x21\x88\xcc\x01\x00\xe0";
pub const ACTIVE: &[u8] = &[211, 3, 0x10, 0xc5, 0x10];
