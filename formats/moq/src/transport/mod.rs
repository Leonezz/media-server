pub mod data_streams;
pub mod error_codes;
pub mod kvp;
pub mod messages;
pub mod params;

/// Two non-contiguous chunks with a clonable cursor for WireDecode tests.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct SplitBytes<'a>(pub &'a [u8], pub &'a [u8]);

#[cfg(test)]
impl bytes::Buf for SplitBytes<'_> {
    fn remaining(&self) -> usize {
        self.0.len() + self.1.len()
    }

    fn chunk(&self) -> &[u8] {
        if self.0.is_empty() { self.1 } else { self.0 }
    }

    fn advance(&mut self, cnt: usize) {
        let first = self.0.len().min(cnt);
        self.0 = &self.0[first..];
        self.1 = &self.1[cnt - first..];
    }
}
