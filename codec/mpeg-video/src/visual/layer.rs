//! Video object layer syntax. Only a fully parsed rectangular layer can
//! supply the context for the next video object plane.
use super::{
    Context, DeferredReason, Section,
    codes::{AspectRatio, ChromaFormat, LayerType, LayerVersion, Priority, Shape, Sprite},
    marker,
    object::priority,
    plane::Layout,
    quant::{Matrices, Precision},
    timing::Timing,
};
use crate::{VideoResult, error::invalid};
use std::num::{NonZeroU8, NonZeroU16};
use wire_codec::{BitCursor, FieldSpec, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
pub struct LayerIdentifier {
    /// Coded version of this layer.
    #[wire(values=LayerVersion)]
    pub video_object_layer_verid: LayerVersion,
    /// Layer priority, with one denoting highest priority.
    #[wire(values=Priority)]
    pub video_object_layer_priority: Priority,
}

impl LayerIdentifier {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            video_object_layer_verid: b.try_map_bits(
                f.video_object_layer_verid,
                LayerVersion::BITS,
                |v| LayerVersion::try_from(v as u8),
            )?,
            video_object_layer_priority: priority(b, f.video_object_layer_priority)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
pub struct PixelAspect {
    /// Explicit horizontal sample extent.
    pub par_width: NonZeroU8,
    /// Explicit vertical sample extent.
    pub par_height: NonZeroU8,
}

impl PixelAspect {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            par_width: b.try_map_bits(f.par_width, 8, |v| {
                NonZeroU8::new(v as u8).ok_or_else(|| invalid("par_width", v))
            })?,
            par_height: b.try_map_bits(f.par_height, 8, |v| {
                NonZeroU8::new(v as u8).ok_or_else(|| invalid("par_height", v))
            })?,
        })
    }
}

