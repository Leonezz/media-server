//! AV2-ISOBMFF §3.5.1.1. A colour sample and its external alpha are
//! committed together. Both source tracks keep independent decoder banks
//! and stsd slots, even when the two descriptions have identical headers.

use std::{
    collections::BTreeMap,
    num::{NonZeroU32, NonZeroU64},
};

use bytes::Bytes;
use codec_av2::{
    assembly::{Av2Output, Av2OutputOrder, Av2TemporalAssembler, Av2TemporalUnit},
    frame::{Av2FrameSources, Av2ReferenceSources},
    seq::Av2ChromaFormat,
};
use codec_common::MediaFrameTimestamp;
use media_core::{MediaFrame, sample::SampleClock};
use mp4_formats::boxes::{Av2AlphaRole, Av2SampleEntryKind, PixelChannelId, SampleEntry};

use super::{Av2RemuxEntry, projection};
use crate::{
    av2::{self, Av2PairTimeline, Av2PlaneTime},
    demux::Av2DirectBinding,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::{
        MuxVideoConfig, RemuxSample, VideoPresentation,
        av2::Av2FileClock,
        timing,
        visual::{PreparedVisual, VisualTables},
    },
};

/// An auxiliary declaration can only be used through a paired remux.
/// The caller resolves the original auxv → cdsc → vide association.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2AlphaEntry(Av2RemuxEntry);

impl Av2AlphaEntry {
    /// A complete, clear, self-contained sample entry and its one-based
    /// index in the auxiliary track's original stsd.
    pub fn decode_exact(bytes: Bytes, description_index: u32) -> Mp4AdapterResult<Self> {
        Av2RemuxEntry::decode_for(bytes, description_index, Av2AlphaRole::Auxiliary).map(Self)
    }
}

/// One physical sample from each track, after checking source references
/// and edits. DTS and duration match in decoding order. CTS and picture
/// properties are matched independently, in actual output order.
pub struct Av2PairSample<'a> {
    pub colour_entry: &'a Av2RemuxEntry,
    /// Required whenever the colour declaration has a transport projection.
    /// A direct fourth colour or unused component can instead be preserved
    /// verbatim, with the configuration resolved from this source sample.
    pub colour_config: Option<&'a MediaFrame>,
    pub colour: RemuxSample,
    pub alpha_entry: &'a Av2AlphaEntry,
    pub alpha: RemuxSample,
    /// Both source tracks end at this pair and have been explicitly
    /// declared complete (§7.1). An ordinary clip boundary is insufficient.
    pub end_of_bitstream: bool,
}

/// Preflight the same state transitions used by the seekable file muxer,
/// without opening an output or retaining the media payloads.
#[derive(Default)]
pub struct Av2PairValidator {
    colour: Track,
    alpha: Track,
    timeline: Av2PairTimeline<u64>,
    clock: Option<Clock>,
    layer: Option<String>,
}

#[derive(Default)]
struct Track {
    visual: VisualTables,
    slots: BTreeMap<NonZeroU32, (NonZeroU32, Av2RemuxEntry)>,
    active: Option<(NonZeroU32, Av2TemporalAssembler)>,
    output: Output,
    file_clock: Av2FileClock,
}

#[derive(Clone, Default)]
struct Output {
    // Each plane keeps its own X across decoder and description resets.
    direct: Av2DirectBinding,
    order: Av2OutputOrder<u64>,
    references: Av2ReferenceSources<()>,
}

