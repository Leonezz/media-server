//! A file copy keeps its original declaration. The active frame headers
//! alone do not describe unselected sequences, au2C maxima or ICC data.

mod file;
mod pair;
pub use file::{Av2FileRemuxEntry, Av2FileValidator};
pub use pair::{Av2AlphaEntry, Av2PairSample, Av2PairValidator};

use std::{collections::BTreeMap, fmt, num::NonZeroU32, sync::Arc};

use bytes::Bytes;
use codec_av2::{
    assembly::{Av2FrameConfig, Av2TemporalUnit},
    content::Av2ContentInterpretation,
};
use codec_common::video::{VideoCodecCommon, VideoConfig};
use media_core::MediaFrame;
use mp4_formats::boxes::{
    Av2AlphaRole, Av2CodecConfiguration, Av2PixelInformationBox, Av2SourceEntry, ColourType,
    SampleEntry,
};
use wire_codec::WireDecode;

use super::{Av2FileClock, Av2Track, MuxVideoConfig, Plan, Selection, Target, projection};
use crate::{
    av2,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::VIDEO_TIMESCALE,
    track::{DecodedTrackConfig, av2_entry_properties, validate_av2_sample_dimensions},
};

/// Preflight the stts/ctts tables for a cut without opening a destination.
/// Callers supply already validated temporal units in decode order.
#[derive(Default, Clone)]
pub struct Av2RemuxClock {
    // Track origin in ns and the previous relative tick.
    previous: Option<(u64, u64)>,
    offsets: Av2FileClock,
}

impl Av2RemuxClock {
    /// For indexing: can rounding from any eligible origin change validity?
    /// A cut starts at or before its most recent random access point. If
    /// no CTS precedes that point, signed ctts bounds suffice for either
    /// version. A step of at least one full tick stays positive at any phase.
    pub fn needs_check(
        latest_start_ns: u64,
        previous_dts_ns: Option<u64>,
        dts_ns: u64,
        pts_ns: u64,
    ) -> bool {
        const SECOND: u128 = 1_000_000_000;
        let scaled = |ns| u128::from(ns) * u128::from(VIDEO_TIMESCALE);
        pts_ns < latest_start_ns
            || scaled(pts_ns.abs_diff(dts_ns)) > i32::MAX as u128 * SECOND
            || previous_dts_ns.is_some_and(|previous| {
                !(SECOND..=u128::from(u32::MAX) * SECOND)
                    .contains(&scaled(dts_ns.saturating_sub(previous)))
            })
    }

    pub fn push(&mut self, header: &MediaFrame, dts_ns: u64, pts_ns: u64) -> Mp4AdapterResult<()> {
        let (selected, _) = configuration(header)?;
        self.push_file(
            selected.syntax().prefix.monotonic_output_order_flag,
            dts_ns,
            pts_ns,
        )
    }

    /// Use the common monotonic_output_order_flag of the assembled unit,
    /// including when its layers cannot share one transport configuration.
    pub fn push_file(&mut self, monotonic: bool, dts_ns: u64, pts_ns: u64) -> Mp4AdapterResult<()> {
        self.advance(monotonic, dts_ns, pts_ns).map(drop)
    }

    fn advance(
        &mut self,
        monotonic: bool,
        dts_ns: u64,
        pts_ns: u64,
    ) -> Mp4AdapterResult<(u64, i64)> {
        let origin = self.previous.map_or(dts_ns, |p| p.0);
        let (dts, pts) = self.offsets.advance(
            origin,
            self.previous.map(|p| p.1),
            monotonic,
            dts_ns,
            pts_ns,
        )?;
        self.previous = Some((origin, dts));
        Ok((dts, pts))
    }

    /// A negative initial CTS can change the bounds of every offset.
    pub fn finish(self) -> Mp4AdapterResult<()> {
        self.offsets.finish()
    }
}

fn configuration(header: &MediaFrame) -> Mp4AdapterResult<(&Av2FrameConfig, Option<&str>)> {
    let MediaFrame::VideoConfig {
        config, layer_id, ..
    } = header
    else {
        return Err(Mp4AdapterError::Av2ConfigurationMismatch);
    };
    let VideoConfig::Av2(selected) = config.as_ref() else {
        return Err(Mp4AdapterError::Av2ConfigurationMismatch);
    };
    Ok((selected, layer_id.as_deref()))
}

/// A clear AV2 declaration eligible for remux into a self-contained file.
/// Decode a single complete stsd entry, including its size and FourCC.
#[derive(Clone)]
pub struct Av2RemuxEntry {
    description_index: NonZeroU32,
    source: Arc<Av2SourceEntry>,
    binding: Arc<Av2CodecConfiguration>,
    content: Option<Av2ContentInterpretation>,
    has_nclx: bool,
}

impl PartialEq for Av2RemuxEntry {
    fn eq(&self, other: &Self) -> bool {
        self.description_index == other.description_index && self.source == other.source
    }
}

impl Eq for Av2RemuxEntry {}

impl fmt::Debug for Av2RemuxEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let SampleEntry::Av2 { visual, .. } = self.source.entry() else {
            unreachable!("AV2 source entry")
        };
        f.debug_struct("Av2RemuxEntry")
            .field("description_index", &self.description_index)
            .field("kind", &self.binding.kind())
            .field("width", &visual.width)
            .field("height", &visual.height)
            .finish_non_exhaustive()
    }
}