const RATE_LOW_BITS: u32 = 15;
const BUFFER_LOW_BITS: u32 = 3;
const OCCUPANCY_LOW_BITS: u32 = 15;
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(marker_bit, doc = "Fixed one between parts of VBV parameters.")]
pub struct BufferModel {
    /// Upper fifteen bits of the coded bit rate.
    pub first_half_bit_rate: u16,
    /// Lower fifteen bits of the coded bit rate.
    pub latter_half_bit_rate: u16,
    /// Upper fifteen bits of the buffer size.
    pub first_half_vbv_buffer_size: u16,
    /// Lower three bits of the buffer size.
    pub latter_half_vbv_buffer_size: u8,
    /// Upper eleven bits of the initial occupancy.
    pub first_half_vbv_occupancy: u16,
    /// Lower fifteen bits of the initial occupancy.
    pub latter_half_vbv_occupancy: u16,
}
impl BufferModel {
    pub fn bit_rate_code(&self) -> u32 {
        (u32::from(self.first_half_bit_rate) << RATE_LOW_BITS)
            | u32::from(self.latter_half_bit_rate)
    }
    pub fn buffer_size_code(&self) -> u32 {
        (u32::from(self.first_half_vbv_buffer_size) << BUFFER_LOW_BITS)
            | u32::from(self.latter_half_vbv_buffer_size)
    }
    pub fn occupancy_code(&self) -> u32 {
        (u32::from(self.first_half_vbv_occupancy) << OCCUPANCY_LOW_BITS)
            | u32::from(self.latter_half_vbv_occupancy)
    }

    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let first_half_bit_rate = b.u16_bits(f.first_half_bit_rate, 15)?;
        marker(b, f.marker_bit)?;
        let latter_half_bit_rate = b.u16_bits(f.latter_half_bit_rate, RATE_LOW_BITS)?;
        marker(b, f.marker_bit)?;
        let first_half_vbv_buffer_size = b.u16_bits(f.first_half_vbv_buffer_size, 15)?;
        marker(b, f.marker_bit)?;
        let latter_half_vbv_buffer_size =
            b.u8_bits(f.latter_half_vbv_buffer_size, BUFFER_LOW_BITS)?;
        let first_half_vbv_occupancy = b.u16_bits(f.first_half_vbv_occupancy, 11)?;
        marker(b, f.marker_bit)?;
        let latter_half_vbv_occupancy =
            b.u16_bits(f.latter_half_vbv_occupancy, OCCUPANCY_LOW_BITS)?;
        marker(b, f.marker_bit)?;
        Ok(Self {
            first_half_bit_rate,
            latter_half_bit_rate,
            first_half_vbv_buffer_size,
            latter_half_vbv_buffer_size,
            first_half_vbv_occupancy,
            latter_half_vbv_occupancy,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(vbv_parameters, doc = "A video buffering verifier model is present.")]
pub struct Control {
    /// Colour subsampling of this layer.
    #[wire(values=ChromaFormat)]
    pub chroma_format: ChromaFormat,
    /// Low-delay operation is signalled.
    pub low_delay: bool,
    /// Explicit VBV parameters.
    pub vbv: Option<BufferModel>,
}

impl Control {
    fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        Ok(Self {
            chroma_format: b.try_map_bits(f.chroma_format, ChromaFormat::BITS, |v| {
                ChromaFormat::try_from(v as u8)
            })?,
            low_delay: b.bit(f.low_delay)?,
            vbv: if b.bit(f.vbv_parameters)? {
                Some(b.scope(f.vbv, BufferModel::read)?)
            } else {
                None
            },
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
pub struct NewPrediction {
    /// Requested return channel message.
    pub requested_upstream_message_type: u8,
    /// Prediction segment granularity.
    pub newpred_segment_type: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(data_partitioned, doc = "A separate reversible VLC flag follows.")]
#[wire_transient(newpred_enable, doc = "New prediction parameters are present.")]
#[wire_transient(scalability, doc = "A scalable layer description follows.")]
pub struct Resilience {
    /// Whether packet resynchronisation markers are suppressed.
    pub resync_marker_disable: bool,
    /// Reversible variable length coding for partitioned data.
    pub reversible_vlc: Option<bool>,
    /// Explicit reference-picture signalling.
    pub new_prediction: Option<NewPrediction>,
    /// Whether I/P planes can select reduced resolution.
    pub reduced_resolution_vop_enable: Option<bool>,
    #[wire(skip)]
    pub scalable_layer: Option<super::Deferred>,
}

impl Resilience {
    fn read(b: &mut impl BitCursor, version: LayerVersion, end: usize) -> VideoResult<Self> {
        let f = Self::F;
        let resync_marker_disable = b.bit(f.resync_marker_disable)?;
        let reversible_vlc = if b.bit(f.data_partitioned)? {
            Some(b.bit(f.reversible_vlc)?)
        } else {
            None
        };
        let (new_prediction, reduced_resolution_vop_enable) = if version != LayerVersion::One {
            let prediction = if b.bit(f.newpred_enable)? {
                Some(b.scope(f.new_prediction, |b| {
                    let m = NewPrediction::F;
                    Ok::<_, crate::VideoError>(NewPrediction {
                        requested_upstream_message_type: b
                            .u8_bits(m.requested_upstream_message_type, 2)?,
                        newpred_segment_type: b.bit(m.newpred_segment_type)?,
                    })
                })?)
            } else {
                None
            };
            (prediction, Some(b.bit(f.reduced_resolution_vop_enable)?))
        } else {
            (None, None)
        };
        let scalable_layer = if b.bit(f.scalability)? {
            Some(super::Deferred::read(b, end, DeferredReason::Scalability)?)
        } else {
            super::stuffing(b)?;
            None
        };
        Ok(Self {
            resync_marker_disable,
            reversible_vlc,
            new_prediction,
            reduced_resolution_vop_enable,
            scalable_layer,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(not_8_bit, doc = "Quantiser and sample precisions are present.")]
#[wire_transient(quant_type, doc = "Matrix-based quantisation is selected.")]
#[wire_transient(
    complexity_estimation_disable,
    doc = "No complexity-estimation header follows."
)]
#[wire_scope(
    error_resilience,
    doc = "Resynchronisation, partitioning and prediction."
)]
pub struct Tools {
    /// Explicit quantiser and source precisions.
    pub precision: Option<Precision>,
    /// Matrix-based quantisation parameters.
    pub matrices: Option<Matrices>,
    /// Quarter-pixel compensation in later versions.
    pub quarter_sample: Option<bool>,
    #[wire(skip)]
    pub resilience: Section<Resilience>,
}
impl Tools {
    fn read(b: &mut impl BitCursor, version: LayerVersion, end: usize) -> VideoResult<Self> {
        let f = Self::F;
        let precision = if b.bit(f.not_8_bit)? {
            Some(b.scope(f.precision, Precision::read)?)
        } else {
            None
        };
        let matrices = if b.bit(f.quant_type)? {
            Some(b.scope(f.matrices, Matrices::read)?)
        } else {
            None
        };
        let quarter_sample = if version != LayerVersion::One {
            Some(b.bit(f.quarter_sample)?)
        } else {
            None
        };
        let resilience = if b.bit(f.complexity_estimation_disable)? {
            Section::Parsed(b.scope(f.error_resilience, |b| Resilience::read(b, version, end))?)
        } else {
            Section::defer(b, end, DeferredReason::ComplexityEstimation)?
        };
        Ok(Self {
            precision,
            matrices,
            quarter_sample,
            resilience,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(marker_bit, doc = "Fixed one between rectangular dimensions.")]
#[wire_scope(coding_tools, doc = "Quantisation, compensation and resilience.")]
pub struct Rectangle {
    /// Width in luma samples.
    pub video_object_layer_width: NonZeroU16,
    /// Height in luma lines.
    pub video_object_layer_height: NonZeroU16,
    /// Interlaced coding tools are available.
    pub interlaced: bool,
    /// Overlapped block motion compensation is disabled.
    pub obmc_disable: bool,
    /// Sprite coding mode for this version.
    #[wire(values=Sprite)]
    pub sprite_enable: Sprite,
    #[wire(skip)]
    pub tools: Section<Tools>,
}

pub(super) const DIMENSION_BITS: u32 = 13;
pub(super) const QUANT_BITS: u8 = 5;

fn dimension(
    b: &mut impl BitCursor,
    field: FieldSpec,
    name: &'static str,
) -> VideoResult<NonZeroU16> {
    b.try_map_bits(field, DIMENSION_BITS, |v| {
        NonZeroU16::new(v as u16).ok_or_else(|| invalid(name, v))
    })
}

impl Rectangle {
    fn read(b: &mut impl BitCursor, version: LayerVersion, end: usize) -> VideoResult<Self> {
        let f = Self::F;
        marker(b, f.marker_bit)?;
        let video_object_layer_width =
            dimension(b, f.video_object_layer_width, "video_object_layer_width")?;
        marker(b, f.marker_bit)?;
        let video_object_layer_height =
            dimension(b, f.video_object_layer_height, "video_object_layer_height")?;
        marker(b, f.marker_bit)?;
        let interlaced = b.bit(f.interlaced)?;
        let obmc_disable = b.bit(f.obmc_disable)?;
        let sprite_bits = if version == LayerVersion::One {
            1
        } else {
            Sprite::BITS
        };
        let sprite_enable =
            b.try_map_bits(f.sprite_enable, sprite_bits, |v| Sprite::try_from(v as u8))?;
        let tools = if sprite_enable == Sprite::None {
            Section::Parsed(b.scope(f.coding_tools, |b| Tools::read(b, version, end))?)
        } else {
            Section::defer(b, end, DeferredReason::Sprite)?
        };
        Ok(Self {
            video_object_layer_width,
            video_object_layer_height,
            interlaced,
            obmc_disable,
            sprite_enable,
            tools,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(
    vol_control_parameters,
    doc = "Chroma, low delay and buffer model follow."
)]
#[wire_scope(
    rectangular_layer,
    doc = "Parameters specific to rectangular pictures."
)]
pub struct VideoLayer {
    /// Pixel aspect ratio code.
    #[wire(values=AspectRatio)]
    pub aspect_ratio_info: AspectRatio,
    /// Explicit pixel aspect ratio when the code is extended.
    pub extended_par: Option<PixelAspect>,
    /// Optional buffer and sampling constraints.
    pub control: Option<Control>,
    /// Representation of the object boundary.
    #[wire(values=Shape)]
    pub video_object_layer_shape: Shape,
    /// Additional shape mode for grayscale layers.
    pub video_object_layer_shape_extension: Option<u8>,
    /// Clock for the planes in this layer.
    pub timing: Timing,
    #[wire(skip)]
    pub rectangle: Section<Rectangle>,
}

impl VideoLayer {
    fn read(b: &mut impl BitCursor, version: LayerVersion, end: usize) -> VideoResult<Self> {
        let f = Self::F;
        let aspect_ratio_info = b.try_map_bits(f.aspect_ratio_info, AspectRatio::BITS, |v| {
            AspectRatio::try_from(v as u8)
        })?;
        let extended_par = if aspect_ratio_info == AspectRatio::Extended {
            Some(b.scope(f.extended_par, PixelAspect::read)?)
        } else {
            None
        };
        let control = if b.bit(f.vol_control_parameters)? {
            Some(b.scope(f.control, Control::read)?)
        } else {
            None
        };
        let video_object_layer_shape =
            b.try_map_bits(f.video_object_layer_shape, 2, |v| Shape::try_from(v as u8))?;
        let video_object_layer_shape_extension =
            if video_object_layer_shape == Shape::Grayscale && version != LayerVersion::One {
                Some(b.u8_bits(f.video_object_layer_shape_extension, 4)?)
            } else {
                None
            };
        let timing = b.scope(f.timing, Timing::read)?;
        let rectangle = if video_object_layer_shape == Shape::Rectangular {
            Section::Parsed(b.scope(f.rectangular_layer, |b| Rectangle::read(b, version, end))?)
        } else {
            Section::defer(b, end, DeferredReason::NonRectangular)?
        };
        Ok(Self {
            aspect_ratio_info,
            extended_par,
            control,
            video_object_layer_shape,
            video_object_layer_shape_extension,
            timing,
            rectangle,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(
    is_object_layer_identifier,
    doc = "Explicit version and priority follow."
)]
#[wire_scope(video_layer, doc = "Visual object layer parameters.")]
pub struct Layer {
    /// Signals independent access to this layer.
    pub random_accessible_vol: bool,
    /// Selects the layer coding tools.
    #[wire(values=LayerType)]
    pub video_object_type_indication: LayerType,
    /// Explicit version and priority. An implicit version is inherited
    /// from the enclosing visual object, never the previous layer.
    pub identifier: Option<LayerIdentifier>,
    #[wire(skip)]
    pub body: Section<VideoLayer>,
}
impl LayerType {
    fn deferred(self) -> Option<DeferredReason> {
        match self {
            Self::SimpleStudio | Self::CoreStudio => Some(DeferredReason::Studio),
            Self::Reserved(_) => Some(DeferredReason::UnknownLayer),
            Self::FineGranularityScalable => Some(DeferredReason::Scalability),
            _ => None,
        }
    }
}

impl LayerVersion {
    fn deferred(self) -> Option<DeferredReason> {
        match self {
            Self::Studio => Some(DeferredReason::Studio),
            Self::Reserved(_) => Some(DeferredReason::UnknownLayer),
            Self::One | Self::Two | Self::Five => None,
        }
    }
}

impl Layer {
    pub(super) fn read(b: &mut impl BitCursor, context: Context, end: usize) -> VideoResult<Self> {
        let f = Self::F;
        let random_accessible_vol = b.bit(f.random_accessible_vol)?;
        let video_object_type_indication =
            b.try_map_bits(f.video_object_type_indication, LayerType::BITS, |v| {
                LayerType::try_from(v as u8)
            })?;
        let early = if context.studio_sequence() {
            Some(DeferredReason::Studio)
        } else {
            video_object_type_indication.deferred()
        };
        let (identifier, body) = if let Some(reason) = early {
            (None, Section::defer(b, end, reason)?)
        } else {
            let identifier = b
                .bit(f.is_object_layer_identifier)?
                .then(|| b.scope(f.identifier, LayerIdentifier::read))
                .transpose()?;
            let version = match identifier {
                Some(id) => id.video_object_layer_verid,
                None => LayerVersion::try_from(u8::from(context.object_version()))?,
            };
            let body = if let Some(reason) = version.deferred() {
                Section::defer(b, end, reason)?
            } else {
                Section::Parsed(b.scope(f.video_layer, |b| VideoLayer::read(b, version, end))?)
            };
            (identifier, body)
        };
        Ok(Self {
            random_accessible_vol,
            video_object_type_indication,
            identifier,
            body,
        })
    }

    pub(super) fn rectangular(&self) -> Result<Rectangular<'_>, DeferredReason> {
        let layer = self.body.available()?;
        // Public syntax values may also have been assembled by a caller.
        if let Some(reason) = self.video_object_type_indication.deferred().or_else(|| {
            self.identifier
                .and_then(|id| id.video_object_layer_verid.deferred())
        }) {
            return Err(reason);
        }
        if layer.video_object_layer_shape != Shape::Rectangular {
            return Err(DeferredReason::NonRectangular);
        }
        let rectangle = layer.rectangle.available()?;
        if rectangle.sprite_enable != Sprite::None {
            return Err(DeferredReason::Sprite);
        }
        let tools = rectangle.tools.available()?;
        let resilience = tools.resilience.available()?;
        if let Some(tail) = &resilience.scalable_layer {
            return Err(tail.reason);
        }
        Ok(Rectangular {
            layer,
            rectangle,
            tools,
            resilience,
        })
    }

    pub(super) fn layout(&self) -> Result<Layout, DeferredReason> {
        self.rectangular().map(|v| v.layout())
    }
}

/// Validated references to the active non-scalable VOL. Header inspection
/// and texture parsing select exactly the same branch of the layer syntax.
pub(super) struct Rectangular<'a> {
    pub layer: &'a VideoLayer,
    pub rectangle: &'a Rectangle,
    pub tools: &'a Tools,
    pub resilience: &'a Resilience,
}
impl Rectangular<'_> {
    pub(super) fn layout(&self) -> Layout {
        let Self {
            layer,
            rectangle,
            tools,
            resilience,
        } = self;
        Layout {
            resolution: layer.timing.vop_time_increment_resolution,
            interlaced: rectangle.interlaced,
            quant_bits: tools
                .precision
                .map_or(QUANT_BITS, |p| p.quant_precision.get()),
            new_prediction: resilience.new_prediction.is_some(),
            reduced_resolution: resilience.reduced_resolution_vop_enable == Some(true),
        }
    }
}
