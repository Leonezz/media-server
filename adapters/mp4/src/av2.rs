//! AV2 file binding. The selected description supplies the
//! external parameter bank. Each physical sample supplies exactly one TU.

mod embedded;
mod pair;
pub use embedded::{Av2EmbeddedAlpha, Av2EmbeddedAlphaPair, Av2EmbeddedLayer};
pub use pair::{Av2PairLayout, Av2PairTimeline, Av2PlaneMatch, Av2PlaneTime};

use bytes::Bytes;
use codec_av2::{
    assembly::{
        Av2AssemblyError, Av2CodedFrame, Av2FrameConfig, Av2OperatingPoint,
        Av2OperatingPointAssembler, Av2Output, Av2TemporalAssembler, Av2TemporalUnit,
    },
    atlas::Av2AtlasLayout,
    content::{
        Av2AspectRatio, Av2AspectRatioIdc, Av2ChromaPosition, Av2ChromaPositions, Av2Color,
        Av2ContentInterpretation, Av2MatrixCoefficients, Av2ScanType, Av2TransferCharacteristics,
    },
    errors::Av2CodecError,
    lcr::{Av2LayerConfigurationRecord, Av2LcrAuxiliaryType, Av2LcrLayerType},
    obu::{Av2Obu, Av2ObuType, GLOBAL_XLAYER_ID},
    ops::{Av2OperatingPointLayers, Av2OperatingPointScope, Av2OpsIntent, Av2OpsLayerSource},
    seq::{Av2ChromaFormat, Av2Level, Av2Profile},
};
use codec_common::MediaFrameTimestamp;
use media_core::sample::SampleClock;
use mp4_formats::boxes::{
    Av2AlphaRole, Av2CodecConfiguration, Av2LayerIdentifier, Av2OperatingPointIdentifier,
    Av2PixelInformationBox, Av2Sample, Av2SampleEntryKind, Av2SapTarget, CmafAv2Sequence,
    ColourInformationBox, ColourType, PixelAspectRatioBox, PixelChannelId, VisualSampleExtensions,
};
use wire_codec::{
    WireDecodeWith,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    inventory::{SampleSapGroups, SapGroupError},
};

