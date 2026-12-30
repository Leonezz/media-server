//! Interpret one physically located track without requiring other tracks
//! or descriptions to be playable. The caller owns the raw index.
use bytes::Bytes;
use codec_av2::assembly::Av2TemporalUnit;
use codec_common::video::{ParameterEffect, ParameterEvent, ParameterPhase, ParameterSetsRef};
use codec_h264::slice::AvcParameterSets;
use codec_hevc::slice::HevcParameterSets;
use media_core::{
    MediaFrame,
    sample::{SamplePayload, SampleSource, SourceSpan},
};
use mp4_formats::boxes::{Av2AlphaRole, MovieBox, TrackBox};

use super::{
    SampleContext, SampleEvidence, SelectedTrack, decode_description, record_spans, track_defaults,
};
use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::TrackFragmentDefaults,
    timeline::IndexedSample,
    track::DecodedTrackConfig,
};

pub struct SampleInterpreter {
    track: SelectedTrack,
}

/// Delivery may need a single transport configuration even when the file
/// carries a valid multi-layer TU. A disagreement with the sample entry
/// is separate from both an unsupported projection and damaged OBU data.
pub enum Av2SampleProjection {
    File,
    PropertyConflict(Box<Mp4AdapterError>),
    Transport {
        source: SampleSource,
        configuration: Option<Box<(SampleSource, MediaFrame)>>,
    },
}

pub struct InterpretedSample {
    /// A sample-entry violation retained solely for inspection. The codec
    /// context remains usable for parsing later dependent pictures.
    pub visual_error: Option<Box<Mp4AdapterError>>,
    pub configuration: Option<(SampleSource, MediaFrame)>,
    pub source: SampleSource,
    pub frame: MediaFrame,
    /// Present for avc3 and hev1, including samples with no changes.
    pub parameters: Option<SampleParameters>,
}

/// A committed codec operation. Ordinals identify the original NAL, even
/// when the codec processes dependencies in a different order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParameterChange {
    pub phase: ParameterPhase,
    pub ordinal: usize,
    pub effect: ParameterEffect,
}

/// Copy-on-write tables captured at an actual codec boundary.
#[derive(Clone)]
pub enum ParameterSnapshot {
    Avc(AvcParameterSets),
    Hevc(HevcParameterSets),
}

/// The selected decoder record has its own ordinal space and evidence
/// budget. Its operations may already be indexed on a physical config frame.
#[derive(Clone)]
pub struct DescriptionParameters {
    pub snapshot: ParameterSnapshot,
    pub changes: Vec<ParameterChange>,
    pub omitted: usize,
}

/// What the adapter did with the decoder record at the picture boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InbandConfigOutcome {
    /// No new record was built. Some dependencies may still be pending.
    #[default]
    NoCandidate,
    /// A complete record matched the active one, settling pending inputs.
    Unchanged,
    /// A different record started a new configuration generation.
    Published,
}

/// One successful sample's parameter decisions, scoped by its SampleSource.
/// An absent snapshot means the corresponding boundary made no change.
#[derive(Clone, Default)]
pub struct SampleParameters {
    /// Previous state was discarded on a description switch or after loss.
    pub reset: bool,
    pub inband_config: InbandConfigOutcome,
    /// Prefix and tail operations in codec order, excluding initialization.
    pub changes: Vec<ParameterChange>,
    /// Trailing operations omitted from changes. Snapshots remain complete.
    pub omitted: usize,
    /// Earlier phases still have complete provenance even if a later phase
    /// exceeded the operation budget.
    pub first_omitted_phase: Option<ParameterPhase>,
    /// Actual initialization from the selected description, including startup.
    pub description: Option<DescriptionParameters>,
    /// Earliest physical parameter NAL in the tail, including omitted events.
    pub first_tail_ordinal: Option<usize>,
    /// State visible to this picture, including any previous deferred update.
    pub current: Option<ParameterSnapshot>,
    /// State after the picture, applicable only to subsequent samples.
    pub deferred: Option<ParameterSnapshot>,
}

impl SampleParameters {
    /// Each description and each sample has an independent decision budget.
    pub const MAX_CHANGES: usize = 4096;

    /// No decision or boundary to add to a sparse history. The enclosing
    /// sample still came through the in-band parameter interpreter.
    pub fn is_empty(&self) -> bool {
        !self.reset
            && self.inband_config == InbandConfigOutcome::NoCandidate
            && self.changes.is_empty()
            && self.omitted == 0
            && self.first_omitted_phase.is_none()
            && self.description.is_none()
            && self.first_tail_ordinal.is_none()
            && self.current.is_none()
            && self.deferred.is_none()
    }

