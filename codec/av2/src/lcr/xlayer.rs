//! Extended layer descriptions shared by global payloads and local LCRs.

use wire_codec::{BitCursor, FieldSpec, WireSchema, cicp::CicpColorPrimaries};

use super::{
    Av2LcrAuxiliaryType, Av2LcrLayerType, Av2LcrPurpose, Av2LcrRenderingMethod, Av2LcrViewType,
    map_index,
};
use crate::{
    content::{
        Av2Color, Av2ColorDescription, Av2ColorDescriptionIdc, Av2ExplicitColor,
        Av2MatrixCoefficients, Av2TransferCharacteristics,
    },
    errors::{Av2CodecError, Av2CodecResult},
    seq::{Av2BitDepth, Av2ChromaFormat, MAX_NUM_MLAYERS, MAX_NUM_TLAYERS, bounded_uvlc},
};

// The corresponding sequence header signals width and height minus one in at most 16 bits.
const MAX_DIMENSION: u32 = u16::MAX as u32 + 1;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Atlas {
    Absent,
    Local,
    Global,
}

fn dimension<B: BitCursor>(b: &mut B, field: FieldSpec, max: u32) -> Av2CodecResult<u32> {
    let name = field.descriptor().name;
    let n = bounded_uvlc(b, field, name, max)?;
    if n == 0 {
        return Err(b.field_error(field, Av2CodecError::invalid(name, n)));
    }
    Ok(n)
}

fn align<B: BitCursor>(b: &mut B) -> Av2CodecResult<()> {
    let f = Av2LcrXLayerInfo::F;
    let mut index = 0;
    while !b.is_byte_aligned() {
        b.scope_indexed(f.byte_alignment, index, |b| {
            b.try_map_bit(f.zero_bit, |v| {
                if v {
                    return Err(Av2CodecError::invalid("zero_bit", v));
                }
                Ok(())
            })
        })?;
        index += 1;
    }
    Ok(())
}

/// Information for one extended layer in a local or global record.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_xlayer_info", spec = media_standards::AV2, syntax = "5.8.6", semantics = "6.8.7")]
#[wire_transient(
    lcr_rep_info_present_flag,
    domain = Flag,
    doc = "Presence of a representation description."
)]
#[wire_transient(
    lcr_xlayer_purpose_present_flag,
    domain = Flag,
    doc = "Presence of a layer-specific purpose."
)]
#[wire_transient(
    lcr_xlayer_color_info_present_flag,
    domain = Flag,
    doc = "Presence of layer colour information."
)]
#[wire_transient(
    lcr_embedded_layer_info_present_flag,
    domain = Flag,
    doc = "Presence of the embedded layer map."
)]
#[wire_scope(byte_alignment, syntax = "5.2.4", doc = "One byte alignment bit.")]
#[wire_transient(zero_bit, domain = Reserved, syntax = "5.2.4", doc = "Required zero alignment bit.")]
pub struct Av2LcrXLayerInfo {
    /// Sequence dimensions, sample format and cropping window.
    #[wire(domain = Structure)]
    pub lcr_rep_info: Option<Av2LcrRepresentation>,
    /// Application purpose specific to this extended layer.
    #[wire(values = Av2LcrPurpose)]
    pub lcr_xlayer_purpose_id: Option<Av2LcrPurpose>,
    /// Explicit or preset colour description.
    #[wire(domain = Structure)]
    pub lcr_xlayer_color_info: Option<Av2LcrColorInfo>,
    /// Per-embedded-layer information, when present.
    #[wire(domain = Structure)]
    pub lcr_embedded_layer_info: Option<Av2LcrEmbeddedLayerInfo>,
    /// Extended-layer rendering when a global atlas has no per-layer mapping.
    #[wire(domain = Structure)]
    pub xlayer_atlas: Option<Av2LcrXLayerAtlas>,
}