impl Output {
    fn observe(
        &mut self,
        unit: &Av2TemporalUnit,
        id: u64,
        changed: bool,
    ) -> Mp4AdapterResult<Vec<u64>> {
        let missing = || {
            Mp4AdapterError::UnsupportedCodec(
                "AV2 alpha pairing requires a known reference and output history".into(),
            )
        };
        self.direct.observe(unit)?;
        let mut released = Vec::new();
        if changed || unit.ends_previous_multistream() {
            self.references.reset();
        }
        let batches = if changed {
            if !self.order.accepts_reconfiguration(unit) {
                return Err(missing());
            }
            self.order.observe_reconfigured_unit(unit, |_| id)
        } else {
            self.order.observe_unit(unit, |_| id)
        }
        .ok_or_else(missing)?;
        for (i, (frame, batch)) in unit.frames().iter().zip(batches).enumerate() {
            match self
                .references
                .observe(frame, i == 0, ())
                .ok_or_else(missing)?
            {
                Av2FrameSources::References(refs) if refs.iter().any(Option::is_none) => {
                    return Err(missing());
                }
                _ => {}
            }
            released.extend(batch.before);
            if matches!(
                frame.output(),
                Av2Output::Immediate | Av2Output::ShowExisting
            ) {
                released.push(id);
            }
            released.extend(batch.after);
        }
        Ok(released)
    }
}

#[derive(Clone, Copy)]
struct CompositionPoint {
    source: i128,
    output: i64,
}

#[derive(Clone, Copy)]
struct Clock {
    origin_ns: u64,
    dts: u64,
    pts: i64,
    alpha_pts: i64,
    source: SampleClock,
    end_of_bitstream: bool,
    display: Option<(CompositionPoint, CompositionPoint)>,
    // Next source CTS if every display still matches the constant DTS grid.
    next_cts: Option<i128>,
}

impl Clock {
    fn next(previous: Option<Self>, pair: &Av2PairSample<'_>) -> Mp4AdapterResult<Self> {
        let (c, a) = (&pair.colour, &pair.alpha);
        let mismatch = || {
            Mp4AdapterError::UnsupportedCodec(
                "AV2 colour and alpha require synchronous, continuous, visible video samples"
                    .into(),
            )
        };
        if previous.is_some_and(|p| p.end_of_bitstream) {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 sample after declared end of bitstream".into(),
            ));
        }
        if c.presentation.is_some() || a.presentation.is_some() {
            return Err(mismatch());
        }
        let origin_ns = previous.map_or(c.dts_ns, |p| p.origin_ns);
        let dts = timing::video_decode_tick(origin_ns, c.dts_ns, previous.map(|p| p.dts))?;
        let next_cts = match previous {
            None => Some(i128::from(c.clock.dts)),
            Some(p) => p.next_cts.filter(|_| c.clock.duration == p.source.duration),
        };
        Ok(Self {
            origin_ns,
            dts,
            pts: timing::video_composition_tick(origin_ns, c.pts_ns),
            alpha_pts: timing::video_composition_tick(origin_ns, a.pts_ns),
            source: c.clock,
            end_of_bitstream: pair.end_of_bitstream,
            display: previous.and_then(|p| p.display),
            next_cts,
        })
    }

    fn present(&mut self, sample: &Av2PlaneTime<u64>) -> Mp4AdapterResult<()> {
        let point = CompositionPoint {
            source: sample.clock.pts(),
            output: timing::video_composition_tick(self.origin_ns, sample.pts_ns),
        };
        if self
            .display
            .is_some_and(|(_, prev)| point.output <= prev.output)
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 presentation times collide or regress on the output video clock".into(),
            ));
        }
        self.display = Some((self.display.map_or(point, |(first, _)| first), point));
        self.next_cts = self
            .next_cts
            .filter(|&next| point.source == next)
            .map(|next| next + i128::from(self.source.duration));
        Ok(())
    }

    /// ISO/IEC 14496-12 §8.6.1.2.3. A terminal decode delta supplies a
    /// composition duration only on a plane that also presents last. If
    /// neither does, require a known media interval or a proven cadence.
    fn finish(self, edit: Option<VideoPresentation>) -> Mp4AdapterResult<(NonZeroU64, u32)> {
        let invalid = || {
            Mp4AdapterError::InvalidSampleTable(
                "AV2 colour and alpha require a known common composition end".into(),
            )
        };
        let (first, latest) = self.display.ok_or_else(invalid)?;
        let aligned = latest.output == self.pts || latest.output == self.alpha_pts;
        let elapsed = latest.output.abs_diff(first.output);
        let duration = i128::from(self.source.duration);
        let span = match edit.and_then(|e| e.media_span) {
            Some(span) => span,
            None if aligned || self.next_cts.is_some() => timing::video_media_span(
                latest.source - first.source + duration,
                self.source.timescale,
            )
            .ok_or_else(invalid)?,
            None => return Err(invalid()),
        };
        let terminal = span
            .get()
            .checked_sub(elapsed)
            .filter(|&d| d != 0)
            .ok_or_else(invalid)?;
        let delta = if aligned {
            terminal
        } else {
            // Neither final STTS entry controls composition. Preserve the
            // same physical decode duration on both tracks.
            timing::video_media_span(duration, self.source.timescale)
                .ok_or_else(invalid)?
                .get()
        };
        if let Some(edit) = edit {
            edit.check_span(u128::from(span.get()))?;
        }
        Ok((span, u32::try_from(delta).map_err(|_| invalid())?))
    }
}

