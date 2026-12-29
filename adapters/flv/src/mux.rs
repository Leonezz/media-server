use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    errors::CodecCommonError,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo},
};
use codec_vp8::vpcc::VpCodec;
use flv_formats::tag::{
    FLVTag,
    audio_tag_header::{AudioTagHeader, LegacyAudioTagHeader, SoundFormat},
    enhanced::{
        ex_audio::ex_audio_header::ExAudioTagHeader,
        ex_video::ex_video_header::{ExVideoTagHeader, VideoFourCC, VideoPacketType},
    },
    flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
    flv_tag_header::{FLVTagHeader, FLVTagType},
    on_meta_data::{AudioCodecId, VideoCodecId},
    video_tag_header::{AVCPacketType, CodecID, LegacyVideoTagHeader, VideoTagHeader},
};
use media_core::MediaFrame;
use smallvec::{SmallVec, smallvec};
use wire_codec::{NaluPackaging, WireCodecError, WireEncode, WireEncodeWith};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{FlvAdapterError, FlvAdapterResult, MAX_TAG_DATA_BYTES},
    metadata,
};

/// Output choices made once per delivery. A legacy MP3 viewer can coexist
/// with a FourCC viewer on the same publication.
#[derive(Clone, Copy, Debug)]
pub struct FlvMuxOptions {
    emit_mod_ex: bool,
    pub(super) aac_fourcc: bool,
    pub(super) avc_fourcc: bool,
    enhanced: bool,
    mp3_fourcc: bool,
    ac3: bool,
    eac3: bool,
}

impl FlvMuxOptions {
    pub const STANDARD: Self = Self {
        emit_mod_ex: false,
        aac_fourcc: false,
        avc_fourcc: false,
        enhanced: false,
        mp3_fourcc: false,
        ac3: false,
        eac3: false,
    };

    pub const fn enhanced(emit_mod_ex: bool) -> Self {
        Self::negotiated(emit_mod_ex, true, true, true)
    }

    pub const fn negotiated(emit_mod_ex: bool, mp3_fourcc: bool, ac3: bool, eac3: bool) -> Self {
        Self {
            emit_mod_ex,
            // Select one signaling mode for the whole track, including its
            // metadata, sequence header and samples on integer milliseconds.
            aac_fourcc: emit_mod_ex,
            avc_fourcc: emit_mod_ex,
            enhanced: true,
            mp3_fourcc,
            ac3,
            eac3,
        }
    }

    /// AAC and AVC need a FourCC header to carry ModEx. A viewer may
    /// advertise nano offsets while accepting only a subset of FourCCs.
    pub const fn restrict_fourcc(mut self, aac: bool, avc: bool) -> Self {
        self.aac_fourcc &= aac;
        self.avc_fourcc &= avc;
        self
    }

    pub fn mp3_fourcc(self) -> bool {
        self.mp3_fourcc
    }

    /// The muxer writes only AVC in legacy video tags. Every other codec
    /// needs both Enhanced FLV and a FourCC that the tag writer understands.
    pub fn supports_video(self, codec: VideoCodecCommon) -> bool {
        codec == VideoCodecCommon::AVC
            || (self.enhanced && TryInto::<VideoFourCC>::try_into(codec).is_ok())
    }

    /// Check actual decoder changes and coded frames, independently of
    /// descriptive metadata which can predate the current decoder.
    pub fn unsupported_video(self, frame: &MediaFrame) -> Option<VideoCodecCommon> {
        let codec = match frame {
            MediaFrame::VideoConfig { config, .. } => config.as_ref().into(),
            MediaFrame::Video { frame_info, .. } => frame_info.codec_id,
            _ => return None,
        };
        (!self.supports_video(codec)).then_some(codec)
    }

    pub fn supports_audio(self, codec: AudioCodecCommon) -> bool {
        match codec {
            AudioCodecCommon::OPUS => self.enhanced,
            AudioCodecCommon::AC3 => self.ac3,
            AudioCodecCommon::EAC3 => self.eac3,
            // SoundFormat 14 is selected from a validated MP3 frame at 8 kHz.
            AudioCodecCommon::MP38KHZ => false,
            _ => TryInto::<SoundFormat>::try_into(codec).is_ok(),
        }
    }

