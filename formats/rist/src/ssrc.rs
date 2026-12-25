//! VSF TR-06-1 SSRC LSB rule: primary RTP uses even SSRCs (`LSB = 0`),
//! retransmitted RTP packets set `LSB = 1`.

#[inline]
pub const fn original_ssrc(ssrc: u32) -> u32 {
    ssrc & !1
}

#[inline]
pub const fn retransmit_ssrc(ssrc: u32) -> u32 {
    ssrc | 1
}

#[inline]
pub const fn is_retransmitted_ssrc(ssrc: u32) -> bool {
    (ssrc & 1) != 0
}
