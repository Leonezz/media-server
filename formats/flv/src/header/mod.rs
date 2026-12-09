use wire_codec::WireSchema;

pub mod reader;
pub mod writer;

///
/// 0                   1                   2                   3
/// 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |       F       |       L       |       V       |    Version    |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | Reserved|a|r|v|                  data_offset                  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |               |
/// +-+-+-+-+-+-+-+-+
#[derive(Debug, WireSchema)]
#[wire(name = "flv_header")]
#[wire_scope(type_flags)]
#[wire_transient(type_flags_reserved_5bits)]
#[wire_transient(type_flags_reserved_1bit)]
pub struct FLVHeader {
    flv_marker: [u8; 3], // should always be flv
    flv_version: u8,     // flv version
    // reserved: 5 bits,       // should be 0
    has_audio: bool, // 1 means there are audio tags
    // type_flags_reserved: bits, // should be 0
    has_video: bool, // 1 means there are video tags
    #[wire(unit = "bytes")]
    data_offset: u32, // serves as header bytes length
}

impl FLVHeader {
    pub fn new(has_audio: bool, has_video: bool) -> Self {
        Self {
            flv_marker: *b"FLV",
            flv_version: 1,
            has_audio,
            has_video,
            data_offset: 9,
        }
    }
}