impl Av2LcrXLayerInfo {
    pub(super) fn parse<B: BitCursor>(b: &mut B, atlas: Atlas) -> Av2CodecResult<Self> {
        let f = Self::F;
        let rep = b.bit(f.lcr_rep_info_present_flag)?;
        let purpose = b.bit(f.lcr_xlayer_purpose_present_flag)?;
        let color = b.bit(f.lcr_xlayer_color_info_present_flag)?;
        let embedded = b.bit(f.lcr_embedded_layer_info_present_flag)?;
        let lcr_rep_info = rep
            .then(|| b.scope(f.lcr_rep_info, Av2LcrRepresentation::parse))
            .transpose()?;
        let lcr_xlayer_purpose_id = purpose
            .then(|| {
                b.try_map_bits(f.lcr_xlayer_purpose_id, 7, |v| {
                    Av2LcrPurpose::try_from(v as u8)
                })
            })
            .transpose()?;
        let lcr_xlayer_color_info = color
            .then(|| b.scope(f.lcr_xlayer_color_info, Av2LcrColorInfo::parse))
            .transpose()?;
        align(b)?;
        let lcr_embedded_layer_info = embedded
            .then(|| {
                b.scope(f.lcr_embedded_layer_info, |b| {
                    Av2LcrEmbeddedLayerInfo::parse(b, atlas, lcr_rep_info.as_ref())
                })
            })
            .transpose()?;
        let xlayer_atlas = (!embedded && atlas == Atlas::Global)
            .then(|| b.scope(f.xlayer_atlas, Av2LcrXLayerAtlas::parse))
            .transpose()?;
        Ok(Self {
            lcr_rep_info,
            lcr_xlayer_purpose_id,
            lcr_xlayer_color_info,
            lcr_embedded_layer_info,
            xlayer_atlas,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.lcr_embedded_layer_info.as_ref().map_or(0, |info| {
            info.layers.capacity() * size_of::<Av2LcrEmbeddedLayer>()
        })
    }
}

/// Assignment of an entire extended layer to a global atlas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_xlayer_atlas", spec = media_standards::AV2, syntax = "5.8.6", semantics = "6.8.7")]
pub struct Av2LcrXLayerAtlas {
    /// Associated atlas segment.
    #[wire(domain = Identifier)]
    pub lcr_xlayer_atlas_segment_id: u8,
    /// Lower values have higher rendering priority.
    #[wire(domain = Numeric)]
    pub lcr_xlayer_priority_order: u8,
    /// How the extended layer combines with earlier layers.
    #[wire(values = Av2LcrRenderingMethod)]
    pub lcr_xlayer_rendering_method: Av2LcrRenderingMethod,
}

impl Av2LcrXLayerAtlas {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            lcr_xlayer_atlas_segment_id: b.u8_bits(f.lcr_xlayer_atlas_segment_id, 8)?,
            lcr_xlayer_priority_order: b.u8_bits(f.lcr_xlayer_priority_order, 8)?,
            lcr_xlayer_rendering_method: b.try_map_bits(f.lcr_xlayer_rendering_method, 8, |v| {
                Av2LcrRenderingMethod::try_from(v as u8)
            })?,
        })
    }
}

/// Maximum coded picture extent and optional interpretation of the decoded samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_rep_info", spec = media_standards::AV2, syntax = "5.8.7", semantics = "6.8.8")]
#[wire_transient(
    lcr_format_info_present_flag,
    domain = Flag,
    doc = "Presence of bit depth and chroma format."
)]
#[wire_transient(
    lcr_cropping_window_present_flag,
    domain = Flag,
    doc = "Presence of four cropping offsets."
)]
pub struct Av2LcrRepresentation {
    /// Maximum picture width in luma samples.
    #[wire(domain = Numeric)]
    pub lcr_max_pic_width: u32,
    /// Maximum picture height in luma samples.
    #[wire(domain = Numeric)]
    pub lcr_max_pic_height: u32,
    /// Sample format when explicitly signalled.
    #[wire(domain = Structure)]
    pub format: Option<Av2LcrFormat>,
    /// Maximum-picture cropping offsets.
    #[wire(domain = Structure)]
    pub cropping_window: Option<Av2LcrCroppingWindow>,
}

impl Av2LcrRepresentation {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let lcr_max_pic_width = dimension(b, f.lcr_max_pic_width, MAX_DIMENSION)?;
        let lcr_max_pic_height = dimension(b, f.lcr_max_pic_height, MAX_DIMENSION)?;
        let format = b.bit(f.lcr_format_info_present_flag)?;
        let crop = b.bit(f.lcr_cropping_window_present_flag)?;
        Ok(Self {
            lcr_max_pic_width,
            lcr_max_pic_height,
            format: format
                .then(|| b.scope(f.format, Av2LcrFormat::parse))
                .transpose()?,
            cropping_window: crop
                .then(|| {
                    b.scope(f.cropping_window, |b| {
                        Av2LcrCroppingWindow::parse(b, lcr_max_pic_width, lcr_max_pic_height)
                    })
                })
                .transpose()?,
        })
    }
}

