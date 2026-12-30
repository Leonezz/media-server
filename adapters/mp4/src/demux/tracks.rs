//! One selection and description state for indexed files and both streaming readers.
mod inventory;
pub use inventory::{
    Av2SampleProjection, DescriptionParameters, InbandConfigOutcome, InterpretedSample,
    ParameterChange, ParameterSnapshot, SampleInterpreter, SampleParameters,
};

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU64,
    sync::Arc,
};

use bytes::Bytes;
use codec_av2::assembly::Av2TemporalUnit;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    errors::CodecCommonError,
    video::{
        InbandParameterSets, ParameterEvent, VideoCodecCommon, VideoConfig, VideoFrameInfo,
        VideoFrameUnit,
    },
};
use media_core::{
    MediaFrame,
    sample::{SamplePayload, SampleSource, SourceSpan},
};
use mp4_formats::{
    boxes::{
        HandlerType, MovieBox, MovieFragmentBox, SampleEntry, TrackBox, TrackExtendsBox,
        cenc::SampleEncryptionEntry, subtitle::WebVttSample,
    },
    fourcc::FourCC,
};
use wire_codec::{NaluPackaging, WireDecode};
use yams_diagnostics::{Diagnostic, DiagnosticReport, ResultExt, frame};

use super::{
    Ac3BitrateCorrection, DemuxDiagnostics, FileProfile, MAX_IN_MEMORY_BOX_BYTES, Mp4DemuxConfig,
    Mp4FileInfo, SkippedTrack, SkippedTracks,
};
use crate::{
    cenc::{CencKey, CencKeyRing, CencTrackInfo, decrypt_sample},
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{
        FragmentSample, FragmentTrackKind, TrackFragmentDefaults, essential_groups,
        resolve_selected_samples,
    },
    inventory::unsupported_essential_group,
    timeline::{
        IndexedSample, PresentationEdit, compute_edit_shift_ns, expand_track_samples,
        normalize_timelines_with_floor, ticks_to_ns,
    },
    track::{
        DecodedTrackConfig, MpegAudioDeclaration, build_stream_metadata, decode_sample_entry,
        decode_subtitle_entry, supports_cmaf_audio_codec,
    },
};

/// Only inventory may keep a valid bitstream with a visual mismatch.
/// Both observations are staged locally and discarded on any sample failure.
#[derive(Default)]
struct SampleEvidence {
    visual_error: Option<Box<Mp4AdapterError>>,
    parameters: Option<SampleParameters>,
}

#[derive(Default)]
struct SampleContext<'a> {
    from_fragment: bool,
    senc_entry: Option<&'a SampleEncryptionEntry>,
    inspection: Option<&'a mut SampleEvidence>,
}

// A decoder can be replaced after loss or a change of description.
// The transport binding belongs to the whole initialized track.
#[derive(Clone, Copy, Default)]
struct Av2TrackBinding {
    constraint: crate::av2::SequenceConstraint,
    xlayer_id: Option<u8>,
}

// Description tables are shared with a pending fragment. Confirming the first
// self-describing audio sample uses copy-on-write so rejection can roll back.
#[derive(Clone)]
struct SelectedTrack {
    last_ac3_correction: Option<Ac3BitrateCorrection>,
    descriptions: Arc<[Option<DecodedTrackConfig>]>,
    cenc: Arc<[Option<CencTrackInfo>]>,
    cenc_keys: Arc<[Option<CencKey>]>,
    fallback_constant_iv: Option<[u8; 16]>,
    stbl_senc: Option<Arc<[SampleEncryptionEntry]>>,
    stbl_senc_cursor: usize,
    active_slot: usize,
    // The next validated sample must re-establish a description after loss.
    needs_configuration: bool,
    generation: u64,
    records: Arc<[Option<SourceSpan>]>,
    record_base: u64,
    effective_video: Option<Arc<VideoConfig>>,
    parameters: Option<InbandParameterSets>,
    av2: Option<Box<crate::av2::TransportDecoder>>,
    av2_binding: Av2TrackBinding,
    edit: Result<Option<PresentationEdit>, crate::timeline::MediaEditError>,
    frag: TrackFragmentDefaults,
}

fn track_defaults(
    moov: &MovieBox,
    trak: &TrackBox,
    read_sample_tables: bool,
) -> (TrackFragmentDefaults, u32) {
    let track_id = trak.tkhd.track_id;
    let stbl = &trak.mdia.minf.stbl;
    let trex = moov.mvex.as_ref().and_then(|m| m.trex_for_track(track_id));
    let frag = TrackFragmentDefaults {
        track_id,
        timescale: trak.mdia.mdhd.timescale,
        edit_shift_ns: compute_edit_shift_ns(trak, moov.mvhd.timescale),
        next_dts_ticks: sum_stts_ticks(trak),
        stsd_entry_count: u32::try_from(stbl.stsd.entries.len()).unwrap_or(u32::MAX),
        unsupported_essential_group: unsupported_essential_group(&stbl.sgpd),
    };
    // Hybrid files begin on the first chunk. Streaming input starts from trex.
    let index = stbl
        .stsc
        .entries
        .first()
        .filter(|_| read_sample_tables && stbl.stsz.sample_count() != 0)
        .map(|entry| entry.sample_description_index.get())
        .or_else(|| trex.map(|t| t.default_sample_description_index))
        .unwrap_or(1);
    (frag, index)
}

fn record_spans(trak: &TrackBox, payload: &[u8], header_size: u64) -> Arc<[Option<SourceSpan>]> {
    trak.mdia
        .minf
        .stbl
        .stsd
        .entries
        .iter()
        .map(|entry| {
            let range = wire_codec::subslice_byte_range(payload, entry.decoder_record()?)?;
            Some(SourceSpan {
                offset: header_size.checked_add(range.start as u64)?,
                size: u32::try_from(range.len()).ok()?,
            })
        })
        .collect()
}

impl SelectedTrack {
    fn edit_end_ns(&self) -> Option<i128> {
        match self.edit {
            Ok(Some(edit)) => edit.end_ns,
            Ok(None) | Err(_) => None,
        }
    }

