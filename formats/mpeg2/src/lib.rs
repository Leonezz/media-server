//! ISO/IEC 13818-1 PES syntax common to program streams and transport streams.
//! Outer record boundaries, including the zero-length video exception, belong
//! to the enclosing container.

use wire_codec::{
    BitCursor, ByteCursor, ByteWriter, InspectLabel, InspectValues, ScopeTarget, ValueInfo,
    ValueTable, WireCodecError, WireSchema,
};

pub const PES_START_CODE_PREFIX: [u8; 3] = [0, 0, 1];
pub const TIMESTAMP_33_MAX: u64 = (1u64 << 33) - 1;
pub const TIMESCALE: u64 = 90_000;
pub const MODULO_33: i128 = 1i128 << 33;
pub const HALF_MODULO_33: i128 = MODULO_33 / 2;

/// Signed difference in the half-open interval [-2^32, 2^32).
pub fn signed_mod33_diff(a: u64, b: u64) -> i128 {
    let delta = i128::from(a & TIMESTAMP_33_MAX) - i128::from(b & TIMESTAMP_33_MAX);
    (delta + HALF_MODULO_33).rem_euclid(MODULO_33) - HALF_MODULO_33
}

/// One conversion at the output boundary, rounded to the nearest 90 kHz tick.
pub fn ns_to_ticks_mod33(ns: u64, base_ticks: u64) -> Timestamp33 {
    const NS_PER_SECOND: u128 = 1_000_000_000;
    let ticks = (u128::from(ns) * u128::from(TIMESCALE) + NS_PER_SECOND / 2) / NS_PER_SECOND;
    Timestamp33::new_masked((ticks + u128::from(base_ticks)) as u64)
}

/// Container preroll policy has already been applied by the caller.
pub fn nonnegative_ticks_to_ns(ticks: i128) -> Option<u64> {
    let nanos = u128::try_from(ticks).ok()?.checked_mul(1_000_000_000)? / u128::from(TIMESCALE);
    u64::try_from(nanos).ok()
}

pub mod stream_id {
    /// System-header selector for an individual extended stream (Table 2-40).
    pub const SYSTEM_EXTENSION: u8 = 0xB7;
    pub const SYSTEM_ALL_AUDIO: u8 = 0xB8;
    pub const SYSTEM_ALL_VIDEO: u8 = 0xB9;
    pub const PROGRAM_END: u8 = 0xB9;
    pub const PACK_HEADER: u8 = 0xBA;
    pub const SYSTEM_HEADER: u8 = 0xBB;
    pub const PROGRAM_STREAM_MAP: u8 = 0xBC;
    pub const PRIVATE_STREAM_1: u8 = 0xBD;
    pub const PADDING_STREAM: u8 = 0xBE;
    pub const PRIVATE_STREAM_2: u8 = 0xBF;
    pub const AUDIO_MIN: u8 = 0xC0;
    pub const AUDIO_MAX: u8 = 0xDF;
    pub const VIDEO_MIN: u8 = 0xE0;
    pub const VIDEO_MAX: u8 = 0xEF;
    pub const ECM_STREAM: u8 = 0xF0;
    pub const EMM_STREAM: u8 = 0xF1;
    pub const DSMCC_STREAM: u8 = 0xF2;
    pub const H222_TYPE_E: u8 = 0xF8;
    /// PES stream whose identity is completed by the stream ID extension.
    pub const EXTENDED_STREAM_ID: u8 = 0xFD;
    pub const PROGRAM_STREAM_DIRECTORY: u8 = 0xFF;

    pub const fn is_video(id: u8) -> bool {
        id >= VIDEO_MIN && id <= VIDEO_MAX
    }

