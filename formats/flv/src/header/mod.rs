use wire_codec::WireSchema;

pub mod reader;
pub mod writer;

wire_codec::value_table! {
    FileVersions, "flv.file_version", media_standards::FLV_10_1, "Annex E.2",
    [
        (Exact(FLVHeader::VERSION as u64), Assigned, "FLV1", "Version 1 of the FLV file format."),
    ]
}

/// FLV file signature, track flags and byte offset of the data.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "flv_header", spec = media_standards::FLV_10_1, syntax = "Annex E.2")]
#[wire_scope(
    type_flags,
    doc = "MSB-first bitfield byte combining reserved bits with the audio and video presence flags."
)]
#[wire_transient(
    type_flags_reserved_5bits,
    domain = Reserved,
    doc = "Five high bits reserved as zero in the FLV TypeFlags byte."
)]
#[wire_transient(
    type_flags_reserved_1bit,
    domain = Reserved,
    doc = "Bit reserved as zero between the FLV audio and video flags."
)]
pub struct FLVHeader {
    /// 3-byte ASCII file signature identifying an FLV stream ("FLV").
    #[wire(domain = Fixed, constraint = "Annex E.2", note = "Must be the three bytes FLV.")]
    flv_marker: [u8; 3],
    /// FLV container format version byte (1 for standard FLV).
    #[wire(values = FileVersions)]
    flv_version: u8, // flv version
    // reserved: 5 bits,       // should be 0
    /// Set if the stream contains audio tags, clear if it contains none.
    #[wire(domain = Flag)]
    has_audio: bool, // 1 means there are audio tags
    // type_flags_reserved: bits, // should be 0
    /// Set if the stream contains video tags, clear if it contains none.
    #[wire(domain = Flag)]
    has_video: bool, // 1 means there are video tags
    /// Offset from the start of the file to the first PreviousTagSize.
    #[wire(domain = Numeric, unit = "bytes")]
    data_offset: u32, // serves as header bytes length
}

impl FLVHeader {
    pub const LEN: usize = 9;
    const VERSION: u8 = 1;

    pub fn new(has_audio: bool, has_video: bool) -> Self {
        Self {
            flv_marker: *b"FLV",
            flv_version: Self::VERSION,
            has_audio,
            has_video,
            data_offset: Self::LEN as u32,
        }
    }

    #[inline]
    pub const fn version(&self) -> u8 {
        self.flv_version
    }

    #[inline]
    pub const fn has_audio(&self) -> bool {
        self.has_audio
    }

    #[inline]
    pub const fn has_video(&self) -> bool {
        self.has_video
    }

    #[inline]
    pub const fn data_offset(&self) -> u32 {
        self.data_offset
    }
}
