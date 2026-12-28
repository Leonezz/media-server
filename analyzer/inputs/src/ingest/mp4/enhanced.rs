//! File-local E-AC-3 records. The MP4 sample clock locates a packet.
//! The primary service defines its PCM extent, including a short last
//! group. Only a signalled edit may shorten that decoded extent.
use super::{Captured, Encoded, Mp4Record, Track, intersect_samples, inventory, span_in, to_pcm};
use crate::{
    AnalyzerError, AnalyzerResult, ByteSource, FrameId, FrameKind, codecs, ingest::IngestDraft,
};
use codec_ac3::{Eac3Config, Eac3Packet};
use codec_common::audio::AudioConfig;
use media_core::sample::{SamplePayload, SourceSpan};
use std::sync::Arc;
use yams_diagnostics::ResultExt;

impl Track {
    fn bind_eac3(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        sample: &mut Mp4Record,
        location: SourceSpan,
        config: &Arc<Eac3Config>,
    ) -> AnalyzerResult<()> {
        if let Some(id) = sample.config
            && matches!(
                draft.container_configs.mp4.configs.get(&id).map(Arc::as_ref),
                Some(Encoded::AudioConfig { config, .. }) if matches!(config.as_ref(), AudioConfig::Eac3(_))
            )
        {
            return Ok(());
        }
        let range = span_in(&draft.packets[sample.init.0 as usize], location)?;
        let raw = bytes.slice_bytes(range.clone())?;
        let id = FrameId(draft.frames.len() as u32);
        // An excursion through another stsd slot activates a fresh decoder.
        // Configuration records are immutable and distinguish repeated uses
        // of the same declaration across a switch or discontinuity.
        let generation = u64::from(id.0) + 1;
        self.config = Some((generation, id));
        sample.config = Some(id);
        sample.source.generation = generation;
        self.presentation = None;
        let track = &mut draft.tracks[self.id.0 as usize];
        track.decoder_config = Some(raw.clone());
        let primary = config.primary();
        track.sample_rate = Some(primary.sample_rate());
        track.channels = Some(primary.channels().into());
        let frame =
            Encoded::audio_config(sample.dts_ns, AudioConfig::Eac3(config.as_ref().clone()))
                .diagnose(AnalyzerError::Container)?;
        draft
            .container_configs
            .mp4
            .configs
            .insert(id, Arc::new(frame));
        let mut declaration = sample.clone();
        declaration.source.payload = SamplePayload::Description(location);
        declaration.sync = None;
        declaration.edited_ns = None;
        self.index_record(
            draft,
            declaration,
            Captured {
                raw,
                range,
                packets: vec![sample.init],
                codec: codecs::EAC3,
                kind: FrameKind::Config,
                damaged: false,
            },
        );
        Ok(())
    }

    pub(super) fn index_eac3(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        mut record: Mp4Record,
        mut sample: Captured,
        location: SourceSpan,
        config: Arc<Eac3Config>,
    ) -> AnalyzerResult<FrameId> {
        let init = record.init;
        let track_id = record.source.track_id;
        let invalid = || AnalyzerError::InvalidSampleSource {
            track_id,
            init: init.0,
        };
        let clock = record.clock().ok_or_else(invalid)?;
        let packet = *sample.packets.last().ok_or_else(invalid)?;
        let rate = config.primary().sample_rate();
        let edits = &mut draft.container_configs.mp4.edits;
        let key = (init, track_id);
        if !self.seen_audio && clock.dts != 0 {
            edits.remove(&key);
        }
        let edit = edits.get(&key).copied();
        record.presentation = edit
            .map(|e| e.audio(rate))
            .transpose()
            .diagnose(AnalyzerError::Container)?
            .flatten();
        self.bind_eac3(draft, bytes, &mut record, location, &config)?;
        self.seen_audio = true;
        let checked = crate::audio::eac3::packet(sample.raw.clone(), Some(&config));
        let diagnostic = match checked {
            Ok(p) => {
                let count = p.samples_per_channel();
                let start = to_pcm(clock, rate, clock.dts.into());
                let window = edit.map_or(0..u128::MAX, |e| e.audio_interval(rate));
                record.audible_samples =
                    intersect_samples(start, start + u128::from(count), window);
                // Annex F.2 requires six blocks. Keep complete, verified
                // primary samples available for inspection and playback.
                (p.blocks() != Eac3Packet::ISO_BLOCKS).then(|| {
                    (
                        "MP4_EAC3_PARTIAL_SAMPLE",
                        format!(
                            "Track {track_id}, {} blocks in an E-AC-3 sample, expected 6",
                            p.blocks()
                        ),
                    )
                })
            }
            Err(error) => {
                sample.damaged = true;
                record.audible_samples = Some(0..0);
                Some((
                    "MP4_INVALID_SAMPLE",
                    format!(
                        "Track {track_id}, byte {}. {}",
                        sample.range.start,
                        inventory::reason(&error)
                    ),
                ))
            }
        };
        let id = self.index_record(draft, record, sample);
        if let Some((code, detail)) = diagnostic {
            inventory::issue(draft, packet, Some(id), code, detail);
        }
        Ok(id)
    }
}