impl SampleSapGroups {
    /// AV2-ISOBMFF §3.3.6. Check every identifier, even for samples
    /// explicitly mapped to index zero. Membership does not prove sync.
    /// With no assembled TU, only check the mapping, description indices
    /// and identifier syntax. Missing context cannot prove a layer absent.
    pub fn validate_av2(
        &self,
        scope: Option<&Av2OperatingPointScope<'_>>,
    ) -> Result<(), SapGroupError> {
        for mapping in self.iter() {
            let group = mapping?;
            let (Some((box_type, index)), Some(parameter)) = (group.mapping, group.parameter)
            else {
                continue;
            };
            let fault = |reason| SapGroupError {
                box_type,
                index,
                reason,
            };
            let target = parameter
                .av2_target()
                .map_err(|_| fault("invalid AV2 SAP identifier"))?;
            let Some(scope) = scope else {
                continue;
            };
            match target {
                None | Some(Av2SapTarget::AllLayers) => (),
                Some(Av2SapTarget::Layer(id)) => {
                    let mask = if id.mlayer_id() == Av2LayerIdentifier::ALL_MLAYERS {
                        u8::MAX
                    } else {
                        1 << id.mlayer_id()
                    };
                    let matches = |x| scope.mlayer_mask(x) & mask != 0;
                    let present = if id.xlayer_id() == GLOBAL_XLAYER_ID {
                        (0..GLOBAL_XLAYER_ID).any(matches)
                    } else {
                        matches(id.xlayer_id())
                    };
                    if !present {
                        return Err(fault("AV2 SAP target layer is absent from the sample"));
                    }
                }
                Some(Av2SapTarget::OperatingPoint(id)) => {
                    // An OPS is named by (X, ID), including the global namespace
                    // (§6.10.1). A temporal filter can drop every frame in this
                    // TU without removing a point from its active set.
                    let count = scope.point_count(id.xlayer_id(), id.ops_id());
                    if count == 0
                        || (id.op_index() != Av2OperatingPointIdentifier::ALL_POINTS
                            && id.op_index() >= count)
                    {
                        return Err(fault(
                            "AV2 SAP operating point is not active for the sample",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// AV2-ISOBMFF §§2.1 and 3.3.1. Check the original sample clock before
/// edits or rounding. AV2 §§6.4.1 and 7.3.1 give every output of a TU
/// the same time, including in a multistream sequence.
pub fn validate_av2_sample_clock(
    unit: &Av2TemporalUnit,
    clock: SampleClock,
) -> Mp4AdapterResult<()> {
    validate_output_offset(
        unit,
        (clock.composition_offset != i64::from(i32::MIN))
            .then_some(i128::from(clock.composition_offset)),
        clock.timescale.get(),
    )
}

pub(crate) fn validate_av2_frame_timestamp(
    unit: &Av2TemporalUnit,
    timestamp: MediaFrameTimestamp,
) -> Mp4AdapterResult<()> {
    // The non-output sentinel belongs to ctts, not to media nanoseconds.
    validate_output_offset(
        unit,
        Some(i128::from(timestamp.pts()) - i128::from(timestamp.dts())),
        1_000_000_000,
    )
}

fn validate_output_offset(
    unit: &Av2TemporalUnit,
    offset: Option<i128>,
    timescale: u32,
) -> Mp4AdapterResult<()> {
    if offset == Some(0) {
        return Ok(());
    }
    // Assembly checks the common mode of a CMVS. Every completed X
    // ends with a coded output (§7.3.6), even after a hidden key. A
    // later release of an implicit picture does not move its CTS.
    if let Some(frame) = unit
        .frames()
        .last()
        .filter(|f| f.output() != Av2Output::NotOutput)
    {
        let offset = offset.ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable(
                "AV2 output frame has the ctts non-output marker".into(),
            )
        })?;
        if frame.config().syntax().prefix.monotonic_output_order_flag {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "monotonic AV2 output requires CTS=DTS, got an offset of {offset} at timescale {timescale}"
            )));
        }
    }
    Ok(())
}

/// Exact correspondence for synchronous AV2 colour and auxiliary samples.
/// Compare original ticks before conversion to a shared presentation clock.
/// Zero-duration and non-output samples cannot establish a visible pair.
pub fn matching_av2_sample_clocks(colour: SampleClock, alpha: SampleClock) -> bool {
    matching_decode_clocks(colour, alpha) && matching_composition_time(colour, alpha)
}

fn matching_composition_time(colour: SampleClock, alpha: SampleClock) -> bool {
    colour.pts() * i128::from(alpha.timescale.get())
        == alpha.pts() * i128::from(colour.timescale.get())
}

fn matching_decode_clocks(colour: SampleClock, alpha: SampleClock) -> bool {
    let comparable =
        |c: SampleClock| c.duration != 0 && c.composition_offset != i64::from(i32::MIN);
    // The widest term is a u64 DTS times a u32 timescale.
    let equal = |a: i128, b: i128| {
        a * i128::from(alpha.timescale.get()) == b * i128::from(colour.timescale.get())
    };
    comparable(colour)
        && comparable(alpha)
        && equal(i128::from(colour.dts), i128::from(alpha.dts))
        && equal(i128::from(colour.duration), i128::from(alpha.duration))
}

/// Reserved codes are preserved by the wire reader, but do not establish
/// profile coverage or an ordered level bound under §3.2.2.4.
pub(crate) fn validate_cmaf_limits(profile: Av2Profile, level: Av2Level) -> Mp4AdapterResult<()> {
    if !codec_av2::seq::defined_av2_limits(profile, level) {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "reserved AV2 profile or level in a CMAF track".into(),
        ));
    }
    Ok(())
}

/// AV2-ISOBMFF §4. A CMAF track can have multiple descriptions, but
/// its seven sequence properties must remain constant across all of them.
/// An au2C capability declaration alone cannot establish those properties.
#[derive(Default, Clone, Copy)]
pub(crate) enum SequenceConstraint {
    #[default]
    Ordinary,
    Cmaf(Option<CmafAv2Sequence>),
}

impl SequenceConstraint {
    pub(crate) fn observe<'a>(
        &mut self,
        obus: impl IntoIterator<Item = &'a Av2Obu>,
    ) -> Mp4AdapterResult<()> {
        let Self::Cmaf(current) = self else {
            return Ok(());
        };
        for seq in obus.into_iter().filter_map(Av2Obu::sequence_header) {
            validate_cmaf_limits(seq.seq_profile_idc, seq.seq_level_idx)?;
            let next = CmafAv2Sequence::from(seq);
            if current.is_some_and(|key| key != next) {
                return Err(Mp4AdapterError::VideoConfigurationChanged);
            }
            *current = Some(next);
        }
        Ok(())
    }
}