    /// ISO/IEC 13818-1 Table 2-21.
    #[inline]
    pub const fn has_optional_pes_header(id: u8) -> bool {
        !matches!(
            id,
            PROGRAM_STREAM_MAP
                | PADDING_STREAM
                | PRIVATE_STREAM_2
                | ECM_STREAM
                | EMM_STREAM
                | PROGRAM_STREAM_DIRECTORY
                | DSMCC_STREAM
                | H222_TYPE_E
        )
    }
}

/// ISO/IEC 13818-1 stream types shared by program and transport stream maps.
/// Profile-specific private assignments stay in their respective formats.
pub mod stream_type {
    pub const MPEG1_VIDEO: u8 = 0x01;
    pub const MPEG2_VIDEO: u8 = 0x02;
    pub const MPEG1_AUDIO: u8 = 0x03;
    pub const MPEG2_AUDIO: u8 = 0x04;
    pub const PRIVATE_SECTIONS: u8 = 0x05;
    pub const PES_PRIVATE_DATA: u8 = 0x06;
    pub const AAC_ADTS: u8 = 0x0F;
    pub const MPEG4_VIDEO: u8 = 0x10;
    pub const AAC_LATM: u8 = 0x11;
    pub const TIMED_METADATA: u8 = 0x15;
    pub const AVC: u8 = 0x1B;
    pub const HEVC: u8 = 0x24;
    /// A complete stream or a temporal sub-bitstream with TemporalId 0.
    pub const VVC: u8 = 0x33;
    /// Additional temporal sublayers requiring the associated sub-bitstream.
    pub const VVC_TEMPORAL_SUBSET: u8 = 0x34;
}

