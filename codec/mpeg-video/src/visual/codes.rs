//! ISO/IEC 14496-2 visual start codes and field assignments. In
//! particular B3 means a GOV here and a sequence header in H.262.
pub use crate::codepoint::Reserved;
use crate::{VideoError, codepoint::codes, error::invalid};
use media_standards::{ISO_14496_2_2004, ISO_14496_2_AMD3};
use wire_codec::InspectLabel;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectId(u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerId(u8);

const LAYER_BASE: u8 = 0x20;
impl ObjectId {
    pub fn index(self) -> u8 {
        self.0
    }
}
impl LayerId {
    pub fn index(self) -> u8 {
        self.0 - LAYER_BASE
    }
}

impl From<ObjectId> for u64 {
    fn from(value: ObjectId) -> u64 {
        value.0.into()
    }
}
impl From<LayerId> for u64 {
    fn from(value: LayerId) -> u64 {
        value.0.into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="mpeg4_visual.start_code",spec=ISO_14496_2_2004,clause="Table 6-3")]
pub enum StartCode {
    #[inspect(range=0x00..=0x1f)]
    VideoObject(ObjectId),
    #[inspect(range=0x20..=0x2f)]
    Layer(LayerId),
    #[inspect(value = 0xb0)]
    Sequence,
    #[inspect(value = 0xb1)]
    SequenceEnd,
    #[inspect(value = 0xb2)]
    UserData,
    #[inspect(value = 0xb3)]
    Group,
    #[inspect(value = 0xb4)]
    SessionError,
    #[inspect(value = 0xb5)]
    VisualObject,
    #[inspect(value = 0xb6)]
    Plane,
    #[inspect(value = 0xb7)]
    Slice,
    #[inspect(value = 0xb8)]
    Extension,
    #[inspect(value = 0xb9)]
    FgsPlane,
    #[inspect(value = 0xba)]
    FaceBody,
    #[inspect(value = 0xbb)]
    FaceBodyPlane,
    #[inspect(value = 0xbc)]
    Mesh,
    #[inspect(value = 0xbd)]
    MeshPlane,
    #[inspect(value = 0xbe)]
    StillTexture,
    #[inspect(value = 0xbf)]
    TextureSpatial,
    #[inspect(value = 0xc0)]
    TextureSnrLayer,
    #[inspect(value = 0xc1)]
    TextureTile,
    #[inspect(value = 0xc2)]
    ShapeLayer,
    #[inspect(value = 0xc3)]
    Stuffing,
    #[inspect(range=0x30..=0xaf,range=0xc4..=0xc5,status=reserved)]
    Reserved(Reserved<Self>),
}
impl TryFrom<u8> for StartCode {
    type Error = VideoError;
    fn try_from(code: u8) -> Result<Self, Self::Error> {
        Ok(match code {
            0x00..=0x1f => Self::VideoObject(ObjectId(code)),
            0x20..=0x2f => Self::Layer(LayerId(code)),
            0xb0 => Self::Sequence,
            0xb1 => Self::SequenceEnd,
            0xb2 => Self::UserData,
            0xb3 => Self::Group,
            0xb4 => Self::SessionError,
            0xb5 => Self::VisualObject,
            0xb6 => Self::Plane,
            0xb7 => Self::Slice,
            0xb8 => Self::Extension,
            0xb9 => Self::FgsPlane,
            0xba => Self::FaceBody,
            0xbb => Self::FaceBodyPlane,
            0xbc => Self::Mesh,
            0xbd => Self::MeshPlane,
            0xbe => Self::StillTexture,
            0xbf => Self::TextureSpatial,
            0xc0 => Self::TextureSnrLayer,
            0xc1 => Self::TextureTile,
            0xc2 => Self::ShapeLayer,
            0xc3 => Self::Stuffing,
            0x30..=0xaf | 0xc4..=0xc5 => Self::Reserved(Reserved::new(code)),
            0xc6..=0xff => return Err(invalid("system_start_code", code)),
        })
    }
}
impl From<StartCode> for u8 {
    fn from(code: StartCode) -> Self {
        match code {
            StartCode::VideoObject(id) => id.0,
            StartCode::Layer(id) => id.0,
            StartCode::Sequence => 0xb0,
            StartCode::SequenceEnd => 0xb1,
            StartCode::UserData => 0xb2,
            StartCode::Group => 0xb3,
            StartCode::SessionError => 0xb4,
            StartCode::VisualObject => 0xb5,
            StartCode::Plane => 0xb6,
            StartCode::Slice => 0xb7,
            StartCode::Extension => 0xb8,
            StartCode::FgsPlane => 0xb9,
            StartCode::FaceBody => 0xba,
            StartCode::FaceBodyPlane => 0xbb,
            StartCode::Mesh => 0xbc,
            StartCode::MeshPlane => 0xbd,
            StartCode::StillTexture => 0xbe,
            StartCode::TextureSpatial => 0xbf,
            StartCode::TextureSnrLayer => 0xc0,
            StartCode::TextureTile => 0xc1,
            StartCode::ShapeLayer => 0xc2,
            StartCode::Stuffing => 0xc3,
            StartCode::Reserved(r) => r.raw,
        }
    }
}

// Table G-1, including the additional Simple levels in amendments 2
// and 4, and Simple Studio levels 5 and 6 in amendment 5.
codes!(ISO_14496_2_2004, ProfileLevel, "mpeg4_visual.profile_and_level_indication", "Table G-1", 8, "profile_and_level_indication", {
    0x01 => SimpleL1,
    0x02 => SimpleL2,
    0x03 => SimpleL3,
    0x04 => SimpleL4a,
    0x05 => SimpleL5,
    0x06 => SimpleL6,
    0x08 => SimpleL0,
    0x09 => SimpleL0b,
    0x10 => SimpleScalableL0,
    0x11 => SimpleScalableL1,
    0x12 => SimpleScalableL2,
    0x21 => CoreL1,
    0x22 => CoreL2,
    0x32 => MainL2,
    0x33 => MainL3,
    0x34 => MainL4,
    0x42 => NBitL2,
    0x51 => ScalableTextureL1,
    0x61 => SimpleFaceAnimationL1,
    0x62 => SimpleFaceAnimationL2,
    0x63 => SimpleFaceBodyAnimationL1,
    0x64 => SimpleFaceBodyAnimationL2,
    0x71 => BasicAnimatedTextureL1,
    0x72 => BasicAnimatedTextureL2,
    0x81 => HybridL1,
    0x82 => HybridL2,
    0x91 => AdvancedRealTimeSimpleL1,
    0x92 => AdvancedRealTimeSimpleL2,
    0x93 => AdvancedRealTimeSimpleL3,
    0x94 => AdvancedRealTimeSimpleL4,
    0xa1 => CoreScalableL1,
    0xa2 => CoreScalableL2,
    0xa3 => CoreScalableL3,
    0xb1 => AdvancedCodingEfficiencyL1,
    0xb2 => AdvancedCodingEfficiencyL2,
    0xb3 => AdvancedCodingEfficiencyL3,
    0xb4 => AdvancedCodingEfficiencyL4,
    0xc1 => AdvancedCoreL1,
    0xc2 => AdvancedCoreL2,
    0xd1 => AdvancedScalableTextureL1,
    0xd2 => AdvancedScalableTextureL2,
    0xd3 => AdvancedScalableTextureL3,
    0xe1 => SimpleStudioL1,
    0xe2 => SimpleStudioL2,
    0xe3 => SimpleStudioL3,
    0xe4 => SimpleStudioL4,
    0xe5 => CoreStudioL1,
    0xe6 => CoreStudioL2,
    0xe7 => CoreStudioL3,
    0xe8 => CoreStudioL4,
    0xeb => SimpleStudioL5,
    0xec => SimpleStudioL6,
    0xf0 => AdvancedSimpleL0,
    0xf1 => AdvancedSimpleL1,
    0xf2 => AdvancedSimpleL2,
    0xf3 => AdvancedSimpleL3,
    0xf4 => AdvancedSimpleL4,
    0xf5 => AdvancedSimpleL5,
    0xf7 => AdvancedSimpleL3b,
    0xf8 => FineGranularityScalableL0,
    0xf9 => FineGranularityScalableL1,
    0xfa => FineGranularityScalableL2,
    0xfb => FineGranularityScalableL3,
    0xfc => FineGranularityScalableL4,
    0xfd => FineGranularityScalableL5,
} reserved [0x00, 0x07, 0xf6] [0x0a..=0x0f, 0x13..=0x20, 0x23..=0x31, 0x35..=0x41, 0x43..=0x50, 0x52..=0x60, 0x65..=0x70, 0x73..=0x80, 0x83..=0x90, 0x95..=0xa0, 0xa4..=0xb0, 0xb5..=0xc0, 0xc3..=0xd0, 0xd4..=0xe0, 0xe9..=0xea, 0xed..=0xef, 0xfe..=0xff]);

impl ProfileLevel {
    pub(super) fn studio(self) -> bool {
        matches!(
            self,
            Self::SimpleStudioL1
                | Self::SimpleStudioL2
                | Self::SimpleStudioL3
                | Self::SimpleStudioL4
                | Self::CoreStudioL1
                | Self::CoreStudioL2
                | Self::CoreStudioL3
                | Self::CoreStudioL4
                | Self::SimpleStudioL5
                | Self::SimpleStudioL6
        )
    }
}

codes!(ISO_14496_2_2004, Version, "mpeg4_visual.visual_object_verid", "6.3.2", 4, "visual_object_verid", {
    1 => One,
    2 => Two,
    4 => Studio,
    5 => Five,
} reserved [0, 3] [6..=15]);

codes!(ISO_14496_2_2004, Priority, "mpeg4_visual.priority", "6.3.2", 3, "priority", {
    1 => Highest,
    2 => Two,
    3 => Three,
    4 => Four,
    5 => Five,
    6 => Six,
    7 => Lowest,
} reserved [0] []);

codes!(ISO_14496_2_2004, ObjectType, "mpeg4_visual.visual_object_type", "6.3.2", 4, "visual_object_type", {
    1 => Video,
    2 => StillTexture,
    3 => Mesh,
    4 => FaceBody,
    5 => ThreeDimensionalMesh,
} reserved [0] [6..=15]);

codes!(ISO_14496_2_2004, VideoFormat, "mpeg4_visual.video_format", "6.3.2", 3, "video_format", {
    0 => Component,
    1 => Pal,
    2 => Ntsc,
    3 => Secam,
    4 => Mac,
    5 => Unspecified,
} reserved [] [6..=7]);

codes!(ISO_14496_2_2004, LayerType, "mpeg4_visual.video_object_type_indication", "6.3.3", 8, "video_object_type_indication", {
    0x01 => Simple,
    0x02 => SimpleScalable,
    0x03 => Core,
    0x04 => Main,
    0x05 => NBit,
    0x06 => BasicAnimatedTexture,
    0x07 => AnimatedMesh,
    0x08 => SimpleFace,
    0x09 => StillScalableTexture,
    0x0a => AdvancedRealTimeSimple,
    0x0b => CoreScalable,
    0x0c => AdvancedCodingEfficiency,
    0x0d => AdvancedScalableTexture,
    0x0e => SimpleFaceBodyAnimation,
    0x0f => SimpleStudio,
    0x10 => CoreStudio,
    0x11 => AdvancedSimple,
    0x12 => FineGranularityScalable,
} reserved [0x00] [0x13..=0xff]);

codes!(ISO_14496_2_2004, LayerVersion, "mpeg4_visual.video_object_layer_verid", "6.3.3", 4, "video_object_layer_verid", {
    1 => One,
    2 => Two,
    4 => Studio,
    5 => Five,
} reserved [0, 3] [6..=15]);

codes!(ISO_14496_2_2004, AspectRatio, "mpeg4_visual.aspect_ratio_info", "6.3.3", 4, "aspect_ratio_info", {
    1 => Square,
    2 => Par12By11,
    3 => Par10By11,
    4 => Par16By11,
    5 => Par40By33,
    15 => Extended,
} reserved [] [6..=14]);

codes!(ISO_14496_2_2004, ChromaFormat, "mpeg4_visual.chroma_format", "6.3.3", 2, "chroma_format", {
    1 => Yuv420,
} reserved [0] [2..=3]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="mpeg4_visual.video_object_layer_shape",spec=ISO_14496_2_2004,clause="6.3.3")]
#[repr(u8)]
pub enum Shape {
    #[inspect(value = 0)]
    Rectangular = 0,
    #[inspect(value = 1)]
    Binary = 1,
    #[inspect(value = 2)]
    BinaryOnly = 2,
    #[inspect(value = 3)]
    Grayscale = 3,
}
impl TryFrom<u8> for Shape {
    type Error = VideoError;
    fn try_from(code: u8) -> Result<Self, Self::Error> {
        match code {
            0 => Ok(Self::Rectangular),
            1 => Ok(Self::Binary),
            2 => Ok(Self::BinaryOnly),
            3 => Ok(Self::Grayscale),
            _ => Err(invalid("video_object_layer_shape", code)),
        }
    }
}
impl From<Shape> for u8 {
    fn from(value: Shape) -> Self {
        value as Self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="mpeg4_visual.vop_coding_type",spec=ISO_14496_2_2004,clause="6.3.5")]