/// Sample precision and subsampling for a representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_format_info", spec = media_standards::AV2, syntax = "5.8.7", semantics = "6.8.8")]
pub struct Av2LcrFormat {
    /// Decoded sample precision.
    #[wire(values = Av2BitDepth)]
    pub lcr_bit_depth_idc: Av2BitDepth,
    /// Decoded chroma sampling arrangement.
    #[wire(values = Av2ChromaFormat)]
    pub lcr_chroma_format_idc: Av2ChromaFormat,
}

impl Av2LcrFormat {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let depth = bounded_uvlc(
            b,
            f.lcr_bit_depth_idc,
            "lcr_bit_depth_idc",
            Av2BitDepth::Eight.as_u8().into(),
        )?;
        let chroma = bounded_uvlc(
            b,
            f.lcr_chroma_format_idc,
            "lcr_chroma_format_idc",
            Av2ChromaFormat::Yuv422.as_u8().into(),
        )?;
        Ok(Self {
            lcr_bit_depth_idc: Av2BitDepth::try_from(depth as u8)?,
            lcr_chroma_format_idc: Av2ChromaFormat::try_from(chroma as u8)?,
        })
    }
}

/// Offsets applied after upscaling to the maximum picture extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_cropping_window", spec = media_standards::AV2, syntax = "5.8.7", semantics = "6.8.8")]
pub struct Av2LcrCroppingWindow {
    /// Offset from the left edge in luma samples.
    #[wire(domain = Numeric)]
    pub lcr_cropping_win_left_offset: u16,
    /// Offset from the right edge in luma samples.
    #[wire(domain = Numeric)]
    pub lcr_cropping_win_right_offset: u16,
    /// Offset from the top edge in luma samples.
    #[wire(domain = Numeric)]
    pub lcr_cropping_win_top_offset: u16,
    /// Offset from the bottom edge in luma samples.
    #[wire(domain = Numeric)]
    pub lcr_cropping_win_bottom_offset: u16,
}

impl Av2LcrCroppingWindow {
    fn parse<B: BitCursor>(b: &mut B, width: u32, height: u32) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut offset = |field: FieldSpec, dimension: u32| {
            bounded_uvlc(b, field, field.descriptor().name, dimension - 1).map(|v| v as u16)
        };
        Ok(Self {
            lcr_cropping_win_left_offset: offset(f.lcr_cropping_win_left_offset, width)?,
            lcr_cropping_win_right_offset: offset(f.lcr_cropping_win_right_offset, width)?,
            lcr_cropping_win_top_offset: offset(f.lcr_cropping_win_top_offset, height)?,
            lcr_cropping_win_bottom_offset: offset(f.lcr_cropping_win_bottom_offset, height)?,
        })
    }
}

/// The embedded layer mask and one description for each set bit.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_embedded_layer_info", spec = media_standards::AV2, syntax = "5.8.8", semantics = "6.8.9")]
pub struct Av2LcrEmbeddedLayerInfo {
    /// Bit j indicates that embedded layer j is present.
    #[wire(domain = Bitmask)]
    pub lcr_mlayer_map: u8,
    /// Entries in ascending embedded layer ID order.
    #[wire(rename = "embedded_layer", domain = Structure)]
    pub layers: Vec<Av2LcrEmbeddedLayer>,
}

impl Av2LcrEmbeddedLayerInfo {
    fn parse<B: BitCursor>(
        b: &mut B,
        atlas: Atlas,
        rep: Option<&Av2LcrRepresentation>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let lcr_mlayer_map = b.u8_bits(f.lcr_mlayer_map, u32::from(MAX_NUM_MLAYERS))?;
        let mut layers = Vec::with_capacity(lcr_mlayer_map.count_ones() as usize);
        for id in 0..MAX_NUM_MLAYERS {
            if lcr_mlayer_map & (1 << id) != 0 {
                layers.push(b.scope_indexed(f.layers, u32::from(id), |b| {
                    Av2LcrEmbeddedLayer::parse(b, id, atlas, rep)
                })?);
            }
        }
        Ok(Self {
            lcr_mlayer_map,
            layers,
        })
    }

    /// Resolve sparse embedded layer IDs against the signalled bitmap.
    pub fn layer(&self, id: u8) -> Option<&Av2LcrEmbeddedLayer> {
        self.layers.get(map_index(self.lcr_mlayer_map.into(), id)?)
    }
}

