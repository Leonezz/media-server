//! RFC 7983 first-byte demultiplexing for STUN / DTLS / RTP+RTCP on a single UDP or ICE-TCP port.

/// Packet classification per RFC 7983 Section 7.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemuxKind {
    /// First byte in `0..=3`: STUN (RFC 8489).
    Stun,
    /// First byte in `20..=63`: DTLS (RFC 6347 / RFC 9147).
    Dtls,
    /// First byte in `128..=191`: RTP or RTCP (RFC 3550 / RFC 5761).
    RtpOrRtcp,
    /// Any other first byte or empty datagram.
    Unknown,
}

#[inline]
pub fn demux_packet(buf: &[u8]) -> DemuxKind {
    match buf.first().copied() {
        Some(0..=3) => DemuxKind::Stun,
        Some(20..=63) => DemuxKind::Dtls,
        Some(128..=191) => DemuxKind::RtpOrRtcp,
        _ => DemuxKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rfc7983_demux() {
        assert_eq!(demux_packet(&[]), DemuxKind::Unknown);
        assert_eq!(demux_packet(&[0x00, 0x01]), DemuxKind::Stun);
        assert_eq!(demux_packet(&[0x01, 0x01]), DemuxKind::Stun);
        assert_eq!(demux_packet(&[22, 0xfe, 0xfd]), DemuxKind::Dtls);
        assert_eq!(demux_packet(&[0x80, 96]), DemuxKind::RtpOrRtcp);
        assert_eq!(demux_packet(&[0x80, 200]), DemuxKind::RtpOrRtcp);
        assert_eq!(demux_packet(&[0x40, 0x01]), DemuxKind::Unknown);
    }
}