pub(crate) fn single_layer(obu: &Av2Obu) -> Mp4AdapterResult<()> {
    single_layer_for(obu, Av2AlphaRole::Colour)
}

fn single_layer_for(obu: &Av2Obu, role: Av2AlphaRole) -> Mp4AdapterResult<()> {
    let header = obu.header();
    let unsupported = || Mp4AdapterError::UnsupportedCodec("multilayer AV2 file track".into());
    if !matches!(header.xlayer_id(), 0 | GLOBAL_XLAYER_ID)
        || header.mlayer_id() != 0
        || header.obu_type == Av2ObuType::Msdo
        || obu.sequence_header().is_some_and(|s| s.max_mlayer_id != 0)
    {
        return Err(unsupported());
    }
    if let Some(lcr) = obu.layer_configuration_record() {
        if matches!(lcr, Av2LayerConfigurationRecord::Global(g) if g.lcr_xlayer_map != 1) {
            return Err(unsupported());
        }
        if let Some(info) = lcr
            .xlayer(0)
            .and_then(|x| x.lcr_embedded_layer_info.as_ref())
        {
            if info.lcr_mlayer_map != 1 {
                return Err(unsupported());
            }
            let layer = info.layer(0).ok_or_else(unsupported)?;
            let required = match role {
                Av2AlphaRole::Colour => (Av2LcrLayerType::Texture, None),
                Av2AlphaRole::Auxiliary => {
                    (Av2LcrLayerType::Auxiliary, Some(Av2LcrAuxiliaryType::Alpha))
                }
            };
            if (layer.lcr_layer_type, layer.lcr_auxiliary_type) != required {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 layer configuration conflicts with the track role".into(),
                ));
            }
        }
    }
    if let Some(atlas) = obu.atlas_segment() {
        let other_inputs = match &atlas.layout {
            Av2AtlasLayout::Single(_) | Av2AtlasLayout::Enhanced(_) => false,
            Av2AtlasLayout::Basic(b) => b
                .segments
                .iter()
                .any(|s| s.ats_input_stream_id.is_some_and(|x| x != 0)),
            Av2AtlasLayout::Multistream(m) => m.segments.iter().any(|s| {
                s.ats_msi_input_stream_id != 0 || s.ats_msi_alpha_segment_flag == Some(true)
            }),
        };
        if other_inputs {
            return Err(unsupported());
        }
    }
    if let Some(set) = obu.operating_point_set() {
        for op in set.operating_points() {
            if !matches!(
                op.ops_op_intent.unwrap_or_else(|| set.intent()),
                Av2OpsIntent::Unspecified | Av2OpsIntent::Scalability
            ) {
                return Err(unsupported());
            }
            let more = match &op.layers {
                Av2OperatingPointLayers::Local(l) => l.ops_mlayer_info.ops_mlayer_map > 1,
                Av2OperatingPointLayers::Global(g) => {
                    g.ops_xlayer_map != 1
                        || g.layers.iter().any(|l| {
                            matches!(l.ops_mlayer_info,
                        Av2OpsLayerSource::Explicit(map) if map.ops_mlayer_map > 1)
                        })
                }
            };
            if more {
                return Err(unsupported());
            }
        }
    }
    Ok(())
}

// AV2 §7.3.8.11. The default range is studio swing. Do not manufacture
// an external CI for a file that only spells out those same defaults.
pub(crate) const DEFAULT_COLOR: Av2Color = Av2Color {
    primaries: CicpColorPrimaries::Unspecified,
    transfer: Av2TransferCharacteristics::Cicp(CicpTransferCharacteristics::Unspecified),
    matrix: Av2MatrixCoefficients::Cicp(CicpMatrixCoefficients::Unspecified),
    full_range: false,
};

/// AV2-ISOBMFF §§3.2.3 and 3.3.3. Compare the resolved presentation
/// properties, since an explicit triplet and a preset can mean the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Presentation {
    color: Av2Color,
    pub(crate) chroma: Option<Av2ChromaPosition>,
    pub(crate) pasp: Option<PixelAspectRatioBox>,
}

