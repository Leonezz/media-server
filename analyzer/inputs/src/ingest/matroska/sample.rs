//! One codec parser per Matroska track. Configuration changes are
//! actual source records. Each lace points to its own access unit and
//! back to the single physical packet that carried it.
use std::collections::HashMap;

use matroska_formats::{Frames, Lacing};
use mp4_formats::{boxes::ProResSampleEntryKind, fourcc::FourCC};

use crate::{
    CodecKind, FrameKind, MediaFrame, MediaTrack, SubUnitId, TrackCapabilities,
    TrackCapabilityReason, TrackKind, audio::recorded, codecs::*, video,
};

use super::{
    time::{BlockClock, NS},
    *,
};

const MAX_FRAMES: usize = 4_000_000;

pub(super) struct Input {
    pub packet: PacketId,
    pub start: usize,
    pub cluster: u64,
    pub scale: u64,
    pub data: Frames,
}

pub(super) struct State {
    id: TrackId,
    codec: CodecKind,
    configuration: Option<FrameId>,
    length: Option<analyzer_core::StateVersion<u8>>,
    prores: Option<ProResSampleEntryKind>,
    invalid: bool,
    limit: Option<TrackCapabilityReason>,
    gop: u32,
    video: video::Track,
    priming: super::time::Priming,
}

// A transformed track is inspectable, but the stored bytes cannot be
// passed verbatim to this codec. Keep the original CodecID on Track.
fn codec(track: &Track, prores: Option<ProResSampleEntryKind>) -> CodecKind {
    // This short label is copied into each indexed frame and its summary.
    // The document retains the complete CodecID, including long private IDs.
    let opaque = || {
        let label = if track.codec_id.len() <= 64 {
            track.codec_id.as_str()
        } else {
            "Unknown"
        };
        CodecKind::Unknown(label.into())
    };
    if track.content_encodings.is_some() {
        return opaque();
    }
    match (track.track_type, track.codec_id.as_str()) {
        (1, matroska_formats::MPEG2_VIDEO_CODEC_ID) => MPEG2_VIDEO,
        (
            1,
            matroska_formats::MPEG4_VISUAL_AP_CODEC_ID
            | matroska_formats::MPEG4_VISUAL_ASP_CODEC_ID
            | matroska_formats::MPEG4_VISUAL_SP_CODEC_ID,
        ) => MPEG4_VISUAL,
        (1, "V_MPEG4/ISO/AVC") => AVC,
        (1, "V_MPEGH/ISO/HEVC") => HEVC,
        (1, matroska_formats::VVC_CODEC_ID) => VVC,
        (1, "V_AV1") => AV1,
        (1, matroska_formats::MJPEG_CODEC_ID) => MJPEG,
        (1, "V_PRORES") if prores.is_some() => PRORES,
        (1, "V_VP8") => VP8,
        (1, "V_VP9") => VP9,
        (2, "A_AAC") => AAC,
        (2, "A_OPUS") => OPUS,
        (2, "A_MPEG/L3") => MP3,
        (2, "A_AC3") => AC3,
        (2, "A_EAC3") => EAC3,
        _ => opaque(),
    }
}

fn prores_tag(raw: &[u8]) -> Option<ProResSampleEntryKind> {
    ProResSampleEntryKind::from_fourcc(FourCC::new(raw.try_into().ok()?))
}

/// V_PRORES may omit the complete sample envelope. Leave the bytes and
/// their offsets intact for both inspection and reconstruction.
pub(crate) fn video_framing(codec: &CodecKind, raw: &[u8], width: Option<u8>) -> video::Framing {
    if codec.id() == Some(PRORES_ID) && raw.get(4..8) != Some(b"icpf") {
        video::Framing::Unit
    } else {
        video::Framing::Sample(width)
    }
}