#[repr(u8)]
pub enum CodingType {
    #[inspect(value = 0)]
    Intra = 0,
    #[inspect(value = 1)]
    Predictive = 1,
    #[inspect(value = 2)]
    Bidirectional = 2,
    #[inspect(value = 3)]
    Sprite = 3,
}
impl TryFrom<u8> for CodingType {
    type Error = VideoError;
    fn try_from(code: u8) -> Result<Self, Self::Error> {
        match code {
            0 => Ok(Self::Intra),
            1 => Ok(Self::Predictive),
            2 => Ok(Self::Bidirectional),
            3 => Ok(Self::Sprite),
            _ => Err(invalid("vop_coding_type", code)),
        }
    }
}
impl From<CodingType> for u8 {
    fn from(value: CodingType) -> Self {
        value as Self
    }
}

/// Intra DC switching uses the running quantiser **before** this
/// macroblock's DQUANT, or the initial value at a packet boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table="mpeg4_visual.intra_dc_vlc_thr",spec=ISO_14496_2_2004,clause="6.3.5")]
#[repr(u8)]
pub enum DcThreshold {
    #[inspect(value = 0)]
    AlwaysSeparate = 0,
    #[inspect(value = 1)]
    At13 = 1,
    #[inspect(value = 2)]
    At15 = 2,
    #[inspect(value = 3)]
    At17 = 3,
    #[inspect(value = 4)]
    At19 = 4,
    #[inspect(value = 5)]
    At21 = 5,
    #[inspect(value = 6)]
    At23 = 6,
    #[inspect(value = 7)]
    AlwaysTexture = 7,
}
impl DcThreshold {
    pub(super) const BITS: u32 = 3;