impl Presentation {
    pub(crate) fn from_config(config: &Av2FrameConfig) -> Mp4AdapterResult<Self> {
        let mut result = Self {
            color: DEFAULT_COLOR,
            chroma: None,
            pasp: None,
        };
        let Some(ci) = config.content_interpretation() else {
            return Ok(result);
        };
        // The timed track checks timing_info at each presentation instant.
        // It is not a static property of the visual sample entry (§3.3.3).
        if ci.ci_scan_type_idc != Av2ScanType::Unspecified {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 scan type requires additional container signalling".into(),
            ));
        }
        if let Some(description) = ci.color_description {
            let color = description.color().ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec("unassigned AV2 colour description".into())
            })?;
            result.color = Av2Color::try_new(
                color.primaries.as_u8().into(),
                color.transfer.as_u8().into(),
                color.matrix.as_u8().into(),
                color.full_range,
            )?;
        }
        if let Some(grid) = ci.chroma_positions {
            if grid.ci_chroma_sample_position_top != grid.ci_chroma_sample_position_bottom {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 field-specific chroma locations cannot share one pixi".into(),
                ));
            }
            result.chroma = Some(grid.ci_chroma_sample_position_top);
        }
        result.pasp =
            ci.aspect_ratio
                .and_then(Av2AspectRatio::ratio)
                .map(|(h_spacing, v_spacing)| PixelAspectRatioBox {
                    h_spacing,
                    v_spacing,
                });
        Ok(result)
    }

    pub(crate) fn colr(self) -> ColourInformationBox {
        ColourInformationBox {
            colour_type: ColourType::Nclx {
                colour_primaries: self.color.primaries.as_u8().into(),
                transfer_characteristics: self.color.transfer.as_u8().into(),
                matrix_coefficients: self.color.matrix.as_u8().into(),
                full_range_flag: self.color.full_range,
            },
        }
    }

    pub(crate) fn resolved(
        mut self,
        unit: &Av2TemporalUnit,
        explicit: bool,
    ) -> Mp4AdapterResult<Self> {
        if let Some(color) = layer_color(unit, explicit.then_some(self.color))? {
            self.color = color;
        }
        Ok(self)
    }
}

// §3.2.3.1. Container values take precedence only over unspecified
// components. An explicit range must always agree, including studio swing.
fn layer_color(
    unit: &Av2TemporalUnit,
    container: Option<Av2Color>,
) -> Mp4AdapterResult<Option<Av2Color>> {
    // One sample publishes one presentation. X and M are fixed by the
    // single-layer binding. Check each represented T against the same OPS.
    let first = &unit.frames()[0];
    let color = frame_color(unit, first, container)?;
    let mut seen = 1u8 << first.header().tlayer_id();
    for frame in &unit.frames()[1..] {
        let bit = 1u8 << frame.header().tlayer_id();
        if seen & bit == 0 && frame_color(unit, frame, container)? != color {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        seen |= bit;
    }
    Ok(color)
}

pub(crate) fn frame_color(
    unit: &Av2TemporalUnit,
    frame: &Av2CodedFrame,
    container: Option<Av2Color>,
) -> Mp4AdapterResult<Option<Av2Color>> {
    let mut resolved = container;
    let mut observe = |value: Option<Av2Color>| -> Mp4AdapterResult<()> {
        let color = value.ok_or_else(|| {
            Mp4AdapterError::UnsupportedCodec("unassigned AV2 layer colour description".into())
        })?;
        let color = Av2Color::try_new(
            color.primaries.as_u8().into(),
            color.transfer.as_u8().into(),
            color.matrix.as_u8().into(),
            color.full_range,
        )?;
        let Some(previous) = resolved.as_mut() else {
            resolved = Some(color);
            return Ok(());
        };
        let merged = previous
            .merge(color)
            .ok_or(Mp4AdapterError::Av2ConfigurationMismatch)?;
        if container.is_some_and(|c| c != merged) {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        *previous = merged;
        Ok(())
    };
    // LCR selection is fixed for the active sequence. Ignore unreferenced
    // candidates, including ones having a different colour description.
    if let Some(selected) = frame.layer_selection() {
        for record in selected.local().into_iter().chain(selected.global()) {
            if let Some(info) = record
                .xlayer_info(frame.header().xlayer_id())
                .and_then(|x| x.lcr_xlayer_color_info)
            {
                observe(info.color())?;
            }
        }
    }
    // §6.10.1. The assembler has applied external and in-band updates
    // in order, including scoped clears and replacement by a colourless set.
    for binding in unit.operating_point_colors() {
        if binding.applies_to(frame.header()) {
            observe(binding.info.color())?;
        }
    }
    Ok(resolved)
}

pub(crate) fn apply_content(
    unit: Av2TemporalUnit,
    content: Option<Av2ContentInterpretation>,
    has_nclx: bool,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    Ok(match resolved_content(&unit, content, has_nclx)? {
        Some(ci) => unit.with_external_content(ci)?,
        None => unit,
    })
}

/// Resolve the presentation for this TU. An OPS colour can change at
/// the next TU without changing the CI carried by the sequence.
pub(crate) fn resolved_content(
    unit: &Av2TemporalUnit,
    mut content: Option<Av2ContentInterpretation>,
    has_nclx: bool,
) -> Mp4AdapterResult<Option<Av2ContentInterpretation>> {
    let container = has_nclx.then(|| {
        content
            .as_ref()
            .and_then(Av2ContentInterpretation::color)
            .unwrap_or(DEFAULT_COLOR)
    });
    let resolved = layer_color(unit, container)?;
    if let Some(color) = resolved
        && !has_nclx
    {
        let mut ci = content.unwrap_or_default();
        ci.color_description = Av2ContentInterpretation::from_color(color).color_description;
        content = Some(ci);
    }
    Ok(content)
}

/// Recover the externally provided properties without inventing CI bytes
/// or an offset in the OBU stream (§3.4.1).
pub(crate) fn external_content(
    visual: &VisualSampleExtensions,
    pixi: Option<&Av2PixelInformationBox>,
    pasp: Option<PixelAspectRatioBox>,
) -> Mp4AdapterResult<Option<Av2ContentInterpretation>> {
    let color = match visual.colr.as_ref().map(|v| &v.colour_type) {
        Some(ColourType::Nclx {
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range_flag,
        }) => Av2Color::try_new(
            *colour_primaries,
            *transfer_characteristics,
            *matrix_coefficients,
            *full_range_flag,
        )?,
        None => DEFAULT_COLOR,
        Some(_) => {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 colour description has no nclx interpretation".into(),
            ));
        }
    };
    let chroma = pixi
        .map(Av2PixelInformationBox::av2_chroma_position)
        .transpose()?
        .flatten();
    if color == DEFAULT_COLOR && chroma.is_none() && pasp.is_none() {
        return Ok(None);
    }
    let mut ci = Av2ContentInterpretation::from_color(color);
    if color == DEFAULT_COLOR {
        ci.color_description = None;
    }
    ci.chroma_positions = chroma.map(|position| Av2ChromaPositions {
        ci_chroma_sample_position_top: position,
        ci_chroma_sample_position_bottom: position,
    });
    ci.aspect_ratio = pasp.map(|ratio| Av2AspectRatio {
        ci_aspect_ratio_idc: Av2AspectRatioIdc::Extended,
        ci_sar_width: ratio.h_spacing,
        ci_sar_height: ratio.v_spacing,
    });
    Ok(Some(ci))
}