/// One embedded layer and its optional atlas mapping, view and resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_embedded_layer", spec = media_standards::AV2, syntax = "5.8.8", semantics = "6.8.9")]
#[wire_transient(
    lcr_same_sh_max_resolution_flag,
    domain = Flag,
    doc = "No explicit dimensions when set."
)]
pub struct Av2LcrEmbeddedLayer {
    /// Bit k indicates that temporal layer k is present.
    #[wire(domain = Bitmask)]
    pub lcr_tlayer_map: u8,
    /// Per-layer atlas association and composition order.
    #[wire(domain = Structure)]
    pub atlas: Option<Av2LcrLayerAtlas>,
    /// Role of the embedded layer.
    #[wire(values = Av2LcrLayerType)]
    pub lcr_layer_type: Av2LcrLayerType,
    /// Purpose of an auxiliary image.
    #[wire(values = Av2LcrAuxiliaryType)]
    pub lcr_auxiliary_type: Option<Av2LcrAuxiliaryType>,
    /// Perspective associated with the image.
    #[wire(values = Av2LcrViewType)]
    pub lcr_view_type: Av2LcrViewType,
    /// Explicitly identified perspective.
    #[wire(domain = Identifier)]
    pub lcr_view_id: Option<u8>,
    /// Prediction dependencies on smaller layer IDs, inferred zero for layer zero.
    #[wire(domain = Bitmask)]
    pub lcr_dependent_layer_map: u8,
    /// Explicit limits, absent when the sequence maxima apply.
    #[wire(domain = Structure)]
    pub resolution: Option<Av2LcrResolution>,
}

impl Av2LcrEmbeddedLayer {
    fn parse<B: BitCursor>(
        b: &mut B,
        id: u8,
        atlas: Atlas,
        rep: Option<&Av2LcrRepresentation>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let lcr_tlayer_map = b.u8_bits(f.lcr_tlayer_map, MAX_NUM_TLAYERS)?;
        let atlas = (atlas != Atlas::Absent)
            .then(|| b.scope(f.atlas, Av2LcrLayerAtlas::parse))
            .transpose()?;
        let lcr_layer_type =
            b.try_map_bits(f.lcr_layer_type, 8, |v| Av2LcrLayerType::try_from(v as u8))?;
        let lcr_auxiliary_type = (lcr_layer_type == Av2LcrLayerType::Auxiliary)
            .then(|| {
                b.try_map_bits(f.lcr_auxiliary_type, 8, |v| {
                    Ok::<_, Av2CodecError>(Av2LcrAuxiliaryType::from(v as u8))
                })
            })
            .transpose()?;
        let lcr_view_type =
            b.try_map_bits(f.lcr_view_type, 8, |v| Av2LcrViewType::try_from(v as u8))?;
        let lcr_view_id = (lcr_view_type == Av2LcrViewType::Explicit)
            .then(|| b.u8_bits(f.lcr_view_id, 8))
            .transpose()?;
        let lcr_dependent_layer_map = if id == 0 {
            0
        } else {
            b.u8_bits(f.lcr_dependent_layer_map, id.into())?
        };
        let resolution = (!b.bit(f.lcr_same_sh_max_resolution_flag)?)
            .then(|| b.scope(f.resolution, |b| Av2LcrResolution::parse(b, rep)))
            .transpose()?;
        align(b)?;
        Ok(Self {
            lcr_tlayer_map,
            atlas,
            lcr_layer_type,
            lcr_auxiliary_type,
            lcr_view_type,
            lcr_view_id,
            lcr_dependent_layer_map,
            resolution,
        })
    }
}

/// Rendering of one embedded layer on an atlas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_layer_atlas", spec = media_standards::AV2, syntax = "5.8.8", semantics = "6.8.9")]
pub struct Av2LcrLayerAtlas {
    /// Associated atlas segment.
    #[wire(domain = Identifier)]
    pub lcr_layer_atlas_segment_id: u8,
    /// Lower values have higher rendering priority.
    #[wire(domain = Numeric)]
    pub lcr_priority_order: u8,
    /// How the embedded layer combines with earlier layers.
    #[wire(values = Av2LcrRenderingMethod)]
    pub lcr_rendering_method: Av2LcrRenderingMethod,
}

