//! MP4-only audio. The sample clock locates a packet, the codec determines
//! its PCM extent, and only the presentation edit may shorten that extent.
use super::{
    AlacConfig, AlacSampleError, Captured, Configuration, FlacConfig, FlacSample, Mp4AudioSamples,
    Mp4Record, Mp4UsacPreRoll, Track, intersect_samples, inventory, span_in, to_pcm,
};
use crate::{
    AnalyzerError, AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind, codecs,
    ingest::IngestDraft,
};
use analyzer_core::{Key, model::PreviewLimit};
use codec_aac::{
    mpeg4_configuration::usac_specific_config::UsacConfig,
    usac_frame::{
        FrameContext, FrameEnd, SyntaxHistory, SynthesisEntry, SynthesisHistory, SynthesisLimit,
        UsacFrame,
    },
};
use codec_ac3::Eac3Config;
use media_core::sample::{SamplePayload, SourceSpan};
use std::sync::Arc;
use wire_codec::WireDecodeWith;
use yams_diagnostics::ResultExt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FileAudio {
    Eac3(Arc<Eac3Config>),
    Flac(Arc<FlacConfig>),
    Alac(Arc<AlacConfig>),
    Usac(Arc<UsacConfig>),
}
impl FileAudio {
    pub(super) fn sample_rate(&self) -> u32 {
        match self {
            Self::Eac3(c) => c.streams()[0].sample_rate(),
            Self::Flac(c) => c.format().sample_rate().get(),
            Self::Alac(c) => c.specific().sample_rate.get(),
            Self::Usac(c) => c.frequency().hz(),
        }
    }
    pub(super) fn channels(&self) -> Option<u16> {
        match self {
            Self::Eac3(c) => Some(c.streams()[0].channels().into()),
            Self::Flac(c) => Some(c.format().channels().into()),
            Self::Alac(c) => Some(c.specific().num_channels.get().into()),
            Self::Usac(c) => c.output_channels().map(u16::from),
        }
    }

    pub(super) fn preview_limit(&self) -> Option<crate::TrackCapabilityReason> {
        if let Self::Usac(config) = self
            && let Err(limit) = config.check_synthesis()
        {
            return Some(crate::TrackCapabilityReason::PreviewLimit(
                PreviewLimit::new(
                    Key::literal("unsupported_usac_configuration"),
                    inventory::reason(&limit),
                ),
            ));
        }
        codecs::audio_context_limit(self.sample_rate())
    }

    pub(super) fn codec(&self) -> CodecKind {
        match self {
            Self::Eac3(_) => codecs::EAC3,
            Self::Flac(_) => codecs::FLAC,
            Self::Alac(_) => codecs::ALAC,
            Self::Usac(_) => codecs::USAC,
        }
    }
}

enum Packet {
    Eac3 {
        samples: u32,
        blocks: u8,
    },
    Flac(FlacSample),
    Alac {
        samples: u32,
        exceeded_limit: Option<u32>,
    },
    Usac(UsacAdmission),
    UnsupportedAlac(AlacSampleError),
    UnconfirmedFlac,
}

impl Packet {
    fn samples(&self) -> Option<u64> {
        match self {
            Self::Eac3 { samples, .. } | Self::Alac { samples, .. } => Some(u64::from(*samples)),
            Self::Flac(frame) => Some(frame.count()),
            Self::UnconfirmedFlac | Self::UnsupportedAlac(_) | Self::Usac(_) => None,
        }
    }

