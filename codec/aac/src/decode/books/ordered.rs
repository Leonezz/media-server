//! Non-canonical prefix codes shared by parametric stereo and MPEG
//! Surround. Rows follow lexicographic bit-string order. Each prefix
//! denotes an aligned interval in a left-justified word. Check that all
//! intervals meet exactly and cover the word space at compile time.
pub(in crate::decode) type Book<T> = &'static [Entry<T>];
#[derive(Clone, Copy)]
pub(in crate::decode) struct Entry<T> {
    start: u32,
    pub width: u32,
    pub symbol: T,
}

pub(in crate::decode) fn lookup<T: Copy>(book: Book<T>, word: u32) -> &'static Entry<T> {
    &book[book.partition_point(|e| e.start <= word) - 1]
}

pub(in crate::decode) const fn intervals<T: Copy, const N: usize>(
    rows: [(u32, T); N],
) -> [Entry<T>; N] {
    let mut entries = [Entry {
        start: 0,
        width: 0,
        symbol: rows[0].1,
    }; N];
    let mut start = 0_u64;
    let mut i = 0;
    while i < N {
        let (width, symbol) = rows[i];
        // Input::lookahead has at least 25 usable bits at any offset.
        assert!(width > 0 && width <= 25);
        let step = 1_u64 << (32 - width);
        assert!(start.is_multiple_of(step) && start < (1_u64 << 32));
        entries[i] = Entry {
            start: start as u32,
            width,
            symbol,
        };
        start += step;
        i += 1;
    }
    assert!(start == 1_u64 << 32);
    entries
}