wire_codec::value_table! {
    /// MPEG-2 Systems stream type assignments. The carrier determines applicability.
    pub StreamType, "mpeg2.stream_type", media_standards::H222_0_V9, "Table 2-34",
    [
        (Exact(0x00), Reserved, "Reserved", "Reserved by ITU-T and ISO/IEC."),
        (Exact(stream_type::MPEG1_VIDEO as u64), Assigned, "MPEG-1 video", "ISO/IEC 11172-2 coded video."),
        (Exact(stream_type::MPEG2_VIDEO as u64), Assigned, "MPEG-2 video", "H.262 video or a constrained parameter MPEG-1 video stream."),
        (Exact(stream_type::MPEG1_AUDIO as u64), Assigned, "MPEG-1 audio", "ISO/IEC 11172-3 coded audio."),
        (Exact(stream_type::MPEG2_AUDIO as u64), Assigned, "MPEG-2 audio", "ISO/IEC 13818-3 coded audio."),
        (Exact(stream_type::PRIVATE_SECTIONS as u64), Assigned, "Private sections", "Private data in MPEG-2 sections."),
        (Exact(stream_type::PES_PRIVATE_DATA as u64), Assigned, "Private PES data", "Private PES payload whose format may be identified by descriptors."),
        (Exact(0x07), Assigned, "MHEG", "ISO/IEC 13522 multimedia and hypermedia information."),
        (Exact(0x08), Assigned, "DSM-CC", "Command and control data defined in H.222.0 Annex A."),
        (Exact(0x09), Assigned, "H.222.1", "ITU-T H.222.1 data."),
        (Exact(0x0A), Assigned, "DSM-CC type A", "ISO/IEC 13818-6 type A data."),
        (Exact(0x0B), Assigned, "DSM-CC type B", "ISO/IEC 13818-6 type B data."),
        (Exact(0x0C), Assigned, "DSM-CC type C", "ISO/IEC 13818-6 type C data."),
        (Exact(0x0D), Assigned, "DSM-CC type D", "ISO/IEC 13818-6 type D data."),
        (Exact(0x0E), Assigned, "Auxiliary stream", "MPEG-2 Systems auxiliary data."),
        (Exact(stream_type::AAC_ADTS as u64), Assigned, "AAC ADTS", "MPEG-2 AAC with ADTS framing."),
        (Exact(stream_type::MPEG4_VIDEO as u64), Assigned, "MPEG-4 Visual", "ISO/IEC 14496-2 coded video."),
        (Exact(stream_type::AAC_LATM as u64), Assigned, "MPEG-4 audio LATM", "ISO/IEC 14496-3 audio with LATM framing."),
        (Exact(0x12), Assigned, "SL or M4Mux in PES", "MPEG-4 Systems packets carried in PES."),
        (Exact(0x13), Assigned, "SL or M4Mux in sections", "MPEG-4 Systems packets carried in ISO/IEC 14496 sections."),
        (Exact(0x14), Assigned, "Synchronized download", "ISO/IEC 13818-6 synchronized download protocol."),
        (Exact(stream_type::TIMED_METADATA as u64), Assigned, "Metadata in PES", "Metadata transported in PES packets."),
        (Exact(0x16), Assigned, "Metadata sections", "Metadata with metadata section framing."),
        (Exact(0x17), Assigned, "Data carousel metadata", "Metadata in a DSM-CC data carousel."),
        (Exact(0x18), Assigned, "Object carousel metadata", "Metadata in a DSM-CC object carousel."),
        (Exact(0x19), Assigned, "Synchronized download metadata", "Metadata delivered by DSM-CC synchronized download."),
        (Exact(0x1A), Assigned, "MPEG-2 IPMP", "Intellectual property management and protection according to ISO/IEC 13818-11."),
        (Exact(stream_type::AVC as u64), Assigned, "AVC", "H.264 video, including compatible base layers and sub-bitstreams."),
        (Exact(0x1C), Assigned, "MPEG-4 audio", "ISO/IEC 14496-3 audio without additional transport framing."),
        (Exact(0x1D), Assigned, "MPEG-4 text", "ISO/IEC 14496-17 streaming text."),
        (Exact(0x1E), Assigned, "Auxiliary video", "ISO/IEC 23002-3 auxiliary pictures."),
        (Exact(0x1F), Assigned, "SVC", "Scalable extension sub-bitstream of AVC."),
        (Exact(0x20), Assigned, "MVC", "Multiview extension sub-bitstream of AVC."),
        (Exact(0x21), Assigned, "JPEG 2000", "Video coded according to ITU-T T.800."),
        (Exact(0x22), Assigned, "MPEG-2 additional view", "Additional stereoscopic view coded as H.262."),
        (Exact(0x23), Assigned, "AVC additional view", "Additional stereoscopic view coded as H.264."),
        (Exact(stream_type::HEVC as u64), Assigned, "HEVC", "H.265 video or a temporal sub-bitstream."),
        (Exact(0x25), Assigned, "HEVC temporal subset", "Additional temporal sublayers of HEVC video."),
        (Exact(0x26), Assigned, "MVCD", "Multiview video with depth sub-bitstream of AVC."),
        (Exact(0x27), Assigned, "TEMI", "Timeline and external media information."),
        (Exact(0x28), Assigned, "HEVC Annex G enhancement", "Enhancement sub-partition including temporal layer zero."),
        (Exact(0x29), Assigned, "HEVC Annex G temporal enhancement", "Temporal enhancement sub-partition under H.265 Annex G."),
        (Exact(0x2A), Assigned, "HEVC Annex H enhancement", "Enhancement sub-partition including temporal layer zero."),
        (Exact(0x2B), Assigned, "HEVC Annex H temporal enhancement", "Temporal enhancement sub-partition under H.265 Annex H."),
        (Exact(0x2C), Assigned, "Green access units", "Sections carrying green access units."),
        (Exact(0x2D), Assigned, "MPEG-H 3D audio main", "Main audio stream using MHAS transport."),
        (Exact(0x2E), Assigned, "MPEG-H 3D audio auxiliary", "Auxiliary audio stream using MHAS transport."),
        (Exact(0x2F), Assigned, "Quality access units", "Sections carrying quality access units."),
        (Exact(0x30), Assigned, "Media orchestration", "Sections carrying media orchestration access units."),
        (Exact(0x31), Assigned, "HEVC tile substream", "Motion-constrained tile sets, parameter sets or slice headers."),
        (Exact(0x32), Assigned, "JPEG XS", "ISO/IEC 21122-2 video."),
        (Exact(stream_type::VVC as u64), Assigned, "VVC video stream or temporal sub-bitstream", "H.266 video or the temporal sub-bitstream containing TemporalId 0."),
        (Exact(stream_type::VVC_TEMPORAL_SUBSET as u64), Assigned, "VVC temporal video subset", "Additional temporal sublayers requiring the associated sub-bitstream."),
        (Exact(0x35), Assigned, "EVC", "Essential video coding stream or temporal sub-bitstream."),
        (Exact(0x36), Assigned, "LCEVC", "Low complexity enhancement video coding stream."),
        (Range(0x37, 0x7E), Reserved, "Reserved", "Reserved for future MPEG-2 Systems assignments."),
        (Exact(0x7F), Assigned, "IPMP", "Intellectual property management and protection stream."),
        (Range(0x80, 0xFF), Private, "User private", "A system-specific registration or profile determines the format."),
    ]
}