    pub fn separate_dc(self, running_quant: std::num::NonZeroU8) -> bool {
        let switch = match self {
            Self::AlwaysSeparate => return true,
            Self::At13 => 13,
            Self::At15 => 15,
            Self::At17 => 17,
            Self::At19 => 19,
            Self::At21 => 21,
            Self::At23 => 23,
            Self::AlwaysTexture => return false,
        };
        running_quant.get() < switch
    }
}
impl TryFrom<u8> for DcThreshold {
    type Error = VideoError;
    fn try_from(code: u8) -> Result<Self, Self::Error> {
        match code {
            0 => Ok(Self::AlwaysSeparate),
            1 => Ok(Self::At13),
            2 => Ok(Self::At15),
            3 => Ok(Self::At17),
            4 => Ok(Self::At19),
            5 => Ok(Self::At21),
            6 => Ok(Self::At23),
            7 => Ok(Self::AlwaysTexture),
            _ => Err(invalid("intra_dc_vlc_thr", code)),
        }
    }
}
impl From<DcThreshold> for u8 {
    fn from(value: DcThreshold) -> Self {
        value as Self
    }
}

codes!(ISO_14496_2_2004, Sprite, "mpeg4_visual.sprite_enable", "6.3.3", 2, "sprite_enable", {
    0 => None,
    1 => Static,
    2 => GlobalMotion,
} reserved [3] []);

