//! A file copy keeps its original declaration. The active frame headers
//! alone do not describe unselected sequences, au2C maxima or ICC data.

use std::{fmt, sync::Arc};

use bytes::Bytes;
use codec_av2::{
    assembly::{Av2FrameConfig, Av2TemporalUnit},
    content::Av2ContentInterpretation,
};
use codec_common::video::{VideoCodecCommon, VideoConfig};
use media_core::MediaFrame;
use mp4_formats::boxes::{
    Av2CodecConfiguration, Av2PixelInformationBox, Av2SourceEntry, ColourType, SampleEntry,
};
use wire_codec::WireDecode;

use super::{Av2Track, MuxVideoConfig, Plan, Target, projection};
use crate::{
    av2,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::{DecodedTrackConfig, decode_sample_entry, validate_av2_sample_dimensions},
};

/// A clear AV2 declaration eligible for remux into a self-contained file.
/// Decode a single complete stsd entry, including its size and FourCC.
#[derive(Clone)]
pub struct Av2RemuxEntry {
    source: Arc<Av2SourceEntry>,
    binding: Arc<Av2CodecConfiguration>,
    content: Option<Av2ContentInterpretation>,
    has_nclx: bool,
}

impl PartialEq for Av2RemuxEntry {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Eq for Av2RemuxEntry {}

impl fmt::Debug for Av2RemuxEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let SampleEntry::Av2 { visual, .. } = self.source.entry() else {
            unreachable!("AV2 source entry")
        };
        f.debug_struct("Av2RemuxEntry")
            .field("kind", &self.binding.kind())
            .field("width", &visual.width)
            .field("height", &visual.height)
            .finish_non_exhaustive()
    }
}