    pub(super) fn check_audio(self, codec: AudioCodecCommon) -> FlvAdapterResult<()> {
        if self.supports_audio(codec) {
            Ok(())
        } else {
            Err(FlvAdapterError::UnsupportedAudioCodec(codec))
        }
    }
}

/// File and HTTP delivery share one startup epoch. A timed script can overtake
/// media, and two independent RTP queues can deliver the later track first.
/// Once a coded tag is returned its origin cannot be moved.
#[derive(Debug, Default)]
pub struct FlvOutput {
    mux: FlvMuxState,
    start: FlvStart,
    pending: Vec<(MediaFrame, FLVTag)>,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, Default)]
enum FlvStart {
    #[default]
    Headers,
    AudioConfigured,
    AudioVideo,
    WaitingForAudio,
    WaitingForVideo,
}

impl FlvStart {
    fn waiting(self) -> bool {
        matches!(self, Self::WaitingForAudio | Self::WaitingForVideo)
    }

    // None commits this prefix. Announcing a track in a file header is
    // insufficient. A negotiated pair can be known before either
    // configuration, otherwise both plans must actually have arrived.
    fn defer(self, frame: &MediaFrame, video_configured: bool) -> Option<Self> {
        let both = matches!(self, Self::AudioVideo)
            || (matches!(self, Self::AudioConfigured) && video_configured);
        match (self, frame) {
            (Self::Headers, MediaFrame::AudioConfig { .. }) => Some(Self::AudioConfigured),
            (
                _,
                MediaFrame::AudioConfig { .. }
                | MediaFrame::VideoConfig { .. }
                | MediaFrame::Metadata { .. },
            ) => Some(self),
            _ if earliest_ns(frame) < 1_000_000 => None,
            (_, MediaFrame::Video { .. }) if both => Some(Self::WaitingForAudio),
            (_, MediaFrame::Audio { .. }) if both => Some(Self::WaitingForVideo),
            (Self::WaitingForAudio, MediaFrame::Video { .. })
            | (Self::WaitingForVideo, MediaFrame::Audio { .. }) => Some(self),
            _ => None,
        }
    }
}

fn earliest_ns(frame: &MediaFrame) -> u64 {
    frame
        .get_decode_timestamp_ns()
        .min(frame.get_presentation_timestamp_ns())
}

type OutputTags = SmallVec<[(MediaFrame, FLVTag); 1]>;

impl FlvOutput {
    const MAX_HEADERS: usize = 256;
    const MAX_BYTES: usize = 1024 * 1024;
    // Retained input plus prepared tag data. Reaching the media limit
    // commits the prefix rather than rejecting a legal large keyframe.
    const MAX_MEDIA_BYTES: usize = 8 * 1024 * 1024;

    /// The driver arms one absolute deadline on the transition into
    /// has_pending_media(). Neither new input nor a byte flush renews it.
    pub const COMPANION_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

    /// Choose this only when negotiation confirmed both tracks. Their
    /// sequence headers can arrive on either side of the first coded sample.
    pub fn for_audio_video() -> Self {
        Self {
            start: FlvStart::AudioVideo,
            ..Self::default()
        }
    }

    pub fn has_pending_media(&self) -> bool {
        self.start.waiting()
    }