    pub(super) fn record(&mut self, event: ParameterEvent<'_>) {
        match event {
            ParameterEvent::Change {
                phase,
                ordinal,
                effect,
            } => {
                if phase == ParameterPhase::Tail {
                    // The codec may install an SPS before an earlier PPS.
                    let first = self.first_tail_ordinal.get_or_insert(ordinal);
                    *first = (*first).min(ordinal);
                }
                if self.changes.len() < Self::MAX_CHANGES {
                    self.changes.push(ParameterChange {
                        phase,
                        ordinal,
                        effect,
                    });
                } else {
                    self.first_omitted_phase.get_or_insert(phase);
                    self.omitted += 1;
                }
            }
            ParameterEvent::Snapshot { phase, sets } => {
                let snapshot = match sets {
                    ParameterSetsRef::Avc(sets) => ParameterSnapshot::Avc(sets.clone()),
                    ParameterSetsRef::Hevc(sets) => ParameterSnapshot::Hevc(sets.clone()),
                };
                match phase {
                    ParameterPhase::Description => {
                        // from_config_with closes initialization before any
                        // sample operation. Move the journal, including gaps,
                        // so the first sample starts with its full budget.
                        self.description = Some(DescriptionParameters {
                            snapshot,
                            changes: std::mem::take(&mut self.changes),
                            omitted: std::mem::take(&mut self.omitted),
                        });
                        self.first_omitted_phase = None;
                    }
                    ParameterPhase::Prefix => self.current = Some(snapshot),
                    ParameterPhase::Tail => self.deferred = Some(snapshot),
                }
            }
        }
    }
}

impl SampleInterpreter {
    /// Keep the original one-based stsd numbering. Each unavailable slot
    /// has its own error and never substitutes a neighboring entry.
    /// `box_start` and the offsets passed in `IndexedSample` name the
    /// same byte source, even for captures interleaving several streams.
    pub fn new(
        movie: &MovieBox,
        track: &TrackBox,
        payload: &[u8],
        header_size: u64,
        box_start: u64,
    ) -> (Self, Vec<Option<Mp4AdapterError>>) {
        let (frag, index) = track_defaults(movie, track, true);
        let empty_keys = crate::cenc::CencKeyRing::default();
        let entry_count = track.mdia.minf.stbl.stsd.entries.len();
        let mut entries = Vec::with_capacity(entry_count);
        let mut cenc = Vec::with_capacity(entry_count);
        let mut keys = Vec::with_capacity(entry_count);
        let mut errors = Vec::with_capacity(entry_count);
        for slot in 0..entry_count {
            if let Some(grouping_type) = frag.unsupported_essential_group {
                entries.push(None);
                cenc.push(None);
                keys.push(None);
                errors.push(Some(Mp4AdapterError::UnsupportedEssentialGroup {
                    track_id: frag.track_id,
                    grouping_type,
                }));
                continue;
            }
            match decode_description(track, track.mdia.hdlr.handler_type, slot, &empty_keys) {
                Ok((description, c, k)) => {
                    entries.push(Some(description));
                    cenc.push(c);
                    keys.push(k);
                    errors.push(None);
                }
                Err(error) => {
                    entries.push(None);
                    cenc.push(None);
                    keys.push(None);
                    errors.push(Some(error));
                }
            }
        }
        // An invalid default cannot make a later explicit tfhd unusable.
        let initial = frag.description_slot(index).ok();
        let mut state = SelectedTrack::from_entries(
            movie,
            track,
            frag,
            initial.unwrap_or_default(),
            entries,
            cenc,
            keys,
            None,
            None,
        );
        state.needs_configuration |= initial.is_none();
        state.records = record_spans(track, payload, header_size);
        state.record_base = box_start;
        (Self { track: state }, errors)
    }

