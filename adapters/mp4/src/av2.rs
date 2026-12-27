//! Single-layer AV2 file binding. The selected description supplies the
//! external parameter bank. Each physical sample supplies exactly one TU.

use bytes::Bytes;
use codec_av2::{
    assembly::{Av2AssemblyError, Av2FrameConfig, Av2TemporalAssembler, Av2TemporalUnit},
    content::{
        Av2AspectRatio, Av2AspectRatioIdc, Av2ChromaPosition, Av2ChromaPositions, Av2Color,
        Av2ContentInterpretation, Av2MatrixCoefficients, Av2ScanType, Av2TransferCharacteristics,
    },
    errors::Av2CodecError,
    obu::{Av2Obu, Av2ObuType, GLOBAL_XLAYER_ID},
    seq::{Av2Level, Av2Profile},
};
use mp4_formats::boxes::{
    Av2CodecConfiguration, Av2PixelInformationBox, Av2Sample, Av2SampleEntryKind, CmafAv2Sequence,
    ColourInformationBox, ColourType, PixelAspectRatioBox, VisualSampleExtensions,
};
use wire_codec::{
    WireDecodeWith,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

/// Reserved codes are preserved by the wire reader, but do not establish
/// profile coverage or an ordered level bound under §3.2.2.4.
pub(crate) fn validate_cmaf_limits(profile: Av2Profile, level: Av2Level) -> Mp4AdapterResult<()> {
    if !mp4_formats::av2_codec::defined_av2_limits(profile, level) {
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
    let header = obu.header();
    if !matches!(header.xlayer_id(), 0 | GLOBAL_XLAYER_ID)
        || header.mlayer_id() != 0
        || header.obu_type == Av2ObuType::Msdo
        || obu.sequence_header().is_some_and(|s| s.max_mlayer_id != 0)
    {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "multilayer AV2 file track".into(),
        ));
    }
    // These records can change the colour or layer interpretation. The
    // single-layer plan has no equivalent for them in the sample entry.
    if matches!(
        header.obu_type,
        Av2ObuType::LayerConfigurationRecord
            | Av2ObuType::OperatingPointSet
            | Av2ObuType::AtlasSegment
    ) {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "AV2 metadata requires a container mapping".into(),
        ));
    }
    Ok(())
}

// AV2 §7.3.8.11. The default range is studio swing. Do not manufacture
// an external CI for a file that only spells out those same defaults.
const DEFAULT_COLOR: Av2Color = Av2Color {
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
        if ci.ci_scan_type_idc != Av2ScanType::Unspecified || ci.timing_info.is_some() {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 scan or display timing requires additional container signalling".into(),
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

pub(crate) fn validate_description(config: &Av2CodecConfiguration) -> Mp4AdapterResult<()> {
    for obu in config.obus() {
        single_layer(obu)?;
    }
    if config.kind() == Av2SampleEntryKind::Av02
        && !config.obus().iter().any(|o| o.sequence_header().is_some())
    {
        return Err(Mp4AdapterError::InvalidSampleTable(
            "single-layer av2C has no sequence header".into(),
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
    let mut assembler = Av2TemporalAssembler::default();
    if let Some(prefix) = config.first_obu_offset() {
        let first = position(record_offset)?
            .checked_add(prefix)
            .ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable("AV2 configuration offset overflow".into())
            })?;
        assembler.install_external_parameters(first, config.obus())?;
    }
    Ok(assembler)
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
    let offset = position(file_offset)?;
    if raw.len() > Av2TemporalAssembler::MAX_UNIT_BYTES {
        return Err(Av2CodecError::Assembly {
            offset,
            problem: Av2AssemblyError::UnitLimit,
        }
        .into());
    }
    let sample = Av2Sample::decode_with_exact(raw, config)?;
    assemble(assembler, sample, pixi, offset)
}

pub(crate) fn assemble(
    assembler: &mut Av2TemporalAssembler,
    sample: Av2Sample,
    pixi: Option<&Av2PixelInformationBox>,
    offset: usize,
) -> Mp4AdapterResult<Av2TemporalUnit> {
    for obu in sample.obus() {
        single_layer(obu)?;
    }
    let unit = assembler.assemble_external_unit(offset, sample.into_obus())?;
    let selected = active(&unit)?;
    if let Some(pixi) = pixi {
        pixi.validate_sequence(&selected.syntax().prefix)?;
    }
    Ok(unit)
}