    /// Return only frames that really emitted a tag. Validate each deferred
    /// frame with the original options and configuration, before retaining it.
    pub fn push(
        &mut self,
        frame: MediaFrame,
        options: FlvMuxOptions,
    ) -> FlvAdapterResult<OutputTags> {
        if matches!(self.mux.flv_origin, Some(FlvOrigin::Timed(_))) {
            return self.emit(frame, options);
        }
        let next = self.start.defer(&frame, self.mux.video.is_some());
        if self.pending.is_empty()
            && !next.is_some_and(FlvStart::waiting)
            && !(frame.is_metadata() && frame.get_decode_timestamp_ns() != 0)
        {
            let tags = self.emit(frame, options)?;
            if let Some(start) = next {
                self.start = start;
            }
            return Ok(tags);
        }

        if matches!(frame, MediaFrame::VideoConfig { .. }) {
            // An invalid or over-budget replacement fences the previous
            // NAL width even when the candidate is discarded.
            self.mux.awaiting_config = true;
        }
        let mut mux = self.mux.clone();
        let clock = OutputClock::Flv {
            origin_ms: earliest_ns(&frame) / 1_000_000,
        };
        let tag = mux.mux_with_clock(&frame, options, clock)?;
        if let Some(tag) = tag {
            let frames = self.pending.len() + 1;
            let bytes = self
                .bytes
                .saturating_add(frame.retained_bytes())
                .saturating_add(size_of::<FLVTag>())
                .saturating_add(tag.tag_header.data_size as usize);
            let Some(start) = next else {
                return self.commit(mux, Some((frame, tag)));
            };
            if start.waiting() {
                if bytes >= Self::MAX_MEDIA_BYTES || frames >= Self::MAX_HEADERS {
                    return self.commit(mux, Some((frame, tag)));
                }
            } else if frames > Self::MAX_HEADERS || bytes > Self::MAX_BYTES {
                return Err(FlvAdapterError::StartupLimit { frames, bytes });
            }
            self.pending.push((frame, tag));
            self.bytes = bytes;
        }
        self.mux = mux;
        if let Some(start) = next {
            self.start = start;
        }
        Ok(SmallVec::new())
    }

    fn emit(&mut self, frame: MediaFrame, options: FlvMuxOptions) -> FlvAdapterResult<OutputTags> {
        match self.mux.mux(&frame, options)? {
            Some(tag) => Ok(smallvec![(frame, tag)]),
            None => Ok(SmallVec::new()),
        }
    }

    /// Commit a silent companion's prefix at its deadline. A script-only
    /// preamble stays deferred until media or clean EOF.
    pub fn flush_media(&mut self) -> FlvAdapterResult<OutputTags> {
        if !self.has_pending_media() {
            return Ok(SmallVec::new());
        }
        self.commit(self.mux.clone(), None)
    }

    /// HTTP also delivers script-only streams at clean EOF.
    pub fn finish(&mut self) -> FlvAdapterResult<OutputTags> {
        if self.pending.is_empty() {
            return Ok(SmallVec::new());
        }
        self.commit(self.mux.clone(), None)
    }

    fn commit(
        &mut self,
        mut mux: FlvMuxState,
        mut last: Option<(MediaFrame, FLVTag)>,
    ) -> FlvAdapterResult<OutputTags> {
        // Headers at zero are untimed, but a zero coded DTS or PTS is real.
        let prefix = self
            .pending
            .iter()
            .chain(last.iter())
            .map(|(frame, _)| frame);
        let first_ns = prefix
            .clone()
            .filter(|f| !f.is_metadata() && !f.is_sequence_header())
            .map(earliest_ns)
            .min();
        let origin_ms = prefix
            .filter(|f| {
                (f.is_sequence_header() || f.is_metadata()) && f.get_decode_timestamp_ns() != 0
            })
            .map(MediaFrame::get_decode_timestamp_ms)
            .chain(first_ns.map(|ns| ns / 1_000_000))
            .chain(match mux.flv_origin {
                Some(FlvOrigin::Configuration(ms)) => Some(ms),
                _ => None,
            })
            .min()
            .expect("a deferred prefix contains a timed script or coded sample");
        let clock = OutputClock::Flv { origin_ms };
        for (frame, tag) in self.pending.iter_mut().chain(last.iter_mut()) {
            let ns = frame.get_decode_timestamp_ns();
            if ns != 0 {
                tag.tag_header.timestamp = clock.wire_ms(ns)?;
            }
        }
        let mut tags = OutputTags::from_vec(std::mem::take(&mut self.pending));
        tags.extend(last);
        if first_ns.is_some() {
            // A live update may overtake an older cached sample. Move only
            // those updates, keeping configurations and coded tags in order.
            // The queue is bounded, and contains no scripts in the usual case.
            for i in (0..tags.len()).rev() {
                let script = &tags[i].0;
                if !script.is_metadata() {
                    continue;
                }
                let at = script.get_decode_timestamp_ns();
                if let Some(delta) = tags[i + 1..].iter().rposition(|(sample, _)| {
                    !sample.is_sequence_header()
                        && !sample.is_metadata()
                        && sample.get_decode_timestamp_ns() < at
                }) {
                    tags[i..=i + 1 + delta].rotate_left(1);
                }
            }
        }
        mux.flv_origin = Some(FlvOrigin::Timed(origin_ms));
        self.mux = mux;
        self.start = FlvStart::Headers;
        self.bytes = 0;
        Ok(tags)
    }
}

