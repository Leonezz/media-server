//! Strong-typed Zero-I/O wire formats for IETF Media over QUIC (`MOQT`, `MSF`, `LOC`)
//! and stateless HTTP/3 WebTransport framing.

pub mod codec_id;
pub mod errors;
pub mod loc;
pub mod msf;
pub mod primitives;
pub mod transport;
pub mod varint;
pub mod webtransport;

#[cfg(test)]
mod tests;
