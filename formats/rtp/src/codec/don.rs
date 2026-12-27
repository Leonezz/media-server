/// RFC 6184 §5.5 and RFC 9328 §4.4 resolve the half-cycle tie by
/// comparing the raw numbers. A wrapping subtraction cast to i16
/// incorrectly gives a negative delta for 0x8000 → 0.
pub(super) fn don_diff(previous: u16, current: u16) -> i64 {
    const MODULUS: i64 = 1 << u16::BITS;
    let delta = i64::from(current) - i64::from(previous);
    if delta >= MODULUS / 2 {
        delta - MODULUS
    } else if delta <= -MODULUS / 2 {
        delta + MODULUS
    } else {
        delta
    }
}
