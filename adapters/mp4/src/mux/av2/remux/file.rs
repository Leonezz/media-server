//! Verbatim single-track file copies. Each sample keeps every layer and
//! its original entry. Neither the transport projection nor the external
//! colour/alpha track pair can represent this state.

use std::{collections::BTreeMap, num::NonZeroU32};

use bytes::Bytes;
use codec_av2::{
    assembly::{Av2FrameConfig, Av2Output, Av2TemporalAssembler, Av2TemporalUnit},
    frame::{Av2FrameSources, Av2ReferenceSources},
    seq::Av2ChromaFormat,
};
use codec_common::MediaFrameTimestamp;
use media_core::{MediaFrame, sample::SampleClock};
use mp4_formats::boxes::{Av2AlphaRole, Av2SampleEntryKind, PixelChannelId};

use super::{Av2RemuxClock, Av2RemuxEntry, projection};
use crate::{
    av2,
    demux::Av2DirectBinding,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::{
        MuxVideoConfig, RemuxSample, timing,
        visual::{PreparedVisual, VisualTables},
    },
};

/// One complete clear av02 or au02 stsd entry for a standalone video track.
/// The original track's data reference and lack of an auxiliary association
/// must be established by the caller. The one-based slot is part of its
/// identity, even when another entry has exactly the same bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av2FileRemuxEntry(Av2RemuxEntry);

impl Av2FileRemuxEntry {
    pub fn decode_exact(bytes: Bytes, description_index: u32) -> Mp4AdapterResult<Self> {
        let entry = Self(Av2RemuxEntry::decode_source(bytes, description_index)?);
        if !entry.single_depth_channel() {
            av2::check_channels(entry.0.pixels(), Av2AlphaRole::Colour)?;
        }
        Ok(entry)
    }

    // A standalone file can preserve an explicit depth channel without
    // inventing a colour or alpha association. §3.2.3.2 makes LCR optional.
    fn single_depth_channel(&self) -> bool {
        self.0
            .pixels()
            .is_some_and(|p| matches!(p.channels(), [c] if c.channel_idc == PixelChannelId::Depth))
    }

    /// A supplied transport configuration must satisfy all the same
    /// constraints as an ordinary single-layer remux.
    pub fn validate_config(&self, header: &MediaFrame) -> Mp4AdapterResult<()> {
        self.checked(header).map(drop)
    }

    fn checked<'a>(
        &self,
        header: &'a MediaFrame,
    ) -> Mp4AdapterResult<(&'a Av2FrameConfig, Option<&'a str>)> {
        av2::validate_description(&self.0.binding, Av2AlphaRole::Colour)?;
        let (expected, layer) = self.0.checked(header)?;
        av2::Presentation::from_config(expected)?;
        Ok((expected, layer))
    }

    fn direct(
        &self,
        mut binding: Av2DirectBinding,
        unit: &Av2TemporalUnit,
        grouped: bool,
    ) -> Mp4AdapterResult<Av2DirectBinding> {
        let entry = &self.0;
        let has_properties = grouped || Av2DirectBinding::required_by_entry(entry.source.entry());
        if let Some(layer) = binding.for_file(unit, has_properties)? {
            layer.validate_properties(unit, entry.pixels(), entry.content, entry.has_nclx)?;
            // Table 3.1: this declaration describes one coded plane. Check
            // only the direct layer, including after physical X-ID changes.
            if self.single_depth_channel()
                && unit.frames().iter().any(|frame| {
                    layer.identity().matches(frame)
                        && frame.config().syntax().prefix.chroma_format_idc
                            != Av2ChromaFormat::Monochrome
                })
            {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "a single AV2 depth channel requires a monochrome raster".into(),
                ));
            }
        }
        Ok(binding)
    }
}

enum Evidence {
    Transport { x: u8, layer: Option<String> },
    // A file-only TU can have several X layers. It neither chooses nor
    // clears the track's previous single-layer transport identity.
    FileOnly { last_typed_x: Option<u8> },
}

struct Active {
    index: NonZeroU32,
    assembler: Av2TemporalAssembler,
    direct: Av2DirectBinding,
    evidence: Evidence,
    references: References,
    source: SampleClock,
    clock: Av2RemuxClock,
}

#[derive(Default, Clone)]
struct References(BTreeMap<u8, Av2ReferenceSources<()>>);