// ISO/IEC 14496-2:2004/Amd 3 explicitly assigns colour primaries code 8.
codes!(ISO_14496_2_AMD3, ColourPrimaries, "mpeg4_visual.colour_primaries", "Table 6-8", 8, "colour_primaries", {
    0x01 => Bt709,
    0x02 => Unspecified,
    0x04 => Bt470M,
    0x05 => Bt470Bg,
    0x06 => Smpte170M,
    0x07 => Smpte240M,
    0x08 => GenericFilm,
} reserved [0x03] [0x09..=0xff]);

codes!(ISO_14496_2_AMD3, TransferCharacteristics, "mpeg4_visual.transfer_characteristics", "Table 6-9", 8, "transfer_characteristics", {
    0x01 => Bt709,
    0x02 => Unspecified,
    0x04 => Gamma22,
    0x05 => Gamma28,
    0x06 => Smpte170M,
    0x07 => Smpte240M,
    0x08 => Linear,
    0x09 => Log100,
    0x0a => Log316,
    0x0b => Iec61966_2_4,
    0x0c => Bt1361,
} reserved [0x03] [0x0d..=0xff]);

codes!(ISO_14496_2_AMD3, MatrixCoefficients, "mpeg4_visual.matrix_coefficients", "Table 6-10", 8, "matrix_coefficients", {
    0x01 => Bt709,
    0x02 => Unspecified,
    0x04 => Fcc,
    0x05 => Bt470Bg,
    0x06 => Smpte170M,
    0x07 => Smpte240M,
    0x08 => YCgCo,
} reserved [0x03] [0x09..=0xff]);
