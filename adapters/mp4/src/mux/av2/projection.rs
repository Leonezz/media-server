//! AV2-ISOBMFF §§3.2.2.2, 3.3.2 and 3.4.1. Convert an assembled TU to
//! a physical sample. The codec reassembles it before the mux commits it.

use std::sync::Arc;

use codec_av2::{
    assembly::{
        Av2CodedFrame, Av2FrameConfig, Av2RandomAccess, Av2TemporalAssembler, Av2TemporalUnit,
    },
    obu::{Av2Obu, Av2ObuType as Kind, GLOBAL_XLAYER_ID},
};
use mp4_formats::boxes::{
    Av2CodecConfiguration, Av2Sample, Av2SampleEntryKind, OutOfBandAv2CodecConfigurationBox,
};

use crate::{
    av2,
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

pub(super) fn same(a: &Av2Obu, b: &Av2Obu) -> bool {
    a.header() == b.header() && a.payload() == b.payload()
}

/// External declarations precede physical updates within each group.
/// Preserve all candidates in the description, including unselected ones.
/// A copy in the sample can use a different LEB128 width.
fn headers<'a>(
    config: &'a Av2FrameConfig,
    inline: impl IntoIterator<Item = &'a Av2Obu>,
) -> Mp4AdapterResult<Vec<&'a Av2Obu>> {
    let mut external = config
        .external_parameters()
        .map(|(_, o)| o)
        .collect::<Vec<_>>();
    external.sort_by_key(|o| Av2Sample::configuration_order(o));
    let mut remaining = external.iter().copied().peekable();
    let mut additions = Vec::new();
    for obu in inline {
        let Some(key) = Av2Sample::configuration_order(obu) else {
            continue;
        };
        // Consume each external declaration at most once. After a new
        // declaration in a group, even an exact repetition in that same
        // group may override it. Keep those later records in input order.
        let mut repeated = false;
        while let Some(prior) =
            remaining.next_if(|p| Av2Sample::configuration_order(p) <= Some(key))
        {
            if same(prior, obu) {
                repeated = true;
                break;
            }
        }
        if !repeated {
            additions.push(obu);
        }
    }
    external.extend(additions);
    if !external.iter().any(|o| same(o, config.sequence())) {
        external.push(config.sequence());
    }
    for obu in &external {
        av2::transport_obu(obu, config.sequence().header().xlayer_id())?;
    }
    external.sort_by_key(|o| Av2Sample::configuration_order(o));
    Ok(external)
}

pub(super) fn out_of_band(
    config: &Av2FrameConfig,
    inline: &[Av2Obu],
    current: Option<&Arc<Av2CodecConfiguration>>,
) -> Mp4AdapterResult<Arc<Av2CodecConfiguration>> {
    let records = headers(config, inline)?;
    OutOfBandAv2CodecConfigurationBox::validate_count(records.len())?;
    if let Some(previous) = current
        && previous.obus().len() == records.len()
        && previous
            .obus()
            .iter()
            .zip(&records)
            .all(|(a, b)| same(a, b))
    {
        return Ok(previous.clone());
    }
    Av2TemporalAssembler::validate_unit_size(records.iter().copied())?;
    Ok(Arc::new(
        OutOfBandAv2CodecConfigurationBox::try_new(records.into_iter().cloned().collect())?
            .try_into()?,
    ))
}

// These records form the unordered end of the prefix to one coded
// picture. A suffix on the preceding picture is outside this prefix.
fn frame_prefix(obu: &Av2Obu) -> bool {
    matches!(
        obu.header().obu_type,
        Kind::BufferRemovalTiming | Kind::FilmGrain | Kind::QuantizationMatrix
    ) || (obu.header().xlayer_id() != GLOBAL_XLAYER_ID && obu.metadata_is_suffix() == Some(false))
}