impl References {
    fn observe(&mut self, unit: &Av2TemporalUnit) -> Mp4AdapterResult<()> {
        if unit.ends_previous_multistream() {
            self.0.clear();
        } else if unit.initial_stream_assignment().is_some() {
            // A stream can be absent when the first MSDO assigns its
            // index. Keep its references for the next dependent picture.
            self.0 = std::mem::take(&mut self.0)
                .into_iter()
                .filter_map(|(x, sources)| Some((unit.successor_stream_id(x)?, sources)))
                .collect();
        }
        let mut previous = None;
        for frame in unit.frames() {
            let stream = frame.stream_id();
            let first = previous.replace(stream) != Some(stream);
            let sources = self.0.entry(stream).or_default().observe(frame, first, ());
            let complete = match sources {
                Some(Av2FrameSources::ShowExisting(())) => true,
                Some(Av2FrameSources::References(refs)) => refs.iter().all(Option::is_some),
                None => false,
            };
            if !complete || frame.info().missing_reference_history() {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 file copy requires the reference history of every layer".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Bounded preflight state for one continuous selection of a single AV2
/// track. Retains the used declarations and current decoder state, without
/// retaining an output sample table. A rejected sample changes no state.
#[derive(Default)]
pub struct Av2FileValidator {
    pub(in crate::mux) visual: VisualTables,
    slots: BTreeMap<NonZeroU32, (NonZeroU32, Av2FileRemuxEntry)>,
    active: Option<Active>,
}

pub(in crate::mux) struct PreparedFile {
    pub(in crate::mux) visual: PreparedVisual,
    pub(in crate::mux) slot: NonZeroU32,
    pub(in crate::mux) description: Option<MuxVideoConfig>,
    pub(in crate::mux) dts_ticks: u64,
    pub(in crate::mux) pts_ticks: i64,
    pub(in crate::mux) duration: u32,
    pub(in crate::mux) size: u32,
    new_entry: Option<Av2FileRemuxEntry>,
    active: Active,
}

impl Av2FileValidator {
    /// Supply every physical sample in decode order. Pass its transport
    /// configuration when one is available. All supplied configurations
    /// must describe the same X. After a file-only sample no typed
    /// configuration can stand for that history until a slot change.
    pub fn validate(
        &mut self,
        entry: &Av2FileRemuxEntry,
        expected: Option<&MediaFrame>,
        source_offset: u64,
        sample: &RemuxSample,
    ) -> Mp4AdapterResult<()> {
        let prepared = self.prepare(entry, expected, source_offset, sample)?;
        self.commit(prepared);
        Ok(())
    }

    /// Validate the translated ctts range once the entire cut is known.
    pub fn finish(self) -> Mp4AdapterResult<()> {
        self.check_finish()
    }

    pub(in crate::mux) fn check_finish(&self) -> Mp4AdapterResult<()> {
        let active = self
            .active
            .as_ref()
            .ok_or(Mp4AdapterError::NoSupportedTracks)?;
        self.visual.check_finish()?;
        active.clock.offsets.finish()
    }

    pub(in crate::mux) fn prepare(
        &self,
        entry: &Av2FileRemuxEntry,
        expected: Option<&MediaFrame>,
        source_offset: u64,
        sample: &RemuxSample,
    ) -> Mp4AdapterResult<PreparedFile> {
        let source = sample.clock;
        if sample.presentation.is_some()
            || source.duration == 0
            || source.dts.checked_add(u64::from(source.duration)).is_none()
            || self.active.as_ref().is_some_and(|active| {
                let p = active.source;
                p.timescale != source.timescale
                    || p.dts.checked_add(u64::from(p.duration)) != Some(source.dts)
            })
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 file copy requires continuous video samples in one source clock".into(),
            ));
        }
        let duration = timing::VideoDuration::checked(
            sample.dts_ns,
            crate::timeline::video_duration_ns(source),
        )?
        .expect("nonzero source duration checked above");
        let size = u32::try_from(sample.payload.len()).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("video sample exceeds 4 GiB".into())
        })?;