/// Project an MPEG-2 Systems registry ending in a user-private range into
/// a carrier's profile-specific view. The base table and all standard rows
/// stay unchanged. Private assignments must retain their profile qualification.
pub const fn with_private_assignments<const N: usize>(
    base: &ValueTable,
    private: &[ValueInfo],
) -> [ValueInfo; N] {
    use wire_codec::{ValueKey, ValueStatus};

    let (user, standard) = base.entries().split_last().unwrap();
    assert!(matches!(user.status, ValueStatus::Private));
    let ValueKey::Range(mut next, end) = user.key else {
        panic!("expected a user-private range")
    };
    assert!(
        N == standard.len() + private.len(),
        "wrong number of registry rows"
    );
    let mut rows = [*user; N];
    let (common, profile) = rows.split_at_mut(standard.len());
    common.copy_from_slice(standard);
    let mut i = 0;
    while i < private.len() {
        let entry = private[i];
        assert!(matches!(entry.status, ValueStatus::Private));
        let (lo, hi) = match entry.key {
            ValueKey::Exact(code) => (code, code),
            ValueKey::Range(lo, hi) => (lo, hi),
            ValueKey::Text(_) => panic!("expected a numeric MPEG code"),
        };
        assert!(
            lo == next && lo <= hi && hi <= end,
            "invalid private assignment"
        );
        profile[i] = entry;
        next = hi + 1;
        i += 1;
    }
    assert!(next == end + 1, "private range has uncovered codes");
    rows
}

// System headers add three selectors to the PES stream IDs. Keep the
// extra selectors out of PES fields, where the same bytes can be start codes.
macro_rules! stream_ids {
    ($($entry:tt),+ $(,)?) => {
        wire_codec::value_table! {
            /// Stream IDs used in packet headers and program stream maps.
            pub PesStreamId, "mpeg2.pes_stream_id", media_standards::H222_0_V9, "Table 2-22",
            [$($entry),+]
        }

        wire_codec::value_table! {
            /// Stream selectors for system header buffer bounds.
            pub SystemStreamId, "mpeg2.system_stream_id", media_standards::H222_0_V9, "2.5.3.6",
            [
                (Exact(stream_id::SYSTEM_EXTENSION as u64), Assigned, "Stream ID extension", "A following extension identifies a single extended stream."),
                (Exact(stream_id::SYSTEM_ALL_AUDIO as u64), Assigned, "All audio", "The buffer bound applies to every audio stream."),
                (Exact(stream_id::SYSTEM_ALL_VIDEO as u64), Assigned, "All video", "The buffer bound applies to every video stream."),
                $($entry),+
            ]
        }
    };
}