    fn new(
        moov: &MovieBox,
        trak: &TrackBox,
        descriptions: Vec<(DecodedTrackConfig, Option<CencTrackInfo>, Option<CencKey>)>,
        av2_constraint: crate::av2::SequenceConstraint,
        fallback_constant_iv: Option<[u8; 16]>,
        read_sample_tables: bool,
    ) -> Mp4AdapterResult<Self> {
        let (frag, index) = track_defaults(moov, trak, read_sample_tables);
        let initial_slot = frag.description_slot(index)?;
        let mut descs = Vec::with_capacity(descriptions.len());
        let mut cenc = Vec::with_capacity(descriptions.len());
        let mut keys = Vec::with_capacity(descriptions.len());
        for (d, c, k) in descriptions {
            descs.push(Some(d));
            cenc.push(c);
            keys.push(k);
        }
        let stbl_senc = if read_sample_tables
            && let Some(senc_box) = &trak.mdia.minf.stbl.senc
            && let Some(info) = cenc
                .get(initial_slot)
                .and_then(Option::as_ref)
                .or_else(|| cenc.iter().find_map(Option::as_ref))
        {
            Some(Arc::from(senc_box.parse_entries(info.per_sample_iv_size)?))
        } else {
            None
        };
        let mut state = Self::from_entries(
            moov,
            trak,
            frag,
            initial_slot,
            descs,
            cenc,
            keys,
            fallback_constant_iv,
            stbl_senc,
        );
        // A delivery path cannot express a series of cuts as one PCM trim.
        // The inventory path keeps the same error with the physical samples.
        if trak.mdia.hdlr.handler_type == HandlerType::Audio
            && let Err(error) = state.edit
        {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {} audio edit. {error}",
                trak.tkhd.track_id
            )));
        }
        state.av2_binding.constraint = av2_constraint;
        Ok(state)
    }

    fn new_subtitle(
        moov: &MovieBox,
        trak: &TrackBox,
        descriptions: Vec<Option<DecodedTrackConfig>>,
        read_sample_tables: bool,
    ) -> Mp4AdapterResult<Self> {
        let (frag, index) = track_defaults(moov, trak, read_sample_tables);
        let default_slot = frag.description_slot(index)?;
        let initial_slot = if descriptions.get(default_slot).is_some_and(Option::is_some) {
            default_slot
        } else {
            descriptions
                .iter()
                .position(Option::is_some)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable(format!(
                        "subtitle track {} has no supported stsd entries",
                        frag.track_id
                    ))
                })?
        };
        let count = descriptions.len();
        Ok(Self::from_entries(
            moov,
            trak,
            frag,
            initial_slot,
            descriptions,
            vec![None; count],
            vec![None; count],
            None,
            None,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_entries(
        moov: &MovieBox,
        trak: &TrackBox,
        frag: TrackFragmentDefaults,
        initial_slot: usize,
        descriptions: Vec<Option<DecodedTrackConfig>>,
        cenc: Vec<Option<CencTrackInfo>>,
        cenc_keys: Vec<Option<CencKey>>,
        fallback_constant_iv: Option<[u8; 16]>,
        stbl_senc: Option<Arc<[SampleEncryptionEntry]>>,
    ) -> Self {
        let edit = PresentationEdit::from_track(trak, moov.mvhd.timescale, frag.next_dts_ticks);
        // AV2 selects parameter sets at the frame header. MPEG audio and
        // AC-3 also need a sample before they can publish a configuration.
        let needs_configuration = matches!(
            descriptions.get(initial_slot).and_then(Option::as_ref),
            Some(
                DecodedTrackConfig::Av2 { .. }
                    | DecodedTrackConfig::MpegAudio { .. }
                    | DecodedTrackConfig::Audio {
                        codec: AudioCodecCommon::AC3 | AudioCodecCommon::EAC3,
                        ..
                    }
            )
        );
        Self {
            last_ac3_correction: None,
            descriptions: descriptions.into(),
            cenc: cenc.into(),
            cenc_keys: cenc_keys.into(),
            fallback_constant_iv,
            stbl_senc,
            stbl_senc_cursor: 0,
            active_slot: initial_slot,
            needs_configuration,
            generation: 0,
            records: Arc::default(),
            record_base: 0,
            effective_video: None,
            parameters: None,
            av2: None,
            av2_binding: Default::default(),
            edit,
            frag,
        }
    }

    fn description(&self) -> &DecodedTrackConfig {
        self.entry(self.active_slot)
    }

    fn entry(&self, slot: usize) -> &DecodedTrackConfig {
        self.descriptions[slot]
            .as_ref()
            .expect("admitted description")
    }

    fn source(&self, payload: SamplePayload) -> SampleSource {
        SampleSource {
            track_id: self.frag.track_id,
            description_index: (self.active_slot + 1) as u32,
            generation: self.generation,
            payload,
        }
    }

    fn config_source(&self) -> Option<SampleSource> {
        let in_band = match self.effective_video.as_deref() {
            Some(VideoConfig::Av2(config)) => {
                !config.sequence_is_external() || config.multi_frame().is_some()
            }
            other => other.is_some(),
        };
        let payload = if in_band
            || matches!(
                self.description(),
                DecodedTrackConfig::Audio {
                    codec: AudioCodecCommon::MP3,
                    ..
                }
            ) {
            SamplePayload::InBand
        } else {
            SamplePayload::Description(self.records.get(self.active_slot).copied().flatten()?)
        };
        Some(self.source(payload))
    }

    fn config_frame(&self, timestamp_nano: u64) -> MediaFrame {
        match self.description() {
            DecodedTrackConfig::Video { config, .. } => MediaFrame::VideoConfig {
                timestamp_nano,
                config: Box::new(self.effective_video.as_deref().unwrap_or(config).clone()),
                layer_id: None,
            },
            DecodedTrackConfig::Av2 { .. } => MediaFrame::VideoConfig {
                timestamp_nano,
                config: Box::new(
                    self.effective_video
                        .as_deref()
                        .expect("AV2 configuration activated by a sample")
                        .clone(),
                ),
                layer_id: None,
            },
            DecodedTrackConfig::Audio { config, format, .. } => MediaFrame::AudioConfig {
                timestamp_nano,
                audio_format: *format,
                config: Box::new(config.clone()),
            },
            DecodedTrackConfig::MpegAudio { .. } => unreachable!("unconfirmed MPEG audio"),
            DecodedTrackConfig::Subtitle { .. } => unreachable!("subtitle has no codec config"),
        }
    }

    /// Confirm each self-describing packet before publishing its description.
    /// Only the first packet of a new entry may resolve an unknown layer or
    /// correct a stale AC-3 bitrate. The original dac3 source remains intact.
    fn confirm_audio(
        &mut self,
        slot: usize,
        sample: IndexedSample,
        raw: &Bytes,
    ) -> Mp4AdapterResult<()> {
        let (codec, bitrate_bps) = match self.entry(slot) {
            DecodedTrackConfig::Audio {
                config: AudioConfig::Eac3(cfg),
                ..
            } => {
                if sample.clock.duration != codec_ac3::Eac3Packet::ISO_SAMPLE_TICKS {
                    return Err(Mp4AdapterError::InvalidSampleTable(format!(
                        "track {} E-AC-3 sample at {} has {} ticks, expected {}",
                        self.frag.track_id,
                        sample.file_offset,
                        sample.clock.duration,
                        codec_ac3::Eac3Packet::ISO_SAMPLE_TICKS,
                    )));
                }
                return crate::track::validate_eac3_sample(cfg, raw).map(drop).ctx(
                    Mp4AdapterError::DecodeAudioSample,
                    |error| {
                        frame!(
                            "mp4.decode_audio_sample",
                            track_id = self.frag.track_id,
                            description_index = sample.sample_description_index,
                            codec = AudioCodecCommon::EAC3.get_codec_name(),
                            file_offset = sample.file_offset,
                            bytes = sample.size
                        )
                        .with_reason(error.diagnostic())
                    },
                );
            }
            DecodedTrackConfig::MpegAudio { bitrate_bps, .. } => {
                (AudioCodecCommon::MP3, *bitrate_bps)
            }
            DecodedTrackConfig::Audio {
                codec: codec @ (AudioCodecCommon::MP3 | AudioCodecCommon::AC3),
                bitrate_bps,
                ..
            } => (*codec, *bitrate_bps),
            _ => return Ok(()),
        };
        let actual = AudioConfig::from_inband_frame(codec, raw.clone()).ctx(
            Mp4AdapterError::DecodeAudioSample,
            |e| {
                frame!(
                    "mp4.decode_audio_sample",
                    track_id = self.frag.track_id,
                    description_index = sample.sample_description_index,
                    codec = codec.get_codec_name(),
                    file_offset = sample.file_offset,
                    bytes = sample.size
                )
                .with_reason(e.diagnostic())
            },
        )?;
        let mismatch = || Mp4AdapterError::AudioConfigMismatch {
            codec: codec.get_codec_name(),
        };
        match (self.entry(slot), &actual) {
            (
                DecodedTrackConfig::MpegAudio {
                    version,
                    sample_rate_hz,
                    ..
                },
                AudioConfig::Mp3(frame),
            ) => {
                if *version != frame.version() {
                    return Err(mismatch());
                }
                if *sample_rate_hz != frame.sample_rate() {
                    return Err(Mp4AdapterError::AudioRateMismatch {
                        declared: *sample_rate_hz,
                        actual: frame.sample_rate(),
                    });
                }
            }
            (
                DecodedTrackConfig::Audio {
                    config: AudioConfig::Ac3(declared),
                    ..
                },
                AudioConfig::Ac3(frame),
            ) => {
                if declared == frame {
                    return Ok(());
                }
                if !declared.same_decoder_config(frame)
                    || declared.bsmod() != frame.bsmod()
                    || (!self.needs_configuration && self.active_slot == slot)
                {
                    return Err(mismatch());
                }
                self.last_ac3_correction = Some(Ac3BitrateCorrection {
                    track_id: self.frag.track_id,
                    declared_bps: declared.bit_rate(),
                    actual_bps: frame.bit_rate(),
                });
            }
            (DecodedTrackConfig::Audio { config, .. }, _)
                if config.same_decoder_config(&actual) =>
            {
                return Ok(());
            }
            _ => return Err(mismatch()),
        }
        let bitrate_bps = match &actual {
            AudioConfig::Ac3(frame) => Some(frame.bit_rate()),
            _ => bitrate_bps,
        };
        let format = actual.audio_format()?;
        Arc::make_mut(&mut self.descriptions)[slot] = Some(DecodedTrackConfig::Audio {
            codec,
            config: actual,
            format,
            bitrate_bps,
        });
        Ok(())
    }

    fn invalidate(&mut self) {
        self.needs_configuration = true;
        self.effective_video = None;
        self.parameters = None;
        self.av2 = None;
    }

    fn build_frame(
        &mut self,
        mut raw: Bytes,
        sample: IndexedSample,
        timeline_shift_ns: i128,
        context: SampleContext<'_>,
    ) -> Mp4AdapterResult<(Option<MediaFrame>, Vec<MediaFrame>)> {
        let slot = self
            .frag
            .description_slot(sample.sample_description_index)?;
        let desc = self.descriptions[slot].as_ref().ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable(format!(
                "track {} sample_description_index {} references unsupported stsd entry",
                self.frag.track_id, sample.sample_description_index
            ))
        })?;
        if let Some(info) = self.cenc.get(slot).and_then(Option::as_ref)
            && info.is_protected
        {
            let is_video = matches!(desc, DecodedTrackConfig::Video { .. });
            let key = self.cenc_keys.get(slot).and_then(Option::as_ref).ok_or(
                Mp4AdapterError::EncryptedTrack {
                    track_id: self.frag.track_id,
                    scheme: info.scheme.fourcc(),
                    kid: info.kid,
                },
            )?;
            let owned_entry = if !context.from_fragment
                && context.senc_entry.is_none()
                && let Some(ref table) = self.stbl_senc
            {
                let e = table.get(self.stbl_senc_cursor);
                self.stbl_senc_cursor += 1;
                e
            } else {
                context.senc_entry
            };
            if owned_entry.is_none() && (info.per_sample_iv_size > 0 || is_video) {
                return Err(Mp4AdapterError::CencError(format!(
                    "missing required senc entry for protected track {} sample",
                    self.frag.track_id
                )));
            }
            let iv = owned_entry
                .map(|e| e.iv.as_ref())
                .filter(|b| !b.is_empty())
                .or(info.constant_iv.as_deref())
                .or_else(|| self.fallback_constant_iv.as_ref().map(|iv| iv.as_slice()))
                .ok_or_else(|| {
                    Mp4AdapterError::CencError(format!(
                        "missing IV for encrypted track {} sample",
                        self.frag.track_id
                    ))
                })?;
            let subs = owned_entry.map(|e| e.subsamples.as_slice()).unwrap_or(&[]);
            let mut buf = raw.to_vec();
            decrypt_sample(
                info.scheme,
                key,
                iv,
                info.crypt_byte_block,
                info.skip_byte_block,
                &mut buf,
                subs,
            )?;
            raw = Bytes::from(buf);
        }
        let changed = self.needs_configuration || slot != self.active_slot;
        let dts_ns = u64::try_from(sample.dts_ns.max(0)).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("sample DTS exceeds u64 nanoseconds".into())
        })?;
        self.confirm_audio(slot, sample, &raw)?;
        let desc = self.descriptions[slot].as_ref().ok_or_else(|| {
            Mp4AdapterError::InvalidSampleTable(format!(
                "track {} sample_description_index {} references unsupported stsd entry",
                self.frag.track_id, sample.sample_description_index
            ))
        })?;
        let video_timestamp = |pts_ns| {
            // Do not carry a clipped timestamp into a new timeline.
            let duration = if sample.dts_ns >= 0 && sample.pts_ns >= 0 {
                crate::timeline::video_duration_ns(sample.clock)
            } else {
                None
            };
            MediaFrameTimestamp::new(pts_ns, dts_ns).with_decode_duration_ns(duration)
        };
        let mut emit_config = changed && !matches!(desc, DecodedTrackConfig::Subtitle { .. });
        let mut binding = self.av2_binding;
        let frames = match desc {
            DecodedTrackConfig::Av2 {
                config,
                pixi,
                content,
                has_nclx,
                has_direct_properties,
                width,
                height,
                ..
            } => {
                let pts_ns = u64::try_from(sample.pts_ns.max(0)).map_err(|_| {
                    Mp4AdapterError::InvalidSampleTable("sample PTS exceeds u64 nanoseconds".into())
                })?;
                let decode = || -> Mp4AdapterResult<_> {
                    if changed || self.av2.is_none() {
                        let offset = if config.first_obu_offset().is_some() {
                            self.records
                                .get(slot)
                                .copied()
                                .flatten()
                                .and_then(|location| self.record_base.checked_add(location.offset))
                                .ok_or_else(|| {
                                    Mp4AdapterError::InvalidSampleTable(
                                        "cannot locate the selected av2C in its initialization"
                                            .into(),
                                    )
                                })?
                        } else {
                            0
                        };
                        self.av2 =
                            Some(Box::new(crate::av2::TransportDecoder::new(config, offset)?));
                    }
                    let stream = self.av2.as_deref_mut().expect("AV2 description bound");
                    let unit = stream.decode(config, sample.file_offset, raw)?;
                    if *has_direct_properties {
                        stream.check_direct(&unit, pixi.as_ref())?;
                    }
                    // Inspection keeps the raw clock and TU together for the
                    // same validation as file-only descriptions in the analyzer.
                    if context.inspection.is_none() {
                        crate::av2::validate_av2_sample_clock(&unit, sample.clock)?;
                        let x = unit.frames()[0].header().xlayer_id();
                        if binding.xlayer_id.replace(x).is_some_and(|old| old != x) {
                            return Err(Mp4AdapterError::VideoConfigurationChanged);
                        }
                    }
                    if let Err(error) =
                        crate::track::validate_av2_sample_dimensions(&unit, *width, *height)
                    {
                        let Some(evidence) = context.inspection else {
                            return Err(error);
                        };
                        evidence.visual_error = Some(Box::new(error));
                    }
                    let unit = crate::av2::apply_content(unit, *content, *has_nclx)?;
                    // §3.3.5 also covers a zero trex default with no trun
                    // override. The non-sync bit is clear in that case.
                    if matches!(binding.constraint, crate::av2::SequenceConstraint::Cmaf(_))
                        && ((changed && !unit.is_closed_random_access())
                            || sample.is_sync != unit.is_closed_random_access())
                    {
                        return Err(Mp4AdapterError::Av2SyncMismatch);
                    }
                    binding
                        .constraint
                        .observe(unit.obus().iter().map(|record| &record.obu))?;
                    Ok(unit)
                };
                let unit = decode().ctx(Mp4AdapterError::DecodeVideoSample, |e| {
                    frame!(
                        "mp4.decode_sample",
                        track_id = self.frag.track_id,
                        description_index = sample.sample_description_index,
                        codec = VideoCodecCommon::AV2.get_codec_name(),
                        file_offset = sample.file_offset,
                        bytes = sample.size,
                        timescale = sample.clock.timescale.get(),
                        dts_ticks = sample.clock.dts,
                        composition_offset = sample.clock.composition_offset
                    )
                    .with_reason(e.diagnostic())
                })?;
                emit_config = self.activate_av2(&unit, changed)?;
                let frame_type = if unit.is_closed_random_access() {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                };
                vec![MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AV2,
                        frame_type,
                        video_timestamp(pts_ns),
                    ),
                    payload: VideoFrameUnit::Av2 {
                        unit: Box::new(unit),
                    },
                }]
            }
            DecodedTrackConfig::Video {
                codec,
                config,
                nalu_len_size,
                inband_parameter_sets,
                ..
            } => {
                let pts_ns = u64::try_from(sample.pts_ns.max(0)).map_err(|_| {
                    Mp4AdapterError::InvalidSampleTable("sample PTS exceeds u64 nanoseconds".into())
                })?;
                let sample_context = |error: &CodecCommonError| {
                    frame!(
                        "mp4.decode_sample",
                        track_id = self.frag.track_id,
                        description_index = sample.sample_description_index,
                        codec = codec.get_codec_name(),
                        file_offset = sample.file_offset,
                        bytes = sample.size,
                        dts_ns
                    )
                    .with_reason(error.diagnostic())
                };
                if *codec == VideoCodecCommon::VP8 {
                    crate::track::validate_vp8_sample(&raw)?;
                }
                let unit = codec_common::video::reader::parse_nal_units_zero_copy(
                    raw,
                    *codec,
                    NaluPackaging::LengthPrefixed {
                        len_bytes: nalu_len_size.unwrap_or(4),
                    },
                )
                .ctx(Mp4AdapterError::DecodeVideoSample, sample_context)?;
                if changed {
                    self.effective_video = None;
                    self.parameters = None;
                    self.av2 = None;
                }
                if *inband_parameter_sets {
                    let mut output = context.inspection.map(|evidence| {
                        evidence.parameters.insert(SampleParameters {
                            reset: changed,
                            ..Default::default()
                        })
                    });
                    let mut record = |event: ParameterEvent<'_>| {
                        if let Some(batch) = output.as_deref_mut() {
                            batch.record(event);
                        }
                    };
                    if self.parameters.is_none() {
                        self.parameters =
                            InbandParameterSets::from_config_with(config, &mut record);
                    }
                    if let Some(sets) = &mut self.parameters
                        && let Some(updated) = sets
                            .observe_with(config, &unit, record)
                            .ctx(Mp4AdapterError::DecodeVideoSample, sample_context)?
                    {
                        let outcome = if self
                            .effective_video
                            .as_deref()
                            .unwrap_or(config)
                            .same_decoder_config(&updated)
                        {
                            InbandConfigOutcome::Unchanged
                        } else {
                            self.effective_video = Some(Arc::new(updated));
                            emit_config = true;
                            InbandConfigOutcome::Published
                        };
                        if let Some(batch) = output {
                            batch.inband_config = outcome;
                        }
                    }
                }
                // A sync flag is a container claim. Inter pictures and
                // show-existing instructions cannot become restart points.
                let is_key = unit.is_random_access();
                let frame_type = if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                };
                vec![MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(*codec, frame_type, video_timestamp(pts_ns)),
                    payload: unit,
                }]
            }
            DecodedTrackConfig::Audio { codec, format, .. } => {
                let mut frame_info = AudioFrameInfo::new(
                    *codec,
                    FrameType::CodedFrames,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    dts_ns,
                );
                frame_info.duration_nano = NonZeroU64::new(sample.duration_ns);
                // This hint belongs to the first encoded packet only. A
                // receiver joining at a later tfdt must not skip it again.
                if sample.dts_ns == self.frag.edit_shift_ns + timeline_shift_ns
                    && let Ok(Some(edit)) = self.edit
                    && let Some(edit) = edit.for_audio(*codec)
                {
                    frame_info.presentation = edit.audio(format.sample_rate.as_hz())?;
                }
                vec![MediaFrame::Audio {
                    frame_info,
                    payload: raw,
                }]
            }
            DecodedTrackConfig::MpegAudio { .. } => unreachable!("MPEG audio confirmed above"),
            DecodedTrackConfig::Subtitle { format, language } => match format {
                media_core::SubtitleFormat::WebVtt => {
                    let parsed = WebVttSample::decode_exact(raw)?;
                    if parsed.cues.is_empty() {
                        vec![MediaFrame::Metadata {
                            timestamp_nano: dts_ns,
                            metadata: Box::new(media_core::StreamMetadata {
                                subtitle: Some(media_core::TimedSubtitleSample {
                                    format: *format,
                                    duration_ns: sample.duration_ns,
                                    cue_id: None,
                                    settings: None,
                                    language: language.clone(),
                                    payload: Bytes::new(),
                                }),
                                ..Default::default()
                            }),
                        }]
                    } else {
                        parsed
                            .cues
                            .into_iter()
                            .map(|cue| MediaFrame::Metadata {
                                timestamp_nano: dts_ns,
                                metadata: Box::new(media_core::StreamMetadata {
                                    subtitle: Some(media_core::TimedSubtitleSample {
                                        format: *format,
                                        duration_ns: sample.duration_ns,
                                        cue_id: cue.id,
                                        settings: cue.settings,
                                        language: language.clone(),
                                        payload: Bytes::from(cue.payload),
                                    }),
                                    ..Default::default()
                                }),
                            })
                            .collect()
                    }
                }
                media_core::SubtitleFormat::TtmlImsc1 => vec![MediaFrame::Metadata {
                    timestamp_nano: dts_ns,
                    metadata: Box::new(media_core::StreamMetadata {
                        subtitle: Some(media_core::TimedSubtitleSample {
                            format: *format,
                            duration_ns: sample.duration_ns,
                            cue_id: None,
                            settings: None,
                            language: language.clone(),
                            payload: raw,
                        }),
                        ..Default::default()
                    }),
                }],
            },
        };
        let config = self.finish_description(slot, emit_config, dts_ns)?;
        self.av2_binding = binding;
        Ok((config, frames))
    }

    fn activate_av2(&mut self, unit: &Av2TemporalUnit, changed: bool) -> Mp4AdapterResult<bool> {
        let activated = crate::av2::active(unit)?;
        let emit = changed
            || !matches!(self.effective_video.as_deref(),
                Some(VideoConfig::Av2(previous)) if previous.same_decoder_config(activated)
            );
        if emit {
            self.effective_video = Some(Arc::new(VideoConfig::from(activated.clone())));
        }
        self.parameters = None;
        Ok(emit)
    }

    fn finish_description(
        &mut self,
        slot: usize,
        emit_config: bool,
        dts_ns: u64,
    ) -> Mp4AdapterResult<Option<MediaFrame>> {
        if emit_config {
            self.generation = self.generation.checked_add(1).ok_or_else(|| {
                Mp4AdapterError::InvalidSampleTable("configuration generation overflow".into())
            })?;
        }
        self.active_slot = slot;
        self.needs_configuration = false;
        Ok(emit_config.then(|| self.config_frame(dts_ns)))
    }
}