        let index = entry.0.description_index;
        let (slot, entry, new_entry) = match self.slots.get(&index) {
            Some((slot, known)) if known == entry => (*slot, known, None),
            Some(_) => return Err(Mp4AdapterError::Av2ConfigurationMismatch),
            None => {
                let slot = u32::try_from(self.slots.len())
                    .ok()
                    .and_then(|n| n.checked_add(1))
                    .and_then(NonZeroU32::new)
                    .ok_or_else(|| {
                        Mp4AdapterError::InvalidSampleTable("AV2 description index overflow".into())
                    })?;
                (slot, entry, Some(entry.clone()))
            }
        };
        let previous = self.active.as_ref().filter(|p| p.index == index);
        let binding = &entry.0.binding;
        let mut assembler = match previous {
            Some(p) => p.assembler.clone(),
            None => av2::bind(binding, 0)?,
        };
        let prior = self.active.as_ref().map(|p| &p.evidence);
        let last_typed_x = prior.and_then(|e| match e {
            Evidence::Transport { x, .. } => Some(*x),
            Evidence::FileOnly { last_typed_x } => *last_typed_x,
        });
        let (unit, evidence) = if let Some(header) = expected {
            let (expected, layer) = entry.checked(header)?;
            if matches!(
                previous.map(|p| &p.evidence),
                Some(Evidence::FileOnly { .. })
            ) || matches!(prior, Some(Evidence::Transport { layer: old, .. }) if old.as_deref() != layer)
            {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            let x = expected.sequence().header().xlayer_id();
            if last_typed_x.is_some_and(|old| old != x) {
                return Err(Mp4AdapterError::VideoConfigurationChanged);
            }
            let unit = av2::decode(
                &mut assembler,
                binding,
                entry.0.pixels(),
                source_offset,
                sample.payload.clone(),
            )?;
            if binding.kind() == Av2SampleEntryKind::Au02 {
                projection::check_in_band_copy(&unit, expected)?;
            }
            let unit = entry.0.apply(unit, expected, previous.is_none())?;
            if !expected.same_coding_parameters(av2::active(&unit)?) {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            (
                unit,
                Evidence::Transport {
                    x,
                    layer: layer.map(str::to_owned),
                },
            )
        } else {
            (
                av2::decode_all_layers(
                    &mut assembler,
                    binding,
                    source_offset,
                    sample.payload.clone(),
                )?,
                Evidence::FileOnly { last_typed_x },
            )
        };
        if unit.is_closed_random_access() != sample.is_sync {
            return Err(Mp4AdapterError::Av2SyncMismatch);
        }
        if previous.is_none() && !unit.is_closed_random_access() {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 file copy must start each description at a closed random access point".into(),
            ));
        }
        if unit
            .frames()
            .iter()
            .any(|f| f.output() != Av2Output::NotOutput && f.display_size().is_none())
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 file copy requires known output dimensions".into(),
            ));
        }
        entry.0.validate_sample_dimensions(&unit)?;
        let visual = self
            .visual
            .prepare(entry.0.source.entry(), sample, &assembler, &unit)?;
        let direct = entry.direct(
            previous.map(|p| p.direct).unwrap_or_default(),
            &unit,
            sample.visual_groups.is_some(),
        )?;
        let mut references = previous.map(|p| p.references.clone()).unwrap_or_default();
        references.observe(&unit)?;

        av2::validate_av2_sample_clock(&unit, source)?;
        av2::validate_av2_frame_timestamp(
            &unit,
            MediaFrameTimestamp::new(sample.pts_ns, sample.dts_ns),
        )?;
        let monotonic = unit.frames()[0]
            .config()
            .syntax()
            .prefix
            .monotonic_output_order_flag;
        // Description changes reset the decoder, never the track clock.
        let mut clock = self
            .active
            .as_ref()
            .map(|p| p.clock.clone())
            .unwrap_or_default();
        let origin = clock.previous.map_or(sample.dts_ns, |p| p.0);
        let duration = duration.ticks(origin, sample.dts_ns);
        let (dts_ticks, pts_ticks) = clock.advance(monotonic, sample.dts_ns, sample.pts_ns)?;
        Ok(PreparedFile {
            visual,
            slot,
            description: previous.is_none().then(|| entry.0.preserved(None)),
            dts_ticks,
            pts_ticks,
            duration,
            size,
            new_entry,
            active: Active {
                index,
                assembler,
                direct,
                evidence,
                references,
                source,
                clock,
            },
        })
    }

    pub(in crate::mux) fn commit(&mut self, prepared: PreparedFile) {
        if let Some(entry) = prepared.new_entry {
            self.slots
                .insert(prepared.active.index, (prepared.slot, entry));
        }
        self.visual.commit(prepared.visual);
        self.active = Some(prepared.active);
    }
}
