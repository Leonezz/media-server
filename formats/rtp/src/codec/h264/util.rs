pub fn don_diff(m: u16, n: u16) -> i64 {
    if m == n {
        return 0;
    }

    if (m < n) && (n - m) < 32768 {
        return n as i64 - m as i64;
    }

    if (m > n) && (m - n) >= 32768 {
        return 65536 - m as i64 + n as i64;
    }

    if (m < n) && (n - m) >= 32768 {
        return -(m as i64 + 65536 - n as i64);
    }

    if (m > n) && (m - n) < 32768 {
        return -(m as i64 - n as i64);
    }

    unreachable!()
}