fn has_config(codec: &CodecKind) -> bool {
    // WebM VP9 codec feature records are not ISO vpcC records.
    matches!(
        codec.id(),
        Some(AVC_ID | HEVC_ID | AV1_ID | AAC_ID | OPUS_ID | MPEG2_VIDEO_ID | MPEG4_VISUAL_ID)
    )
}

// A registered track identity alone does not authorize sample parsing.
// Keep VVC opaque until its configuration establishes NAL framing.
fn has_sample_syntax(codec: &CodecKind) -> bool {
    !matches!(codec.id(), None | Some(VVC_ID))
}

fn separate_alpha(track: &Track) -> bool {
    track.video.is_some_and(|v| v.alpha_mode != 0)
        && matches!(track.codec_id.as_str(), "V_VP8" | "V_VP9")
}

/// The VPx base picture alone cannot represent an alpha stream carried
/// in BlockAdditional. Syntax and packet access remain independent.
pub fn requires_separate_alpha(session: &AnalysisSession, id: TrackId) -> bool {
    session.matroska_track(id).is_some_and(separate_alpha)
}

fn describe(id: TrackId, codec: CodecKind, t: &Track) -> MediaTrack {
    let kind = match t.track_type {
        1 => TrackKind::Video,
        2 => TrackKind::Audio,
        _ => TrackKind::Unknown,
    };
    MediaTrack {
        id,
        kind,
        codec,
        label: format!("#{} · {}", t.number, t.codec_id),
        timescale: NS,
        width: t.video.and_then(|v| u32::try_from(v.width).ok()),
        height: t.video.and_then(|v| u32::try_from(v.height).ok()),
        sample_rate: t.audio.and_then(|a| {
            let hz = a.output_sampling_frequency;
            (hz.fract() == 0. && hz <= f64::from(u32::MAX)).then_some(hz as u32)
        }),
        channels: t.audio.and_then(|a| u16::try_from(a.channels).ok()),
        source_track_id: u32::try_from(t.number).ok(),
        decoder_config: None,
        init_packet: None,
        container_info: None,
    }
}

pub(super) fn prepare(
    draft: &mut IngestDraft,
    bytes: &Bytes,
    records: &mut Records,
) -> AnalyzerResult<HashMap<u64, State>> {
    let mut states = HashMap::new();
    for index in 0..records.tracks.len() {
        let decl = &records.tracks[index];
        let track = &decl.track;
        let id = TrackId(index as u32);
        let number = track.number;
        let private = track
            .codec_private
            .as_ref()
            .and_then(|r| bytes.get(absolute(decl.start, r.clone())));
        let prores = private
            .filter(|_| track.codec_id == "V_PRORES")
            .and_then(prores_tag);
        let codec = codec(track, prores);
        draft.tracks.push(describe(id, codec.clone(), track));
        let known = has_sample_syntax(&codec);
        let reason = if track.content_encodings.is_some() {
            Some(TrackCapabilityReason::PreviewLimit(
                analyzer_core::model::PreviewLimit::new(
                    crate::Key::literal("matroska_content_encoding"),
                    "Matroska content encoding",
                ),
            ))
        } else if codec == VVC {
            Some(TrackCapabilityReason::PreviewLimit(
                analyzer_core::model::PreviewLimit::new(
                    crate::Key::literal("vvc_sample_framing"),
                    "VVC sample framing requires a parsed VVCDecoderConfigurationRecord",
                ),
            ))
        } else if !known {
            Some(TrackCapabilityReason::NoPreviewDecoder {
                codec: codec.clone(),
            })
        } else if separate_alpha(track) {
            Some(TrackCapabilityReason::PreviewLimit(
                analyzer_core::model::PreviewLimit::new(
                    crate::Key::literal("separate_alpha"),
                    "Preview requires a separate alpha bitstream",
                ),
            ))
        } else if let Some(binding) = draft.container_configs.video.get(&codec) {
            binding.preview_limit(None)
        } else {
            None
        };
        records.capabilities.push(TrackCapabilities {
            discovered: true,
            demux_supported: track.content_encodings.is_none(),
            indexed: false,
            syntax_inspectable: known,
            preview_compatible: false,
            reason,
        });
        let required = matches!(codec.id(), Some(AVC_ID | HEVC_ID | OPUS_ID | AAC_ID));
        let mut state = State {
            id,
            codec,
            configuration: None,
            length: None,
            prores,
            invalid: required,
            limit: None,
            gop: 0,
            video: video::Track::default(),
            priming: Default::default(),
        };
        if has_config(&state.codec)
            && let Some(private) = track.codec_private.clone()
        {
            let range = absolute(decl.start, private);
            let offset = range.start;
            at(
                state.configure(draft, records, bytes, decl.packet, range),
                offset,
            )?;
        }
        states.insert(number, state);
    }
    Ok(states)
}

