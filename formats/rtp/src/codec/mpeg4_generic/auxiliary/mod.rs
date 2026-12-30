use bytes::Bytes;
use wire_codec::WireSchema;

pub mod packet_size;
pub mod reader;
pub mod writer;

/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+- .. -+-+-+-+-+-+-+-+-+
/// | auxiliary-data-size |   auxiliary-data   | . padding bits  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+- .. -+-+-+-+-+-+-+-+-+
#[derive(Debug, WireSchema)]
#[wire(name = "auxiliary_data", spec = media_standards::RFC3640, syntax = "3.2.2")]
pub struct AuxiliaryData {
    /// Bit length of the auxiliary data, stored in auxiliaryDataSizeLength bits at the start of the section.
    #[wire(domain = Numeric)]
    pub auxiliary_data_size: u64,
    /// Remaining bytes of the auxiliary data payload and its trailing byte-alignment padding bits.
    #[wire(domain = Opaque)]
    pub data: Bytes,
}
