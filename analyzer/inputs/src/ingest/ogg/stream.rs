//! A logical stream owns the codec headers and sample clock. Only the
//! last page of a packet can give that packet a granule position.
use codec_common::audio::AudioConfig;
use codec_opus::head::OPUS_HEAD_MAGIC;
use ogg_formats::Page;
use yams_diagnostics::Diagnostic;

use crate::{
    AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind, FrameTime, MediaFrame, MediaTrack,
    PacketId, TrackCapabilities, TrackCapabilityReason, TrackId, TrackKind,
    audio::recorded::{self, Audible, Recorded},
    codecs::OPUS,
    ingest::IngestDraft,
};

use super::{
    Fault, MAX_RECORDS, OggStream, at,
    clock::Clock,
    packet::{Assembly, Packet},
};

enum Stage {
    Identification,
    Comments { config: FrameId, pre_skip: u16 },
    Audio { config: FrameId, clock: Clock },
    Opaque,
}

pub(super) struct Stream {
    id: TrackId,
    assembly: Assembly,
    stage: Stage,
}

fn identify(prefix: &[u8]) -> (TrackKind, &'static str, Stage) {
    if prefix.starts_with(OPUS_HEAD_MAGIC) {
        (TrackKind::Audio, "Opus", Stage::Identification)
    } else if prefix.starts_with(b"\x01vorbis") {
        (TrackKind::Audio, "Vorbis", Stage::Opaque)
    } else if prefix.starts_with(b"\x7fFLAC") || prefix.starts_with(b"fLaC") {
        (TrackKind::Audio, "FLAC", Stage::Opaque)
    } else if prefix.starts_with(b"\x80theora") {
        (TrackKind::Video, "Theora", Stage::Opaque)
    } else if prefix.starts_with(b"Speex   ") {
        (TrackKind::Audio, "Speex", Stage::Opaque)
    } else {
        (TrackKind::Unknown, "Ogg", Stage::Opaque)
    }
}

impl Stream {
    pub fn begin(draft: &mut IngestDraft, link: u32, beginning: PacketId, page: &Page) -> Self {
        let id = TrackId(draft.tracks.len() as u32);
        let serial = page.serial_number;
        let prefix = page.fragments.first().map_or(&[][..], |f| f.bytes.as_ref());
        let (kind, name, stage) = identify(prefix);
        let opus = matches!(stage, Stage::Identification);
        let codec = if opus {
            OPUS
        } else {
            CodecKind::Unknown(name.into())
        };
        draft.container_configs.ogg.streams.push(OggStream {
            serial,
            link,
            beginning,
            end: None,
            codec: name,
            capabilities: TrackCapabilities {
                discovered: true,
                demux_supported: true,
                indexed: false,
                syntax_inspectable: opus,
                preview_compatible: false,
                reason: (!opus).then(|| TrackCapabilityReason::NoPreviewDecoder {
                    codec: codec.clone(),
                }),
            },
        });
        draft.tracks.push(MediaTrack {
            id,
            kind,
            codec,
            label: format!("#{serial} · {name}"),
            timescale: if opus { 48_000 } else { 0 },
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: Some(serial),
            decoder_config: None,
            init_packet: Some(beginning),
            container_info: None,
        });
        Self {
            id,
            assembly: Assembly::default(),
            stage,
        }
    }