pub(crate) fn validate_description(
    config: &Av2CodecConfiguration,
    role: Av2AlphaRole,
) -> Mp4AdapterResult<()> {
    for obu in config.obus() {
        single_layer_for(obu, role)?;
    }
    validate_sequence_bank(config)
}

pub(crate) fn validate_sequence_bank(config: &Av2CodecConfiguration) -> Mp4AdapterResult<()> {
    if config.kind() == Av2SampleEntryKind::Av02
        && !config.obus().iter().any(|o| o.sequence_header().is_some())
    {
        return Err(Mp4AdapterError::InvalidSampleTable(
            "av2C has no sequence header".into(),
        ));
    }
    Ok(())
}

fn position(offset: u64) -> Mp4AdapterResult<usize> {
    usize::try_from(offset).map_err(|_| {
        Mp4AdapterError::InvalidSampleTable("AV2 source offset exceeds address space".into())
    })
}

pub(crate) fn bind(
    config: &Av2CodecConfiguration,
    record_offset: u64,
) -> Mp4AdapterResult<Av2TemporalAssembler> {
    bind_file_sample(config, record_offset, None).map(|(full, _)| full)
}

/// Bind the complete sample history and, if requested, a separate operating
/// point to one clear sample entry (AV2-ISOBMFF §§3.2.2, 3.3.2, AV2 Annex F).
/// `record_offset` is the physical start of the av2C/au2C payload, which
/// can follow the media. A new description or a gap requires a fresh pair.
///
/// Pass every sample to [crate::demux::decode_av2_file_sample] in decoding order.
/// Check its clock, properties and SAP mappings on the original TU. Before
/// decoding the next sample, call [Av2OperatingPointAssembler::select] even
/// when the chosen point retains no pictures. Discard both histories on
/// error and finish both when validating a complete stream.
pub fn bind_file_sample(
    config: &Av2CodecConfiguration,
    record_offset: u64,
    choice: Option<Av2OperatingPoint>,
) -> Mp4AdapterResult<(Av2TemporalAssembler, Option<Av2OperatingPointAssembler>)> {
    let mut assembler = Av2TemporalAssembler::default();
    let mut selector = choice.map(Av2OperatingPointAssembler::new);
    if let Some(prefix) = config.first_obu_offset() {
        let first = position(record_offset)?
            .checked_add(prefix)
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable("AV2 configuration offset overflow".into())
            })?;
        assembler.install_external_parameters(first, config.obus())?;
        if let Some(selected) = &mut selector {
            selected.install_external_parameters(first, config.obus())?;
        }
    }
    Ok((assembler, selector))
}