    fn warnings(
        &self,
        track_id: u32,
        offset: usize,
        sync: Option<super::SampleSync>,
        mut emit: impl FnMut(&'static str, String),
    ) {
        // ETSI TS 102 366 Annex F.2. Retain complete primary samples
        // for inspection and playback even in a short final group.
        const GROUP_BLOCKS: u8 = 6;
        match self {
            Self::Eac3 { blocks, .. } if *blocks != GROUP_BLOCKS => emit(
                "MP4_EAC3_PARTIAL_SAMPLE",
                format!(
                    "Track {track_id}, {blocks} blocks in an E-AC-3 sample, expected {GROUP_BLOCKS}"
                ),
            ),
            Self::Usac(admission) => {
                if let Some(limit) = admission.unsupported() {
                    emit(
                        "MP4_UNSUPPORTED_USAC_SAMPLE",
                        format!(
                            "Track {track_id}, byte {offset}. {}",
                            inventory::reason(limit)
                        ),
                    );
                }
            }
            Self::UnsupportedAlac(e) => emit(
                "MP4_UNSUPPORTED_ALAC_SAMPLE",
                format!("Track {track_id}, byte {offset}. {}", inventory::reason(e)),
            ),
            Self::Alac {
                exceeded_limit: Some(limit),
                ..
            } => emit(
                "MP4_ALAC_MAX_FRAME_BYTES",
                format!(
                    "Track {track_id}, ALAC packet at {offset} exceeds the declared maximum of {limit} bytes"
                ),
            ),
            Self::UnconfirmedFlac => emit(
                "MP4_FLAC_BOUNDARY_UNKNOWN",
                format!(
                    "Track {track_id}, cannot confirm that the short FLAC block at {offset} is final"
                ),
            ),
            _ => {}
        }
        // Sync signalling and a codec-specific warning can disagree with
        // the same packet independently.
        if sync.is_some_and(|s| !s.is_sync) {
            let codec = match self {
                Self::Flac(_) => "FLAC",
                Self::Alac { .. } => "ALAC",
                _ => return,
            };
            emit(
                "MP4_SYNC_CONFLICT",
                format!(
                    "Track {track_id}, independently decodable {codec} sample at {offset} marked non-sync"
                ),
            );
        }
    }
}

// The MP4 index records only verified entry points or actual syntax
// restarts. A merely independent AU cannot recreate signal history.
#[derive(Clone, Copy)]
enum UsacAdmission {
    Playable,
    Fallback,
    Restart,
    Pending,
    Unsupported(SynthesisLimit),
    UnsupportedRestart(SynthesisLimit),
}

impl UsacAdmission {
    fn blocked(limit: SynthesisLimit) -> Self {
        match limit {
            SynthesisLimit::Unsupported { .. } => Self::Unsupported(limit),
            // Configuration limits are reported by the description.
            _ => Self::Pending,
        }
    }

    fn unsupported(&self) -> Option<&SynthesisLimit> {
        match self {
            Self::Unsupported(limit) | Self::UnsupportedRestart(limit) => Some(limit),
            _ => None,
        }
    }

    fn pre_roll(self) -> Option<Mp4UsacPreRoll> {
        match self {
            Self::Restart => Some(Mp4UsacPreRoll::Restart),
            Self::Fallback => Some(Mp4UsacPreRoll::Fallback),
            Self::UnsupportedRestart(_) => Some(Mp4UsacPreRoll::SyntaxOnly),
            _ => None,
        }
    }
}

/// Start is the beginning of a new binding. A gap in the same binding
/// needs a real pre-roll to recover overlap, even after an entropy reset.
pub(super) enum UsacSequence {
    Start,
    Interrupted,
    Ready {
        pts_us: u64,
        history: SynthesisHistory,
    },
    Syntax {
        pts_us: u64,
        history: SyntaxHistory,
    },
}

impl UsacSequence {
    fn packet(
        &mut self,
        raw: tokio_util::bytes::Bytes,
        config: &UsacConfig,
        pts_us: u64,
    ) -> Result<Packet, String> {
        // Use the same strict presentation order as the coded-order reader.
        // Take before parsing so a damaged sample cannot bridge a gap.
        let previous = match std::mem::replace(self, Self::Interrupted) {
            Self::Ready { pts_us: last, .. } | Self::Syntax { pts_us: last, .. }
                if last >= pts_us =>
            {
                Self::Interrupted
            }
            prior => prior,
        };
        let (frame, admission) = previous.inspect(raw, config)?;
        // An unresolved spectrum cannot advance any playback path.
        if matches!(
            admission,
            UsacAdmission::Playable | UsacAdmission::Fallback | UsacAdmission::Restart
        ) && let Some(history) = frame.synthesis_history(config)
        {
            *self = Self::Ready { pts_us, history };
            return Ok(Packet::Usac(admission));
        }
        if let Some(history) = frame.syntax_history(config) {
            *self = Self::Syntax { pts_us, history };
        }
        Ok(Packet::Usac(if admission.unsupported().is_some() {
            admission
        } else {
            UsacAdmission::Pending
        }))
    }

