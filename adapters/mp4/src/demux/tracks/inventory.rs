//! Interpret one physically located track without requiring other tracks
//! or descriptions to be playable. The caller owns the raw index.
use bytes::Bytes;
use codec_aac::mpeg4_configuration::usac_specific_config::UsacConfig;
use media_core::{
    MediaFrame,
    sample::{SamplePayload, SampleSource, SourceSpan},
};
use mp4_formats::boxes::{MovieBox, TrackBox};
use std::sync::Arc;

use super::{SelectedTrack, decode_description, record_spans, track_defaults};
use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::TrackFragmentDefaults,
    timeline::IndexedSample,
    track::{DecodedTrackConfig, ParsedSampleEntry},
};

/// How a local stsd slot may be read. Media uses the interpreter's state,
/// whereas USAC supplies its checked configuration for file analysis only.
#[derive(Debug)]
pub enum DescriptionAccess {
    Media,
    Usac(Arc<UsacConfig>),
}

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
    ) -> (Self, Vec<Mp4AdapterResult<DescriptionAccess>>) {
        let (frag, index) = track_defaults(movie, track, true);
        let empty_keys = crate::cenc::CencKeyRing::default();
        let entry_count = track.mdia.minf.stbl.stsd.entries.len();
        let mut entries = Vec::with_capacity(entry_count);
        let mut cenc = Vec::with_capacity(entry_count);
        let mut keys = Vec::with_capacity(entry_count);
        let mut access = Vec::with_capacity(entry_count);
        for slot in 0..entry_count {
            if let Some(grouping_type) = frag.unsupported_essential_group {
                entries.push(None);
                cenc.push(None);
                keys.push(None);
                access.push(Err(Mp4AdapterError::UnsupportedEssentialGroup {
                    track_id: frag.track_id,
                    grouping_type,
                }));
                continue;
            }
            match decode_description(track, track.mdia.hdlr.handler_type, slot, &empty_keys) {
                Ok((ParsedSampleEntry::Media(description), c, k)) => {
                    entries.push(Some(description));
                    cenc.push(c);
                    keys.push(k);
                    access.push(Ok(DescriptionAccess::Media));
                }
                Ok((ParsedSampleEntry::Usac(config), _, _)) => {
                    entries.push(None);
                    cenc.push(None);
                    keys.push(None);
                    access.push(Ok(DescriptionAccess::Usac(config)));
                }
                Err(error) => {
                    entries.push(None);
                    cenc.push(None);
                    keys.push(None);
                    access.push(Err(error));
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
        (Self { track: state }, access)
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
        let (config, frames) =
            candidate.build_frame(raw, sample, false, timeline_shift_ns, None, false)?;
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
            configuration,
            source,
            frame,
        })
    }
}