impl Av2LcrLayerAtlas {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            lcr_layer_atlas_segment_id: b.u8_bits(f.lcr_layer_atlas_segment_id, 8)?,
            lcr_priority_order: b.u8_bits(f.lcr_priority_order, 8)?,
            lcr_rendering_method: b.try_map_bits(f.lcr_rendering_method, 8, |v| {
                Av2LcrRenderingMethod::try_from(v as u8)
            })?,
        })
    }
}

/// Explicit resolution limits of an embedded layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_resolution", spec = media_standards::AV2, syntax = "5.8.8", semantics = "6.8.9")]
pub struct Av2LcrResolution {
    /// Upper bound on coded frame width.
    #[wire(domain = Numeric)]
    pub lcr_max_expected_width: u32,
    /// Upper bound on coded frame height.
    #[wire(domain = Numeric)]
    pub lcr_max_expected_height: u32,
}

impl Av2LcrResolution {
    fn parse<B: BitCursor>(b: &mut B, rep: Option<&Av2LcrRepresentation>) -> Av2CodecResult<Self> {
        let f = Self::F;
        let width = rep.map_or(MAX_DIMENSION, |r| r.lcr_max_pic_width);
        let height = rep.map_or(MAX_DIMENSION, |r| r.lcr_max_pic_height);
        Ok(Self {
            lcr_max_expected_width: dimension(b, f.lcr_max_expected_width, width)?,
            lcr_max_expected_height: dimension(b, f.lcr_max_expected_height, height)?,
        })
    }
}

/// An extended layer's colour description, using the operating point colour table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_xlayer_color_info", spec = media_standards::AV2, syntax = "5.8.9", semantics = "6.8.10")]
pub struct Av2LcrColorInfo {
    /// Rice-Golomb coded selector.
    #[wire(values = Av2ColorDescriptionIdc)]
    pub layer_color_description_idc: Av2ColorDescriptionIdc,
    /// Three explicitly coded colour components when the selector is zero.
    #[wire(skip)]
    pub explicit: Option<Av2LcrExplicitColor>,
    /// True for full swing, false for studio swing.
    #[wire(domain = Flag)]
    pub layer_full_range_flag: bool,
}

/// Explicit colour triplet for an extended layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "layer_explicit_color", spec = media_standards::AV2, syntax = "5.8.9", semantics = "6.8.10")]
pub struct Av2LcrExplicitColor {
    /// Chromaticity coordinates and white point.
    #[wire(values = wire_codec::cicp::CicpColorPrimariesV4)]
    pub layer_color_primaries: CicpColorPrimaries,
    /// Transfer characteristics including AV2 reservations.
    #[wire(values = Av2TransferCharacteristics)]
    pub layer_transfer_characteristics: Av2TransferCharacteristics,
    /// Colour component transform.
    #[wire(values = wire_codec::cicp::CicpMatrixCoefficientsV4)]
    pub layer_matrix_coefficients: Av2MatrixCoefficients,
}

impl Av2LcrColorInfo {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let layer_color_description_idc =
            b.scope(f.layer_color_description_idc, Av2ColorDescription::read_idc)?;
        let explicit = if layer_color_description_idc == Av2ColorDescriptionIdc::Explicit {
            let e = Av2LcrExplicitColor::F;
            Some(Av2LcrExplicitColor {
                layer_color_primaries: b.try_map_bits(e.layer_color_primaries, 8, |v| {
                    CicpColorPrimaries::try_from(v as u8)
                })?,
                layer_transfer_characteristics: b.try_map_bits(
                    e.layer_transfer_characteristics,
                    8,
                    |v| Av2TransferCharacteristics::try_from(v as u8),
                )?,
                layer_matrix_coefficients: b.try_map_bits(e.layer_matrix_coefficients, 8, |v| {
                    Av2MatrixCoefficients::try_from(v as u8)
                })?,
            })
        } else {
            None
        };
        Ok(Self {
            layer_color_description_idc,
            explicit,
            layer_full_range_flag: b.bit(f.layer_full_range_flag)?,
        })
    }

    /// Resolve the common colour presets without assigning meaning to future codes.
    pub fn color(&self) -> Option<Av2Color> {
        Av2ColorDescription {
            ci_color_description_idc: self.layer_color_description_idc,
            explicit: self.explicit.map(|v| Av2ExplicitColor {
                ci_color_primaries: v.layer_color_primaries,
                ci_transfer_characteristics: v.layer_transfer_characteristics,
                ci_matrix_coefficients: v.layer_matrix_coefficients,
            }),
            ci_full_range_flag: self.layer_full_range_flag,
        }
        .color()
    }
}
