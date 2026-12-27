//! AV2-ISOBMFF §3.5.1.1. A colour sample and its external alpha are
//! committed together. Both source tracks keep independent decoder banks
//! and stsd slots, even when the two descriptions have identical headers.

use std::{collections::BTreeMap, num::NonZeroU32};

use bytes::Bytes;
use codec_av2::assembly::Av2TemporalAssembler;
use media_core::{MediaFrame, sample::SampleClock};
use mp4_formats::boxes::{Av2AlphaRole, Av2SampleEntryKind, SampleEntry};

use super::{Av2RemuxEntry, projection};
use crate::{
    av2,
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::{MuxVideoConfig, RemuxSample, VIDEO_TIMESCALE, timing},
    timeline::u_ticks_to_ns,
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
/// and edits. Both samples must have the same original and retimed clocks.
pub struct Av2PairSample<'a> {
    pub colour_entry: &'a Av2RemuxEntry,
    pub colour_config: &'a MediaFrame,
    pub colour: RemuxSample,
    pub alpha_entry: &'a Av2AlphaEntry,
    pub alpha: RemuxSample,
}

/// Preflight the same state transitions used by the seekable file muxer,
/// without opening an output or retaining the media payloads.
#[derive(Default)]
pub struct Av2PairValidator {
    colour: Track,
    alpha: Track,
    clock: Option<Clock>,
    layer: Option<String>,
}

#[derive(Default)]
struct Track {
    slots: BTreeMap<NonZeroU32, (NonZeroU32, Av2RemuxEntry)>,
    active: Option<(NonZeroU32, Av2TemporalAssembler)>,
}

#[derive(Clone, Copy)]
struct Clock {
    colour: SampleClock,
    alpha_timescale: NonZeroU32,
    origin_ns: u64,
    dts: u64,
    pts: i64,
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
        if !av2::matching_av2_sample_clocks(c.clock, a.clock)
            || c.presentation.is_some()
            || a.presentation.is_some()
            || c.dts_ns != a.dts_ns
            || c.pts_ns != a.pts_ns
        {
            return Err(mismatch());
        }
        let origin_ns = previous.map_or(c.dts_ns, |p| p.origin_ns);
        let dts = timing::rescale_ns_to_ticks(
            c.dts_ns.checked_sub(origin_ns).ok_or_else(mismatch)?,
            VIDEO_TIMESCALE,
        );
        let pts = timing::rescale_signed_ns_to_ticks(
            i128::from(c.pts_ns) - i128::from(origin_ns),
            VIDEO_TIMESCALE,
        );
        if let Some(prev) = previous
            && (prev.colour.timescale != c.clock.timescale
                || prev.alpha_timescale != a.clock.timescale
                || prev.colour.dts.checked_add(u64::from(prev.colour.duration))
                    != Some(c.clock.dts)
                || c.clock.pts() <= prev.colour.pts()
                || pts <= prev.pts
                || dts <= prev.dts
                || dts - prev.dts > u64::from(u32::MAX))
        {
            return Err(mismatch());
        }
        Ok(Self {
            colour: c.clock,
            alpha_timescale: a.clock.timescale,
            origin_ns,
            dts,
            pts,
        })
    }
}

pub(in crate::mux) struct PreparedPair {
    pub(in crate::mux) colour: PreparedTrack,
    pub(in crate::mux) alpha: PreparedTrack,
    pub(in crate::mux) duration: u32,
    clock: Clock,
    layer: Option<String>,
}

impl PreparedPair {
    pub(in crate::mux) fn ticks(&self) -> (u64, i64) {
        (self.clock.dts, self.clock.pts)
    }
}

pub(in crate::mux) struct PreparedTrack {
    pub(in crate::mux) slot: NonZeroU32,
    pub(in crate::mux) description: Option<MuxVideoConfig>,
    source: Av2RemuxEntry,
    assembler: Av2TemporalAssembler,
    dimensions: (u32, u32),
}

impl Track {
    fn prepare(
        &self,
        source: &Av2RemuxEntry,
        sample: &RemuxSample,
        colour: Option<&MediaFrame>,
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
        let role = if colour.is_some() {
            Av2AlphaRole::Colour
        } else {
            Av2AlphaRole::Auxiliary
        };
        let unit = av2::decode_for(
            &mut assembler,
            &source.binding,
            source.pixels(),
            0,
            sample.payload.clone(),
            role,
        )?;
        let (unit, layer) = match colour {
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
        if source.binding.kind() == Av2SampleEntryKind::Au02 {
            projection::check_in_band_copy(&unit, av2::active(&unit)?)?;
        }
        if unit.is_closed_random_access() != sample.is_sync {
            return Err(Mp4AdapterError::Av2SyncMismatch);
        }
        let description = source.description(&unit, changed, layer)?;
        Ok(PreparedTrack {
            slot,
            description,
            source: source.clone(),
            assembler,
            dimensions: av2::validate_av2_paired_plane(source.pixels(), &unit, role)?,
        })
    }

    fn commit(&mut self, track: PreparedTrack) {
        let index = track.source.description_index;
        self.slots
            .entry(index)
            .or_insert((track.slot, track.source));
        self.active = Some((index, track.assembler));
    }
}

fn aspect(entry: &Av2RemuxEntry) -> Mp4AdapterResult<(u64, u64)> {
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
    Ok(pasp.map_or((1, 1), |p| (u64::from(p.h_spacing), u64::from(p.v_spacing))))
}

impl Av2PairValidator {
    /// Consume a validated pair only if both sides succeed. On error the
    /// previous clocks, selected slots and reference pictures are unchanged.
    pub fn validate(&mut self, pair: Av2PairSample<'_>) -> Mp4AdapterResult<()> {
        let prepared = self.prepare(&pair)?;
        self.commit(prepared);
        Ok(())
    }

    pub(in crate::mux) fn prepare(
        &self,
        pair: &Av2PairSample<'_>,
    ) -> Mp4AdapterResult<PreparedPair> {
        let clock = Clock::next(self.clock, pair)?;
        let duration = timing::video_duration(u_ticks_to_ns(
            u64::from(clock.colour.duration),
            clock.colour.timescale,
        ))?
        .ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("AV2 pair duration is below one nanosecond".into())
        })?;
        let colour =
            self.colour
                .prepare(pair.colour_entry, &pair.colour, Some(pair.colour_config))?;
        let alpha = self.alpha.prepare(&pair.alpha_entry.0, &pair.alpha, None)?;
        let (w, h) = aspect(&colour.source)?;
        let (aw, ah) = aspect(&alpha.source)?;
        if colour.dimensions != alpha.dimensions || w * ah != aw * h {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 colour and alpha picture dimensions or pixel aspect ratios differ".into(),
            ));
        }
        let MediaFrame::VideoConfig { layer_id, .. } = pair.colour_config else {
            unreachable!("checked colour configuration")
        };
        if self.clock.is_some() && self.layer != *layer_id {
            return Err(Mp4AdapterError::Av2ConfigurationMismatch);
        }
        Ok(PreparedPair {
            colour,
            alpha,
            duration,
            clock,
            layer: layer_id.clone(),
        })
    }

    pub(in crate::mux) fn commit(&mut self, prepared: PreparedPair) {
        self.clock = Some(prepared.clock);
        self.layer = prepared.layer;
        self.colour.commit(prepared.colour);
        self.alpha.commit(prepared.alpha);
    }
}
