//! Six-bit MPEG-4 Systems streamType codes (ISO/IEC 14496-1:2010, Table 6).

use media_standards::Mpeg4StreamType;

use crate::codec::mpeg4_generic::errors::RtpMpeg4Error;

// Keep the typed variants and both wire conversions tied to the same assignments.
macro_rules! stream_types {
    ($($variant:ident = $code:ident,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
        #[repr(u8)]
        pub enum StreamType {
            $($variant = Mpeg4StreamType::$code,)+
            ISOReserved(u8),
            Private(u8),
        }

        impl TryFrom<u8> for StreamType {
            type Error = RtpMpeg4Error;

            fn try_from(value: u8) -> Result<Self, Self::Error> {
                match value {
                    $(Mpeg4StreamType::$code => Ok(Self::$variant),)+
                    0x0E..=0x1F => Ok(Self::ISOReserved(value)),
                    0x20..=0x3F => Ok(Self::Private(value)),
                    _ => Err(RtpMpeg4Error::InvalidStreamType(value)),
                }
            }
        }

        impl From<StreamType> for u8 {
            fn from(stream_type: StreamType) -> Self {
                match stream_type {
                    $(StreamType::$variant => Mpeg4StreamType::$code,)+
                    StreamType::ISOReserved(value) | StreamType::Private(value) => value,
                }
            }
        }
    };
}

stream_types! {
    Forbidden = FORBIDDEN,
    ObjectDescriptorStream = OBJECT_DESCRIPTOR_STREAM,
    ClockReferenceStream = CLOCK_REFERENCE_STREAM,
    SceneDescriptionStream = SCENE_DESCRIPTION_STREAM,
    VisualStream = VISUAL_STREAM,
    AudioStream = AUDIO_STREAM,
    MPEG7Stream = MPEG7_STREAM,
    IPMPStream = IPMP_STREAM,
    ObjectContentInfoStream = OBJECT_CONTENT_INFO_STREAM,
    MPEGJStream = MPEGJ_STREAM,
    InteractionStream = INTERACTION_STREAM,
    IPMPToolStream = IPMP_TOOL_STREAM,
    FontDataStream = FONT_DATA_STREAM,
    StreamingText = STREAMING_TEXT,
}
