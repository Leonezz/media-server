//! File-side index of committed elementary streams. The adapter owns
//! program and playback selection. Old TrackIds remain immutable snapshots.
use std::collections::HashMap;

use mpegts_adapter::{MpegTsStreamInfo, PsiEvent, StreamCodec, TS_TIMESCALE};
use mpegts_formats::{Pid, PmtStream, stream_type};

use crate::{
    CodecKind, FrameId, MediaTrack, TrackCapabilities, TrackCapabilityReason, TrackId, TrackKind,
    audio::DemuxedAudio, codecs, ingest::IngestDraft,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Disposition {
    Selected(StreamCodec),
    Skipped(StreamCodec),
    Unsupported,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Declaration {
    stream_type: u8,
    disposition: Disposition,
}

impl Declaration {
    fn new(stream: &PmtStream, selected: &MpegTsStreamInfo) -> Self {
        let pid = Some(stream.elementary_pid);
        let disposition = match StreamCodec::from_pmt_stream(stream) {
            Some(codec) if pid == selected.video_pid || pid == selected.audio_pid => {
                Disposition::Selected(codec)
            }
            Some(codec) => Disposition::Skipped(codec),
            None => Disposition::Unsupported,
        };
        Self {
            stream_type: stream.stream_type,
            disposition,
        }
    }

    fn identity(self) -> (TrackKind, CodecKind) {
        let codec = match self.disposition {
            Disposition::Selected(codec) | Disposition::Skipped(codec) => codec,
            Disposition::Unsupported => {
                return match self.stream_type {
                    stream_type::MPEG1_VIDEO => (
                        TrackKind::Video,
                        CodecKind::Unknown("MPEG-1 Video".to_owned()),
                    ),
                    stream_type::MPEG2_VIDEO => (
                        TrackKind::Video,
                        CodecKind::Unknown("MPEG-2 Video".to_owned()),
                    ),
                    stream_type::MPEG4_VIDEO => (
                        TrackKind::Video,
                        CodecKind::Unknown("MPEG-4 Visual".to_owned()),
                    ),
                    stream_type::AAC_LATM => (TrackKind::Audio, codecs::AAC),
                    stream_type::EAC3_ATSC => (TrackKind::Audio, codecs::EAC3),
                    _ => (
                        TrackKind::Unknown,
                        CodecKind::Unknown(format!("stream_type 0x{:02X}", self.stream_type)),
                    ),
                };
            }
        };
        match codec {
            StreamCodec::H264 => (TrackKind::Video, codecs::AVC),
            StreamCodec::Hevc => (TrackKind::Video, codecs::HEVC),
            StreamCodec::Aac => (TrackKind::Audio, codecs::AAC),
            StreamCodec::Mp3 => (TrackKind::Audio, codecs::MP3),
            StreamCodec::Ac3 => (TrackKind::Audio, codecs::AC3),
            StreamCodec::Opus { .. } => (TrackKind::Audio, codecs::OPUS),
        }
    }

    fn register(self, draft: &mut IngestDraft, pid: Pid) -> TrackId {
        let (kind, codec) = self.identity();
        let id = TrackId(draft.tracks.len() as u32);
        draft.tracks.push(MediaTrack {
            id,
            kind,
            label: format!("{kind:?} ({}, PID 0x{:04x})", codec.short_name(), pid.get()),
            codec,
            timescale: TS_TIMESCALE as u32,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: Some(pid.get().into()),
            init_packet: None,
            container_info: None,
        });
        let reason = match self.disposition {
            Disposition::Selected(_) => TrackCapabilityReason::EmptyTrack,
            Disposition::Skipped(_) => TrackCapabilityReason::SkippedByPlaybackSelection,
            Disposition::Unsupported => TrackCapabilityReason::UnsupportedElementaryStream {
                stream_type: self.stream_type,
            },
        };
        draft.container_configs.mpeg_tracks.insert(
            id,
            TrackCapabilities {
                discovered: true,
                demux_supported: self.disposition != Disposition::Unsupported,
                indexed: false,
                syntax_inspectable: false,
                preview_compatible: false,
                reason: Some(reason),
            },
        );
        id
    }
}

pub(super) struct ActiveTrack {
    declaration: Declaration,
    pub(super) id: TrackId,
    pub(super) video_config: Option<FrameId>,
    pub(super) audio: DemuxedAudio,
}

#[derive(Default)]
pub(super) struct ProgramTracks {
    active: HashMap<Pid, ActiveTrack>,
}

impl ProgramTracks {
    pub(super) fn observe(&mut self, draft: &mut IngestDraft, event: &PsiEvent) {
        match event {
            PsiEvent::Pat {
                invalidated_map: true,
                ..
            } => self.active.clear(),
            PsiEvent::Pmt {
                committed: Some(selection),
                section,
                ..
            } => {
                let mut previous = std::mem::take(&mut self.active);
                for stream in &section.streams {
                    let pid = stream.elementary_pid;
                    // The adapter rejects conflicting declarations. Identical
                    // repeats in one section still identify a single stream.
                    if self.active.contains_key(&pid) {
                        continue;
                    }
                    let declaration = Declaration::new(stream, selection);
                    let track = previous
                        .remove(&pid)
                        .filter(|old| old.declaration == declaration)
                        .unwrap_or_else(|| ActiveTrack {
                            declaration,
                            id: declaration.register(draft, pid),
                            video_config: None,
                            audio: DemuxedAudio::default(),
                        });
                    self.active.insert(pid, track);
                }
            }
            _ => {}
        }
    }

    pub(super) fn selected(&mut self, pid: Pid) -> Option<&mut ActiveTrack> {
        self.active
            .get_mut(&pid)
            .filter(|t| matches!(t.declaration.disposition, Disposition::Selected(_)))
    }

    pub(super) fn only_unsupported(&self) -> bool {
        !self.active.is_empty()
            && self
                .active
                .values()
                .all(|t| t.declaration.disposition == Disposition::Unsupported)
    }
}
