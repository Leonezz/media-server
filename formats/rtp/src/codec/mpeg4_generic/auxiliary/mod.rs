use tokio_util::bytes::Bytes;
use wire_codec::WireSchema;

pub mod packet_size;
pub mod reader;
pub mod writer;

/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+- .. -+-+-+-+-+-+-+-+-+
/// | auxiliary-data-size |   auxiliary-data   | . padding bits  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+- .. -+-+-+-+-+-+-+-+-+
#[derive(Debug, WireSchema)]
#[wire(name = "auxiliary_data")]
pub struct AuxiliaryData {
    pub auxiliary_data_size: u64,
    pub data: Bytes,
}