/// An empty sample table is conclusive only in a non-fragmented movie.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SampleLayout {
    Flat,
    FragmentedFile,
    FragmentStream,
}

impl SampleLayout {
    fn reads_tables(self) -> bool {
        self != Self::FragmentStream
    }
}

/// Only automatic selections with no media delivered yet may change tracks.
#[derive(Clone, Default)]
struct TrackSelection {
    active: Option<SelectedTrack>,
    alternates: VecDeque<SelectedTrack>,
    /// An explicit track remains mandatory even if a later moof restricts it.
    required: bool,
}

impl TrackSelection {
    // HTTP has already checked the selected AV2 track against the file and,
    // when present, its manifest. A fragment cannot negotiate a replacement.
    fn check_av2_reselection(
        &mut self,
        restrictions: &HashMap<u32, FourCC>,
    ) -> Mp4AdapterResult<()> {
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        let track_id = active.frag.track_id;
        let av2 =
            |track: &SelectedTrack| matches!(track.description(), DecodedTrackConfig::Av2 { .. });
        if let Some(&group) = restrictions.get(&track_id)
            && (av2(active)
                || self
                    .alternates
                    .iter()
                    .find(|track| !restrictions.contains_key(&track.frag.track_id))
                    .is_some_and(av2))
        {
            active.frag.unsupported_essential_group.get_or_insert(group);
        }
        if let Some(grouping_type) = active.frag.unsupported_essential_group {
            return Err(Mp4AdapterError::UnsupportedEssentialGroup {
                track_id,
                grouping_type,
            });
        }
        Ok(())
    }

