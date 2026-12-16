mod boxes;
mod file;
mod fragment;
mod timing;
mod tracks;

pub use boxes::encode_styp_box;
pub use file::Mp4Muxer;
pub(crate) use fragment::{Boundary, FragmentMux, InitKind};
pub(crate) use tracks::{Input, PendingSample, Track, TrackSelection};

use std::io::Write;

use bytes::{Bytes, BytesMut};
use codec_common::{audio::AudioFrameInfo, video::VideoFrameUnit};
use media_core::MediaFrame;
use mp4_formats::boxes::SampleEntry;
use wire_codec::{ByteWriter, NaluPackaging, WireEncodeWith};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    track::{audio_default_sample_ticks, encode_audio_sample_entry},
};

pub(crate) const MOVIE_TIMESCALE: u32 = 1_000;
pub(crate) const VIDEO_TIMESCALE: u32 = 90_000;
pub(crate) const MAX_SAMPLE_STEP_NS: u64 = 500_000_000; // 500ms pre-flush A/V skew threshold
pub(crate) const DEFAULT_FRAGMENT_DURATION_NS: u64 = 2_000_000_000; // 2s
pub(crate) const DEFAULT_MAX_FRAGMENT_DURATION_NS: u64 = 10_000_000_000; // 10s ceiling
pub(crate) const DEFAULT_MAX_FRAGMENT_BYTES: usize = 32 * 1024 * 1024; // 32 MiB ceiling

/// Summary counters produced by [`Mp4Muxer`] or [`Fmp4Muxer`] upon finishing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mp4MuxStats {
    pub video_frames: u64,
    pub audio_frames: u64,
    pub bytes_written: u64,
    pub fragments_written: u64,
}

pub(crate) fn encode_video_sample_payload(payload: &VideoFrameUnit) -> Mp4AdapterResult<Bytes> {
    // Emitted `avcC`/`hvcC` records are always normalized to 4-byte NALU length prefixes.
    let packaging = NaluPackaging::LengthPrefixed { len_bytes: 4 };
    let mut buf = BytesMut::new();
    {
        let mut writer = ByteWriter::new(&mut buf);
        payload.encode_with(&mut writer, packaging)?;
    }
    Ok(buf.freeze())
}

pub(crate) fn build_mux_audio_config(
    config: &codec_common::audio::AudioConfig,
) -> Mp4AdapterResult<MuxAudioConfig> {
    let (entry, timescale) = encode_audio_sample_entry(0, config)?;
    let (default_sample_ticks, is_opus) = audio_default_sample_ticks(config);
    Ok(MuxAudioConfig {
        entry,
        timescale,
        default_sample_ticks,
        is_opus,
    })
}

#[derive(Debug, Clone)]
pub(crate) struct MuxVideoConfig {
    pub(crate) entry: SampleEntry,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) selected_layer: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct MuxAudioConfig {
    pub(crate) entry: SampleEntry,
    pub(crate) timescale: u32,
    pub(crate) default_sample_ticks: u32,
    pub(crate) is_opus: bool,
}

impl MuxAudioConfig {
    /// Trim encoder padding without interpreting a timestamp gap as a longer packet.
    fn sample_ticks(&self, info: &AudioFrameInfo, payload: &[u8]) -> u32 {
        let packet = if self.is_opus {
            codec_opus::packet::OpusPacketSummary::inspect(payload)
                .map(|summary| summary.total_samples_48k())
                .unwrap_or(self.default_sample_ticks)
        } else {
            self.default_sample_ticks
        }
        .max(1);
        info.duration_nano.map_or(packet, |duration| {
            timing::rescale_ns_to_ticks(duration.get(), self.timescale).clamp(1, u64::from(packet))
                as u32
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BufferedSample {
    pub(crate) ingested_at: std::time::Instant,
    pub(crate) dts_ns: u64,
    pub(crate) pts_ns: u64,
    pub(crate) is_sync: bool,
    /// A missing interval cannot be expressed by stretching the previous trun.
    pub(crate) gap_before: bool,
    pub(crate) intrinsic_duration_ticks: Option<u32>,
    pub(crate) payload: Bytes,
}

/// Configuration for streaming non-seekable [`Fmp4Muxer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fmp4MuxConfig {
    /// Target minimum fragment span in nanoseconds (`None` splits at every video keyframe, or
    /// every 2 seconds for audio-only streams).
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
        Self {
            writer,
            config,
            mux: FragmentMux::new(TrackSelection::Configured),
        }
    }

    fn flush_fragment(&mut self, boundary: Boundary) -> Mp4AdapterResult<()> {
        if self.mux.pending_samples() == 0 {
            return Ok(());
        }
        if !self.mux.initialized() {
            let init = self.mux.init(InitKind::Fmp4)?;
            self.writer.write_all(&init)?;
        }
        for fragment in self.mux.flush(boundary)? {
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
            self.config.max_fragment_bytes,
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
