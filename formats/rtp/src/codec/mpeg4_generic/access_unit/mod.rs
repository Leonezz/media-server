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
#[wire(name = "access_unit", spec = media_standards::RFC3640, syntax = "3.2.3")]
pub struct AccessUnit {
    #[wire(skip)]
    pub header: AuHeader,
    pub body: Bytes,

    #[wire(skip)]
    pub rtp_timestamp: u32,
}

impl fmt::Debug for AccessUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "au_header: {:?}, body len: {}, timestamp: {}",
            self.header,
            self.body.len(),
            self.rtp_timestamp
        )
    }
}

#[derive(Debug, WireSchema)]
#[wire(name = "access_unit_fragment", spec = media_standards::RFC3640, syntax = "3.2.3.1")]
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

            rtp_timestamp: self.timestamp,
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
#[wire(name = "access_unit_section", spec = media_standards::RFC3640, syntax = "3.2.3")]
#[wire_scope(fragment)]
#[wire_scope(access_unit)]
pub struct AccessUnitSection {
    #[wire(skip)]
    pub access_units_or_fragment: Either<Vec<AccessUnit>, AccessUnitFragment>,
}