    fn exclude(&mut self, restrictions: &HashMap<u32, FourCC>) -> Option<(u32, FourCC)> {
        // A restriction on a pending alternative outlives the moof that declared it.
        self.alternates
            .retain(|t| !restrictions.contains_key(&t.frag.track_id));
        let id = self.active.as_ref()?.frag.track_id;
        let &group = restrictions.get(&id)?;
        self.active = self.alternates.pop_front().map(|mut track| {
            // The startup configuration belonged to a different track, even if
            // both tracks happen to use the same stsd index or codec.
            track.needs_configuration = true;
            track
        });
        Some((id, group))
    }
}

#[derive(Clone, Default)]
pub(crate) struct DemuxTracks {
    skipped_tracks: Option<Arc<SkippedTracks>>,
    video: TrackSelection,
    av2_selection_bound: bool,
    audio: TrackSelection,
    subtitle: Option<SelectedTrack>,
    all_trex: Arc<[TrackExtendsBox]>,
    timeline_shift_ns: Option<i128>,
    timeline_committed: bool,
}

pub(crate) struct IndexedTracks {
    pub(crate) tracks: DemuxTracks,
    pub(crate) file_info: Mp4FileInfo,
    pub(crate) startup_frames: Vec<MediaFrame>,
    pub(crate) video_samples: Vec<IndexedSample>,
    pub(crate) audio_samples: Vec<IndexedSample>,
}

impl DemuxTracks {
    pub(crate) fn bind_av2_selection(&mut self) {
        self.av2_selection_bound = true;
    }

    /// Use actual timestamps where available. A selected track may have its
    /// own initialization or arrive in a later moof, so reserve its declared
    /// decoder preroll until its first sample is known.
    fn preroll_ns(&self, samples: &[FragmentSample]) -> i128 {
        let mut video = self.video.active.as_ref();
        let mut audio = self.audio.active.as_ref();
        let mut first = 0;
        for sample in samples {
            match sample.kind {
                FragmentTrackKind::Video => video = None,
                FragmentTrackKind::Audio => audio = None,
                FragmentTrackKind::Subtitle => {}
            }
            first = first.min(sample.sample.dts_ns).min(sample.sample.pts_ns);
        }
        for track in video.into_iter().chain(audio) {
            first = first.min(track.frag.edit_shift_ns);
        }
        -first
    }

    pub(crate) fn set_fallback_constant_iv(&mut self, iv: Option<[u8; 16]>) {
        for track in self
            .video
            .active
            .as_mut()
            .into_iter()
            .chain(&mut self.video.alternates)
            .chain(&mut self.audio.active)
            .chain(&mut self.audio.alternates)
        {
            track.fallback_constant_iv = iv;
        }
    }

    pub(crate) fn first_tfdt_ns(&self, moof: &MovieFragmentBox) -> Option<u64> {
        for traf in &moof.trafs {
            let tfdt = traf.tfdt?;
            let track = [
                self.video.active.as_ref(),
                self.audio.active.as_ref(),
                self.subtitle.as_ref(),
            ]
            .into_iter()
            .flatten()
            .find(|t| t.frag.track_id == traf.tfhd.track_id)?;
            let ns = ticks_to_ns(
                i128::from(tfdt.base_media_decode_time),
                track.frag.timescale,
            ) + track.frag.edit_shift_ns
                + self.timeline_shift_ns.unwrap_or(0);
            if ns >= 0 {
                return Some(u64::try_from(ns).unwrap_or(u64::MAX));
            }
        }
        None
    }

    pub(crate) fn timeline_committed(&self) -> bool {
        self.timeline_committed
    }

    pub(crate) fn reset_timeline(&mut self) {
        self.timeline_shift_ns = None;
        self.timeline_committed = false;
        self.invalidate_av2();
    }

    pub(crate) fn invalidate_av2(&mut self) {
        if let Some(track) = self.video.active.as_mut()
            && track.av2.is_some()
        {
            track.invalidate();
        }
    }

    pub(crate) fn pair_uncommitted(&mut self, peer: &mut Self) {
        debug_assert!(!self.timeline_committed && !peer.timeline_committed);
        let shift = self.preroll_ns(&[]).max(peer.preroll_ns(&[]));
        let shared = (shift > 0).then_some(shift);
        self.timeline_shift_ns = shared;
        peer.timeline_shift_ns = shared;
    }

    /// Separately initialized renditions share a presentation clock. Account
    /// for both edit lists before either decoder normalizes its first sample.
    /// A replacement inherits the offset already used for delivered media.
    pub(crate) fn align_timeline_with(&mut self, peer: &Self) {
        if self.timeline_committed {
            return;
        }
        if peer.timeline_committed {
            self.timeline_shift_ns = peer.timeline_shift_ns;
            self.timeline_committed = true;
            return;
        }
        let shift = self.preroll_ns(&[]).max(peer.preroll_ns(&[]));
        self.timeline_shift_ns = (shift > 0).then_some(shift);
    }

    fn select(
        moov: &MovieBox,
        config: &Mp4DemuxConfig,
        playback: FileProfile,
        layout: SampleLayout,
    ) -> Mp4AdapterResult<(Self, Vec<SkippedTrack>)> {
        let mut failures = TrackFailures::default();
        let mut select = |include, handler, id| {
            if !include {
                return Ok(TrackSelection::default());
            }
            select_track(moov, handler, id, playback, layout, config, &mut failures)
        };
        let video = select(
            config.include_video,
            HandlerType::Video,
            config.video_track_id,
        )?;
        let audio = select(
            config.include_audio,
            HandlerType::Audio,
            config.audio_track_id,
        )?;
        let subtitle = if config.include_subtitles {
            select_subtitle_track(moov, layout.reads_tables(), &mut failures)?
        } else {
            None
        };
        if video.active.is_none() && audio.active.is_none() && subtitle.is_none() {
            return Err(failures.first.unwrap_or(Mp4AdapterError::NoSupportedTracks));
        }
        let skipped_tracks = failures.first.map(|error| {
            Arc::new(SkippedTracks {
                count: failures.skipped.len(),
                first_failure: DiagnosticReport::capture(&error)
                    .with_fallback(error.diagnostic_or("mp4.decode_track")),
            })
        });
        Ok((
            Self {
                skipped_tracks,
                video,
                av2_selection_bound: false,
                audio,
                subtitle,
                all_trex: moov
                    .mvex
                    .as_ref()
                    .map(|m| Arc::from(m.trexs.as_slice()))
                    .unwrap_or_default(),
                timeline_shift_ns: None,
                timeline_committed: false,
            },
            failures.skipped,
        ))
    }