impl Av2RemuxEntry {
    pub fn decode_exact(bytes: Bytes) -> Mp4AdapterResult<Self> {
        let source = Arc::new(Av2SourceEntry::decode_exact(bytes)?);
        let SampleEntry::Av2 {
            visual,
            additional_colr,
            ..
        } = source.entry()
        else {
            unreachable!("AV2 source entry")
        };
        // The new track has exactly one local data reference. Changing its
        // index here would turn a byte-preserving copy into a rewrite.
        if visual.data_reference_index != 1 {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 remux requires the first local data reference".into(),
            ));
        }
        if additional_colr.iter().any(|c| !matches!(&c.colour_type,
            ColourType::RestrictedIcc(profile) | ColourType::UnrestrictedIcc(profile) if !profile.is_empty()
        )) {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "unsupported additional AV2 colour description".into(),
            ));
        }
        let DecodedTrackConfig::Av2 {
            config,
            content,
            has_nclx,
            ..
        } = decode_sample_entry(source.entry())?
        else {
            unreachable!("AV2 source binding")
        };
        // Validate the complete external bank before accepting a candidate
        // for preview, even if the first picture uses only a subset.
        av2::bind(&config, 0)?;
        Ok(Self {
            source,
            binding: Arc::new(config),
            content,
            has_nclx,
        })
    }

    /// Check a selected configuration against this declaration. The sample
    /// must still activate exactly this configuration on its own timeline.
    pub fn validate_config(&self, config: &MediaFrame) -> Mp4AdapterResult<()> {
        self.checked(config).map(drop)
    }

    /// Check the actual cropped pictures against this source declaration.
    pub fn validate_sample_dimensions(&self, unit: &Av2TemporalUnit) -> Mp4AdapterResult<()> {
        let SampleEntry::Av2 { visual, .. } = self.source.entry() else {
            unreachable!("AV2 source entry")
        };
        validate_av2_sample_dimensions(unit, visual.width, visual.height)
    }

    pub(in crate::mux) fn checked<'a>(
        &self,
        header: &'a MediaFrame,
    ) -> Mp4AdapterResult<(&'a Av2FrameConfig, Option<&'a str>)> {
        let MediaFrame::VideoConfig {
            config, layer_id, ..
        } = header
        else {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        };
        let VideoConfig::Av2(selected) = config.as_ref() else {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        };
        av2::single_layer(selected.sequence())?;
        av2::validate_pixels(self.pixels(), selected)?;
        if selected.multi_frame_is_external() || selected.content_obu().is_some() {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        if let Some(limits) = self.binding.in_band() {
            if selected.sequence_is_external() || selected.external_parameters().len() != 0 {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            limits.check_obu(selected.sequence(), 0)?;
        } else {
            let declared = self.binding.obus();
            if !declared
                .iter()
                .any(|obu| projection::same(obu, selected.sequence()))
            {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            // §3.3.2 lets a reader skip all inline copies. They cannot
            // invalidate or add a future OPS, metadata or sequence source.
            // As in same_external_parameters, compare the active SH once
            // regardless of whether it was repeated in the current sample.
            let expected = selected
                .external_parameters()
                .map(|(_, obu)| obu)
                .filter(|obu| !projection::same(obu, selected.sequence()))
                .map(|obu| (obu.header(), obu.payload()));
            let actual = declared
                .iter()
                .filter(|obu| !projection::same(obu, selected.sequence()))
                .map(|obu| (obu.header(), obu.payload()));
            if !actual.eq(expected) {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
        }
        let mut actual = selected
            .content_interpretation()
            .copied()
            .unwrap_or_default();
        if !self.has_nclx {
            // An active LCR or OPS can supply colour when there is no nclx.
            // apply() resolves it from the real sample before commit.
            actual.color_description = None;
        }
        if actual != self.content.unwrap_or_default() {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        Ok((selected, layer_id.as_deref()))
    }

    pub(super) fn pixels(&self) -> Option<&Av2PixelInformationBox> {
        let SampleEntry::Av2 { pixi, .. } = self.source.entry() else {
            unreachable!("AV2 source entry")
        };
        pixi.as_ref()
    }

    pub(super) fn apply(
        &self,
        unit: Av2TemporalUnit,
        expected: &Av2FrameConfig,
        changed: bool,
    ) -> Mp4AdapterResult<Av2TemporalUnit> {
        let unit = av2::apply_content(unit, self.content, self.has_nclx)?;
        let active = av2::active(&unit)?;
        // The first sample confirms the entire bank. Later samples cannot
        // replace av2C. decode() already tests optional copies with and
        // without the repeated headers, including any metadata updates.
        if expected.content_interpretation() != active.content_interpretation()
            || (changed && !expected.same_external_parameters(active))
        {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        Ok(unit)
    }

    pub(super) fn description(
        &self,
        unit: &Av2TemporalUnit,
        changed: bool,
        layer: Option<&str>,
    ) -> Mp4AdapterResult<Option<MuxVideoConfig>> {
        self.validate_sample_dimensions(unit)?;
        if !changed {
            return Ok(None);
        }
        if !unit.is_closed_random_access() || unit.display_size().is_none() {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 remux must start each description at a closed random access point with known dimensions".into(),
            ));
        }
        let SampleEntry::Av2 { visual, .. } = self.source.entry() else {
            unreachable!("AV2 source entry")
        };
        Ok(Some(MuxVideoConfig {
            codec: VideoCodecCommon::AV2,
            entry: SampleEntry::PreservedAv2(self.source.clone()),
            width: visual.width.into(),
            height: visual.height.into(),
            selected_layer: layer.map(str::to_owned),
            cenc_params: None,
        }))
    }
}

impl Av2Track {
    pub(in crate::mux) fn configure_source(
        &mut self,
        entry: &Av2RemuxEntry,
        config: &Av2FrameConfig,
        layer: Option<&str>,
    ) -> Mp4AdapterResult<()> {
        let presentation = av2::Presentation::from_config(config)?;
        if let Some(prior) = self.plan.as_mut() {
            let Target::Source(old) = &prior.target else {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            };
            if old == entry {
                // In-band sequence/MFH changes do not start a new stsd slot.
                prior.expected = config.clone();
                prior.presentation = presentation;
                return Ok(());
            }
        }
        // Retain the last committed decoder until a sample actually
        // activates the replacement. Failed candidates never advance it.
        let active = self.plan.take().and_then(|p| p.active);
        self.plan = Some(Box::new(Plan {
            layer: layer.map(str::to_owned),
            expected: config.clone(),
            binding: entry.binding.clone(),
            presentation,
            target: Target::Source(entry.clone()),
            active,
        }));
        Ok(())
    }
}
