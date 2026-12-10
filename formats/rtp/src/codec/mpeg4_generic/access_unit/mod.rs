use super::au_header::AuHeader;
use std::fmt;
use tokio_util::{
    bytes::{Bytes, BytesMut},
    either::Either,
};
use wire_codec::WireSchema;
pub mod packet_size;
pub mod reader;
pub mod writer;
#[derive(WireSchema)]
#[wire(name = "access_unit")]
pub struct AccessUnit {
    #[wire(skip)]
    pub header: AuHeader,
    pub body: Bytes,

    #[wire(skip)]
    pub presentation_timestamp_ms: u32,
}

impl fmt::Debug for AccessUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "au_header: {:?}, body len: {}, timestamp: {}",
            self.header,
            self.body.len(),
            self.presentation_timestamp_ms
        )
    }
}

#[derive(Debug, WireSchema)]
#[wire(name = "access_unit_fragment")]
pub struct AccessUnitFragment {
    #[wire(skip)]
    pub header: AuHeader,
    pub body: BytesMut,

    #[wire(skip)]
    pub timestamp: u32,
}
impl AccessUnitFragment {
    pub fn complete(self) -> AccessUnit {
        AccessUnit {
            header: self.header,
            body: self.body.freeze(),

            presentation_timestamp_ms: self.timestamp,
        }
    }
}

/// ```text
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |AU(1)                                                          |
/// +                                                               |
/// |                                                               |
/// |               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |               |AU(2)                                          |
/// +-+-+-+-+-+-+-+-+                                               |
/// |                                                               |
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               | AU(n)                         |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |AU(n) continued|
/// |-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, WireSchema)]
#[wire(name = "access_unit_section")]
#[wire_scope(fragment)]
#[wire_scope(access_unit)]
pub struct AccessUnitSection {
    #[wire(skip)]
    pub access_units_or_fragment: Either<Vec<AccessUnit>, AccessUnitFragment>,
}