    /// Seekable inputs can confirm in-band audio before the first read. A pipe
    /// defers that confirmation to the same decoder when the sample arrives.
    pub(crate) fn open_indexed(
        moov: &MovieBox,
        config: &Mp4DemuxConfig,
        profile: FileProfile,
        is_fragmented: bool,
        file_len: Option<u64>,
        mut read_audio: impl FnMut(u32, IndexedSample) -> Mp4AdapterResult<Option<Bytes>>,
    ) -> Mp4AdapterResult<IndexedTracks> {
        let layout = if is_fragmented {
            SampleLayout::FragmentedFile
        } else {
            SampleLayout::Flat
        };
        let (mut tracks, skipped) = Self::select(moov, config, profile, layout)?;
        let [video, audio] = [&tracks.video, &tracks.audio].map(|selection| {
            selection.active.as_ref().map(|selected| {
                moov.tracks
                    .iter()
                    .find(|t| t.tkhd.track_id == selected.frag.track_id)
                    .expect("selected track exists")
            })
        });
        // A pipe holds both selected indexes. Count uniform stsz runs before
        // expanding either, without charging tracks we will never read.
        if file_len.is_none() {
            let samples = [video, audio]
                .into_iter()
                .flatten()
                .map(|track| u64::from(track.mdia.minf.stbl.stsz.sample_count()))
                .sum::<u64>();
            if samples > MAX_IN_MEMORY_BOX_BYTES / size_of::<IndexedSample>() as u64 {
                return Err(Mp4AdapterError::SeekRequired {
                    layout: "sample_index_budget",
                });
            }
        }
        let expand = |track: Option<&TrackBox>| {
            let Some(track) = track else {
                return Ok(Vec::new());
            };
            expand_track_samples(track, moov.mvhd.timescale, file_len)
        };
        let mut video_samples = expand(video)?;
        let mut audio_samples = expand(audio)?;
        if let Some(audio) = &mut tracks.audio.active
            && audio.needs_configuration
            && let Some(&sample) = audio_samples.first()
        {
            let slot = audio
                .frag
                .description_slot(sample.sample_description_index)?;
            // MP3 and AC-3 use one frame. An ec-3 sample can group several
            // syncframes across independent services and dependent substreams.
            const SINGLE_FRAME_LIMIT: usize = 4096;
            let limit = match audio.entry(slot) {
                DecodedTrackConfig::Audio {
                    config: AudioConfig::Eac3(_),
                    ..
                } => codec_ac3::Eac3Packet::MAX_BYTES,
                _ => SINGLE_FRAME_LIMIT,
            };
            if sample.size as usize > limit {
                return Err(Mp4AdapterError::InvalidSampleTable(
                    "oversize self-describing audio sample".into(),
                ));
            }
            // Protected samples are only clear in build_frame. Keep their
            // configuration pending until that normal per-sample path, without
            // advancing the auxiliary-data cursor during the initial probe.
            if !audio.cenc[slot]
                .as_ref()
                .is_some_and(|info| info.is_protected)
                && let Some(raw) = read_audio(audio.frag.track_id, sample)?
            {
                audio.confirm_audio(slot, sample, &raw)?;
                audio.active_slot = slot;
                audio.needs_configuration = false;
            }
        }
        let (file_info, startup_frames) = tracks.startup(
            moov,
            profile.major_brand(),
            is_fragmented,
            skipped,
            &video_samples,
            &audio_samples,
        )?;
        // Normalizing decode preroll for unsigned MediaFrame timestamps must
        // not add to movie presentation duration.
        if !video_samples.is_empty() || !audio_samples.is_empty() {
            // A hybrid file can introduce a selected track only in later moofs.
            // Reserve its declared preroll before committing the indexed clock.
            let floor = [
                (&tracks.video.active, &video_samples),
                (&tracks.audio.active, &audio_samples),
            ]
            .into_iter()
            .filter(|(_, samples)| is_fragmented && samples.is_empty())
            .filter_map(|(track, _)| track.as_ref().map(|t| t.frag.edit_shift_ns))
            .min()
            .unwrap_or(0);
            tracks.timeline_shift_ns = Some(normalize_timelines_with_floor(
                &mut [&mut video_samples, &mut audio_samples],
                floor,
            ));
            tracks.timeline_committed = true;
        }
        Ok(IndexedTracks {
            tracks,
            video_samples,
            audio_samples,
            file_info,
            startup_frames,
        })
    }

    pub(crate) fn open_stream(
        moov: &MovieBox,
        config: &Mp4DemuxConfig,
        playback: FileProfile,
    ) -> Mp4AdapterResult<(Self, Mp4FileInfo, Vec<MediaFrame>)> {
        if moov
            .tracks
            .iter()
            .any(|t| t.mdia.minf.stbl.stsz.sample_count() > 0)
        {
            return Err(Mp4AdapterError::SeekRequired {
                layout: if moov.has_mvex() {
                    "hybrid_movie"
                } else {
                    "sample_tables_in_fragment_stream"
                },
            });
        }
        let (tracks, skipped) = Self::select(moov, config, playback, SampleLayout::FragmentStream)?;
        let (file_info, frames) =
            tracks.startup(moov, playback.major_brand(), true, skipped, &[], &[])?;
        Ok((tracks, file_info, frames))
    }