    fn inspect(
        &self,
        raw: tokio_util::bytes::Bytes,
        config: &UsacConfig,
    ) -> Result<(UsacFrame, UsacAdmission), String> {
        let cold = FrameContext::new(config);
        let read = |context| UsacFrame::decode_with_exact(raw.clone(), context);
        match self {
            Self::Start | Self::Interrupted => {
                let frame = read(cold).map_err(|e| inventory::reason(&e))?;
                let admission = match frame.synthesis_entry(config) {
                    Ok(SynthesisEntry::PreRoll) => UsacAdmission::Restart,
                    Ok(SynthesisEntry::Initial) if matches!(self, Self::Start) => {
                        UsacAdmission::Playable
                    }
                    Ok(_) => UsacAdmission::Pending,
                    Err(limit) => UsacAdmission::blocked(limit),
                };
                Ok((frame, admission))
            }
            Self::Ready { history, .. } => {
                let live = cold.with_synthesis_history(history);
                let frame = read(live).map_err(|e| inventory::reason(&e))?;
                // The outer AU may inherit different syntax during a seek.
                // A failed cold trial must not invalidate the live packet.
                let admission = match frame.synthesis_priming(live) {
                    Err(limit) => UsacAdmission::blocked(limit),
                    Ok(_)
                        if frame.has_independent_pre_roll()
                            && read(cold).is_ok_and(|candidate| {
                                candidate.synthesis_entry(config) == Ok(SynthesisEntry::PreRoll)
                            }) =>
                    {
                        UsacAdmission::Fallback
                    }
                    Ok(_) => UsacAdmission::Playable,
                };
                Ok((frame, admission))
            }
            Self::Syntax { history, .. } => {
                let parsed = read(cold.with_history(history));
                // Inheriting a syntax-only predecessor can fail at the
                // outer core_mode_last even when the children are correct.
                if parsed
                    .as_ref()
                    .map_or(true, |frame| frame.has_independent_pre_roll())
                    && let Ok(candidate) = read(cold)
                    && candidate.has_independent_pre_roll()
                {
                    match candidate.synthesis_entry(config) {
                        Ok(SynthesisEntry::PreRoll) => {
                            return Ok((candidate, UsacAdmission::Restart));
                        }
                        Err(limit @ SynthesisLimit::Unsupported { .. })
                            if parsed.is_err() && candidate.end == FrameEnd::Aligned =>
                        {
                            return Ok((candidate, UsacAdmission::UnsupportedRestart(limit)));
                        }
                        _ => {}
                    }
                }
                let frame = parsed.map_err(|e| inventory::reason(&e))?;
                let admission = match frame.synthesis_priming(cold) {
                    Ok(_) => UsacAdmission::Pending,
                    Err(limit) => UsacAdmission::blocked(limit),
                };
                Ok((frame, admission))
            }
        }
    }
}

impl Track {
    fn bind_file_audio(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        sample: &mut Mp4Record,
        location: SourceSpan,
        config: &FileAudio,
    ) -> AnalyzerResult<()> {
        if let Some(id) = sample.config
            && matches!(
                draft.container_configs.mp4.configs.get(&id),
                Some(Configuration::FileAudio(_))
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
        self.flac.interrupt();
        self.usac = UsacSequence::Start;
        let track = &mut draft.tracks[self.id.0 as usize];
        track.decoder_config = Some(raw.clone());
        track.sample_rate = Some(config.sample_rate());
        track.channels = config.channels();
        draft
            .container_configs
            .mp4
            .configs
            .insert(id, Configuration::FileAudio(config.clone()));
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
                codec: config.codec(),
                kind: FrameKind::Config,
                damaged: false,
            },
        );
        Ok(())
    }

