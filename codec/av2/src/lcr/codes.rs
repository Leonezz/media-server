//! Layer configuration identifiers from AV2 Tables 6.6–6.10 and Annex A.

use wire_codec::InspectLabel;

use crate::{
    codes::byte_codes,
    errors::{Av2CodecError, Av2CodecResult},
};

byte_codes! {
    Av2LcrPurpose, "lcr_global_purpose_id", "av2.lcr.purpose", "Table 6.6", {
        0 => Unspecified, "Unspecified";
        1 => Stereoscopic, "Stereoscopic Viewports";
        2 => Immersive, "Immersive Multiple Viewports";
        3 => ImmersiveAlpha, "Immersive Multiple Viewports + Alpha";
        4 => ImmersiveDepth, "Immersive Multiple Viewports + Depth";
        5 => ImmersiveAlphaDepth, "Immersive Multiple Viewports + Alpha + Depth";
        6 => Multiview, "Multiview Playback";
        7 => Subregion, "Subregion Playback";
    }
    reserved ReservedLcrPurpose, 8..=127;
}

byte_codes! {
    Av2LcrRenderingMethod, "lcr_rendering_method", "av2.lcr.rendering_method", "Table 6.7", {
        0 => Overwrite, "Overwrite";
        1 => Blend, "Blend 50%";
        2 => Multiply, "Multiply";
        3 => Darken, "Darken";
        4 => Lighten, "Lighten";
    }
    reserved ReservedLcrRenderingMethod, 5..=255;
}

byte_codes! {
    Av2LcrLayerType, "lcr_layer_type", "av2.lcr.layer_type", "Table 6.8", {
        0 => Texture, "TEXTURE_LAYER";
        1 => Auxiliary, "AUX_LAYER";
    }
    reserved ReservedLcrLayerType, 2..=255;
}

/// Unassigned auxiliary layer code preserved without interpreting its samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReservedLcrAuxiliaryType(u8);

impl From<ReservedLcrAuxiliaryType> for u64 {
    fn from(code: ReservedLcrAuxiliaryType) -> Self {
        Self::from(code.0)
    }
}

/// Auxiliary layer whose application is defined outside the bitstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnspecifiedLcrAuxiliaryType(u8);

impl From<UnspecifiedLcrAuxiliaryType> for u64 {
    fn from(code: UnspecifiedLcrAuxiliaryType) -> Self {
        Self::from(code.0)
    }
}

/// Interpretation of the additional image carried by an auxiliary layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "av2.lcr.auxiliary_type", spec = media_standards::AV2, clause = "Table 6.9")]
pub enum Av2LcrAuxiliaryType {
    #[inspect(value = 0, label = "ALPHA_AUX")]
    Alpha,
    #[inspect(value = 1, label = "DEPTH_AUX")]
    Depth,
    #[inspect(value = 2, label = "SEGMENTATION_AUX")]
    Segmentation,
    #[inspect(value = 3, label = "GAIN_MAP_AUX")]
    GainMap,
    #[inspect(range = 128..=159, status = unspecified)]
    Unspecified(UnspecifiedLcrAuxiliaryType),
    #[inspect(range = 4..=127, range = 160..=255, status = reserved)]
    Reserved(ReservedLcrAuxiliaryType),
}

impl From<u8> for Av2LcrAuxiliaryType {
    fn from(code: u8) -> Self {
        match code {
            0 => Self::Alpha,
            1 => Self::Depth,
            2 => Self::Segmentation,
            3 => Self::GainMap,
            128..=159 => Self::Unspecified(UnspecifiedLcrAuxiliaryType(code)),
            4..=127 | 160..=255 => Self::Reserved(ReservedLcrAuxiliaryType(code)),
        }
    }
}

impl Av2LcrAuxiliaryType {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Alpha => 0,
            Self::Depth => 1,
            Self::Segmentation => 2,
            Self::GainMap => 3,
            Self::Unspecified(code) => code.0,
            Self::Reserved(code) => code.0,
        }
    }
}

impl From<Av2LcrAuxiliaryType> for u8 {
    fn from(value: Av2LcrAuxiliaryType) -> Self {
        value.as_u8()
    }
}

byte_codes! {
    Av2LcrViewType, "lcr_view_type", "av2.lcr.view_type", "Table 6.10", {
        0 => Unspecified, "VIEW_UNSPECIFIED";
        1 => Center, "VIEW_CENTER";
        2 => Left, "VIEW_LEFT";
        3 => Right, "VIEW_RIGHT";
        4 => Explicit, "VIEW_EXPLICIT";
    }
    reserved ReservedLcrViewType, 5..=255;
}

byte_codes! {
    Av2LcrConfiguration, "lcr_config_idc", "av2.lcr.configuration", "Table A.5", {
        0 => Main420, "C_Main_420_10";
        1 => Main422, "C_Main_422_10";
        2 => Main444, "C_Main_444_10";
    }
    reserved ReservedLcrConfiguration, 3..=63;
}

byte_codes! {
    Av2LcrInterop, "lcr_max_interop", "av2.lcr.interop", "Table A.3", {
        0 => Ip0, "IP0";
        1 => Ip1, "IP1";
        2 => Ip2, "IP2";
        15 => Maximum, "Maximum";
    }
    reserved ReservedLcrInterop, 3..=14;
}