    /// Project an inspected clear AV2 TU without decoding it a second time.
    /// The caller owns the file assembler across all samples of this entry,
    /// including after a TU can no longer use a single transport configuration.
    /// File and PropertyConflict preserve the original TU and do not
    /// activate a transport configuration.
    pub fn project_av2(
        &mut self,
        unit: Av2TemporalUnit,
        sample: IndexedSample,
        span: SourceSpan,
    ) -> Mp4AdapterResult<(Av2TemporalUnit, Av2SampleProjection)> {
        let slot = self
            .track
            .frag
            .description_slot(sample.sample_description_index)?;
        let Some(DecodedTrackConfig::Av2 {
            content,
            has_nclx,
            pixi,
            ..
        }) = self.description(sample.sample_description_index)
        else {
            return Ok((unit, Av2SampleProjection::File));
        };
        let project = || {
            for record in unit.obus() {
                crate::av2::single_layer(&record.obu)?;
            }
            crate::av2::single_layer_config(&unit, pixi.as_ref(), Av2AlphaRole::Colour)?;
            crate::av2::resolved_content(&unit, *content, *has_nclx)
        };
        let unit = match project() {
            Err(Mp4AdapterError::UnsupportedCodec(_)) => {
                return Ok((unit, Av2SampleProjection::File));
            }
            Err(error) => {
                return Ok((unit, Av2SampleProjection::PropertyConflict(Box::new(error))));
            }
            Ok(Some(ci)) => unit.with_external_content(ci)?,
            Ok(None) => unit,
        };
        let dts = u64::try_from(sample.dts_ns.max(0)).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("sample DTS exceeds u64 nanoseconds".into())
        })?;
        let changed = self.track.needs_configuration || slot != self.track.active_slot;
        let emit = self.track.activate_av2(&unit, changed)?;
        let configuration = self
            .track
            .finish_description(slot, emit, dts)?
            .and_then(|frame| Some((self.track.config_source()?, frame)));
        let source = self.track.source(SamplePayload::Data {
            span,
            clock: sample.clock,
        });
        Ok((
            unit,
            Av2SampleProjection::Transport {
                source,
                configuration: configuration.map(Box::new),
            },
        ))
    }

    /// Keep the edit in source ticks for decoders that refine the PCM clock.
    /// An unsupported edit still permits inspection of physical samples.
    pub fn presentation_edit(
        &self,
    ) -> Result<Option<crate::timeline::PresentationEdit>, crate::timeline::MediaEditError> {
        self.track.edit
    }

    pub fn defaults(&self) -> &TrackFragmentDefaults {
        &self.track.frag
    }

    pub fn description(&self, index: u32) -> Option<&DecodedTrackConfig> {
        self.track
            .descriptions
            .get(index.checked_sub(1)? as usize)?
            .as_ref()
    }

    pub fn record(&self, index: u32) -> Option<SourceSpan> {
        self.track
            .records
            .get(index.checked_sub(1)? as usize)
            .copied()
            .flatten()
    }

    pub fn initial_configuration(&self) -> Option<(SampleSource, MediaFrame)> {
        let track = &self.track;
        track.descriptions.get(track.active_slot)?.as_ref()?;
        if track.needs_configuration {
            return None;
        }
        Some((track.config_source()?, track.config_frame(0)))
    }

    /// A lost or uninterpretable sample can contain in-band updates. Keep
    /// the previous generation for history only, until a new valid sample.
    pub fn invalidate(&mut self) {
        self.track.invalidate();
    }

    pub fn interpret(
        &mut self,
        raw: Bytes,
        sample: IndexedSample,
        span: SourceSpan,
        timeline_shift_ns: i128,
    ) -> Mp4AdapterResult<InterpretedSample> {
        let result = self.try_interpret(raw, sample, span, timeline_shift_ns);
        if result.is_err() && self.track.av2.is_some() {
            self.track.invalidate();
        }
        result
    }

    fn try_interpret(
        &mut self,
        raw: Bytes,
        sample: IndexedSample,
        span: SourceSpan,
        timeline_shift_ns: i128,
    ) -> Mp4AdapterResult<InterpretedSample> {
        if self.description(sample.sample_description_index).is_none() {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {} description {} is unavailable",
                self.track.frag.track_id, sample.sample_description_index
            )));
        }
        if raw.len() != sample.size as usize || span.size != sample.size {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "incomplete sample extent".into(),
            ));
        }
        let mut candidate = self.track.clone();
        // Container declarations are kept separately, never promoted to
        // codec evidence. Use exactly the player's validated sample mapping.
        let mut evidence = SampleEvidence::default();
        let (config, frames) = candidate.build_frame(
            raw,
            sample,
            timeline_shift_ns,
            SampleContext {
                inspection: Some(&mut evidence),
                ..Default::default()
            },
        )?;
        let frame = frames.into_iter().next().ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable("sample produced no frames".into())
        })?;
        let configuration = config.and_then(|frame| Some((candidate.config_source()?, frame)));
        let source = candidate.source(SamplePayload::Data {
            span,
            clock: sample.clock,
        });
        self.track = candidate;
        Ok(InterpretedSample {
            visual_error: evidence.visual_error,
            configuration,
            source,
            frame,
            parameters: evidence.parameters,
        })
    }
}