struct Unit {
    kind: FrameKind,
    children: Vec<SubUnitId>,
    damaged: bool,
    duration_ns: Option<u64>,
    audible: Option<recorded::Audible>,
    limit: Option<TrackCapabilityReason>,
    diagnosis: Option<String>,
}

fn frame_id(draft: &IngestDraft) -> Result<FrameId> {
    if draft.frames.len() >= MAX_FRAMES || draft.sub_units.len() >= u32::MAX as usize {
        return Err(Fault::Budget { what: "frames" });
    }
    Ok(FrameId(draft.frames.len() as u32))
}

impl State {
    fn configure(
        &mut self,
        draft: &mut IngestDraft,
        records: &mut Records,
        bytes: &Bytes,
        packet: PacketId,
        range: Range<usize>,
    ) -> Result<()> {
        let id = frame_id(draft)?;
        let raw = bytes.slice(range.clone());
        let unit = self.index(draft, id, raw.clone(), range.clone(), FrameKind::Config);
        if self.configuration.is_none() {
            draft.tracks[self.id.0 as usize].decoder_config = Some(raw);
        }
        self.configuration = Some(id);
        // A subsequent in-band sequence or layer can recover on its own.
        // The header reader already discarded the damaged context.
        self.invalid = unit.damaged && !video::mpeg_headers(&self.codec);
        // Only descriptions actually used by a block constrain the track.
        self.limit = unit.limit.clone();
        let frame = self.frame(id, packet, range, unit, None);
        append(draft, records, frame, None);
        Ok(())
    }

