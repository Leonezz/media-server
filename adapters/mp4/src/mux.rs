mod av2;
pub(crate) mod boxes;
mod file;
mod fragment;
mod timing;
mod tracks;
mod visual;

pub use av2::{
    Av2AlphaEntry, Av2FileRemuxEntry, Av2FileValidator, Av2PairSample, Av2PairValidator,
    Av2RemuxClock, Av2RemuxEntry, Av2VideoValidator,
};
pub use boxes::{encode_isoff_styp_box, encode_styp_box};
pub use file::{Mp4Muxer, RemuxSample, VideoPresentation};
pub(crate) use fragment::{Boundary, FragmentMux, InitKind, PreparedInit};
pub use timing::{RemuxAudioStart, VideoClipTiming, VideoSourceClock};
pub(crate) use tracks::{Input, PendingSample, Track, TrackSelection};

use std::{
    io::Write,
    num::{NonZeroU8, NonZeroU32},
    sync::Arc,
};

use bytes::{Bytes, BytesMut};
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    errors::CodecCommonError,
    video::{VideoCodecCommon, VideoFrameUnit},
};
use codec_mp3::Mp3Frame;
use codec_opus::access_unit::OpusAccessUnit;
use media_core::MediaFrame;
use mp4_formats::boxes::{Av2SampleEntryKind, SampleEntry};
use wire_codec::{ByteWriter, NaluPackaging, WireDecode, WireEncodeWith};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::{audio_default_sample_ticks, encode_audio_entry_with_layout, mp4_audio_config},
};

pub(crate) const MOVIE_TIMESCALE: u32 = 1_000;
pub(crate) const VIDEO_TIMESCALE: u32 = 90_000;
pub(crate) const DEFAULT_FRAGMENT_DURATION_NS: u64 = 2_000_000_000; // 2s
pub(crate) const DEFAULT_MAX_FRAGMENT_DURATION_NS: u64 = 10_000_000_000; // 10s ceiling
pub(crate) const DEFAULT_MAX_FRAGMENT_BYTES: usize = 32 * 1024 * 1024; // 32 MiB ceiling

/// One selection drives audio admission, initialization and segment brands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SegmentProfile {
    Cmaf,
    IsoffLive,
}

impl SegmentProfile {
    fn supports_audio(self, codec: AudioCodecCommon) -> bool {
        match self {
            Self::Cmaf => crate::track::supports_cmaf_audio_codec(codec),
            Self::IsoffLive => crate::track::supports_isoff_live_audio_codec(codec),
        }
    }

    pub(crate) fn styp(self) -> Mp4AdapterResult<Bytes> {
        match self {
            Self::Cmaf => encode_styp_box(),
            Self::IsoffLive => encode_isoff_styp_box(),
        }
    }
}

/// Summary counters produced by [`Mp4Muxer`] or [`Fmp4Muxer`] upon finishing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mp4MuxStats {
    pub video_frames: u64,
    pub audio_frames: u64,
    pub bytes_written: u64,
    pub fragments_written: u64,
}

fn require_codec<C: PartialEq + std::fmt::Debug>(expected: C, actual: C) -> Mp4AdapterResult<()> {
    if expected != actual {
        return Err(Mp4AdapterError::UnsupportedCodec(format!(
            "MP4 track expects {expected:?}, received {actual:?}"
        )));
    }
    Ok(())
}

fn validate_video_sample_codec(
    codec: VideoCodecCommon,
    payload: &VideoFrameUnit,
) -> Mp4AdapterResult<()> {
    require_codec(codec, payload.codec_id())?;
    if !crate::track::supports_video_codec(codec) {
        return Err(Mp4AdapterError::UnsupportedCodec(
            codec.get_codec_name().into(),
        ));
    }
    Ok(())
}

fn encode_video_sample_payload(
    codec: VideoCodecCommon,
    payload: &VideoFrameUnit,
) -> Mp4AdapterResult<Bytes> {
    validate_video_sample_codec(codec, payload)?;
    if let VideoFrameUnit::Vp8 { frame } = payload {
        crate::track::validate_vp8_sample(frame)?;
        return Ok(frame.clone());
    }
    // Emitted `avcC`/`hvcC` records are always normalized to 4-byte NALU length prefixes.
    let packaging = NaluPackaging::LengthPrefixed { len_bytes: 4 };
    let mut buf = BytesMut::new();
    {
        let mut writer = ByteWriter::new(&mut buf);
        payload.encode_with(&mut writer, packaging)?;
    }
    Ok(buf.freeze())
}