impl Av2RemuxEntry {
    /// The one-based index is local to the original track. Two identical
    /// entries may be distinct decoder reset points in the same stsd.
    pub fn decode_exact(bytes: Bytes, description_index: u32) -> Mp4AdapterResult<Self> {
        Self::decode_for(bytes, description_index, Av2AlphaRole::Colour)
    }

    fn decode_for(
        bytes: Bytes,
        description_index: u32,
        role: Av2AlphaRole,
    ) -> Mp4AdapterResult<Self> {
        let entry = Self::decode_source(bytes, description_index)?;
        av2::check_channels(entry.pixels(), role)?;
        av2::validate_description(&entry.binding, role)?;
        Ok(entry)
    }

    fn decode_source(bytes: Bytes, description_index: u32) -> Mp4AdapterResult<Self> {
        let description_index = NonZeroU32::new(description_index).ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("AV2 source description index is zero".into())
        })?;
        let source = Arc::new(Av2SourceEntry::decode_exact(bytes)?);
        let SampleEntry::Av2 {
            visual,
            additional_colr,
            config,
            pixi,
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
        // §3.5.1.2 permits reading this av2C but the ninth edition cannot
        // write the required per-layer pixi and codec-agnostic association.
        // Keep this restriction on file output, away from raw extraction.
        if config.kind() == mp4_formats::boxes::Av2SampleEntryKind::Av02
            && av2::Av2EmbeddedAlpha::requires_association(config, pixi.as_ref())?
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "av02 embedded alpha requires per-layer pixi and a container association".into(),
            ));
        }
        let DecodedTrackConfig::Av2 {
            config,
            content,
            has_nclx,
            ..
        } = av2_entry_properties(source.entry())?
        else {
            unreachable!("AV2 source binding")
        };
        av2::validate_sequence_bank(&config)?;
        // Validate the complete external bank before accepting a candidate
        // for preview, even if the first picture uses only a subset.
        av2::bind(&config, 0)?;
        Ok(Self {
            description_index,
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
        let (selected, layer_id) = configuration(header)?;
        self.check_selected(selected)?;
        Ok((selected, layer_id))
    }

    fn check_selected(&self, selected: &Av2FrameConfig) -> Mp4AdapterResult<()> {
        av2::single_layer_sequence(selected, Av2AlphaRole::Colour)?;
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
        Ok(())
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
        Ok(Some(self.preserved(layer)))
    }

    fn preserved(&self, layer: Option<&str>) -> MuxVideoConfig {
        let SampleEntry::Av2 { visual, .. } = self.source.entry() else {
            unreachable!("AV2 source entry")
        };
        MuxVideoConfig {
            codec: VideoCodecCommon::AV2,
            entry: SampleEntry::PreservedAv2(self.source.clone()),
            width: visual.width.into(),
            height: visual.height.into(),
            selected_layer: layer.map(str::to_owned),
            cenc_params: None,
        }
    }
}

/// Only a successful sample binds a source slot to its destination. Reuse
/// the same decoder binding even when a caller rereads the source bytes
/// after an unsuccessful attempt to activate a different description.
pub(super) struct Remux {
    pub(super) entry: Av2RemuxEntry,
    committed: BTreeMap<NonZeroU32, (usize, Av2RemuxEntry)>,
}

impl Remux {
    fn select(&mut self, entry: &Av2RemuxEntry) -> Mp4AdapterResult<()> {
        let known = if self.entry.description_index == entry.description_index {
            Some(&self.entry)
        } else {
            self.committed.get(&entry.description_index).map(|(_, e)| e)
        };
        if known.is_some_and(|original| original != entry) {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        self.entry = known.unwrap_or(entry).clone();
        Ok(())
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
        if let Some(selection) = self.selection.as_mut() {
            let prior = &mut selection.base;
            let Target::Source(source) = &mut prior.target else {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            };
            if prior.active.is_some()
                && prior.expected.sequence().header().xlayer_id()
                    != config.sequence().header().xlayer_id()
            {
                return Err(Mp4AdapterError::VideoConfigurationChanged);
            }
            source.select(entry)?;
            // A new stsd slot resets the decoder even for identical bytes.
            // In-band changes in a single slot keep the committed history.
            prior.binding = source.entry.binding.clone();
            prior.expected = config.clone();
            prior.presentation = presentation;
            return Ok(());
        }
        self.selection = Some(Selection::new(Plan {
            layer: layer.map(str::to_owned),
            expected: config.clone(),
            binding: entry.binding.clone(),
            presentation,
            target: Target::Source(Remux {
                entry: entry.clone(),
                committed: BTreeMap::new(),
            }),
            active: None,
        }));
        Ok(())
    }

    pub(in crate::mux) fn file_slot(&self, entries: &[SampleEntry], entry: &SampleEntry) -> usize {
        let plan = self.selected().expect("prepared AV2 track");
        match &plan.target {
            Target::Source(source) => source
                .committed
                .get(&source.entry.description_index)
                .map(|(slot, _)| *slot),
            Target::Projected(_) => entries.iter().position(|e| e == entry),
        }
        .unwrap_or(entries.len())
    }

    pub(in crate::mux) fn commit_file_slot(&mut self, slot: usize) {
        let plan = &mut self.selection.as_mut().expect("prepared AV2 track").base;
        if let Target::Source(source) = &mut plan.target {
            let entry = &source.entry;
            source
                .committed
                .insert(entry.description_index, (slot, entry.clone()));
        }
    }
}