pub(crate) fn active(unit: &Av2TemporalUnit) -> Mp4AdapterResult<&Av2FrameConfig> {
    unit.config().ok_or_else(|| {
        Mp4AdapterError::UnsupportedCodec(
            "AV2 temporal unit requires multiple decoder configurations".into(),
        )
    })
}

pub(crate) fn decode(
    assembler: &mut Av2TemporalAssembler,
    config: &Av2CodecConfiguration,
    pixi: Option<&Av2PixelInformationBox>,
    file_offset: u64,
    raw: Bytes,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    decode_for(
        assembler,
        config,
        pixi,
        file_offset,
        raw,
        Av2AlphaRole::Colour,
    )
}

pub(crate) fn decode_for(
    assembler: &mut Av2TemporalAssembler,
    config: &Av2CodecConfiguration,
    pixi: Option<&Av2PixelInformationBox>,
    file_offset: u64,
    raw: Bytes,
    role: Av2AlphaRole,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    decode_sample(assembler, config, file_offset, raw, |a, sample, offset| {
        assemble_for(a, sample, pixi, offset, role)
    })
}

/// Preserve every layer of a clear sample and check optional copies (§3.3.2).
/// Initialize the assembler with this entry's external OBUs, then use it
/// in decoding order with physical file offsets. Discard it on error, gaps
/// or a change of entry. The caller checks the sample clock, dimensions
/// and direct properties against the selected layer, even on sparse TUs.
pub fn decode_all_layers(
    assembler: &mut Av2TemporalAssembler,
    config: &Av2CodecConfiguration,
    file_offset: u64,
    raw: Bytes,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    decode_sample(assembler, config, file_offset, raw, |a, sample, offset| {
        Ok(a.assemble_external_unit(offset, sample.into_obus())?)
    })
}

fn decode_sample(
    assembler: &mut Av2TemporalAssembler,
    config: &Av2CodecConfiguration,
    file_offset: u64,
    raw: Bytes,
    assemble: impl FnOnce(
        &mut Av2TemporalAssembler,
        Av2Sample,
        usize,
    ) -> Mp4AdapterResult<Av2TemporalUnit>,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    let offset = position(file_offset)?;
    if raw.len() > Av2TemporalAssembler::MAX_UNIT_BYTES {
        return Err(Av2CodecError::Assembly {
            offset,
            problem: Av2AssemblyError::UnitLimit,
        }
        .into());
    }
    let sample = Av2Sample::decode_with_exact(raw, config)?;
    // §3.3.2 permits a decoder to skip all optional copies. Verify that
    // doing so cannot redirect a layer or change a picture's parameters.
    // Deliver the actual physical source, including the in-band origins.
    let alternative = has_optional_copies(config, sample.obus()).then(|| assembler.clone());
    let unit = assemble(assembler, sample, offset)?;
    if let Some(mut alternative) = alternative {
        // Only physical errors have a meaningful original byte offset.
        // Never report an offset computed in the shorter hypothetical TU.
        let stripped = alternative
            .assemble_external_unit(
                offset,
                unit.obus()
                    .iter()
                    .filter(|r| Av2Sample::configuration_order(&r.obu).is_none())
                    .map(|r| r.obu.clone())
                    .collect(),
            )
            .map_err(|_| Mp4AdapterError::Av2ConfigurationMismatch)?;
        verify_optional_copies(&unit, &stripped, assembler, &alternative)?;
    }
    Ok(unit)
}

pub(crate) fn has_optional_copies(config: &Av2CodecConfiguration, obus: &[Av2Obu]) -> bool {
    config.kind() == Av2SampleEntryKind::Av02
        && obus
            .iter()
            .any(|o| Av2Sample::configuration_order(o).is_some())
}