/// One output stream has a single active video sequence header. A failed
/// reconfiguration preserves the last committed plan but fences subsequent
/// samples until the publisher identifies their configuration again.
#[derive(Debug, Default, Clone)]
pub struct FlvMuxState {
    video: Option<(VideoCodecCommon, Option<u8>)>,
    awaiting_config: bool,
    inband_audio: Option<AudioConfig>,
    // Per output, shared by all tracks. RTMP messages retain their own epoch.
    flv_origin: Option<FlvOrigin>,
}

#[derive(Debug, Clone, Copy)]
enum FlvOrigin {
    // A sequence header can precede its first sample. Keep this lead-in,
    // but let that sample's signed CTS place presentation before the header.
    Configuration(u64),
    Timed(u64),
}

#[derive(Clone, Copy)]
enum OutputClock {
    Flv { origin_ms: u64 },
    Rtmp,
}

impl OutputClock {
    fn wire_ms(self, dts_ns: u64) -> FlvAdapterResult<u32> {
        let ms = dts_ns / 1_000_000;
        match self {
            Self::Flv { origin_ms } => {
                // A late track can interleave behind another, but cannot
                // move the origin of media already written to this output.
                let relative =
                    ms.checked_sub(origin_ms)
                        .ok_or(FlvAdapterError::BeforeFlvOrigin {
                            timestamp_ms: ms as i64,
                            origin_ms: origin_ms as i64,
                        })?;
                i32::try_from(relative)
                    .map(|ms| ms as u32)
                    .map_err(|source| FlvAdapterError::TimestampOutOfRange {
                        dts_ns,
                        origin_ms,
                        source,
                    })
            }
            // RTMP §4 specifies unsigned 32-bit milliseconds with rollover.
            Self::Rtmp => Ok(ms as u32),
        }
    }
}

impl FlvMuxState {
    /// A valid configuration for a self-describing codec updates the track
    /// without creating a tag, a timestamp or a delivery receipt.
    pub fn mux(
        &mut self,
        frame: &MediaFrame,
        options: FlvMuxOptions,
    ) -> FlvAdapterResult<Option<FLVTag>> {
        // Replay may inject untimed sequence headers and metadata at zero,
        // even after the stream has started. A zero *sample* is timed.
        if frame.get_decode_timestamp_ns() == 0
            && (frame.is_sequence_header() || frame.is_metadata())
        {
            return self.mux_with_clock(frame, options, OutputClock::Flv { origin_ms: 0 });
        }
        let earliest_ms = frame
            .get_decode_timestamp_ms()
            .min(frame.get_presentation_timestamp_ms());
        let origin_ms = match self.flv_origin {
            None => earliest_ms,
            Some(FlvOrigin::Configuration(ms)) => ms.min(earliest_ms),
            Some(FlvOrigin::Timed(ms)) => ms,
        };
        let tag = self.mux_with_clock(frame, options, OutputClock::Flv { origin_ms })?;
        if tag.is_some() && !matches!(self.flv_origin, Some(FlvOrigin::Timed(_))) {
            self.flv_origin = Some(if frame.is_sequence_header() {
                FlvOrigin::Configuration(origin_ms)
            } else {
                // Coded samples and real timed script data fix the output epoch.
                FlvOrigin::Timed(origin_ms)
            });
        }
        Ok(tag)
    }

