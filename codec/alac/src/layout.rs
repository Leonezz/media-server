//! The fixed ALACChannelLayoutInfo in the magic cookie. A generic QuickTime
//! channel description may carry other layouts and is a different grammar.
use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::AlacError;

macro_rules! layout_tags {
    ($($tag:literal => $variant:ident : $order:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table="alac.channel_layout_tag", spec=media_standards::ALAC_COOKIE)]
        #[repr(u32)]
        pub enum ChannelLayoutTag {
            $(#[inspect(label=$order)] $variant = $tag,)+
        }
        impl TryFrom<u32> for ChannelLayoutTag {
            type Error = AlacError;
            fn try_from(tag: u32) -> Result<Self, AlacError> {
                match tag {
                    $($tag => Ok(Self::$variant),)+
                    other => Err(AlacError::LayoutTag(other)),
                }
            }
        }
        impl From<ChannelLayoutTag> for u32 {
            fn from(tag: ChannelLayoutTag) -> Self { tag as u32 }
        }
    };
}

layout_tags! {
    0x0064_0001 => Mono: "Mono (C)",
    0x0065_0002 => Stereo: "Stereo (L R)",
    0x0071_0003 => Mpeg3_0B: "MPEG 3.0 B (C L R)",
    0x0074_0004 => Mpeg4_0B: "MPEG 4.0 B (C L R Cs)",
    0x0078_0005 => Mpeg5_0D: "MPEG 5.0 D (C L R Ls Rs)",
    0x007c_0006 => Mpeg5_1D: "MPEG 5.1 D (C L R Ls Rs LFE)",
    0x008e_0007 => Aac6_1: "AAC 6.1 (C L R Ls Rs Cs LFE)",
    0x007f_0008 => Mpeg7_1B: "MPEG 7.1 B (C Lc Rc L R Ls Rs LFE)",
}

impl ChannelLayoutTag {
    /// The low word of each defined tag specifies its channel count.
    pub const fn channels(self) -> u8 {
        self as u32 as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_COOKIE, role=syntax), note="ALACChannelLayoutInfo",doc="Fixed Apple Lossless channel layout record.")]
#[wire_transient(size, unit = "bytes", doc = "Length including the layout identifier.")]
#[wire_transient(id, doc = "The chan identifier.")]
#[wire_transient(reserved1, doc = "Reserved zero word.")]
#[wire_transient(reserved2, doc = "Reserved zero word.")]
pub struct ChannelLayoutInfo {
    #[wire(
        hex,
        doc = "Version and flags for the fixed ALAC channel layout, zero."
    )]
    version_flags: u32,
    #[wire(values=ChannelLayoutTag,hex,doc="Channel assignment in bitstream order.")]
    pub tag: ChannelLayoutTag,
}

impl ChannelLayoutInfo {
    pub const LEN: usize = 24;
    const ID: [u8; 4] = *b"chan";
    const VERSION_FLAGS: u32 = 0;

    pub const fn new(tag: ChannelLayoutTag) -> Self {
        Self {
            version_flags: Self::VERSION_FLAGS,
            tag,
        }
    }
    pub const fn version_flags(self) -> u32 {
        self.version_flags
    }
}

impl WireInspect for ChannelLayoutInfo {
    type Error = AlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, AlacError> {
        let f = Self::F;
        c.try_map_u32_be(f.size, |n| {
            (n == Self::LEN as u32)
                .then_some(())
                .ok_or(AlacError::LayoutSize(n))
        })?;
        c.try_map_array(f.id, |id| {
            (id == Self::ID).then_some(()).ok_or(AlacError::LayoutId)
        })?;
        let version_flags = c.try_map_u32_be(f.version_flags, |v| {
            (v == Self::VERSION_FLAGS)
                .then_some(v)
                .ok_or(AlacError::LayoutVersionFlags(v))
        })?;
        let tag = c.try_map_u32_be(f.tag, ChannelLayoutTag::try_from)?;
        for (field, name) in [(1, f.reserved1), (2, f.reserved2)] {
            c.try_map_u32_be(name, |value| {
                (value == 0)
                    .then_some(())
                    .ok_or(AlacError::LayoutReserved { field, value })
            })?;
        }
        Ok(Self { version_flags, tag })
    }
}

impl WireDecode for ChannelLayoutInfo {
    type Error = AlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, AlacError> {
        Self::decode_wire(c)
    }
}
impl WireEncode for ChannelLayoutInfo {
    type Error = AlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), AlacError> {
        w.transaction(|w| {
            w.write_u32_be(Self::LEN as u32);
            w.write_slice(&Self::ID);
            w.write_u32_be(self.version_flags);
            w.write_u32_be(self.tag.into());
            w.write_u32_be(0);
            w.write_u32_be(0);
            Ok(())
        })
    }
}