pub(crate) fn verify_optional_copies(
    original: &Av2TemporalUnit,
    stripped: &Av2TemporalUnit,
    original_state: &Av2TemporalAssembler,
    stripped_state: &Av2TemporalAssembler,
) -> Mp4AdapterResult<()> {
    // Assembly commits the same surviving external bank to every frame.
    // Compare it once even when frames select different sequence headers
    // or MFHs. verify_projection compares each physical activation.
    if !original.frames()[0]
        .config()
        .same_external_parameters(stripped.frames()[0].config())
        || !original_state.same_metadata_state(stripped_state)
    {
        return Err(Mp4AdapterError::Av2ConfigurationMismatch);
    }
    verify_projection(original, stripped)
}

fn same_source(a: Option<&Av2Obu>, b: Option<&Av2Obu>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.header() == b.header() && a.payload() == b.payload(),
        (None, None) => true,
        _ => false,
    }
}

/// A successful parse alone cannot expose a dropped custom matrix: a
/// decoder may silently use a built-in default for the same level.
pub(crate) fn verify_projection(
    input: &Av2TemporalUnit,
    output: &Av2TemporalUnit,
) -> Mp4AdapterResult<()> {
    // A closed key can start another stream with the same sequence
    // header. Reassembly must neither lose a surviving colour nor import
    // one from that other history. Repacking can move a declaration to
    // av2C or back in-band without changing its slot, point or target.
    let before = input.operating_point_colors();
    let after = output.operating_point_colors();
    if input.frames().len() != output.frames().len()
        || before.len() != after.len()
        || !before.iter().zip(after).all(|(a, b)| a.same_parameters(b))
    {
        return Err(Mp4AdapterError::Av2ConfigurationMismatch);
    }
    for (a, b) in input.frames().iter().zip(output.frames()) {
        let layers = match (a.layer_selection(), b.layer_selection()) {
            (Some(a), Some(b)) => a.same_parameters(b),
            (None, None) => true,
            _ => false,
        };
        if !layers
            || a.header() != b.header()
            || a.output() != b.output()
            || a.display_size() != b.display_size()
            || !a.same_metadata(b)
            || !a.config().same_coding_parameters(b.config())
            || !same_source(a.film_grain_obu(), b.film_grain_obu())
            || !a
                .quantization_matrix_levels()
                .eq(b.quantization_matrix_levels())
            || a.quantization_matrix_levels().any(|level| {
                !same_source(
                    a.quantization_matrix_obu(level),
                    b.quantization_matrix_obu(level),
                )
            })
        {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
    }
    Ok(())
}

pub(crate) fn assemble(
    assembler: &mut Av2TemporalAssembler,
    sample: Av2Sample,
    pixi: Option<&Av2PixelInformationBox>,
    offset: usize,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    assemble_for(assembler, sample, pixi, offset, Av2AlphaRole::Colour)
}

fn assemble_for(
    assembler: &mut Av2TemporalAssembler,
    sample: Av2Sample,
    pixi: Option<&Av2PixelInformationBox>,
    offset: usize,
    role: Av2AlphaRole,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    for obu in sample.obus() {
        single_layer_for(obu, role)?;
    }
    let unit = assembler.assemble_external_unit(offset, sample.into_obus())?;
    single_layer_config(&unit, pixi, role)?;
    Ok(unit)
}

/// The transport mapping admits only X0/M0. File inspection uses this
/// same check when projecting an already assembled single-layer unit.
pub(crate) fn single_layer_config<'a>(
    unit: &'a Av2TemporalUnit,
    pixi: Option<&Av2PixelInformationBox>,
    role: Av2AlphaRole,
) -> Mp4AdapterResult<&'a Av2FrameConfig> {
    let config = active(unit)?;
    check_channels(pixi, role)?;
    if let Some(pixi) = pixi {
        pixi.validate_direct(unit, (0, 0))?;
    }
    Ok(config)
}