stream_ids! {
    (Exact(stream_id::PROGRAM_STREAM_MAP as u64), Assigned, "Program stream map", "Declares the elementary streams in a program stream."),
    (Exact(stream_id::PRIVATE_STREAM_1 as u64), Assigned, "Private stream 1", "Private data with the optional PES header syntax."),
    (Exact(stream_id::PADDING_STREAM as u64), Assigned, "Padding stream", "Carries padding bytes."),
    (Exact(stream_id::PRIVATE_STREAM_2 as u64), Assigned, "Private stream 2", "Private data without the optional PES header."),
    (Range(stream_id::AUDIO_MIN as u64, stream_id::AUDIO_MAX as u64), Assigned, "Audio stream", "The low five bits select the audio stream number."),
    (Range(stream_id::VIDEO_MIN as u64, stream_id::VIDEO_MAX as u64), Assigned, "Video stream", "The low four bits select the video stream number."),
    (Exact(stream_id::ECM_STREAM as u64), Assigned, "ECM", "Entitlement control messages."),
    (Exact(stream_id::EMM_STREAM as u64), Assigned, "EMM", "Entitlement management messages."),
    (Exact(stream_id::DSMCC_STREAM as u64), Assigned, "DSM-CC", "Digital storage media command and control."),
    (Exact(0xF3), Assigned, "MHEG", "ISO/IEC 13522 multimedia and hypermedia information."),
    (Exact(0xF4), Assigned, "H.222.1 type A", "ITU-T H.222.1 stream of type A."),
    (Exact(0xF5), Assigned, "H.222.1 type B", "ITU-T H.222.1 stream of type B."),
    (Exact(0xF6), Assigned, "H.222.1 type C", "ITU-T H.222.1 stream of type C."),
    (Exact(0xF7), Assigned, "H.222.1 type D", "ITU-T H.222.1 stream of type D."),
    (Exact(stream_id::H222_TYPE_E as u64), Assigned, "H.222.1 type E", "ITU-T H.222.1 stream of type E."),
    (Exact(0xF9), Assigned, "Ancillary stream", "Ancillary data for program or system streams carried in a transport stream."),
    (Exact(0xFA), Assigned, "SL-packetized stream", "MPEG-4 Systems synchronization layer packets."),
    (Exact(0xFB), Assigned, "M4Mux stream", "MPEG-4 Systems multiplex."),
    (Exact(0xFC), Assigned, "Metadata stream", "PES packets containing metadata."),
    (Exact(stream_id::EXTENDED_STREAM_ID as u64), Assigned, "Extended stream ID", "The PES extension identifies the stream. A system header bound covers all extended streams."),
    (Exact(0xFE), Reserved, "Reserved data stream", "Reserved for a data stream."),
    (Exact(stream_id::PROGRAM_STREAM_DIRECTORY as u64), Assigned, "Program stream directory", "Directory of access points in a program stream."),
}

wire_codec::value_table! {
    /// Seven-bit extension assignments shared by PES, system headers and program stream maps.
    pub StreamIdExtension, "mpeg2.stream_id_extension", media_standards::ISO_13818_1_2019, "Table 2-27",
    [
        (Exact(0x00), Assigned, "IPMP control information", "MPEG-2 IPMP control information stream."),
        (Exact(0x01), Assigned, "IPMP stream", "MPEG-2 intellectual property management and protection stream."),
        (Range(0x02, 0x0F), Assigned, "MPEG-4 text", "Text stream defined by ISO/IEC 14496-17."),
        (Range(0x10, 0x1F), Assigned, "Auxiliary video", "Auxiliary video stream defined by ISO/IEC 23002-3."),
        (Range(0x20, 0x3F), Reserved, "Reserved data stream", "Reserved for a data stream."),
        (Range(0x40, 0x7F), Private, "Private stream", "Private stream identified by its seven-bit extension."),
    ]
}