pub(in crate::mux) struct PreparedPair {
    pub(in crate::mux) colour: PreparedTrack,
    pub(in crate::mux) alpha: PreparedTrack,
    clock: Clock,
    timeline: Av2PairTimeline<u64>,
    layer: Option<String>,
}

impl PreparedPair {
    pub(in crate::mux) fn ticks(&self) -> (u64, i64, i64) {
        (self.clock.dts, self.clock.pts, self.clock.alpha_pts)
    }
}

pub(in crate::mux) struct PreparedTrack {
    pub(in crate::mux) visual: PreparedVisual,
    pub(in crate::mux) slot: NonZeroU32,
    pub(in crate::mux) description: Option<MuxVideoConfig>,
    source: Av2RemuxEntry,
    assembler: Av2TemporalAssembler,
    output: Output,
    file_clock: Av2FileClock,
    time: Av2PlaneTime<u64>,
    released: Vec<u64>,
}

impl PreparedTrack {
    // This step may still fail. Consume only the staged state so both
    // tracks can retry the same input, even after one queue was drained.
    fn end_bitstream(&mut self) -> Mp4AdapterResult<()> {
        if std::mem::take(&mut self.assembler)
            .finish_bitstream()?
            .is_some()
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "incomplete AV2 sample boundary".into(),
            ));
        }
        self.released
            .extend(std::mem::take(&mut self.output.order).finish());
        Ok(())
    }
}

enum Plane<'a> {
    Colour(Option<&'a MediaFrame>),
    Auxiliary,
}

impl Av2RemuxEntry {
    // §3.5.1.1: either way the direct layer is the sole M0 colour
    // picture. Validate it separately from the auxiliary track's pixi.
    fn check_pair_colour(&self, unit: &Av2TemporalUnit, projected: bool) -> Mp4AdapterResult<()> {
        let Some(pixi) = self.pixels().filter(|pixels| {
            av2::av2_unmapped_channels(Some(pixels))
                .any(|id| matches!(id, PixelChannelId::FourthColour | PixelChannelId::Unused))
        }) else {
            return projected
                .then_some(())
                .ok_or(Mp4AdapterError::Av2ConfigurationMismatch);
        };
        // decode_for has already excluded alpha and depth from this plane.
        let channels = pixi.channels();
        if channels
            .iter()
            .all(|c| c.channel_idc == PixelChannelId::Unused)
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 paired colour track declares every channel unused".into(),
            ));
        }
        // AV2-ISOBMFF Table 3.1 and MPEG w25891 §12.1.10.3. Even unused
        // channels belong to the actual raster and count towards num_channels.
        let selected = av2::active(unit)?;
        let planes = match selected.syntax().prefix.chroma_format_idc {
            Av2ChromaFormat::Monochrome => 1,
            _ => 3,
        };
        if channels.len() != planes {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        if !projected {
            self.check_selected(selected)?;
        }
        Ok(())
    }
}