    /// Package the body for an RTMP message. Its header uses a wrapping
    /// millisecond clock even when the same body also appears in FLV files.
    pub fn mux_rtmp(
        &mut self,
        frame: &MediaFrame,
        options: FlvMuxOptions,
    ) -> FlvAdapterResult<Option<FLVTag>> {
        self.mux_with_clock(frame, options, OutputClock::Rtmp)
    }

    fn mux_with_clock(
        &mut self,
        frame: &MediaFrame,
        options: FlvMuxOptions,
        clock: OutputClock,
    ) -> FlvAdapterResult<Option<FLVTag>> {
        let width = match frame {
            MediaFrame::AudioConfig {
                config,
                audio_format,
                ..
            } => {
                let codec = AudioCodecCommon::from(config.as_ref());
                options.check_audio(codec)?;
                if config.audio_format()? != *audio_format {
                    return Err(FlvAdapterError::AudioConfigMismatch(codec));
                }
                if matches!(
                    config.as_ref(),
                    AudioConfig::Mp3(_)
                        | AudioConfig::Ac3(_)
                        | AudioConfig::Eac3(_)
                        | AudioConfig::G711(_)
                ) {
                    self.inband_audio = Some(config.as_ref().clone());
                    return Ok(None);
                }
                let (tag, _) = encode_frame(frame, 4, options, None, clock)?;
                self.inband_audio = None;
                return Ok(Some(tag));
            }
            MediaFrame::Audio { frame_info, .. }
                if matches!(
                    frame_info.codec_id,
                    AudioCodecCommon::MP3 | AudioCodecCommon::AC3 | AudioCodecCommon::EAC3
                ) =>
            {
                options.check_audio(frame_info.codec_id)?;
                let Some(config) = &self.inband_audio else {
                    return Err(FlvAdapterError::AudioConfigMismatch(frame_info.codec_id));
                };
                return encode_frame(frame, 4, options, Some(config), clock)
                    .map(|(tag, _)| Some(tag));
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.awaiting_config = true;
                let (tag, width) = encode_frame(frame, 4, options, None, clock)?;
                self.video = Some((config.as_ref().into(), width));
                self.awaiting_config = false;
                return Ok(Some(tag));
            }
            MediaFrame::Video { frame_info, .. } => {
                let codec = frame_info.codec_id;
                if self.awaiting_config || self.video.is_some_and(|(active, _)| active != codec) {
                    return Err(FlvAdapterError::VideoConfigRequired {
                        codec,
                        configured: self.video.map(|(active, _)| active),
                        track_id: None,
                    });
                }
                match codec {
                    VideoCodecCommon::AVC | VideoCodecCommon::HEVC => self
                        .video
                        .and_then(|(_, width)| width)
                        .ok_or(FlvAdapterError::MissingNaluLength(codec))?,
                    _ => 4,
                }
            }
            _ => 4,
        };
        encode_frame(frame, width, options, None, clock).map(|(tag, _)| Some(tag))
    }
}

pub fn media_frame_to_flv_tag(
    frame: &MediaFrame,
    nalu_size_length: u8,
) -> FlvAdapterResult<FLVTag> {
    media_frame_to_flv_tag_with_options(frame, nalu_size_length, FlvMuxOptions::enhanced(true))
}

pub fn media_frame_to_flv_tag_with_options(
    frame: &MediaFrame,
    nalu_size_length: u8,
    options: FlvMuxOptions,
) -> FlvAdapterResult<FLVTag> {
    // Standalone tags already use the caller's file coordinates.
    encode_frame(
        frame,
        nalu_size_length,
        options,
        None,
        OutputClock::Flv { origin_ms: 0 },
    )
    .map(|(tag, _)| tag)
}