pub(crate) fn build_mux_audio_config(config: &AudioConfig) -> Mp4AdapterResult<MuxAudioConfig> {
    let config = mp4_audio_config(config);
    let (entry, timescale, opus_streams) = encode_audio_entry_with_layout(&config)?;
    Ok(MuxAudioConfig {
        codec: AudioCodecCommon::from(config.as_ref()),
        entry,
        timescale,
        default_sample_ticks: audio_default_sample_ticks(&config),
        config: Arc::new(config.into_owned()),
        opus_streams,
    })
}

#[derive(Debug, Clone)]
pub(crate) struct MuxVideoConfig {
    pub(crate) codec: VideoCodecCommon,
    pub(crate) entry: SampleEntry,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) selected_layer: Option<String>,
    pub(crate) cenc_params: Option<crate::cenc::CencVideoParams>,
}

#[derive(Debug, Clone)]
pub(crate) struct MuxAudioConfig {
    pub(crate) config: Arc<AudioConfig>,
    pub(crate) codec: AudioCodecCommon,
    pub(crate) entry: SampleEntry,
    pub(crate) timescale: NonZeroU32,
    pub(crate) default_sample_ticks: u32,
    opus_streams: Option<NonZeroU8>,
}

struct ValidatedAudioSample {
    ticks: u32,
    is_sync: bool,
    /// Prepared only on a rising E-AC-3 peak. Commit with the sample,
    /// never from a failed validation or a rejected pending frame.
    raised_peak: Option<Box<MuxAudioConfig>>,
}

impl MuxAudioConfig {
    fn covers(&self, next: &Self) -> bool {
        self.timescale == next.timescale
            && match (self.config.as_ref(), next.config.as_ref()) {
                (AudioConfig::Eac3(current), AudioConfig::Eac3(other)) => {
                    current.covers_declaration(other)
                }
                _ => self.entry == next.entry,
            }
    }

    /// Derive duration and sync flags from the same validated access unit.
    fn validate_sample(&self, payload: &Bytes) -> Mp4AdapterResult<ValidatedAudioSample> {
        let mut sample = ValidatedAudioSample {
            ticks: self.default_sample_ticks,
            is_sync: true,
            raised_peak: None,
        };
        let mismatch = || Mp4AdapterError::AudioConfigMismatch {
            codec: self.codec.get_codec_name(),
        };
        match self.config.as_ref() {
            AudioConfig::Mp3(config) => {
                let frame =
                    Mp3Frame::decode_exact(payload.clone()).map_err(CodecCommonError::from)?;
                if frame.config() != *config {
                    return Err(mismatch());
                }
                // A Layer III frame can borrow its main data from earlier
                // frames even when it starts on a complete sample boundary.
                sample.is_sync = frame.side_info.main_data_begin == 0;
            }
            AudioConfig::Ac3(_) => {
                let actual = AudioConfig::from_inband_frame(self.codec, payload.clone())?;
                if !self.config.same_stream_config(&actual) {
                    return Err(mismatch());
                }
            }
            AudioConfig::Eac3(cfg) => {
                let packet = crate::track::validate_eac3_sample(cfg, payload)?;
                if let Some(next) = cfg.raised_peak_for(&packet)? {
                    sample.raised_peak =
                        Some(Box::new(build_mux_audio_config(&AudioConfig::Eac3(next))?));
                }
            }
            _ => {
                if let Some(streams) = self.opus_streams {
                    sample.ticks = OpusAccessUnit::samples_48k(payload, streams)?;
                }
            }
        }
        Ok(sample)
    }