wire_codec::value_table! {
    /// Scrambling of PES payloads, independent of transport packet scrambling.
    pub PesScramblingControl, "mpeg2.pes_scrambling_control", media_standards::H222_0_V9, "Table 2-23",
    [
        (Exact(0), Assigned, "Not scrambled", "The PES payload is in the clear."),
        (Range(1, 3), Private, "User-defined", "The scrambling mode is defined by the user."),
    ]
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PtsDtsFlags {
    #[default]
    None = 0b00,
    PtsOnly = 0b10,
    PtsAndDts = 0b11,
}

// The forbidden code remains inspectable on a rejected packet. It is not
// a writable timestamp combination.
wire_codec::value_table! {
    TimestampPresence, "mpeg2.pts_dts_flags", media_standards::ISO_13818_1_2022, "2.4.3.7",
    [
        (Exact(PtsDtsFlags::None as u64), Assigned, "None", "Neither timestamp is present."),
        (Exact(0b01), Forbidden, "Forbidden", "A decoding timestamp cannot occur without a presentation timestamp."),
        (Exact(PtsDtsFlags::PtsOnly as u64), Assigned, "PtsOnly", "Only the presentation timestamp follows."),
        (Exact(PtsDtsFlags::PtsAndDts as u64), Assigned, "PtsAndDts", "Presentation and decoding timestamps follow in that order."),
    ]
}

impl InspectValues for PtsDtsFlags {
    const TABLE: &'static ValueTable = TimestampPresence::TABLE;
}

impl InspectLabel for PtsDtsFlags {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.value_info().map(|entry| entry.label.into())
    }

    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(*self as u64)
    }
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("forbidden PES PTS/DTS flags")]
pub struct InvalidPtsDtsFlags;

impl PtsDtsFlags {
    /// ISO/IEC 13818-1, 2.4.3.7. A decoding timestamp cannot occur on its own.
    pub fn for_timestamps(
        pts: Option<Timestamp33>,
        dts: Option<Timestamp33>,
    ) -> Result<Self, InvalidPtsDtsFlags> {
        match (pts, dts) {
            (None, None) => Ok(Self::None),
            (Some(_), None) => Ok(Self::PtsOnly),
            (Some(_), Some(_)) => Ok(Self::PtsAndDts),
            (None, Some(_)) => Err(InvalidPtsDtsFlags),
        }
    }

    pub const fn timestamp_bytes(self) -> usize {
        match self {
            Self::None => 0,
            Self::PtsOnly => Timestamp33::LEN,
            Self::PtsAndDts => Timestamp33::LEN * 2,
        }
    }
}

impl TryFrom<u8> for PtsDtsFlags {
    type Error = InvalidPtsDtsFlags;
    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        match bits {
            0b00 => Ok(Self::None),
            0b10 => Ok(Self::PtsOnly),
            0b11 => Ok(Self::PtsAndDts),
            _ => Err(InvalidPtsDtsFlags),
        }
    }
}

/// The leading nibble of each five-byte PES timestamp field.
#[derive(Debug, Copy, Clone, Eq, PartialEq, InspectLabel)]
#[repr(u8)]
#[inspect(table = "mpeg2.timestamp_prefix", spec = media_standards::ISO_13818_1_2022, clause = "2.4.3.6")]
pub enum TimestampKind {
    /// Presentation timestamp with no decoding timestamp.
    PtsOnly = 0b0010,
    /// Presentation timestamp immediately followed by a decoding timestamp.
    PtsWithDts = 0b0011,
    /// Decoding timestamp after the presentation timestamp.
    Dts = 0b0001,
}