// The new width is returned by the exact record serialized into the tag.
fn encode_frame(
    frame: &MediaFrame,
    nalu_size_length: u8,
    options: FlvMuxOptions,
    active_audio: Option<&AudioConfig>,
    clock: OutputClock,
) -> FlvAdapterResult<(FLVTag, Option<u8>)> {
    if !matches!(nalu_size_length, 1 | 2 | 4) {
        return Err(FlvAdapterError::InvalidNaluWidth(nalu_size_length));
    }
    let dts_ns = frame.get_decode_timestamp_ns();
    let timestamp = clock.wire_ms(dts_ns)?;
    let fraction = (dts_ns % 1_000_000) as u32;
    let mod_ex = (options.emit_mod_ex && fraction > 0).then_some(fraction);

    let mut declared_width = None;
    let body = match frame {
        MediaFrame::Audio {
            frame_info,
            payload,
        } => {
            let codec = frame_info.codec_id;
            let header = audio_header(frame_info, mod_ex, options)?;
            if matches!(
                codec,
                AudioCodecCommon::MP3 | AudioCodecCommon::AC3 | AudioCodecCommon::EAC3
            ) {
                let actual = AudioConfig::from_inband_frame(codec, payload.clone()).ctx(
                    FlvAdapterError::DecodeAudioConfig,
                    |err| {
                        frame!(
                            "flv.validate_audio_sample",
                            dts_ns,
                            codec = codec.get_codec_name(),
                            bytes = payload.len()
                        )
                        .with_reason(err.diagnostic())
                    },
                )?;
                if frame_info.frame_type != FrameType::CodedFrames
                    || actual.audio_format()? != frame_info.format
                    || active_audio.is_some_and(|active| !active.matches_inband(&actual))
                {
                    return Err(FlvAdapterError::AudioConfigMismatch(codec));
                }
            }
            FLVTagBody::Audio {
                header,
                body: payload.clone(),
            }
        }
        MediaFrame::AudioConfig {
            audio_format,
            config,
            ..
        } => {
            let frame_info = AudioFrameInfo::new(
                config.as_ref().into(),
                FrameType::SequenceStart,
                audio_format.sample_rate,
                audio_format.sample_format,
                audio_format.channels,
                dts_ns,
            );
            FLVTagBody::Audio {
                header: audio_header(&frame_info, mod_ex, options)?,
                body: match config.as_ref() {
                    AudioConfig::AAC(asc) if asc.audio_object_type.is_aac_core() => {
                        asc.to_bytes()?
                    }
                    AudioConfig::AAC(_)
                    | AudioConfig::Mp3(_)
                    | AudioConfig::Ac3(_)
                    | AudioConfig::Eac3(_)
                    | AudioConfig::G711(_)
                    | AudioConfig::G722(_) => {
                        return Err(FlvAdapterError::UnsupportedAudioConfig(frame_info.codec_id));
                    }
                    AudioConfig::Opus(opus) => opus.to_opus_head()?.encode_to_bytes()?,
                },
            }
        }
        MediaFrame::Video {
            frame_info,
            payload,
        } => {
            if payload.codec_id() != frame_info.codec_id {
                return Err(FlvAdapterError::VideoCodecMismatch {
                    declared: frame_info.codec_id,
                    actual: payload.codec_id(),
                });
            }
            let header = video_header(frame_info, mod_ex, options)?;
            if let OutputClock::Flv { origin_ms } = clock
                && matches!(
                    frame_info.codec_id,
                    VideoCodecCommon::AVC | VideoCodecCommon::HEVC
                )
                && frame_info.timestamp.pts_ms() < origin_ms
            {
                let cts_ms =
                    frame_info.timestamp.pts_ms() as i64 - frame_info.timestamp.dts_ms() as i64;
                return Err(FlvAdapterError::PresentationTimeOutOfRange {
                    track_id: 0,
                    dts_ns: dts_ns - origin_ms * 1_000_000,
                    offset_ns: cts_ms * 1_000_000,
                });
            }
            let bytes = payload.bytes_cnt(nalu_size_length as usize);
            if bytes > MAX_TAG_DATA_BYTES {
                return Err(FlvAdapterError::TagTooLarge {
                    tag_type: FLVTagType::Video,
                    bytes,
                });
            }
            let encoded = payload.encode_with_to_bytes(NaluPackaging::LengthPrefixed {
                len_bytes: nalu_size_length,
            });
            // Only the length-prefix preflight can reject a NAL without
            // invalidating the active plan. Nested codec errors stay fatal.
            let operation = match &encoded {
                Err(CodecCommonError::Wire(WireCodecError::LengthOverflow { .. })) => {
                    FlvAdapterError::NaluTooLarge
                }
                _ => FlvAdapterError::EncodeVideo,
            };
            let body = encoded.ctx(operation, |err| {
                frame!(
                    "flv.encode_video",
                    dts_ns,
                    len_bytes = nalu_size_length,
                    codec = frame_info.codec_id.get_codec_name()
                )
                .with_reason(err.diagnostic())
            })?;
            FLVTagBody::Video { header, body }
        }
        MediaFrame::VideoConfig { config, .. } => {
            let (body, width) = video_config(config, dts_ns, mod_ex, options).ctx(
                FlvAdapterError::EncodeVideoConfig,
                |error| {
                    frame!(
                        "flv.encode_video_config",
                        dts_ns,
                        codec = VideoCodecCommon::from(config.as_ref()).get_codec_name()
                    )
                    .with_reason(error.diagnostic())
                },
            )?;
            declared_width = width;
            body
        }
        MediaFrame::Metadata { metadata, .. } => FLVTagBody::Script {
            value: metadata::encode_script(metadata, options)?,
        },
    };
    Ok((build_tag(timestamp, body)?, declared_width))
}