    pub(super) fn block(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &Bytes,
        records: &mut Records,
        input: Input,
    ) -> Result<()> {
        let Input {
            packet,
            start,
            cluster,
            scale,
            data,
        } = input;
        let track = &records.tracks[self.id.0 as usize].track;
        if !track.lacing && data.block.lacing != Lacing::None {
            return Err(Fault::Lacing(track.number));
        }
        let delay_ns = track.codec_delay_ns;
        let mut clock = BlockClock::new(cluster, scale, track, &data)?;
        if let Some(r) = data.codec_state.clone() {
            let range = absolute(start, r);
            if has_config(&self.codec) {
                self.configure(draft, records, bytes, packet, range)?;
            } else if self.codec.id() == Some(PRORES_ID) {
                self.prores = bytes.get(range).and_then(prores_tag);
                self.invalid = self.prores.is_none();
            }
        }
        let count = data.block.frames.len();
        let keyframe = data.is_keyframe();
        let track = &draft.tracks[self.id.0 as usize];
        let kind = match track.kind {
            TrackKind::Video if video::mpeg_headers(&self.codec) => FrameKind::Unit,
            TrackKind::Video if has_sample_syntax(&self.codec) => {
                if keyframe {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                }
            }
            TrackKind::Audio if self.codec.id().is_some() => FrameKind::Audio,
            _ => FrameKind::Unit,
        };
        for (index, extent) in data.block.frames.into_iter().enumerate() {
            let range = absolute(start + data.block_offset, extent);
            let id = frame_id(draft)?;
            let mut unit = self.index(draft, id, bytes.slice(range.clone()), range.clone(), kind);
            self.note_sample(&mut records.capabilities[self.id.0 as usize], unit.kind);
            unit.damaged |= self.invalid;
            if unit.kind == FrameKind::VideoKey {
                if unit.damaged {
                    unit.kind = FrameKind::VideoDelta;
                } else {
                    self.gop += 1;
                }
            }
            let stamp = clock.next(index, unit.audible)?;
            unit.duration_ns = stamp.duration_ns;
            if let Some(span) = unit.audible.as_mut() {
                let skip = self
                    .configuration
                    .and_then(|id| draft.container_configs.audio_configs.get(&id))
                    .and_then(|cfg| {
                        if let codec_common::audio::AudioConfig::Opus(opus) = &cfg.config {
                            Some(opus.pre_skip)
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                self.priming.apply(span, delay_ns, skip, stamp.time);
            }
            let sample = MatroskaSample {
                audible: unit.audible,
                cluster_timestamp: cluster,
                relative_timestamp: data.block.timestamp,
                lace_index: index as u8,
                lace_count: count as u16,
                keyframe,
                invisible: data.block.invisible,
                suppress_output: matches!(unit.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                    && (data.block.invisible || stamp.time.is_some_and(|t| t.elapsed_ticks < 0)),
                discardable: data.block.discardable,
                duration_ns: stamp.duration_ns,
                discard_padding_ns: data.discard_padding_ns,
                length_size: self.length.map(|state| state.value),
                prores: self.prores,
            };
            if let Some(time) = stamp.time {
                draft.frame_times.insert(id, time);
            }
            let frame = self.frame(id, packet, range, unit, stamp.time);
            append(draft, records, frame, Some(sample));
        }
        super::time::discard(records, count, data.discard_padding_ns);
        Ok(())
    }

    fn note_sample(&self, caps: &mut TrackCapabilities, kind: FrameKind) {
        if self.codec == HEVC && kind == FrameKind::Unit {
            crate::ingest::note_hevc_auxiliary(caps);
            return;
        }
        if video::mpeg_headers(&self.codec) && kind == FrameKind::Unit {
            if self.codec == MPEG2_VIDEO && caps.reason.is_none() {
                h262_header_only(caps);
            }
            return;
        }
        if self.codec == MPEG2_VIDEO && pending_h262_picture(caps.reason.as_ref()) {
            caps.reason = None;
        }
        let first = !caps.indexed;
        caps.indexed = true;
        // A hard restriction survives subsequent configuration changes.
        if !caps.demux_supported || !hevc_provisional(caps.reason.as_ref()) {
            return;
        }
        if self.invalid {
            let code = if self.configuration.is_some() {
                "invalid_codec_config"
            } else {
                "missing_codec_config"
            };
            caps.reason = Some(TrackCapabilityReason::InvalidDecoderConfig { code: code.into() });
        } else if first
            || caps.reason.is_none()
            || matches!(
                self.limit,
                Some(TrackCapabilityReason::InvalidDecoderConfig { .. })
            )
        {
            caps.reason.clone_from(&self.limit);
        }
        caps.preview_compatible = caps.reason.is_none();
    }

    fn index(
        &mut self,
        draft: &mut IngestDraft,
        id: FrameId,
        raw: Bytes,
        range: Range<usize>,
        kind: FrameKind,
    ) -> Unit {
        let mut unit = Unit {
            kind,
            children: Vec::new(),
            damaged: raw.is_empty(),
            duration_ns: None,
            audible: None,
            limit: None,
            diagnosis: None,
        };
        if !has_sample_syntax(&self.codec) {
            return unit;
        }
        if let Some(binding) = draft.container_configs.video.get(&self.codec) {
            let framing = video_framing(&self.codec, &raw, self.length.map(|state| state.value));
            let outcome = self.video.index(
                Some(binding),
                video::Packet {
                    bytes: raw,
                    start: range.start,
                    id,
                    kind,
                    framing,
                    truncated: false,
                    units: &mut draft.sub_units,
                    children: &mut unit.children,
                },
            );
            draft.container_configs.sample_parameters.record(
                self.id,
                &self.codec,
                id,
                outcome.input,
            );
            unit.diagnosis = outcome.diagnosis.map(|d| d.to_string());
            match outcome.prefix {
                Some(video::PrefixRead::Declaration { field, width }) => {
                    // CodecState replaces CodecPrivate. An invalid replacement
                    // leaves no active width for the following laces.
                    draft
                        .container_configs
                        .framing
                        .get_or_insert_default()
                        .widths
                        .replace(id, field, &mut self.length, width);
                }
                Some(video::PrefixRead::Sample { field, failures }) => {
                    if let Some(active) = self.length {
                        draft
                            .container_configs
                            .framing
                            .get_or_insert_default()
                            .record_sample(id, field, active, failures);
                    }
                }
                None if kind == FrameKind::Config => self.length = None,
                None => {}
            }
            unit.kind = outcome.kind;
            unit.limit = outcome.preview_limit;
            unit.damaged |= outcome.damaged;
        } else if crate::audio::binding(&self.codec).is_some() {
            let audio = if kind == FrameKind::Config {
                recorded::configuration(draft, id, &self.codec, raw)
            } else {
                let config = self
                    .configuration
                    .and_then(|id| draft.container_configs.audio_configs.get(&id));
                recorded::sample(&self.codec, config.map(|v| &v.config), raw)
            };
            unit.children = audio.index(draft, id, range);
            if kind == FrameKind::Config
                && let Some(config) = draft.container_configs.audio_configs.get(&id)
            {
                unit.limit = crate::audio::binding(&self.codec)
                    .and_then(|b| b.preview_limit(&config.config));
            }
            if let Some(error) = &audio.error {
                unit.damaged = true;
                unit.diagnosis = Some(error.report().to_string());
            }
            unit.audible = audio.clock.and_then(recorded::Audible::full);
            let track = &mut draft.tracks[self.id.0 as usize];
            track.sample_rate = audio.rate.or(track.sample_rate);
            track.channels = audio.channels.or(track.channels);
        }
        unit
    }

    fn frame(
        &self,
        id: FrameId,
        packet: PacketId,
        range: Range<usize>,
        unit: Unit,
        time: Option<crate::FrameTime>,
    ) -> MediaFrame {
        let pts_ms = time.map_or(0, |t| t.micros() / 1000);
        let mut summary = format!(
            "{} {} · {}B",
            self.codec.short_name(),
            unit.kind.short_badge(),
            range.len()
        );
        if let Some(detail) = unit.diagnosis {
            summary.push_str(" · ");
            summary.push_str(&detail);
        }
        MediaFrame {
            id,
            track_id: self.id,
            index: id.0 as usize,
            kind: unit.kind,
            codec: self.codec.clone(),
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: unit.duration_ns.map(|d| (d / 1_000_000) as i64),
            summary,
            byte_range: range.clone(),
            payload_range: range,
            gop_index: self.gop,
            sub_units: unit.children,
            packet_ids: vec![packet],
            is_corrupted: unit.damaged,
            is_error_propagated: false,
        }
    }
}

fn append(
    draft: &mut IngestDraft,
    records: &mut Records,
    frame: MediaFrame,
    sample: Option<MatroskaSample>,
) {
    let packet = &mut draft.packets[frame.packet_ids[0].0 as usize];
    if packet.frame_id.is_none() {
        packet.frame_id = Some(frame.id);
    } else {
        packet.extra_frame_ids.push(frame.id);
    }
    records.samples.push(sample);
    draft.frames.push(frame);
}
