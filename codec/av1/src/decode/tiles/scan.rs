//! AV1 §9.2 scan orders. A two-dimensional scan visits anti-diagonals,
//! alternating direction on squares. Rectangles keep the short axis first.
//! The coded extent on either axis never exceeds 32 samples.
use super::{tx_height, tx_width};

/// TX_CLASS_2D = 0, TX_CLASS_HORIZ = 1, TX_CLASS_VERT = 2.
pub fn tx_class(kind: u8) -> u8 {
    match kind {
        11 | 13 | 15 => 1,
        10 | 12 | 14 => 2,
        _ => 0,
    }
}

const fn scans<const N: usize>(w: usize, h: usize) -> [[u16; N]; 3] {
    let mut result = [[0; N]; 3];
    let mut index = 0;
    let mut sum = 0;
    while sum < w + h - 1 {
        let first = sum.saturating_sub(h - 1);
        let last = if sum < w { sum } else { w - 1 };
        let descending = h > w || (h == w && sum % 2 == 1);
        let mut i = first;
        while i <= last {
            let x = if descending { last + first - i } else { i };
            result[0][index] = ((sum - x) * w + x) as u16;
            result[1][index] = ((index % h) * w + index / h) as u16;
            result[2][index] = index as u16;
            index += 1;
            i += 1;
        }
        sum += 1;
    }
    result
}

/// Map scan positions to compact raster indices within a coded transform.
pub fn scan(size: u8, kind: u8) -> &'static [u16] {
    let class = tx_class(kind) as usize;
    macro_rules! order {
        ($w:literal, $h:literal) => {{
            static ORDER: [[u16; $w * $h]; 3] = scans($w, $h);
            &ORDER[class]
        }};
    }
    match (tx_width(size).min(32), tx_height(size).min(32)) {
        (4, 4) => order!(4, 4),
        (8, 8) => order!(8, 8),
        (16, 16) => order!(16, 16),
        (32, 32) => order!(32, 32),
        (4, 8) => order!(4, 8),
        (8, 4) => order!(8, 4),
        (8, 16) => order!(8, 16),
        (16, 8) => order!(16, 8),
        (16, 32) => order!(16, 32),
        (32, 16) => order!(32, 16),
        (4, 16) => order!(4, 16),
        (16, 4) => order!(16, 4),
        (8, 32) => order!(8, 32),
        (32, 8) => order!(32, 8),
        _ => unreachable!("unknown transform size"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_matches_normative_prefixes_and_compact_extents() {
        assert_eq!(
            scan(0, 0),
            &[0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15]
        );
        assert_eq!(&scan(5, 0)[..8], &[0, 1, 4, 2, 5, 8, 3, 6]);
        assert_eq!(&scan(6, 0)[..8], &[0, 8, 1, 16, 9, 2, 24, 17]);
        assert_eq!(&scan(0, 10)[..4], &[0, 1, 2, 3]);
        assert_eq!(&scan(0, 11)[..4], &[0, 4, 8, 12]);
        assert_eq!(scan(17, 0).len(), 512);
        assert_eq!(scan(4, 0).len(), 1024);
        for size in 0..19 {
            for kind in [0, 10, 11] {
                let mut order = scan(size, kind).to_vec();
                order.sort_unstable();
                assert!(order.iter().enumerate().all(|(i, &v)| i == v as usize));
            }
        }
    }
}
