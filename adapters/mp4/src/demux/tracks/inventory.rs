//! Interpret one physically located track without requiring other tracks
//! or descriptions to be playable. The caller owns the raw index.
use bytes::Bytes;
use media_core::{
    MediaFrame,
    sample::{SamplePayload, SampleSource, SourceSpan},
};
use mp4_formats::boxes::{MovieBox, TrackBox};

use super::{SelectedTrack, decode_description, record_spans, track_defaults};
use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::TrackFragmentDefaults,
    timeline::IndexedSample,
    track::DecodedTrackConfig,
};

pub struct SampleInterpreter {
    track: SelectedTrack,
}

pub struct InterpretedSample {
    pub configuration: Option<(SampleSource, MediaFrame)>,
    pub source: SampleSource,
    pub frame: MediaFrame,
}

impl SampleInterpreter {
    /// Keep the original one-based stsd numbering. Each unavailable slot
    /// has its own error and never substitutes a neighboring entry.
    pub fn new(
        movie: &MovieBox,
        track: &TrackBox,
        payload: &[u8],
        header_size: u64,
    ) -> (Self, Vec<Option<Mp4AdapterError>>) {
        let (frag, index) = track_defaults(movie, track, true);
        let (entries, errors) = (0..track.mdia.minf.stbl.stsd.entries.len())
            .map(|slot| {
                if let Some(grouping_type) = frag.unsupported_essential_group {
                    return (
                        None,
                        Some(Mp4AdapterError::UnsupportedEssentialGroup {
                            track_id: frag.track_id,
                            grouping_type,
                        }),
                    );
                }
                match decode_description(track, track.mdia.hdlr.handler_type, slot) {
                    Ok(description) => (Some(description), None),
                    Err(error) => (None, Some(error)),
                }
            })
            .unzip();
        // An invalid default cannot make a later explicit tfhd unusable.
        let initial = frag.description_slot(index).ok();
        let mut state =
            SelectedTrack::from_entries(movie, track, frag, initial.unwrap_or_default(), entries);
        state.needs_configuration |= initial.is_none();
        state.records = record_spans(track, payload, header_size);
        (Self { track: state }, errors)
    }

    /// Keep the edit in source ticks for decoders that refine the PCM clock.
    pub fn presentation_edit(&self) -> Option<crate::timeline::PresentationEdit> {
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
        self.track.needs_configuration = true;
    }

    pub fn interpret(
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
        let (config, frame) = candidate.build_frame(raw, sample, false, timeline_shift_ns)?;
        let configuration = config.and_then(|frame| Some((candidate.config_source()?, frame)));
        let source = candidate.source(SamplePayload::Data {
            span,
            clock: sample.clock,
        });
        self.track = candidate;
        Ok(InterpretedSample {
            configuration,
            source,
            frame,
        })
    }
}