    fn audio_edit(&self, info: &AudioFrameInfo) -> Mp4AdapterResult<Option<timing::AudioEdit>> {
        let Some(window) = info.presentation else {
            return Ok(None);
        };
        if self.codec == AudioCodecCommon::OPUS
            || info.format.sample_rate.as_hz() != self.timescale.get()
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "audio presentation requires a matching non-Opus sample clock".into(),
            ));
        }
        let media_time = i64::try_from(window.skip_samples).map_err(|_| {
            Mp4AdapterError::InvalidSampleTable("audio priming exceeds i64 ticks".into())
        })?;
        Ok(Some(timing::AudioEdit {
            media_time,
            skip_ns: timing::rescale_signed_ticks_to_ns(i128::from(media_time), self.timescale)?,
            duration: window.play_samples,
        }))
    }

    /// Trim encoder padding without interpreting a timestamp gap as a longer packet.
    fn sample_ticks(&self, info: &AudioFrameInfo, packet: u32) -> u32 {
        timing::audio_sample_ticks(self.codec, self.timescale, info.duration_nano, packet)
    }
}

/// Presentation span of one audio sample at an MP4 cut. RTP frames often
/// lack a duration, and a gap before the next timestamp is not part of this
/// sample. In particular, a 48 kHz Opus access unit need not last 20 ms.
pub fn audio_sample_duration_ns(
    config: &AudioConfig,
    info: &AudioFrameInfo,
    payload: &Bytes,
) -> Mp4AdapterResult<u64> {
    require_codec(AudioCodecCommon::from(config), info.codec_id)?;
    if let Some(duration) = info.duration_nano {
        return Ok(duration.get());
    }
    let ticks = match config {
        AudioConfig::Opus(opus) => {
            let streams = opus.to_opus_head()?.channel_mapping.stream_count();
            OpusAccessUnit::samples_48k(payload, streams)?
        }
        _ => audio_default_sample_ticks(config),
    };
    Ok(timing::rescale_ticks_to_ns(
        ticks.into(),
        config.audio_format()?.sample_rate.as_hz(),
    ))
}

#[derive(Debug, Clone, Copy)]
enum BufferedDuration {
    /// Only the last sample of a continuous run can use this hint.
    Video(Option<timing::VideoDuration>),
    /// An audio packet occupies its native ticks even with lookahead.
    Audio(u32),
}

#[derive(Debug, Clone)]
pub(crate) struct BufferedSample {
    pub(crate) ingested_at: std::time::Instant,
    pub(crate) dts_ns: u64,
    /// Presentation can precede the common origin when a track is rebased.
    pub(crate) pts_ns: i128,
    pub(crate) is_sync: bool,
    /// A missing interval cannot be expressed by stretching the previous trun.
    pub(crate) gap_before: bool,
    duration: BufferedDuration,
    pub(crate) payload: Bytes,
}

/// AV2-ISOBMFF §2.1. Preserve the presentation instant of each TU on
/// the same grid as its decode timestamp, including across fragment cuts.
/// Other codecs retain their existing relative-offset convention.
#[derive(Clone, Copy)]
enum VideoComposition {
    Av2 { origin_ns: u64 },
    Relative,
}

impl VideoComposition {
    fn new(codec: VideoCodecCommon, origin_ns: u64) -> Self {
        match codec {
            VideoCodecCommon::AV2 => Self::Av2 { origin_ns },
            _ => Self::Relative,
        }
    }

    fn offset(self, dts_ns: u64, pts_ns: i128) -> i64 {
        let tick = |ns| timing::rescale_signed_ns_to_ticks(ns, VIDEO_TIMESCALE);
        let dts_ns = i128::from(dts_ns);
        match self {
            Self::Av2 { origin_ns } => {
                let origin = i128::from(origin_ns);
                tick(pts_ns - origin) - tick(dts_ns - origin)
            }
            Self::Relative => tick(pts_ns - dts_ns),
        }
    }

    fn checked_offset(self, dts_ns: u64, pts_ns: i128) -> Mp4AdapterResult<i64> {
        let offset = self.offset(dts_ns, pts_ns);
        // ISO/IEC 14496-12 §§8.6.1.1 and 8.8.8. Unlike ctts, a trun has
        // no final shift that could move a visible TU off this marker.
        if matches!(self, Self::Av2 { .. })
            && offset == crate::timeline::VideoEdit::NON_OUTPUT_OFFSET
        {
            return Err(Mp4AdapterError::InvalidFragment(
                "AV2 output would use the trun non-output marker".into(),
            ));
        }
        if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&offset) {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "video composition offset {offset} does not fit ISO BMFF trun"
            )));
        }
        Ok(offset)
    }
}