fn insert_parameters<'a>(records: &mut Vec<&'a Av2Obu>, frame: &'a Av2CodedFrame) {
    let config = frame.config();
    let mut inputs = Vec::new();
    let matching_layer = |o: &Av2Obu| {
        let h = o.header();
        let f = frame.header();
        h.tlayer_id() == f.tlayer_id()
            && h.mlayer_id() == f.mlayer_id()
            && h.xlayer_id() == f.xlayer_id()
    };
    if config.multi_frame_is_external()
        && let Some(mfh) = config.multi_frame()
        && matching_layer(mfh)
    {
        inputs.push(mfh);
    }
    // One physical QM can supply several selected levels. Preserve input
    // order, including the all-level reset before individual assignments.
    let mut matrices = Vec::new();
    for level in frame
        .quantization_matrix_levels()
        .filter(|&l| frame.quantization_matrix_is_external(l))
    {
        let source = frame
            .quantization_matrix_obu(level)
            .expect("selected matrix");
        let offset = frame
            .quantization_matrix_offset(level)
            .expect("selected matrix");
        if matching_layer(source) && !matrices.iter().any(|&(at, _)| at == offset) {
            matrices.push((offset, source));
        }
    }
    matrices.sort_unstable_by_key(|&(offset, _)| offset);
    inputs.extend(matrices.into_iter().map(|(_, o)| o));
    if frame.film_grain_is_external()
        && let Some(grain) = frame.film_grain_obu()
        && matching_layer(grain)
    {
        inputs.push(grain);
    }
    if !inputs.is_empty() {
        let index = records.len() - records.iter().rev().take_while(|o| frame_prefix(o)).count();
        records.splice(index..index, inputs);
    }
}

fn requires_inline_headers(unit: &Av2TemporalUnit, config: &Av2FrameConfig) -> bool {
    matches!(
        unit.random_access(),
        Av2RandomAccess::Closed | Av2RandomAccess::OpenOrSwitch
    ) && config.external_parameters().len() != 0
}

/// A raw au02 copy cannot add missing declarations. A successful parse of
/// the first picture alone cannot prove that later OPS/atlas uses survive.
pub(super) fn check_in_band_copy(
    unit: &Av2TemporalUnit,
    config: &Av2FrameConfig,
) -> Mp4AdapterResult<()> {
    if requires_inline_headers(unit, config) {
        let mut physical = unit.obus().iter();
        for expected in headers(config, [])? {
            if !physical.any(|r| same(&r.obu, expected)) {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
        }
    }
    Ok(())
}

pub(super) fn project(
    unit: &Av2TemporalUnit,
    entry: Av2SampleEntryKind,
) -> Mp4AdapterResult<Vec<Av2Obu>> {
    let activated = av2::active(unit)?;
    let mut records = Vec::with_capacity(unit.obus().len());
    let mut frames = unit.frames().iter();
    for record in unit.obus() {
        let obu = &record.obu;
        match obu.header().obu_type {
            Kind::TemporalDelimiter | Kind::Padding => continue,
            Kind::ContentInterpretation => {
                av2::transport_obu(obu, activated.sequence().header().xlayer_id())?;
                if obu.content_interpretation() != activated.content_interpretation() {
                    return Err(Mp4AdapterError::Av2ConfigurationMismatch);
                }
            }
            _ => {
                if obu.starts_frame() {
                    insert_parameters(&mut records, frames.next().expect("assembled picture"));
                }
                records.push(obu);
            }
        }
    }
    if entry == Av2SampleEntryKind::Au02 && requires_inline_headers(unit, activated) {
        let mut available = headers(activated, records.iter().copied())?;
        available.extend(
            records
                .into_iter()
                .filter(|o| Av2Sample::configuration_order(o).is_none()),
        );
        records = available;
    }
    // Several references can select the same expanded matrix. Charge
    // every physical copy before cloning even the first of those records.
    Av2TemporalAssembler::validate_unit_size(records.iter().copied())?;
    Ok(records.into_iter().cloned().collect())
}

pub(super) struct Repeated {
    pub unit: Av2TemporalUnit,
    pub state: Av2TemporalAssembler,
}

pub(super) fn sample(
    records: Vec<Av2Obu>,
    binding: &Av2CodecConfiguration,
    prior: &Av2TemporalAssembler,
    closed: bool,
) -> Mp4AdapterResult<(Av2Sample, Option<Repeated>)> {
    let sample = Av2Sample::try_new(records, binding)?;
    if !av2::has_optional_copies(binding, sample.obus()) {
        return Ok((sample, None));
    }
    // At a CLK the candidate configuration was built from these exact
    // records. Between access points a matching copy can revive an older
    // definition from the same slot. Test it against the committed bank.
    let mut records = sample.into_obus();
    let repeated = if closed {
        None
    } else {
        let mut state = prior.clone();
        let unit = state.assemble_external_unit(0, records.clone())?;
        Some(Repeated { unit, state })
    };
    records.retain(|o| Av2Sample::configuration_order(o).is_none());
    Ok((Av2Sample::try_new(records, binding)?, repeated))
}