    fn startup(
        &self,
        moov: &MovieBox,
        major_brand: Option<String>,
        is_fragmented: bool,
        skipped_track_details: Vec<SkippedTrack>,
        video_samples: &[IndexedSample],
        audio_samples: &[IndexedSample],
    ) -> Mp4AdapterResult<(Mp4FileInfo, Vec<MediaFrame>)> {
        let duration_ns = compute_duration_ns(
            moov,
            [
                (self.video.active.as_ref(), video_samples),
                (self.audio.active.as_ref(), audio_samples),
            ],
        )?;
        let total_dur: u128 = video_samples
            .iter()
            .map(|s| u128::from(s.duration_ns))
            .sum();
        let frame_rate = if total_dur == 0 {
            None
        } else {
            Some(video_samples.len() as f64 * 1_000_000_000.0 / total_dur as f64)
        };
        let metadata = build_stream_metadata(
            self.video.active.as_ref().map(SelectedTrack::description),
            self.audio.active.as_ref().map(SelectedTrack::description),
            frame_rate,
            (duration_ns > 0).then_some(duration_ns as f64 / 1_000_000_000.0),
        );
        let info = Mp4FileInfo {
            skipped_tracks: self.skipped_tracks.clone(),
            skipped_essential_groups: Vec::new(),
            last_ac3_correction: self
                .audio
                .active
                .as_ref()
                .and_then(|t| t.last_ac3_correction),
            major_brand,
            skipped_track_details,
            duration_ns,
            is_fragmented,
            video_track_id: self.video.active.as_ref().map(|t| t.frag.track_id),
            video_codec: metadata.video_codec,
            width: metadata.width,
            height: metadata.height,
            audio_track_id: self.audio.active.as_ref().map(|t| t.frag.track_id),
            audio_codec: metadata.audio_codec,
            sample_rate: metadata.audio_sample_rate,
            channels: metadata.audio_channels,
            total_video_samples: video_samples.len(),
            total_audio_samples: audio_samples.len(),
            has_b_frames: video_samples
                .iter()
                .any(|s| s.clock.composition_offset != 0),
            declared_duration: declared_duration(moov).is_some(),
        };
        let mut frames = Vec::with_capacity(3);
        frames.push(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(metadata),
        });
        frames.extend(
            self.video
                .active
                .iter()
                .chain(&self.audio.active)
                .filter(|track| !track.needs_configuration)
                .map(|track| track.config_frame(0)),
        );
        Ok((info, frames))
    }

    /// Capture the decoder bytes while the zero-copy moov parse is still alive.
    /// Ranges, never a second copy of the box, survive in the track state.
    pub(crate) fn bind_records(
        &mut self,
        moov: &MovieBox,
        payload: &[u8],
        box_start: u64,
        header_size: u64,
    ) {
        let mut tracks: HashMap<_, _> = self
            .video
            .active
            .iter_mut()
            .chain(&mut self.audio.active)
            .chain(&mut self.video.alternates)
            .chain(&mut self.audio.alternates)
            .map(|track| (track.frag.track_id, track))
            .collect();
        for trak in &moov.tracks {
            if let Some(track) = tracks.remove(&trak.tkhd.track_id) {
                track.records = record_spans(trak, payload, header_size);
                track.record_base = box_start;
            }
        }
    }

    pub(crate) fn startup_sources(&self) -> impl Iterator<Item = Option<SampleSource>> {
        std::iter::once(None).chain(
            self.video
                .active
                .iter()
                .chain(&self.audio.active)
                .filter(|track| !track.needs_configuration)
                .map(SelectedTrack::config_source),
        )
    }

    pub(super) fn sources(
        &self,
        fs: FragmentSample,
        box_start: u64,
    ) -> (Option<SampleSource>, SampleSource) {
        let track = self.selected(fs.kind);
        let span = SourceSpan {
            offset: fs.sample.file_offset - box_start,
            size: fs.sample.size,
        };
        (
            track.config_source(),
            track.source(SamplePayload::Data {
                span,
                clock: fs.sample.clock,
            }),
        )
    }

    pub(crate) fn confirm_audio_info(
        &self,
        info: &mut Mp4FileInfo,
        fs: FragmentSample,
        diagnostics: &mut DemuxDiagnostics,
    ) {
        if fs.kind != FragmentTrackKind::Audio {
            return;
        }
        if let Some(correction) = self
            .audio
            .active
            .as_ref()
            .and_then(|t| t.last_ac3_correction)
            && info.last_ac3_correction != Some(correction)
        {
            info.last_ac3_correction = Some(correction);
            diagnostics.correction(correction);
        }
        // Indexed pipes and protected files learn the configuration on the first packet,
        // but their sample counts already come from stsz.
        if info.audio_codec.is_none() {
            // A later sample in the same mdat may have selected a different slot.
            let slot = (fs.sample.sample_description_index - 1) as usize;
            if let DecodedTrackConfig::Audio { codec, format, .. } =
                self.selected(fs.kind).entry(slot)
            {
                info.audio_codec = Some(*codec);
                info.sample_rate = Some(format.sample_rate.as_hz());
                info.channels = Some(format.channels.count());
            }
        }
    }

    pub(super) fn record_sample(
        &self,
        info: &mut Mp4FileInfo,
        fs: FragmentSample,
        diagnostics: &mut DemuxDiagnostics,
    ) {
        match fs.kind {
            FragmentTrackKind::Video => {
                info.total_video_samples = info.total_video_samples.saturating_add(1);
                info.has_b_frames |= fs.sample.clock.composition_offset != 0;
            }
            FragmentTrackKind::Audio => {
                self.confirm_audio_info(info, fs, diagnostics);
                info.total_audio_samples = info.total_audio_samples.saturating_add(1)
            }
            FragmentTrackKind::Subtitle => {}
        }
        if !info.declared_duration {
            let mut end = fs.sample.pts_ns - self.timeline_shift_ns.unwrap_or_default()
                + i128::from(fs.sample.duration_ns);
            if let Some(limit) = self.selected(fs.kind).edit_end_ns() {
                end = end.min(limit);
            }
            if let Ok(end) = u64::try_from(end) {
                info.duration_ns = info.duration_ns.max(end);
            }
        }
    }

    fn selected(&self, kind: FragmentTrackKind) -> &SelectedTrack {
        match kind {
            FragmentTrackKind::Video => self.video.active.as_ref(),
            FragmentTrackKind::Audio => self.audio.active.as_ref(),
            FragmentTrackKind::Subtitle => self.subtitle.as_ref(),
        }
        .expect("only selected tracks produce samples")
    }

    pub(super) fn track_id(&self, kind: FragmentTrackKind) -> u32 {
        self.selected(kind).frag.track_id
    }

    pub(crate) fn decode_sample(
        &mut self,
        fs: FragmentSample,
        raw: Bytes,
        senc_entry: Option<&SampleEncryptionEntry>,
        from_fragment: bool,
    ) -> Mp4AdapterResult<(Option<MediaFrame>, Vec<MediaFrame>)> {
        let (track, alternates) = match fs.kind {
            FragmentTrackKind::Video => {
                (self.video.active.as_mut(), Some(&mut self.video.alternates))
            }
            FragmentTrackKind::Audio => {
                (self.audio.active.as_mut(), Some(&mut self.audio.alternates))
            }
            FragmentTrackKind::Subtitle => (self.subtitle.as_mut(), None),
        };
        let track = track.expect("only selected tracks produce samples");
        let frames = track
            .build_frame(
                raw,
                fs.sample,
                self.timeline_shift_ns.unwrap_or_default(),
                SampleContext {
                    from_fragment,
                    senc_entry,
                    inspection: None,
                },
            )
            .inspect_err(|_| {
                if track.av2.is_some() {
                    track.invalidate();
                }
            })?;
        if let Some(alternates) = alternates
            && !alternates.is_empty()
        {
            drop(std::mem::take(alternates));
        }
        Ok(frames)
    }

    pub(crate) fn trex(&self) -> &[TrackExtendsBox] {
        &self.all_trex
    }

    // Restrictions belong to this initialization even when the next layout or
    // mdat fails. Decode clocks and configuration changes are still speculative.
    fn apply_restrictions(
        &mut self,
        moof: &MovieFragmentBox,
        info: &mut Mp4FileInfo,
    ) -> Mp4AdapterResult<()> {
        let mut restrictions = HashMap::new();
        for (id, group) in essential_groups(moof) {
            restrictions.entry(id).or_insert(group);
        }
        if self.av2_selection_bound {
            self.video.check_av2_reselection(&restrictions)?;
        }
        if restrictions.is_empty() {
            return Ok(());
        }
        let video = self.video.exclude(&restrictions);
        let audio = self.audio.exclude(&restrictions);
        let subtitle = self
            .subtitle
            .as_ref()
            .and_then(|t| {
                let id = t.frag.track_id;
                restrictions.get(&id).copied().map(|group| (id, group))
            })
            .inspect(|_| {
                self.subtitle = None;
            });
        if video.is_none() && audio.is_none() && subtitle.is_none() {
            return Ok(());
        }
        let metadata = build_stream_metadata(
            self.video.active.as_ref().map(SelectedTrack::description),
            self.audio.active.as_ref().map(SelectedTrack::description),
            None,
            None,
        );
        if video.is_some() {
            info.video_track_id = self.video.active.as_ref().map(|t| t.frag.track_id);
            info.video_codec = metadata.video_codec;
            info.width = metadata.width;
            info.height = metadata.height;
        }
        if audio.is_some() {
            info.audio_track_id = self.audio.active.as_ref().map(|t| t.frag.track_id);
            info.audio_codec = metadata.audio_codec;
            info.sample_rate = metadata.audio_sample_rate;
            info.channels = metadata.audio_channels;
        }
        for (restricted, kind, required) in [
            (video, FragmentTrackKind::Video, self.video.required),
            (audio, FragmentTrackKind::Audio, self.audio.required),
            (subtitle, FragmentTrackKind::Subtitle, false),
        ] {
            let Some((track_id, grouping_type)) = restricted else {
                continue;
            };
            if required
                || (self.video.active.is_none()
                    && self.audio.active.is_none()
                    && self.subtitle.is_none())
            {
                return Err(Mp4AdapterError::UnsupportedEssentialGroup {
                    track_id,
                    grouping_type,
                });
            }
            info.skipped_essential_groups
                .push((track_id, grouping_type));
            info.skipped_track_details.push(SkippedTrack {
                track_id,
                kind,
                reason: "mp4.unsupported_essential_group",
            });
        }
        Ok(())
    }

    pub(crate) fn prepare_fragment(
        &mut self,
        moof: &MovieFragmentBox,
        box_start: u64,
        info: &mut Mp4FileInfo,
        diagnostics: &mut DemuxDiagnostics,
    ) -> Mp4AdapterResult<PendingFragment> {
        let first_group = info.skipped_essential_groups.len();
        self.apply_restrictions(moof, info)?;
        let mut tracks = self.clone();
        let indexed_samples = resolve_selected_samples(
            moof,
            box_start,
            [
                tracks.video.active.as_mut().map(|t| &mut t.frag),
                tracks.audio.active.as_mut().map(|t| &mut t.frag),
                tracks.subtitle.as_mut().map(|t| &mut t.frag),
            ],
            tracks
                .video
                .alternates
                .iter_mut()
                .chain(&mut tracks.audio.alternates)
                .map(|t| &mut t.frag),
            &tracks.all_trex,
            |_, _| {},
        )?;
        let mut traf_senc: Vec<Vec<Option<SampleEncryptionEntry>>> =
            vec![Vec::new(); moof.trafs.len()];
        for (traf_idx, traf) in moof.trafs.iter().enumerate() {
            let (track, is_video) = if let Some(ref v) = tracks.video.active
                && traf.tfhd.track_id == v.frag.track_id
            {
                (v, true)
            } else if let Some(ref a) = tracks.audio.active
                && traf.tfhd.track_id == a.frag.track_id
            {
                (a, false)
            } else {
                continue;
            };
            let traf_sample_count = traf
                .truns
                .iter()
                .try_fold(0usize, |acc, r| acc.checked_add(r.sample_count as usize))
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("traf sample count overflow".into())
                })?;
            let trex = tracks
                .all_trex
                .iter()
                .find(|t| t.track_id == traf.tfhd.track_id);
            let desc_index = traf
                .tfhd
                .sample_description_index
                .or_else(|| trex.map(|t| t.default_sample_description_index))
                .unwrap_or(1);
            let slot = track.frag.description_slot(desc_index)?;
            let cenc_info = track.cenc.get(slot).and_then(Option::as_ref);
            let is_protected = cenc_info.is_some_and(|info| info.is_protected);

            match (traf.senc.as_ref(), cenc_info) {
                (Some(senc_box), Some(info)) => {
                    let entries = senc_box.parse_entries(info.per_sample_iv_size)?;
                    if entries.len() != traf_sample_count {
                        return Err(Mp4AdapterError::CencError(format!(
                            "track {} traf {traf_idx} senc entry count {} does not match trun sample count {traf_sample_count}",
                            traf.tfhd.track_id,
                            entries.len()
                        )));
                    }
                    traf_senc[traf_idx] = entries.into_iter().map(Some).collect();
                }
                (None, Some(info))
                    if is_protected
                        && traf_sample_count > 0
                        && (info.per_sample_iv_size > 0 || is_video) =>
                {
                    return Err(Mp4AdapterError::CencError(format!(
                        "protected track {} traf {traf_idx} is missing required senc box ({traf_sample_count} samples)",
                        traf.tfhd.track_id
                    )));
                }
                _ => {}
            }
        }
        let mut samples = Vec::with_capacity(indexed_samples.len());
        for (fs, traf_idx, sample_in_traf) in indexed_samples {
            let entry = traf_senc
                .get_mut(traf_idx)
                .and_then(|v| v.get_mut(sample_in_traf))
                .and_then(Option::take);
            samples.push((fs, entry));
        }
        let mut pending = PendingFragment { tracks, samples };
        if pending.has_payload() {
            let raw_samples: Vec<FragmentSample> =
                pending.samples.iter().map(|(fs, _)| *fs).collect();
            let shift = *pending
                .tracks
                .timeline_shift_ns
                .get_or_insert_with(|| self.preroll_ns(&raw_samples));
            pending.tracks.timeline_committed = true;
            if shift != 0 {
                for (s, _) in &mut pending.samples {
                    s.sample.dts_ns += shift;
                    s.sample.pts_ns += shift;
                }
            }
        }
        for &(track_id, grouping_type) in &info.skipped_essential_groups[first_group..] {
            diagnostics.group(track_id, grouping_type);
        }
        Ok(pending)
    }
}

// A streaming reader commits both the frame batch and the candidate state only
// after the complete mdat has decoded, including every selected track.
pub(crate) struct PendingFragment {
    pub(crate) tracks: DemuxTracks,
    pub(super) samples: Vec<(FragmentSample, Option<SampleEncryptionEntry>)>,
}

pub(crate) struct SampleTrace<'a> {
    pub(crate) box_start: u64,
    pub(crate) sources: &'a mut Vec<Option<SampleSource>>,
}

impl PendingFragment {
    pub(crate) fn has_payload(&self) -> bool {
        self.samples.iter().any(|(s, _)| s.sample.size != 0)
    }

    // A moof with no payload can still establish tfdt for the next fragment.
    pub(crate) fn finish_empty(self) -> DemuxTracks {
        debug_assert!(!self.has_payload());
        self.tracks
    }