    pub(super) fn index_file_audio(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        mut record: Mp4Record,
        mut sample: Captured,
        location: SourceSpan,
        config: FileAudio,
    ) -> AnalyzerResult<()> {
        let init = record.init;
        let track_id = record.source.track_id;
        let invalid = || AnalyzerError::InvalidSampleSource {
            track_id,
            init: init.0,
        };
        let clock = record.clock().ok_or_else(invalid)?;
        let packet = *sample.packets.last().ok_or_else(invalid)?;
        let rate = config.sample_rate();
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
        self.bind_file_audio(draft, bytes, &mut record, location, &config)?;
        self.seen_audio = true;
        let checked = match &config {
            FileAudio::Usac(c) => self
                .usac
                .packet(sample.raw.clone(), c, record.pts_ns / 1_000),
            FileAudio::Eac3(c) => crate::audio::eac3::packet(sample.raw.clone(), Some(c))
                .map(|p| Packet::Eac3 {
                    samples: p.samples_per_channel(),
                    blocks: p.blocks(),
                })
                .map_err(|e| inventory::reason(&e)),
            FileAudio::Flac(c) => self
                .flac
                .check(sample.raw.clone(), c, clock)
                .map(|p| p.map_or(Packet::UnconfirmedFlac, Packet::Flac))
                .map_err(|e| inventory::reason(&e)),
            FileAudio::Alac(c) => match c.packet(sample.raw.clone(), clock) {
                Ok((p, _)) => Ok(Packet::Alac {
                    samples: p.samples_per_channel(),
                    exceeded_limit: c
                        .specific()
                        .max_frame_bytes
                        .filter(|_| p.exceeds_max_frame_bytes())
                        .map(|n| n.get()),
                }),
                Err(e) if e.is_unsupported() => Ok(Packet::UnsupportedAlac(e)),
                Err(e) => Err(inventory::reason(&e)),
            },
        };
        record.audio_samples = match &checked {
            // Embedded pre-roll neither extends the sample nor advances its clock.
            // Bound to the actual PCM length when applying the presentation edit.
            Ok(Packet::UnsupportedAlac(_)) => Mp4AudioSamples::Unsupported,
            Ok(Packet::Usac(admission)) if admission.unsupported().is_some() => {
                Mp4AudioSamples::Unsupported
            }
            Ok(Packet::Usac(_)) => super::clip_samples(
                clock,
                rate,
                edit.map_or(0..u128::MAX, |e| e.audio_interval(rate)),
            )
            .map(Mp4AudioSamples::Indexed)
            .unwrap_or_default(),
            Ok(p) => match p.samples() {
                Some(count) => {
                    let start = to_pcm(clock, rate, clock.dts.into());
                    let window = edit.map_or(0..u128::MAX, |e| e.audio_interval(rate));
                    intersect_samples(start, start + u128::from(count), window)
                        .map(Mp4AudioSamples::Indexed)
                        .unwrap_or_default()
                }
                None => Mp4AudioSamples::Unavailable,
            },
            Err(_) => {
                sample.damaged = true;
                Mp4AudioSamples::Unavailable
            }
        };
        let offset = sample.range.start;
        let sync = record.sync;
        let id = self.index_record(draft, record, sample);
        let mut emit = |code, detail| inventory::issue(draft, packet, Some(id), code, detail);
        match &checked {
            Ok(p) => p.warnings(track_id, offset, sync, emit),
            Err(detail) => emit(
                "MP4_INVALID_SAMPLE",
                format!("Track {track_id}, byte {offset}. {detail}"),
            ),
        }
        match checked {
            Ok(Packet::Flac(frame)) => {
                draft.container_configs.mp4.flac_samples.insert(id, frame);
            }
            Ok(Packet::Usac(admission)) => {
                if let Some(kind) = admission.pre_roll() {
                    draft.container_configs.mp4.usac_pre_roll.insert(id, kind);
                }
                if let Some(limit) = admission.unsupported() {
                    self.restrict_sample(
                        draft,
                        Key::literal("unsupported_usac_sample"),
                        inventory::reason(limit),
                    );
                }
            }
            Ok(Packet::UnsupportedAlac(error)) => {
                self.restrict_sample(
                    draft,
                    Key::literal("unsupported_alac_sample"),
                    inventory::reason(&error),
                );
            }
            _ => {}
        }
        Ok(())
    }

    fn restrict_sample(&self, draft: &mut IngestDraft, key: Key, detail: String) {
        if let Some(info) = &mut draft.tracks[self.id.0 as usize].container_info {
            info.capabilities.preview_compatible = false;
            info.capabilities.reason.get_or_insert_with(|| {
                crate::TrackCapabilityReason::PreviewLimit(PreviewLimit::new(key, detail))
            });
        }
    }
}
