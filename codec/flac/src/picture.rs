//! RFC 9639 §8.8. Picture descriptions are informational. Never dereference
//! an external reference or allocate an image from the declared dimensions.
use crate::{FlacError, metadata::MAX_BLOCK_BYTES};
use bytes::{Buf, Bytes};
use std::fmt;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FieldSpec, InspectLabel, StructSchema, WireCodecError,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

const URI_MARKER: &str = "-->";
// Type, three lengths, and four informational image properties.
const FIXED_BYTES: usize = size_of::<[u32; 8]>();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservedPictureType(u32);
impl From<ReservedPictureType> for u64 {
    fn from(code: ReservedPictureType) -> Self {
        u64::from(code.0)
    }
}

macro_rules! picture_types {
    ($($code:literal => $variant:ident: $label:literal),+ $(,)?)=>{
        #[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
        #[inspect(table="flac.picture_type",spec=media_standards::RFC9639,clause="Table 13")]
        pub enum PictureType {
            $(#[inspect(value=$code,label=$label)] $variant,)+
            #[inspect(range=21..=4294967295,status=reserved)]
            Reserved(ReservedPictureType),
        }
        impl From<u32> for PictureType {
            fn from(code:u32)->Self {
                match code {
                    $($code=>Self::$variant,)+
                    other=>Self::Reserved(ReservedPictureType(other)),
                }
            }
        }
        impl From<PictureType> for u32 {
            fn from(value:PictureType)->Self {
                match value {
                    $(PictureType::$variant=>$code,)+
                    PictureType::Reserved(code)=>code.0,
                }
            }
        }
    };
}

picture_types! {
    0=>Other:"Other",
    1=>PngIcon:"32 by 32 PNG file icon",
    2=>Icon:"General file icon",
    3=>FrontCover:"Front cover",
    4=>BackCover:"Back cover",
    5=>LinerNotes:"Liner notes page",
    6=>MediaLabel:"Media label",
    7=>LeadArtist:"Lead artist",
    8=>Artist:"Artist",
    9=>Conductor:"Conductor",
    10=>Band:"Band or orchestra",
    11=>Composer:"Composer",
    12=>Lyricist:"Lyricist",
    13=>RecordingLocation:"Recording location",
    14=>Recording:"During recording",
    15=>Performance:"During performance",
    16=>ScreenCapture:"Video screen capture",
    17=>Fish:"Bright colored fish",
    18=>Illustration:"Illustration",
    19=>ArtistLogo:"Artist logo",
    20=>PublisherLogo:"Publisher logo",
}

/// A link is kept as an unresolved URI reference, including relative references.
#[derive(Clone, PartialEq, Eq)]
pub enum PictureMedia {
    Embedded(String),
    Uri,
}
impl InspectLabel for PictureMedia {}
impl PictureMedia {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Embedded(name) => name,
            Self::Uri => URI_MARKER,
        }
    }
}
impl fmt::Debug for PictureMedia {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Embedded(name) => f
                .debug_struct("Embedded")
                .field("media_type_bytes", &name.len())
                .finish(),
            Self::Uri => f.write_str("Uri"),
        }
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::RFC9639,syntax="8.8",doc="Embedded picture or unresolved reference.")]
#[wire_transient(
    media_type_length,
    unit = "bytes",
    doc = "Length of the media type or URI marker."
)]
#[wire_transient(
    description_length,
    unit = "bytes",
    doc = "Length of the UTF-8 description."
)]
#[wire_transient(data_length, unit = "bytes", doc = "Length of the image or URI.")]
pub struct Picture {
    #[wire(values=PictureType,doc="Picture role from Table 13.")]
    picture_type: PictureType,
    /// Printable ASCII media type or the URI marker.
    media_type: PictureMedia,
    /// UTF-8 description without a terminator.
    description: String,
    #[wire(unit = "pixels", doc = "Declared width, zero when unknown.")]
    width: u32,
    #[wire(unit = "pixels", doc = "Declared height, zero when unknown.")]
    height: u32,
    #[wire(unit = "bits/pixel", doc = "Declared color depth, zero when unknown.")]
    depth: u32,
    /// Palette size for indexed color, zero otherwise.
    colors: u32,
    /// Byte-exact image data or unresolved URI.
    data: Bytes,
}
impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Picture")
            .field("picture_type", &self.picture_type)
            .field("media_type", &self.media_type)
            .field("description_bytes", &self.description.len())
            .field("data_bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl Picture {
    pub const fn picture_type(&self) -> PictureType {
        self.picture_type
    }
    pub fn media_type(&self) -> &PictureMedia {
        &self.media_type
    }
    pub fn description(&self) -> &str {
        &self.description
    }
    pub const fn width(&self) -> u32 {
        self.width
    }
    pub const fn height(&self) -> u32 {
        self.height
    }
    pub const fn depth(&self) -> u32 {
        self.depth
    }
    pub const fn colors(&self) -> u32 {
        self.colors
    }
    pub fn data(&self) -> &Bytes {
        &self.data
    }

    fn length(
        c: &mut impl ByteCursor,
        field: FieldSpec,
        budget: &mut usize,
    ) -> Result<usize, FlacError> {
        c.try_map_u32_be(field, |n| {
            let len = n as usize;
            *budget = budget
                .checked_sub(len)
                .ok_or(WireCodecError::LengthOverflow {
                    value: len,
                    max: *budget,
                })?;
            Ok(len)
        })
    }
}
impl WireInspect for Picture {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, FlacError> {
        Self::read(c, |_| Ok(()))
    }
}
impl Picture {
    pub(crate) fn read(
        c: &mut impl ByteCursor,
        check: impl FnOnce(PictureType) -> Result<(), FlacError>,
    ) -> Result<Self, FlacError> {
        let f = Self::F;
        let mut budget = MAX_BLOCK_BYTES - FIXED_BYTES;
        let picture_type = c.try_map_u32_be(f.picture_type, |v| {
            let ty = PictureType::from(v);
            check(ty)?;
            Ok::<_, FlacError>(ty)
        })?;
        let len = Self::length(c, f.media_type_length, &mut budget)?;
        let media_type = c.try_map_bytes(f.media_type, len, |bytes| {
            if !bytes.iter().all(|b| matches!(b, 0x20..=0x7e)) {
                return Err(FlacError::PictureMedia);
            }
            if bytes == URI_MARKER {
                Ok(PictureMedia::Uri)
            } else {
                let name = std::str::from_utf8(&bytes).map_err(|_| FlacError::PictureMedia)?;
                Ok(PictureMedia::Embedded(name.to_owned()))
            }
        })?;
        let len = Self::length(c, f.description_length, &mut budget)?;
        let description = c.try_map_bytes(f.description, len, |bytes| {
            std::str::from_utf8(&bytes)
                .map(str::to_owned)
                .map_err(FlacError::PictureDescription)
        })?;
        let width = c.u32_be(f.width)?;
        let height = c.u32_be(f.height)?;
        let depth = c.u32_be(f.depth)?;
        let colors = c.u32_be(f.colors)?;
        let len = Self::length(c, f.data_length, &mut budget)?;
        let data = c.try_map_bytes(f.data, len, |bytes| {
            if matches!(media_type, PictureMedia::Uri) && !bytes.iter().all(u8::is_ascii_graphic) {
                return Err(FlacError::PictureUri);
            }
            Ok(bytes)
        })?;
        Ok(Self {
            picture_type,
            media_type,
            description,
            width,
            height,
            depth,
            colors,
            data,
        })
    }
}
impl WireDecode for Picture {
    type Error = FlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, FlacError> {
        Self::decode_wire(c)
    }
}
impl WireEncode for Picture {
    type Error = FlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        // Private fields are bounded by the smaller 24-bit block budget on read.
        w.transaction(|w| {
            w.write_u32_be(self.picture_type.into());
            let media = self.media_type.as_str().as_bytes();
            w.write_u32_be(media.len() as u32);
            w.write_slice(media);
            w.write_u32_be(self.description.len() as u32);
            w.write_slice(self.description.as_bytes());
            w.write_u32_be(self.width);
            w.write_u32_be(self.height);
            w.write_u32_be(self.depth);
            w.write_u32_be(self.colors);
            w.write_u32_be(self.data.len() as u32);
            w.write_slice(&self.data);
            Ok(())
        })
    }
}
