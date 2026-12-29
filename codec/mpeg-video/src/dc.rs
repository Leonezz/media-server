//! DC symbol size and the half-range differential mapping shared by MPEG
//! video. The VLC tables and any marker bits belong to the selected grammar.
use std::borrow::Cow;
use wire_codec::InspectLabel;

/// DC codebook selected by the block's colour component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Luma,
    Chroma,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DcSize(pub(crate) u8);

impl InspectLabel for DcSize {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(format!("{} bits", self.0).into())
    }
}

impl DcSize {
    /// ISO/IEC 14496-2 Table B.15 and H.262 §7.2.1. Both grammars
    /// bound the width to at most twelve bits before reading the value.
    pub(crate) fn difference(self, raw: u16) -> i16 {
        let range = 1_i16 << self.0;
        let raw = raw as i16;
        if raw >= range / 2 {
            raw
        } else {
            raw + 1 - range
        }
    }
}