#[derive(Debug, thiserror::Error)]
pub enum TimestampError {
    #[error(transparent)]
    Wire(#[from] WireCodecError),
    #[error("invalid timestamp marker in {field} (got {value})")]
    InvalidMarker { field: &'static str, value: u8 },
}

/// 33-bit 90 kHz presentation or decode timestamp.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, WireSchema)]
#[wire(
    name = "timestamp_33",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.6",
    semantics = "2.4.3.7"
)]
#[wire_transient(
    guard,
    values = TimestampKind,
    doc = "4-bit prefix distinguishing PTS-only (0010), PTS-with-DTS (0011), and DTS (0001)."
)]
#[wire_transient(marker_1, domain = Fixed, doc = "Single marker bit fixed to 1 after bits 32..30.")]
#[wire_transient(marker_2, domain = Fixed, doc = "Single marker bit fixed to 1 after bits 29..15.")]
#[wire_transient(marker_3, domain = Fixed, doc = "Single marker bit fixed to 1 after bits 14..0.")]
pub struct Timestamp33 {
    /// Three high timestamp bits, followed on the wire by a marker.
    #[wire(domain = Numeric)]
    ts_32_30: u8,
    /// Middle 15 timestamp bits.
    #[wire(domain = Numeric)]
    ts_29_15: u16,
    /// Low 15 timestamp bits.
    #[wire(domain = Numeric)]
    ts_14_0: u16,
}

impl Timestamp33 {
    pub const LEN: usize = 5;
    pub const fn new_masked(value: u64) -> Self {
        Self {
            ts_32_30: ((value >> 30) & 7) as u8,
            ts_29_15: ((value >> 15) & 0x7fff) as u16,
            ts_14_0: (value & 0x7fff) as u16,
        }
    }
    pub const fn get(self) -> u64 {
        ((self.ts_32_30 as u64) << 30) | ((self.ts_29_15 as u64) << 15) | self.ts_14_0 as u64
    }

    pub fn decode_field<C: ByteCursor>(
        c: &mut C,
        scope: impl ScopeTarget,
        kind: TimestampKind,
    ) -> Result<Self, TimestampError> {
        let f = &Self::F;
        c.msb_fields::<5, _, _, TimestampError, _>(scope, |b| {
            b.try_map_bits(f.guard, 4, |v| {
                (v as u8 == kind as u8)
                    .then_some(())
                    .ok_or(TimestampError::InvalidMarker {
                        field: "ts.guard",
                        value: v as u8,
                    })
            })?;
            let hi = b.bits(f.ts_32_30, 3)?;
            b.try_map_bits(f.marker_1, 1, |v| {
                (v == 1).then_some(()).ok_or(TimestampError::InvalidMarker {
                    field: "ts.marker_1",
                    value: v as u8,
                })
            })?;
            let mid = b.bits(f.ts_29_15, 15)?;
            b.try_map_bits(f.marker_2, 1, |v| {
                (v == 1).then_some(()).ok_or(TimestampError::InvalidMarker {
                    field: "ts.marker_2",
                    value: v as u8,
                })
            })?;
            let lo = b.bits(f.ts_14_0, 15)?;
            b.try_map_bits(f.marker_3, 1, |v| {
                (v == 1).then_some(()).ok_or(TimestampError::InvalidMarker {
                    field: "ts.marker_3",
                    value: v as u8,
                })
            })?;
            Ok(Self {
                ts_32_30: hi as u8,
                ts_29_15: mid as u16,
                ts_14_0: lo as u16,
            })
        })
    }