fn audio_header(
    info: &AudioFrameInfo,
    mod_ex: Option<u32>,
    options: FlvMuxOptions,
) -> FlvAdapterResult<AudioTagHeader> {
    options.check_audio(info.codec_id)?;
    match metadata::audio_id(
        info.codec_id,
        Some(info.format.sample_rate.as_hz()),
        options,
    )? {
        AudioCodecId::Legacy(sound_format) => {
            let mut header = LegacyAudioTagHeader::try_from(info)?;
            header.sound_format = sound_format;
            Ok(AudioTagHeader::Legacy(header))
        }
        AudioCodecId::FourCC(codec) => Ok(AudioTagHeader::Enhanced(
            ExAudioTagHeader::single_track(info.frame_type.try_into()?, codec, mod_ex),
        )),
    }
}

fn video_header(
    info: &VideoFrameInfo,
    mod_ex: Option<u32>,
    options: FlvMuxOptions,
) -> FlvAdapterResult<VideoTagHeader> {
    // Both values are u64 nanoseconds divided by 1_000_000, so even
    // the largest possible signed difference fits in i64 milliseconds.
    let cts_ms = info.timestamp.pts_ms() as i64 - info.timestamp.dts_ms() as i64;
    if !(-8_388_608..=8_388_607).contains(&cts_ms) {
        return Err(FlvAdapterError::CompositionTimeOutOfRange { cts_ms });
    }
    let cts_ms = cts_ms as i32;
    let VideoCodecId::FourCC(fourcc) = metadata::video_id(info.codec_id, options)? else {
        return Ok(VideoTagHeader::Legacy(LegacyVideoTagHeader {
            codec_id: CodecID::AVC,
            frame_type: info.frame_type.into(),
            video_command: None,
            avc_packet_type: Some(match info.frame_type {
                FrameType::SequenceStart => AVCPacketType::SequenceHeader,
                FrameType::SequenceEnd => AVCPacketType::EndOfSequence,
                FrameType::KeyFrame | FrameType::CodedFrames => AVCPacketType::NALU,
            }),
            composition_time: Some(cts_ms),
        }));
    };
    let (packet_type, composition_time) = match info.frame_type {
        FrameType::SequenceStart => (VideoPacketType::SequenceStart, None),
        FrameType::SequenceEnd => (VideoPacketType::SequenceEnd, None),
        FrameType::CodedFrames | FrameType::KeyFrame => match fourcc {
            VideoFourCC::AVC | VideoFourCC::HEVC if cts_ms == 0 => {
                (VideoPacketType::CodedFramesX, None)
            }
            VideoFourCC::AVC | VideoFourCC::HEVC => (VideoPacketType::CodedFrames, Some(cts_ms)),
            VideoFourCC::VP8 | VideoFourCC::VP9 | VideoFourCC::AV1 => {
                (VideoPacketType::CodedFrames, None)
            }
        },
    };
    Ok(VideoTagHeader::Enhanced(
        ExVideoTagHeader::try_single_track(
            info.frame_type.into(),
            packet_type,
            fourcc,
            composition_time,
            mod_ex,
        )?,
    ))
}