impl Track {
    fn prepare(
        &self,
        source: &Av2RemuxEntry,
        sample: &RemuxSample,
        plane: Plane<'_>,
        ticks: (u64, i64),
    ) -> Mp4AdapterResult<PreparedTrack> {
        let index = source.description_index;
        let slot = match self.slots.get(&index) {
            Some((slot, known)) if known == source => *slot,
            Some(_) => return Err(Mp4AdapterError::Av2ConfigurationMismatch),
            None => u32::try_from(self.slots.len())
                .ok()
                .and_then(|n| n.checked_add(1))
                .and_then(NonZeroU32::new)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable("AV2 description index overflow".into())
                })?,
        };
        let (mut assembler, changed) = match &self.active {
            Some((last, state)) if *last == index => (state.clone(), false),
            _ => (av2::bind(&source.binding, 0)?, true),
        };
        let (role, config) = match plane {
            Plane::Colour(header) => (Av2AlphaRole::Colour, header),
            Plane::Auxiliary => (Av2AlphaRole::Auxiliary, None),
        };
        let unit = av2::decode_for(
            &mut assembler,
            &source.binding,
            source.pixels(),
            0,
            sample.payload.clone(),
            role,
        )?;
        let (unit, layer) = match config {
            Some(config) => {
                let (expected, layer) = source.checked(config)?;
                let unit = source.apply(unit, expected, changed)?;
                if !expected.same_coding_parameters(av2::active(&unit)?) {
                    return Err(Mp4AdapterError::Av2ConfigurationMismatch);
                }
                (unit, layer)
            }
            None => (
                av2::apply_content(unit, source.content, source.has_nclx)?,
                None,
            ),
        };
        if role == Av2AlphaRole::Colour {
            source.check_pair_colour(&unit, config.is_some())?;
        }
        if source.binding.kind() == Av2SampleEntryKind::Au02 {
            projection::check_in_band_copy(&unit, av2::active(&unit)?)?;
        }
        if unit.is_closed_random_access() != sample.is_sync {
            return Err(Mp4AdapterError::Av2SyncMismatch);
        }
        let visual = self
            .visual
            .prepare(source.source.entry(), sample, &assembler, &unit)?;
        let description = source.description(&unit, changed, layer)?;
        av2::validate_av2_sample_clock(&unit, sample.clock)?;
        av2::validate_av2_frame_timestamp(
            &unit,
            MediaFrameTimestamp::new(sample.pts_ns, sample.dts_ns),
        )?;
        let dimensions = av2::validate_av2_paired_plane(source.pixels(), &unit, role)?
            .ok_or(Mp4AdapterError::Av2ConfigurationMismatch)?;
        let file_clock = self.file_clock.next(
            ticks.0,
            ticks.1,
            av2::active(&unit)?
                .syntax()
                .prefix
                .monotonic_output_order_flag,
        )?;
        let time = Av2PlaneTime {
            id: sample.clock.dts,
            clock: sample.clock,
            dts_ns: sample.dts_ns,
            pts_ns: sample.pts_ns,
            dimensions,
            aspect: aspect(source)?,
            visual_groups: sample.visual_groups.clone(),
        };
        let mut output = self.output.clone();
        let released = output.observe(&unit, time.id, changed)?;
        Ok(PreparedTrack {
            visual,
            slot,
            description,
            source: source.clone(),
            assembler,
            output,
            file_clock,
            time,
            released,
        })
    }

    fn commit(&mut self, track: PreparedTrack) {
        self.visual.commit(track.visual);
        let index = track.source.description_index;
        self.slots
            .entry(index)
            .or_insert((track.slot, track.source));
        self.active = Some((index, track.assembler));
        self.output = track.output;
        self.file_clock = track.file_clock;
    }
}