    pub fn write_field(self, writer: &mut ByteWriter<'_>, kind: TimestampKind) {
        writer.write_u8(((kind as u8) << 4) | (self.ts_32_30 << 1) | 1);
        writer.write_u16_be((self.ts_29_15 << 1) | 1);
        writer.write_u16_be((self.ts_14_0 << 1) | 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_clocks_have_the_same_wrap_and_do_not_lose_a_tick_on_round_trip() {
        assert_eq!(signed_mod33_diff(1, TIMESTAMP_33_MAX), 2);
        assert_eq!(signed_mod33_diff(TIMESTAMP_33_MAX, 1), -2);
        assert_eq!(signed_mod33_diff(1 << 32, 0), -HALF_MODULO_33);
        for ticks in [0, 1, 2, 3, 3_003, 90_000, (1 << 32) + 1, TIMESTAMP_33_MAX] {
            let nanos = nonnegative_ticks_to_ns(i128::from(ticks)).unwrap();
            assert_eq!(ns_to_ticks_mod33(nanos, 0).get(), ticks);
            assert_eq!(Timestamp33::new_masked(ticks + (1 << 33)).get(), ticks);
        }
        assert_eq!(nonnegative_ticks_to_ns(-1), None);
        assert_eq!(nonnegative_ticks_to_ns(i128::MAX), None);
        assert_eq!(ns_to_ticks_mod33(11_111, TIMESTAMP_33_MAX).get(), 0);
    }

    #[test]
    fn stream_assignments_preserve_carrier_specific_uses_and_boundaries() {
        use wire_codec::ValueStatus::*;

        for code in 0..=0xff {
            let expected = match code {
                0 | 0x37..=0x7e => Reserved,
                0x80..=0xff => Private,
                _ => Assigned,
            };
            assert_eq!(StreamType::TABLE.lookup(code).unwrap().status, expected);
            assert_eq!(PesStreamId::TABLE.lookup(code).is_some(), code >= 0xbc);
            assert_eq!(
                SystemStreamId::TABLE.lookup(code).is_some(),
                matches!(code, 0xb7..=0xb9 | 0xbc..=0xff)
            );
        }
        assert!(StreamType::TABLE.lookup(0x100).is_none());
        assert_eq!(StreamType::TABLE.lookup(0x1b).unwrap().label, "AVC");
        assert_eq!(StreamType::TABLE.lookup(0x24).unwrap().label, "HEVC");
        assert_eq!(
            SystemStreamId::TABLE.lookup(0xb9).unwrap().label,
            "All video"
        );
        assert_eq!(
            PesStreamId::TABLE.lookup(0xdf).unwrap().label,
            "Audio stream"
        );
        assert_eq!(
            PesStreamId::TABLE.lookup(0xe0).unwrap().label,
            "Video stream"
        );
        assert_eq!(PesStreamId::TABLE.lookup(0xfe).unwrap().status, Reserved);
        let extensions = StreamIdExtension::TABLE;
        for code in 0..=0x7f {
            let status = match code {
                0..=0x1f => Assigned,
                0x20..=0x3f => Reserved,
                _ => Private,
            };
            assert_eq!(extensions.lookup(code).unwrap().status, status);
        }
        assert!(extensions.lookup(0x80).is_none());
        assert_eq!(extensions.lookup(0x0f).unwrap().label, "MPEG-4 text");
        assert_eq!(extensions.lookup(0x10).unwrap().label, "Auxiliary video");
        assert_eq!(extensions.refs[0].clause, Some("Table 2-27"));
        assert_eq!(
            PesScramblingControl::TABLE.lookup(3).unwrap().status,
            Private
        );
        assert!(PesScramblingControl::TABLE.lookup(4).is_none());
    }

    #[test]
    fn pes_flags_reject_the_forbidden_combination() {
        assert_eq!(PtsDtsFlags::try_from(0).unwrap(), PtsDtsFlags::None);
        assert!(PtsDtsFlags::try_from(1).is_err());
        assert_eq!(
            PtsDtsFlags::TABLE.lookup(1).unwrap().status,
            wire_codec::ValueStatus::Forbidden
        );
        assert_eq!(
            Timestamp33::F.guard.descriptor().semantics.values,
            Some(TimestampKind::TABLE)
        );
        assert_eq!(TimestampKind::TABLE.lookup(1).unwrap().label, "Dts");
        assert_eq!(TimestampKind::TABLE.lookup(3).unwrap().label, "PtsWithDts");
        assert!(TimestampKind::TABLE.lookup(0).is_none());
        assert_eq!(PtsDtsFlags::try_from(2).unwrap(), PtsDtsFlags::PtsOnly);
        assert_eq!(PtsDtsFlags::try_from(3).unwrap(), PtsDtsFlags::PtsAndDts);
    }
}