/// Configuration for streaming non-seekable [`Fmp4Muxer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fmp4MuxConfig {
    /// Target minimum span in nanoseconds. Once configured tracks have started,
    /// `None` splits at each video keyframe or every two seconds for audio only.
    /// The first fragment can wait for audio priming up to the hard limits.
    pub fragment_duration_ns: Option<u64>,
    /// Maximum fragment duration ceiling in nanoseconds before force-flushing a non-keyframe fragment.
    pub max_fragment_duration_ns: u64,
    /// Maximum buffered payload bytes per fragment before force-flushing.
    pub max_fragment_bytes: usize,
}

impl Default for Fmp4MuxConfig {
    fn default() -> Self {
        Self {
            fragment_duration_ns: None,
            max_fragment_duration_ns: DEFAULT_MAX_FRAGMENT_DURATION_NS,
            max_fragment_bytes: DEFAULT_MAX_FRAGMENT_BYTES,
        }
    }
}

/// Streaming non-seekable fragmented MP4 (fMP4 / ISO 14496-12 §8.8) muxer.
///
/// Buffers incoming frames until the initialization tracks (`ftyp` + `moov`/`mvex`) are established,
/// then emits self-contained `[moof][mdat]` fragments on keyframes (or duration thresholds) without
/// requiring seekability — suitable for both files and stdout (`-`).
pub struct Fmp4Muxer<W: Write> {
    writer: W,
    config: Fmp4MuxConfig,
    mux: FragmentMux,
}

impl<W: Write> Fmp4Muxer<W> {
    pub fn new(writer: W, config: Fmp4MuxConfig) -> Self {
        Self::new_with_av2_entry(writer, config, Av2SampleEntryKind::Av02)
    }

    /// Select the AV2-ISOBMFF draft binding for fragmented file output.
    /// Live and CMAF muxers negotiate their profiles independently.
    pub fn new_with_av2_entry(writer: W, config: Fmp4MuxConfig, kind: Av2SampleEntryKind) -> Self {
        Self {
            writer,
            config,
            mux: FragmentMux::new(
                TrackSelection::Configured {
                    expect_audio: false,
                },
                config.max_fragment_bytes,
                InitKind::Fmp4(kind),
            ),
        }
    }

    /// A negotiated audio track can precede its first configuration record.
    /// Postpone soft keyframe cuts until its first sample. The original byte
    /// and duration ceilings and explicit end of input still take priority.
    pub fn with_expected_audio(mut self) -> Self {
        self.mux.selection = TrackSelection::Configured { expect_audio: true };
        self
    }

    fn flush_fragment(&mut self, boundary: Boundary<'_>) -> Mp4AdapterResult<()> {
        if self.mux.pending_samples() == 0 {
            return Ok(());
        }
        let prepared_init = (!self.mux.initialized())
            .then(|| self.mux.prepare_init(boundary.raised_peak))
            .transpose()?;
        let fragments = self.mux.flush_with_init(prepared_init.as_ref(), boundary)?;
        if let Some(init) = prepared_init {
            self.writer.write_all(&init.bytes)?;
        }
        for fragment in fragments {
            self.writer.write_all(&fragment.bytes)?;
            self.writer.flush()?;
        }
        Ok(())
    }

    /// Push one [`MediaFrame`] into the fragmented MP4 muxer.
    pub fn write_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<()> {
        let Input::Sample(next) = self.mux.select(frame)? else {
            return Ok(());
        };
        let target = self.config.fragment_duration_ns;
        if self.mux.should_split(
            &next,
            Some(target.unwrap_or(0)),
            target.unwrap_or(DEFAULT_FRAGMENT_DURATION_NS),
            self.config.max_fragment_duration_ns,
        ) {
            self.flush_fragment(Boundary::before(&next))?;
        }
        self.mux.push(next);
        Ok(())
    }

    /// Flush any remaining buffered samples as a final `[moof][mdat]` fragment.
    pub fn finish(mut self) -> Mp4AdapterResult<Mp4MuxStats> {
        self.flush_fragment(Boundary::default())?;
        if !self.mux.initialized() {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        self.writer.flush()?;
        Ok(self.mux.stats)
    }
}
