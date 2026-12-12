use super::{AuHeader, AuHeaderSection};

impl AuHeader {
    // Each field is at most 64 bits, plus up to three flags.
    pub fn bits_len(&self) -> u16 {
        let layout = self.layout;
        let delta_bits =
            |width, present| u16::from(width != 0) + if present { u16::from(width) } else { 0 };
        u16::from(layout.size)
            + u16::from(layout.index_width(self.position))
            + delta_bits(layout.cts, self.cts_delta.is_some())
            + delta_bits(layout.dts, self.dts_delta.is_some())
            + u16::from(layout.rap)
            + u16::from(layout.state)
    }
}

impl AuHeaderSection {
    pub fn encoded_len(&self) -> usize {
        2 + usize::from(self.au_headers_length).div_ceil(8)
    }
}