    pub(crate) fn decode_mdat(
        mut self,
        payload_start: u64,
        payload: Bytes,
        out: &mut Vec<MediaFrame>,
        info: &mut Mp4FileInfo,
        diagnostics: &mut DemuxDiagnostics,
        mut trace: Option<SampleTrace<'_>>,
    ) -> Mp4AdapterResult<DemuxTracks> {
        let payload_end = payload_start
            .checked_add(payload.len() as u64)
            .ok_or_else(|| Mp4AdapterError::InvalidFragment("mdat end offset overflow".into()))?;
        for (fs, senc_entry) in &self.samples {
            let end = fs
                .sample
                .file_offset
                .checked_add(u64::from(fs.sample.size))
                .ok_or_else(|| Mp4AdapterError::InvalidFragment("sample offset overflow".into()))?;
            if fs.sample.file_offset < payload_start || end > payload_end {
                return Err(Mp4AdapterError::InvalidFragment(format!(
                    "fragment sample range [{}, {}) outside mdat [{}, {})",
                    fs.sample.file_offset, end, payload_start, payload_end
                )));
            }
            let rel = (fs.sample.file_offset - payload_start) as usize;
            let raw = payload.slice(rel..rel + fs.sample.size as usize);
            let (config, frames) =
                self.tracks
                    .decode_sample(*fs, raw, senc_entry.as_ref(), true)?;
            if let Some(trace) = &mut trace {
                let (cfg, source) = self.tracks.sources(*fs, trace.box_start);
                if config.is_some() {
                    trace.sources.push(cfg);
                }
                for _ in &frames {
                    trace.sources.push(Some(source));
                }
            }
            out.extend(config);
            out.extend(frames);
        }
        // Publish accounting only after the whole fragment has committed.
        for (fs, _) in self.samples {
            self.tracks.record_sample(info, fs, diagnostics);
        }
        Ok(self.tracks)
    }
}

fn sum_stts_ticks(track: &TrackBox) -> Option<u64> {
    track
        .mdia
        .minf
        .stbl
        .stts
        .entries
        .iter()
        .try_fold(0u64, |acc, e| {
            acc.checked_add(u64::from(e.sample_count) * u64::from(e.sample_delta))
        })
}

type DecodedEntry = (DecodedTrackConfig, Option<CencTrackInfo>, Option<CencKey>);

fn decode_track_stsd_entries(
    trak: &TrackBox,
    desired_handler: HandlerType,
    cenc_keys: &CencKeyRing,
) -> Mp4AdapterResult<Vec<DecodedEntry>> {
    let id = trak.tkhd.track_id;
    if trak.mdia.minf.stbl.stsd.entries.is_empty() {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {id} has empty stsd"
        )));
    }
    (0..trak.mdia.minf.stbl.stsd.entries.len())
        .map(|slot| decode_description(trak, desired_handler, slot, cenc_keys))
        .collect()
}

fn decode_description(
    trak: &TrackBox,
    desired_handler: HandlerType,
    slot: usize,
    cenc_keys: &CencKeyRing,
) -> Mp4AdapterResult<(DecodedTrackConfig, Option<CencTrackInfo>, Option<CencKey>)> {
    let id = trak.tkhd.track_id;
    let entry = &trak.mdia.minf.stbl.stsd.entries[slot];
    if !crate::inventory::local_data(trak, entry) {
        return Err(Mp4AdapterError::NonLocalData {
            track_id: id,
            index: entry.data_reference_index(),
        });
    }
    let (cenc_info, cenc_key, effective_entry) = if matches!(entry, SampleEntry::Encrypted { .. }) {
        let info = CencTrackInfo::from_sample_entry(entry)?
            .ok_or_else(|| Mp4AdapterError::CencError("missing CENC info".to_owned()))?;
        let key = cenc_keys
            .get(&info.kid)
            .cloned()
            .ok_or(Mp4AdapterError::EncryptedTrack {
                track_id: id,
                scheme: info.scheme.fourcc(),
                kid: info.kid,
            })?;
        let inner = entry.decrypted_inner()?.ok_or_else(|| {
            Mp4AdapterError::CencError("encrypted sample entry missing original format".to_owned())
        })?;
        (Some(info), Some(key), Some(inner))
    } else {
        (None, None, None)
    };
    let target = effective_entry.as_ref().unwrap_or(entry);
    if cenc_info.is_some()
        && matches!(
            target,
            SampleEntry::Av2 { .. } | SampleEntry::PreservedAv2(_)
        )
    {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "encrypted AV2 track".into(),
        ));
    }
    let decoded = match decode_sample_entry(target) {
        Err(
            error @ (Mp4AdapterError::UnsupportedAudioObjectType { .. }
            | Mp4AdapterError::UnsupportedEsdsObjectType { .. }),
        ) => return Err(error),
        result => result.ctx(Mp4AdapterError::DecodeDescription, |e| {
            frame!("mp4.decode_description", description_index = slot + 1)
                .with_reason(e.diagnostic())
        })?,
    };
    if !decoded.matches_handler(desired_handler) {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {id} stsd entry does not match handler {:?}",
            trak.mdia.hdlr.handler_type
        )));
    }
    if let DecodedTrackConfig::Audio {
        codec: AudioCodecCommon::AC3 | AudioCodecCommon::EAC3,
        format,
        ..
    } = &decoded
        && format.sample_rate.as_hz() != trak.mdia.mdhd.timescale.get()
    {
        return Err(Mp4AdapterError::AudioRateMismatch {
            declared: trak.mdia.mdhd.timescale.get(),
            actual: format.sample_rate.as_hz(),
        });
    }
    Ok((decoded, cenc_info, cenc_key))
}

/// Validate every description, including unselected siblings. An explicit
/// MPEG audio declaration applies only to the selected ISO BMFF representation.
/// The ordinary CMAF path still checks encrypted entries before key lookup.
pub(crate) fn validate_segmented_audio(
    moov: &MovieBox,
    mpeg_audio: Option<MpegAudioDeclaration>,
) -> Mp4AdapterResult<()> {
    let mut has_audio = false;
    for track in &moov.tracks {
        if track.mdia.hdlr.handler_type != HandlerType::Audio {
            continue;
        }
        has_audio = true;
        let id = track.tkhd.track_id;
        if track.mdia.minf.stbl.stsd.entries.is_empty() {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {id} has empty stsd"
            )));
        }
        for (slot, entry) in track.mdia.minf.stbl.stsd.entries.iter().enumerate() {
            if !crate::inventory::local_data(track, entry) {
                return Err(Mp4AdapterError::NonLocalData {
                    track_id: id,
                    index: entry.data_reference_index(),
                });
            }
            let inner = if matches!(entry, SampleEntry::Encrypted { .. }) {
                entry.decrypted_inner()?
            } else {
                None
            };
            let target = inner.as_ref().unwrap_or(entry);
            let decoded = match decode_sample_entry(target) {
                Err(
                    error @ (Mp4AdapterError::UnsupportedAudioObjectType { .. }
                    | Mp4AdapterError::UnsupportedEsdsObjectType { .. }),
                ) => return Err(error),
                result => result.ctx(Mp4AdapterError::DecodeDescription, |e| {
                    frame!("mp4.decode_description", description_index = slot + 1)
                        .with_reason(e.diagnostic())
                })?,
            };
            if let Some(expected) = mpeg_audio {
                if inner.is_some()
                    || !matches!(decoded, DecodedTrackConfig::MpegAudio { version, .. } if expected.accepts(version))
                {
                    return Err(Mp4AdapterError::DashAudioDescription {
                        track_id: id,
                        description_index: slot + 1,
                    });
                }
            } else if !matches!(decoded, DecodedTrackConfig::Audio { codec, .. } if supports_cmaf_audio_codec(codec))
            {
                return Err(Mp4AdapterError::UnsupportedCodec(format!(
                    "unsupported CMAF audio description in track {id}"
                )));
            }
        }
    }
    if mpeg_audio.is_some() && !has_audio {
        return Err(Mp4AdapterError::NoSupportedTracks);
    }
    Ok(())
}

#[derive(Default)]
struct TrackFailures {
    first: Option<Mp4AdapterError>,
    skipped: Vec<SkippedTrack>,
}

impl TrackFailures {
    fn record(&mut self, track_id: u32, kind: FragmentTrackKind, error: Mp4AdapterError) {
        let reason = yams_diagnostics::DiagnosticReport::attached_reason(&error).map_or_else(
            || error.diagnostic_or("mp4.decode_track").code(),
            |r| r.code(),
        );
        self.skipped.push(SkippedTrack {
            track_id,
            kind,
            reason,
        });
        self.first.get_or_insert(error);
    }
}

fn decode_subtitle_track(
    trak: &TrackBox,
) -> Mp4AdapterResult<Option<Vec<Option<DecodedTrackConfig>>>> {
    let id = trak.tkhd.track_id;
    if let Some(grouping_type) = unsupported_essential_group(&trak.mdia.minf.stbl.sgpd) {
        return Err(Mp4AdapterError::UnsupportedEssentialGroup {
            track_id: id,
            grouping_type,
        });
    }
    let stsd = &trak.mdia.minf.stbl.stsd;
    if stsd.entries.is_empty() {
        return Err(Mp4AdapterError::InvalidSampleTable(format!(
            "track {id} has empty stsd"
        )));
    }
    let lang = {
        let l = trak.mdia.mdhd.language;
        (l.iter().all(u8::is_ascii_lowercase) && l != *b"und")
            .then(|| String::from_utf8(l.to_vec()).ok())
            .flatten()
    };
    let mut entries = Vec::with_capacity(stsd.entries.len());
    let mut supported = false;
    for entry in &stsd.entries {
        if !crate::inventory::local_data(trak, entry) {
            return Err(Mp4AdapterError::NonLocalData {
                track_id: id,
                index: entry.data_reference_index(),
            });
        }
        // Preserve 1-based `stsd` slot alignment so later supported entries never shift.
        let decoded = decode_subtitle_entry(entry, lang.clone());
        supported |= decoded.is_some();
        entries.push(decoded);
    }
    Ok(supported.then_some(entries))
}