fn aspect(entry: &Av2RemuxEntry) -> Mp4AdapterResult<(u32, u32)> {
    let SampleEntry::Av2 {
        visual_ext, pasp, ..
    } = entry.source.entry()
    else {
        unreachable!("AV2 source entry")
    };
    if visual_ext.clap.is_some() || visual_ext.fiel.is_some() {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "AV2 alpha remux cannot align clean apertures or field sequences".into(),
        ));
    }
    Ok(pasp.map_or((1, 1), |p| (p.h_spacing, p.v_spacing)))
}

impl Av2PairValidator {
    pub(in crate::mux) fn into_visual(self) -> (VisualTables, VisualTables) {
        (self.colour.visual, self.alpha.visual)
    }

    /// Consume a validated pair only if both sides succeed. On error the
    /// previous clocks, selected slots and reference pictures are unchanged.
    pub fn validate(&mut self, pair: Av2PairSample<'_>) -> Mp4AdapterResult<()> {
        let prepared = self.prepare(&pair)?;
        self.commit(prepared);
        Ok(())
    }

    /// Require every submitted sample to have exactly one matched output.
    /// Pass the same presentation as the file muxer. A clip ending with
    /// a queued implicit picture or an unknown composition end is incomplete.
    pub fn finish_with_presentation(
        &self,
        edit: Option<VideoPresentation>,
    ) -> Mp4AdapterResult<()> {
        self.finish_timing(edit).map(|_| ())
    }

    pub(in crate::mux) fn finish_timing(
        &self,
        edit: Option<VideoPresentation>,
    ) -> Mp4AdapterResult<(NonZeroU64, u32)> {
        self.timeline.finish()?;
        self.colour.visual.check_finish()?;
        self.alpha.visual.check_finish()?;
        self.colour.file_clock.finish()?;
        self.alpha.file_clock.finish()?;
        self.clock
            .ok_or(Mp4AdapterError::NoSupportedTracks)?
            .finish(edit)
    }

    pub(in crate::mux) fn prepare(
        &self,
        pair: &Av2PairSample<'_>,
    ) -> Mp4AdapterResult<PreparedPair> {
        let mut clock = Clock::next(self.clock, pair)?;
        let mut colour = self.colour.prepare(
            pair.colour_entry,
            &pair.colour,
            Plane::Colour(pair.colour_config),
            (clock.dts, clock.pts),
        )?;
        let mut alpha = self.alpha.prepare(
            &pair.alpha_entry.0,
            &pair.alpha,
            Plane::Auxiliary,
            (clock.dts, clock.alpha_pts),
        )?;
        if pair.end_of_bitstream {
            colour.end_bitstream()?;
            alpha.end_bitstream()?;
        }
        let mut timeline = self.timeline.clone();
        timeline.advance(
            colour.time.clone(),
            alpha.time.clone(),
            colour.released.iter().copied(),
            alpha.released.iter().copied(),
            |c, pair| {
                if let Some((dts, kind)) = pair.visual_issue {
                    return Err(Mp4AdapterError::UnsupportedCodec(format!(
                        "AV2 colour and alpha disagree on {kind} at source DTS {dts}"
                    )));
                }
                clock.present(c)
            },
        )?;
        if pair.end_of_bitstream {
            timeline.finish()?;
        }
        let layer = pair.colour_config.and_then(MediaFrame::video_layer);
        if self.clock.is_some() && self.layer.as_deref() != layer {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        Ok(PreparedPair {
            colour,
            alpha,
            clock,
            timeline,
            layer: layer.map(str::to_owned),
        })
    }

    pub(in crate::mux) fn commit(&mut self, prepared: PreparedPair) {
        self.clock = Some(prepared.clock);
        self.timeline = prepared.timeline;
        self.layer = prepared.layer;
        self.colour.commit(prepared.colour);
        self.alpha.commit(prepared.alpha);
    }
}