fn video_config(
    config: &VideoConfig,
    dts_ns: u64,
    mod_ex: Option<u32>,
    options: FlvMuxOptions,
) -> FlvAdapterResult<(FLVTagBody, Option<u8>)> {
    config.validate_parameter_sets()?;
    let frame_info = VideoFrameInfo::new(
        config.into(),
        FrameType::SequenceStart,
        MediaFrameTimestamp::with_timestamp_nano(dts_ns),
    );
    let header = video_header(&frame_info, mod_ex, options)?;
    let missing = || FlvAdapterError::MissingDecoderRecord(frame_info.codec_id);
    let (body, width) = match config {
        VideoConfig::H264(cfg) => {
            let record = cfg
                .avc_decoder_configuration_record
                .as_ref()
                .ok_or_else(missing)?;
            (
                record.encode_to_bytes()?,
                Some(record.length_size_minus_one + 1),
            )
        }
        VideoConfig::Hevc(cfg) => {
            let record = cfg.to_or_get_hvcc()?.ok_or_else(missing)?;
            (
                record.encode_to_bytes()?,
                Some(record.length_size.byte_len()),
            )
        }
        VideoConfig::Av1(cfg) => (cfg.av1c.encode_to_bytes()?, None),
        VideoConfig::Vp8(cfg) => (cfg.vpcc.encode_vpcc(VpCodec::Vp8)?, None),
        VideoConfig::Vp9(cfg) => (cfg.vpcc.encode_vpcc(VpCodec::Vp9)?, None),
        VideoConfig::Vvc(_) | VideoConfig::Av2(_) => {
            return Err(FlvAdapterError::UnsupportedVideoConfig(frame_info.codec_id));
        }
    };
    Ok((FLVTagBody::Video { header, body }, width))
}

fn build_tag(timestamp: u32, body: FLVTagBody) -> FlvAdapterResult<FLVTag> {
    let (tag_type, size) = match &body {
        FLVTagBody::Audio { header, body } => {
            let len = match header {
                AudioTagHeader::Legacy(h) => h.encoded_len(),
                AudioTagHeader::Enhanced(h) => h.encoded_len()?,
            };
            (FLVTagType::Audio, len + body.len())
        }
        FLVTagBody::Video { header, body } => {
            let len = match header {
                VideoTagHeader::Legacy(h) => h.encoded_len(),
                VideoTagHeader::Enhanced(h) => h.encoded_len()?,
            };
            (FLVTagType::Video, len + body.len())
        }
        FLVTagBody::Script { value } => (
            FLVTagType::Script,
            value
                .iter()
                .map(amf_formats::amf0::Value::encoded_len)
                .sum(),
        ),
    };
    if size > MAX_TAG_DATA_BYTES {
        return Err(FlvAdapterError::TagTooLarge {
            tag_type,
            bytes: size,
        });
    }
    let data_size = size as u32;
    Ok(FLVTag {
        tag_header: FLVTagHeader {
            tag_type,
            data_size,
            timestamp,
            filter_enabled: false,
        },
        body_with_filter: FLVTagBodyWithFilter { filter: None, body },
    })
}