fn select_subtitle_track(
    moov: &MovieBox,
    read_sample_tables: bool,
    failures: &mut TrackFailures,
) -> Mp4AdapterResult<Option<SelectedTrack>> {
    for enabled in [true, false] {
        for trak in &moov.tracks {
            if trak.mdia.hdlr.handler_type != HandlerType::Other(FourCC::SBTL)
                || trak.tkhd.is_enabled() != enabled
            {
                continue;
            }
            let entries = match decode_subtitle_track(trak).ctx(Mp4AdapterError::DecodeTrack, |e| {
                frame!(
                    "mp4.decode_track",
                    track_id = trak.tkhd.track_id,
                    handler = "subtitle",
                    explicit = false
                )
                .with_reason(e.diagnostic())
            }) {
                Ok(Some(entries)) => entries,
                Ok(None) => continue,
                Err(error) => {
                    failures.record(trak.tkhd.track_id, FragmentTrackKind::Subtitle, error);
                    continue;
                }
            };
            return Ok(Some(SelectedTrack::new_subtitle(
                moov,
                trak,
                entries,
                read_sample_tables,
            )?));
        }
    }
    Ok(None)
}

fn select_track(
    moov: &MovieBox,
    desired_handler: HandlerType,
    explicit_id: Option<u32>,
    playback: FileProfile,
    layout: SampleLayout,
    config: &Mp4DemuxConfig,
    failures: &mut TrackFailures,
) -> Mp4AdapterResult<TrackSelection> {
    let tracks = &moov.tracks;
    let label = if desired_handler == HandlerType::Video {
        "video"
    } else {
        "audio"
    };
    let read_sample_tables = layout.reads_tables();
    let alpha = (desired_handler == HandlerType::Video).then(|| moov.av2_alpha());
    let decode = |slot: usize, trak: &TrackBox| {
        let entries = match unsupported_essential_group(&trak.mdia.minf.stbl.sgpd) {
            Some(grouping_type) => Err(Mp4AdapterError::UnsupportedEssentialGroup {
                track_id: trak.tkhd.track_id,
                grouping_type,
            }),
            None if alpha.as_ref().and_then(|a| a.get(slot)).is_some() => {
                Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 alpha requires a verified colour and auxiliary track pair".into(),
                ))
            }
            None => decode_track_stsd_entries(trak, desired_handler, &config.cenc_keys).and_then(
                |descriptions| {
                    let mut constraint = crate::av2::SequenceConstraint::Ordinary;
                    if descriptions
                        .iter()
                        .any(|(d, _, _)| matches!(d, DecodedTrackConfig::Av2 { .. }))
                    {
                        if !playback.av2 {
                            return Err(Mp4AdapterError::MissingAv2Brand);
                        }
                        if playback.cmaf {
                            constraint = crate::av2::SequenceConstraint::Cmaf(None);
                            for (description, _, _) in &descriptions {
                                let DecodedTrackConfig::Av2 { config, .. } = description else {
                                    return Err(Mp4AdapterError::VideoConfigurationChanged);
                                };
                                if let Some(limits) = config.in_band() {
                                    crate::av2::validate_cmaf_limits(
                                        limits.max_profile_idc,
                                        limits.max_level_idx,
                                    )?;
                                }
                                constraint.observe(config.obus())?;
                            }
                        }
                    }
                    Ok((descriptions, constraint))
                },
            ),
        };
        let decoded = match entries {
            Err(err @ Mp4AdapterError::EncryptedTrack { .. }) => Err(err),
            other => other.ctx(Mp4AdapterError::DecodeTrack, |e| {
                frame!(
                    "mp4.decode_track",
                    track_id = trak.tkhd.track_id,
                    handler = label,
                    explicit = explicit_id.is_some()
                )
                .with_reason(e.diagnostic())
            }),
        }?;
        if layout == SampleLayout::Flat && trak.mdia.minf.stbl.stsz.sample_count() == 0 {
            return Err(Mp4AdapterError::EmptyTrack(trak.tkhd.track_id));
        }
        Ok(decoded)
    };
    if let Some(id) = explicit_id {
        let (slot, trak) = tracks
            .iter()
            .enumerate()
            .find(|(_, t)| t.tkhd.track_id == id)
            .ok_or(Mp4AdapterError::TrackNotFound(id))?;
        if trak.mdia.hdlr.handler_type != desired_handler {
            return Err(Mp4AdapterError::TrackHandlerMismatch {
                track_id: id,
                expected: label,
            });
        }
        let (descriptions, constraint) = decode(slot, trak)?;
        return Ok(TrackSelection {
            active: Some(SelectedTrack::new(
                moov,
                trak,
                descriptions,
                constraint,
                config.fallback_constant_iv,
                read_sample_tables,
            )?),
            alternates: VecDeque::new(),
            required: true,
        });
    }

    // Enabled tracks have priority, but each matching candidate gets one attempt.
    let mut selection = TrackSelection::default();
    let kind = match desired_handler {
        HandlerType::Video => FragmentTrackKind::Video,
        HandlerType::Audio => FragmentTrackKind::Audio,
        _ => unreachable!("only audio and video share A/V selection"),
    };
    for enabled in [true, false] {
        for (slot, trak) in tracks.iter().enumerate() {
            if trak.mdia.hdlr.handler_type != desired_handler || trak.tkhd.is_enabled() != enabled {
                continue;
            }
            // A flat track's stbl would already have been consumed by the time
            // a moof was read. Never replace that prefix or skip the alternate's.
            let indexed = read_sample_tables && trak.mdia.minf.stbl.stsz.sample_count() != 0;
            if selection.active.is_some() && indexed {
                continue;
            }
            let (decoded, constraint) = match decode(slot, trak) {
                Ok(decoded) => decoded,
                Err(error) => {
                    failures.record(trak.tkhd.track_id, kind, error);
                    continue;
                }
            };
            let track = SelectedTrack::new(
                moov,
                trak,
                decoded,
                constraint,
                config.fallback_constant_iv,
                read_sample_tables,
            );
            if selection.active.is_none() {
                selection.active = Some(track?);
                if !moov.has_mvex() || indexed {
                    return Ok(selection);
                }
            } else {
                match track {
                    Ok(track) => selection.alternates.push_back(track),
                    Err(error) => failures.record(trak.tkhd.track_id, kind, error),
                }
            }
        }
    }
    Ok(selection)
}

pub fn declared_duration(moov: &MovieBox) -> Option<u64> {
    // mvhd is already expressed on the edited movie timeline. When its
    // duration is unknown, prefer mehd, then use the latest presentation end
    // across all samples (decode order need not match presentation order).
    let known = |version: u8, duration: u64| {
        let unknown = if version == 0 {
            u64::from(u32::MAX)
        } else {
            u64::MAX
        };
        (duration != 0 && duration != unknown).then_some(duration)
    };
    known(moov.mvhd.full_header.version, moov.mvhd.duration).or_else(|| {
        let mehd = moov.mvex.as_ref()?.mehd.as_ref()?;
        known(mehd.full_header.version, mehd.fragment_duration)
    })
}

fn compute_duration_ns(
    moov: &MovieBox,
    tracks: [(Option<&SelectedTrack>, &[IndexedSample]); 2],
) -> Mp4AdapterResult<u64> {
    let end = match declared_duration(moov) {
        Some(ticks) => ticks_to_ns(i128::from(ticks), moov.mvhd.timescale),
        None => {
            let mut end = 0;
            for (track, samples) in tracks {
                let Some(track) = track else { continue };
                let sample_end = samples
                    .iter()
                    .map(|s| s.pts_ns + i128::from(s.duration_ns))
                    .max();
                let track_end = match (sample_end, track.edit_end_ns()) {
                    (Some(a), Some(b)) => a.min(b),
                    (Some(end), None) | (None, Some(end)) => end,
                    // No finite bound for this track at init.
                    (None, None) if moov.has_mvex() => return Ok(0),
                    (None, None) => continue,
                };
                end = end.max(track_end);
            }
            end
        }
    };
    u64::try_from(end).map_err(|_| {
        Mp4AdapterError::InvalidSampleTable("movie duration exceeds u64 nanoseconds".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::CmafSubtitleSegmenter;
    use media_core::SubtitleFormat;
    use mp4_formats::header::BoxHeader;

    #[test]
    fn subtitle_active_slot_skips_unsupported_leading_stsd_entry() {
        let seg =
            CmafSubtitleSegmenter::new(SubtitleFormat::WebVtt, Some("eng".to_owned())).unwrap();
        let init = seg.init_segment().unwrap();
        let ftyp_header = BoxHeader::decode_prefix(init.clone()).unwrap().0;
        let moov_bytes = init
            .slice(ftyp_header.header_size as usize + ftyp_header.payload_size.unwrap() as usize..);
        let moov_header = BoxHeader::decode_prefix(moov_bytes.clone()).unwrap().0;
        let mut moov = MovieBox::decode_exact(moov_bytes.slice(
            moov_header.header_size as usize
                ..moov_header.header_size as usize + moov_header.payload_size.unwrap() as usize,
        ))
        .unwrap();
        let wvtt_entry = moov.tracks[0].mdia.minf.stbl.stsd.entries[0].clone();
        moov.tracks[0].mdia.minf.stbl.stsd.entries = vec![
            SampleEntry::Unknown {
                format: FourCC::new(*b"tx3g"),
                data_reference_index: 1,
                payload: Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 1]),
            },
            wvtt_entry,
        ];
        let trak = &moov.tracks[0];
        let descs = decode_subtitle_track(trak).unwrap().unwrap();
        assert!(descs[0].is_none());
        assert!(descs[1].is_some());
        let selected = SelectedTrack::new_subtitle(&moov, trak, descs, true).unwrap();
        assert_eq!(selected.active_slot, 1);
        assert!(matches!(
            selected.description(),
            DecodedTrackConfig::Subtitle {
                format: SubtitleFormat::WebVtt,
                ..
            }
        ));
    }
}