    pub fn page(
        &mut self,
        draft: &mut IngestDraft,
        source: &ByteSource,
        id: PacketId,
        offset: usize,
        page: &Page,
    ) -> AnalyzerResult<()> {
        let serial = page.serial_number;
        let mut packets = at(self.assembly.accept(page, id, offset), offset, serial)?;
        if packets.len() > MAX_RECORDS - draft.frames.len() {
            return at(Err(Fault::Budget { what: "packets" }), offset, serial);
        }
        let idx = self.id.0 as usize;
        let incomplete = self.assembly.incomplete();
        let granule = page.granule_position;
        match &mut self.stage {
            Stage::Identification => {
                // The ID must be the only packet of a complete BOS page.
                if granule != 0 || packets.len() != 1 || incomplete || page.end {
                    return at(Err(Fault::Header), offset, serial);
                }
                let packet = packets.remove(0);
                let bytes = packet.bytes(source)?;
                let config = FrameId(draft.frames.len() as u32);
                let record = recorded::configuration(draft, config, &OPUS, bytes.clone());
                let track = &mut draft.tracks[idx];
                track.decoder_config = Some(bytes);
                track.sample_rate = record.rate;
                track.channels = record.channels;
                let caps = &mut draft.container_configs.ogg.streams[idx].capabilities;
                if let Some(header) = draft.container_configs.audio_configs.get(&config)
                    && let AudioConfig::Opus(opus) = &header.config
                {
                    caps.reason =
                        crate::audio::binding(&OPUS).and_then(|b| b.preview_limit(&header.config));
                    self.stage = Stage::Comments {
                        config,
                        pre_skip: opus.pre_skip,
                    };
                } else {
                    caps.reason = Some(TrackCapabilityReason::InvalidDecoderConfig {
                        code: "invalid_opus_head".into(),
                    });
                    self.stage = Stage::Opaque;
                }
                append(
                    draft,
                    self.id,
                    packet,
                    FrameKind::Config,
                    Some(record),
                    None,
                );
            }
            Stage::Comments { config, pre_skip } => {
                if packets.is_empty() && !page.end && granule == u64::MAX {
                    return Ok(());
                }
                // Tags can cross pages. Audio always starts on a fresh page.
                if packets.len() != 1 || incomplete || granule != 0 {
                    return at(Err(Fault::Header), offset, serial);
                }
                let packet = packets.remove(0);
                let bytes = packet.bytes(source)?;
                if !bytes.starts_with(codec_opus::tags::OPUS_TAGS_MAGIC) {
                    return at(Err(Fault::Header), offset, serial);
                }
                let tags = recorded::opus_tags(bytes);
                append(draft, self.id, packet, FrameKind::Script, Some(tags), None);
                self.stage = Stage::Audio {
                    config: *config,
                    clock: Clock::new(*pre_skip),
                };
            }
            Stage::Audio { config, clock } => {
                if packets.is_empty() {
                    if granule != u64::MAX {
                        return at(
                            Err(Fault::Granule {
                                granule,
                                samples: 0,
                            }),
                            offset,
                            serial,
                        );
                    }
                } else {
                    let config = &draft.container_configs.audio_configs[config].config;
                    // At most one page of completed packets is staged. Count
                    // decoded samples before anchoring the first page clock.
                    let mut pending = Vec::with_capacity(packets.len());
                    let mut total = 0;
                    for packet in packets {
                        let mut audio =
                            recorded::sample(&OPUS, Some(config), packet.bytes(source)?);
                        if let Some(error) = audio.error.take() {
                            return at(Err(error), packet.extent().start, serial);
                        }
                        let span = at(
                            audio.clock.and_then(Audible::full).ok_or(Fault::Header),
                            offset,
                            serial,
                        )?;
                        total += u64::from(span.count());
                        pending.push((packet, audio, span));
                    }
                    let mut timeline = at(clock.page(granule, page.end, total), offset, serial)?;
                    for (packet, record, mut span) in pending {
                        let time = at(timeline.take(&mut span), offset, serial)?;
                        append(
                            draft,
                            self.id,
                            packet,
                            FrameKind::Audio,
                            Some(record),
                            Some((time, span)),
                        );
                    }
                }
            }
            Stage::Opaque => {
                for packet in packets {
                    append(draft, self.id, packet, FrameKind::Unit, None, None);
                }
            }
        }
        if page.end {
            draft.container_configs.ogg.streams[idx].end = Some(id);
        }
        Ok(())
    }

    pub fn check_tail(&self) -> Result<(), Fault> {
        if self.assembly.incomplete() {
            return Err(Fault::Continuation);
        }
        if matches!(self.stage, Stage::Identification | Stage::Comments { .. }) {
            return Err(Fault::Header);
        }
        Ok(())
    }
}

fn append(
    draft: &mut IngestDraft,
    track_id: TrackId,
    packet: Packet,
    kind: FrameKind,
    record: Option<Recorded>,
    timing: Option<(FrameTime, Audible)>,
) {
    let index = draft.frames.len();
    let id = FrameId(index as u32);
    let range = packet.extent();
    let sub_units = record
        .as_ref()
        .map_or_else(Vec::new, |r| r.index(draft, id, range.clone()));
    let records = &mut draft.container_configs.ogg;
    let track = &draft.tracks[track_id.0 as usize];
    let stream = &mut records.streams[track_id.0 as usize];
    if matches!(kind, FrameKind::Audio | FrameKind::Unit) {
        stream.capabilities.indexed = true;
        stream.capabilities.preview_compatible = stream.capabilities.reason.is_none();
    }
    if packet.pages.len() > 1 {
        records.ranges.insert(id, packet.ranges);
    }
    for &page in &packet.pages {
        let page = &mut draft.packets[page.0 as usize];
        if page.frame_id.is_none() {
            page.frame_id = Some(id);
        } else {
            page.extra_frame_ids.push(id);
        }
    }
    let (pts_ms, duration_ms) = if let Some((time, span)) = timing {
        draft.frame_times.insert(id, time);
        records.audible.insert(id, span);
        (
            time.micros() / 1000,
            Some(i64::from(span.count()) * 1000 / i64::from(span.rate())),
        )
    } else {
        (0, None)
    };
    let mut summary = format!("{} {} · {}B", stream.codec, kind.short_badge(), packet.size);
    let issue = record.and_then(|r| r.error);
    if let Some(error) = issue.as_ref() {
        summary.push_str(" · ");
        summary.push_str(error.diagnostic_or("ogg.packet").code());
    }
    draft.frames.push(MediaFrame {
        id,
        track_id,
        index,
        kind,
        codec: track.codec.clone(),
        dts_ms: pts_ms,
        pts_ms,
        cts_ms: 0,
        duration_ms,
        summary,
        byte_range: range.clone(),
        payload_range: range,
        gop_index: 0,
        sub_units,
        packet_ids: packet.pages,
        is_corrupted: issue.is_some(),
        is_error_propagated: false,
    });
}