/// AV2-ISOBMFF §3.5.1.1. Check an actual colour or alpha picture,
/// including inherited layer declarations. A track association and
/// matching presentation times must be established separately. A leading
/// sample skipped at an open start has no output raster to pair.
pub fn validate_av2_paired_plane(
    pixi: Option<&Av2PixelInformationBox>,
    unit: &Av2TemporalUnit,
    role: Av2AlphaRole,
) -> Mp4AdapterResult<Option<(u32, u32)>> {
    let config = single_layer_config(unit, pixi, role)?;
    single_layer_for(config.sequence(), role)?;
    if role == Av2AlphaRole::Auxiliary
        && config.syntax().prefix.chroma_format_idc != Av2ChromaFormat::Monochrome
    {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "AV2 external alpha requires a monochrome plane".into(),
        ));
    }
    let unsupported = || {
        Mp4AdapterError::UnsupportedCodec(
            "AV2 alpha pairing requires one resolved output instruction in a single-layer sample"
                .into(),
        )
    };
    let discarded = unit.decode_step() == codec_av2::assembly::Av2DecodeStep::DiscardLeading;
    let mut output = None;
    for frame in unit.frames() {
        if frame.header().xlayer_id() != 0
            || frame.header().mlayer_id() != 0
            || (!discarded && frame.info().missing_reference_history())
        {
            return Err(unsupported());
        }
        if let Some(layers) = frame.layer_selection()
            && (layers.msdo().is_some()
                || layers.local_atlas().is_some()
                || layers.global_atlas().is_some())
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 alpha pairing cannot resolve multistream or atlas composition".into(),
            ));
        }
        if let Some(layers) = frame.layer_selection() {
            for source in layers.local().into_iter().chain(layers.global()) {
                single_layer_for(source.obu(), role)?;
            }
        }
        if !discarded && frame.output() != Av2Output::NotOutput {
            if output.is_some() {
                return Err(unsupported());
            }
            output = Some(frame.display_size().ok_or_else(unsupported)?);
        }
    }
    if discarded || output.is_some() {
        Ok(output)
    } else {
        Err(unsupported())
    }
}

pub(crate) fn validate_pixels(
    pixi: Option<&Av2PixelInformationBox>,
    selected: &Av2FrameConfig,
) -> Mp4AdapterResult<()> {
    if let Some(pixi) = pixi {
        pixi.validate_sequence(&selected.syntax().prefix)?;
        check_channels(Some(pixi), Av2AlphaRole::Colour)?;
    }
    Ok(())
}

/// AV2-ISOBMFF §§3.2.3.2 and 3.5, MPEG w25891 Table XX1. Direct pixel
/// declarations that ordinary AV2 colour transport cannot preserve, in
/// component order. Unspecified channels leave interpretation to the
/// bitstream. File copies and paired alpha have their own role checks.
pub fn av2_unmapped_channels(
    pixi: Option<&Av2PixelInformationBox>,
) -> impl Iterator<Item = PixelChannelId> + '_ {
    use PixelChannelId::*;
    pixi.into_iter()
        .flat_map(Av2PixelInformationBox::channels)
        .filter_map(|channel| match channel.channel_idc {
            Unused | Alpha | Depth | FourthColour => Some(channel.channel_idc),
            Unspecified | FirstColour | SecondColour | ThirdColour => None,
        })
}

/// Whether the direct pixel declaration permits ordinary colour preview.
/// Absence of a declaration is neutral. The caller must still resolve the
/// actual layer and check its role, codec configuration and any alpha link.
pub fn av2_allows_colour_preview(pixi: Option<&Av2PixelInformationBox>) -> bool {
    av2_unmapped_channels(pixi).next().is_none()
}

pub(crate) fn check_transport_channels(
    pixi: Option<&Av2PixelInformationBox>,
) -> Mp4AdapterResult<()> {
    if let Some(id) = av2_unmapped_channels(pixi).next() {
        return Err(Mp4AdapterError::UnsupportedCodec(format!(
            "AV2 transport cannot preserve the {id:?} channel declaration"
        )));
    }
    Ok(())
}

pub(crate) fn check_channels(
    pixi: Option<&Av2PixelInformationBox>,
    role: Av2AlphaRole,
) -> Mp4AdapterResult<()> {
    use mp4_formats::boxes::PixelSubsampling;

    let channels = pixi.map_or(&[][..], Av2PixelInformationBox::channels);
    match role {
        Av2AlphaRole::Auxiliary
            if !matches!(channels, [c] if c.channel_idc == PixelChannelId::Alpha
                && c.subsampling.is_none_or(PixelSubsampling::is_full_resolution)) =>
        {
            Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 alpha pairing requires one direct full-resolution alpha channel".into(),
            ))
        }
        Av2AlphaRole::Colour
            if av2_unmapped_channels(pixi)
                .any(|id| matches!(id, PixelChannelId::Alpha | PixelChannelId::Depth)) =>
        {
            Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 auxiliary pixel channels".into(),
            ))
        }
        _ => Ok(()),
    }
}
