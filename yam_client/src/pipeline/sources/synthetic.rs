use std::{
    f64::consts::TAU,
    num::NonZeroU32,
    time::{Duration, Instant},
};

use bytes::Bytes;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, G711Config,
        G722Config, OpusConfig, SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_g711::{linear_to_alaw, linear_to_mulaw};
use codec_g722::G722Encoder;
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use media_core::MediaFrame;
use openh264::{
    OpenH264API,
    encoder::{
        BitRate, Encoder as H264Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile,
    },
    formats::YUVSlices,
};
use openh264_sys2::{ENCODER_OPTION_TRACE_LEVEL, WELS_LOG_QUIET, cmResultSuccess};
use opus::{Application, Bitrate as OpusBitrate, Channels as OpusChannels, Encoder as OpusEncoder};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wire_codec::{WireDecode, nalu::split_annexb_nalus};

use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    cli::{SimulcastSpec, SyntheticArgs, SyntheticAudioChoice, SyntheticVideoChoice},
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceCapabilities, SourceReport},
};

const OPUS_SAMPLE_RATE: u32 = 48_000;
const OPUS_CHANNELS: usize = 2;
const OPUS_FRAME_SAMPLES: usize = 960; // 20ms at 48kHz
const G711_SAMPLE_RATE: u32 = 8_000;
const G711_FRAME_SAMPLES: usize = 160; // 20ms at 8kHz
const G722_SAMPLE_RATE: u32 = 16_000;
const G722_FRAME_SAMPLES: usize = 320; // 20ms at 16kHz
const AUDIO_FRAME_NS: u64 = 20_000_000;

enum SyntheticAudioEncoder {
    Opus {
        encoder: OpusEncoder,
        pcm: Vec<i16>,
        out: Box<[u8; 1500]>,
    },
    Pcmu {
        pcm: Vec<i16>,
        out: Vec<u8>,
    },
    Pcma {
        pcm: Vec<i16>,
        out: Vec<u8>,
    },
    G722 {
        encoder: Box<G722Encoder>,
        pcm: Vec<i16>,
        out: Vec<u8>,
    },
}

impl SyntheticAudioEncoder {
    fn open(choice: SyntheticAudioChoice) -> ClientResult<Option<Self>> {
        match choice {
            SyntheticAudioChoice::None => Ok(None),
            SyntheticAudioChoice::Opus => {
                let mut encoder =
                    OpusEncoder::new(OPUS_SAMPLE_RATE, OpusChannels::Stereo, Application::Audio)
                        .ctx(ClientError::AudioEncoder, |error| {
                            frame!("client.open_opus", sample_rate = OPUS_SAMPLE_RATE)
                                .with_reason(reason!("opus.open", status = error.code() as i32))
                        })?;
                encoder.set_bitrate(OpusBitrate::Bits(64_000)).ctx(
                    ClientError::AudioEncoder,
                    |error| {
                        frame!("client.configure_opus", bitrate = 64_000)
                            .with_reason(reason!("opus.configure", status = error.code() as i32))
                    },
                )?;
                Ok(Some(Self::Opus {
                    encoder,
                    pcm: vec![0i16; OPUS_FRAME_SAMPLES * OPUS_CHANNELS],
                    out: Box::new([0u8; 1500]),
                }))
            }
            SyntheticAudioChoice::Pcmu => Ok(Some(Self::Pcmu {
                pcm: vec![0i16; G711_FRAME_SAMPLES],
                out: Vec::with_capacity(G711_FRAME_SAMPLES),
            })),
            SyntheticAudioChoice::Pcma => Ok(Some(Self::Pcma {
                pcm: vec![0i16; G711_FRAME_SAMPLES],
                out: Vec::with_capacity(G711_FRAME_SAMPLES),
            })),
            SyntheticAudioChoice::G722 => Ok(Some(Self::G722 {
                encoder: Box::new(G722Encoder::new()),
                pcm: vec![0i16; G722_FRAME_SAMPLES],
                out: Vec::with_capacity(G722_FRAME_SAMPLES / 2),
            })),
        }
    }

    fn sample_rate(&self) -> u32 {
        match self {
            Self::Opus { .. } => OPUS_SAMPLE_RATE,
            Self::Pcmu { .. } | Self::Pcma { .. } => G711_SAMPLE_RATE,
            Self::G722 { .. } => G722_SAMPLE_RATE,
        }
    }

    fn config_frame(&self, ts_ns: u64) -> MediaFrame {
        match self {
            Self::Opus { .. } => MediaFrame::AudioConfig {
                timestamp_nano: ts_ns,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            },
            Self::Pcmu { .. } => MediaFrame::AudioConfig {
                timestamp_nano: ts_ns,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz8000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Mono,
                },
                config: Box::new(AudioConfig::G711(G711Config::pcmu())),
            },
            Self::Pcma { .. } => MediaFrame::AudioConfig {
                timestamp_nano: ts_ns,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz8000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Mono,
                },
                config: Box::new(AudioConfig::G711(G711Config::pcma())),
            },
            Self::G722 { .. } => MediaFrame::AudioConfig {
                timestamp_nano: ts_ns,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz16000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Mono,
                },
                config: Box::new(AudioConfig::G722(G722Config::default())),
            },
        }
    }

    fn encode_frame(
        &mut self,
        phase: &mut f64,
        phase_step: f64,
        ts_ns: u64,
    ) -> ClientResult<MediaFrame> {
        match self {
            Self::Opus { encoder, pcm, out } => {
                for sample_idx in 0..OPUS_FRAME_SAMPLES {
                    let s = (phase.sin() * 6_000.0) as i16;
                    pcm[sample_idx * 2] = s;
                    pcm[sample_idx * 2 + 1] = s;
                    *phase = (*phase + phase_step) % TAU;
                }
                let encoded_len =
                    encoder
                        .encode(pcm, out.as_mut())
                        .ctx(ClientError::AudioEncoder, |error| {
                            frame!(
                                "client.encode_opus",
                                timestamp_ns = ts_ns,
                                samples = OPUS_FRAME_SAMPLES
                            )
                            .with_reason(reason!("opus.encode", status = error.code() as i32))
                        })?;
                Ok(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ns,
                    ),
                    payload: Bytes::copy_from_slice(&out[..encoded_len]),
                })
            }
            Self::Pcmu { pcm, out } => {
                out.clear();
                for sample in pcm.iter_mut() {
                    *sample = (phase.sin() * 6_000.0) as i16;
                    out.push(linear_to_mulaw(*sample));
                    *phase = (*phase + phase_step) % TAU;
                }
                Ok(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711MULawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::S16,
                        ChannelLayout::Mono,
                        ts_ns,
                    ),
                    payload: Bytes::copy_from_slice(out),
                })
            }
            Self::Pcma { pcm, out } => {
                out.clear();
                for sample in pcm.iter_mut() {
                    *sample = (phase.sin() * 6_000.0) as i16;
                    out.push(linear_to_alaw(*sample));
                    *phase = (*phase + phase_step) % TAU;
                }
                Ok(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::S16,
                        ChannelLayout::Mono,
                        ts_ns,
                    ),
                    payload: Bytes::copy_from_slice(out),
                })
            }
            Self::G722 { encoder, pcm, out } => {
                out.clear();
                for sample in pcm.iter_mut() {
                    *sample = (phase.sin() * 6_000.0) as i16;
                    *phase = (*phase + phase_step) % TAU;
                }
                encoder.encode(pcm, out);
                Ok(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G722,
                        FrameType::CodedFrames,
                        SampleRate::Hz16000,
                        SampleFormat::S16,
                        ChannelLayout::Mono,
                        ts_ns,
                    ),
                    payload: Bytes::copy_from_slice(out),
                })
            }
        }
    }
}

struct LayerEncoder {
    rid: Option<String>,
    width: usize,
    height: usize,
    encoder: H264Encoder,
    y_buf: Vec<u8>,
    u_buf: Vec<u8>,
    v_buf: Vec<u8>,
    sps: Option<Sps>,
    pps: Option<Pps>,
    sps_raw: Option<Bytes>,
    pps_raw: Option<Bytes>,
    config_emitted: bool,
}

// The wrapper applies the trace level only after InitializeExt. Configure
// it first so native diagnostics (including pointer values) cannot precede
// a JSON report on stderr. Encoder failures are reported via Result below.
fn configure_encoder_logging(encoder: &mut H264Encoder) {
    let mut level = WELS_LOG_QUIET as u32;
    // SAFETY: OpenH264 accepts this option before initialization. SetOption
    // synchronously reads one uint32_t and does not retain the pointer.
    // This changes only the per-encoder trace level, not encoding parameters.
    let status = unsafe {
        encoder.raw_api().set_option(
            ENCODER_OPTION_TRACE_LEVEL,
            std::ptr::from_mut(&mut level).cast(),
        )
    };
    if status != cmResultSuccess {
        tracing::warn!(
            operation = "client.encoder_logging",
            code = "openh264.trace_level",
            status,
            "Could not disable native encoder diagnostics"
        );
    }
}

impl LayerEncoder {
    fn new(
        rid: Option<String>,
        width: u32,
        height: u32,
        fps: u32,
        gop: u32,
        bitrate_bps: u64,
    ) -> ClientResult<Self> {
        let bps_u32 = u32::try_from(bitrate_bps.clamp(50_000, 50_000_000)).unwrap_or(800_000);
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bps_u32))
            .max_frame_rate(FrameRate::from_hz(fps.max(1) as f32))
            .intra_frame_period(IntraFramePeriod::from_num_frames(gop))
            .profile(Profile::Baseline)
            .skip_frames(false);
        let mut encoder = H264Encoder::with_api_config(OpenH264API::from_source(), config).ctx(
            ClientError::VideoEncoder,
            |error| {
                frame!(
                    "client.open_h264",
                    width,
                    height,
                    fps,
                    gop,
                    bitrate = bps_u32
                )
                .with_reason(reason!("openh264.open", status = error.native_code()))
            },
        )?;
        configure_encoder_logging(&mut encoder);
        let w = width as usize;
        let h = height as usize;
        let uv_len = (w / 2) * (h / 2);
        Ok(Self {
            rid,
            width: w,
            height: h,
            encoder,
            y_buf: vec![16u8; w * h],
            u_buf: vec![128u8; uv_len],
            v_buf: vec![128u8; uv_len],
            sps: None,
            pps: None,
            sps_raw: None,
            pps_raw: None,
            config_emitted: false,
        })
    }

    fn encode_frame(&mut self, frame_idx: u64, ts_ns: u64) -> ClientResult<Vec<MediaFrame>> {
        fill_test_pattern(
            self.width,
            self.height,
            frame_idx,
            &mut self.y_buf,
            &mut self.u_buf,
            &mut self.v_buf,
        );
        let slices = YUVSlices::new(
            (&self.y_buf, &self.u_buf, &self.v_buf),
            (self.width, self.height),
            (self.width, self.width / 2, self.width / 2),
        );
        let bs = self
            .encoder
            .encode(&slices)
            .ctx(ClientError::VideoEncoder, |error| {
                frame!(
                    "client.encode_h264",
                    frame_idx,
                    ts_ns,
                    width = self.width,
                    height = self.height
                )
                .with_reason(reason!("openh264.encode", status = error.native_code()))
            })?;
        let mut annexb = Vec::with_capacity(4096);
        bs.write_vec(&mut annexb);

        let raw_nalus = split_annexb_nalus(Bytes::from(annexb));
        let mut vcl_nalus = Vec::with_capacity(raw_nalus.len());
        let mut is_idr = false;
        let mut config_updated = false;

        for raw in raw_nalus {
            if raw.is_empty() {
                continue;
            }
            let raw_copy = raw.clone();
            let nalu = NalUnit::decode_exact(raw)?;
            match nalu.header.nal_unit_type {
                NALUType::SPS => {
                    let parsed = Sps::try_from(&nalu)?;
                    if self.sps_raw.as_ref() != Some(&raw_copy) {
                        self.sps_raw = Some(raw_copy);
                        self.sps = Some(parsed);
                        config_updated = true;
                    }
                }
                NALUType::PPS => {
                    let parsed = Pps::try_from((ChromaFormatIdc::Chroma420, &nalu))?;
                    if self.pps_raw.as_ref() != Some(&raw_copy) {
                        self.pps_raw = Some(raw_copy);
                        self.pps = Some(parsed);
                        config_updated = true;
                    }
                }
                NALUType::IDRSlice => {
                    is_idr = true;
                    vcl_nalus.push(nalu);
                }
                NALUType::SEI | NALUType::AccessUnitDelimiter => {}
                _ => {
                    vcl_nalus.push(nalu);
                }
            }
        }

        let mut out = Vec::new();
        if (!self.config_emitted || config_updated || is_idr)
            && let (Some(sps), Some(pps)) = (&self.sps, &self.pps)
            && !self.config_emitted
        {
            let avcc = AvcDecoderConfigurationRecord::try_from((sps, pps))?;
            out.push(MediaFrame::VideoConfig {
                timestamp_nano: ts_ns,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: self.rid.clone(),
            });
            self.config_emitted = true;
        }

        if !vcl_nalus.is_empty() {
            let frame_type = if is_idr {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            };
            out.push(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    frame_type,
                    MediaFrameTimestamp::with_timestamp_nano(ts_ns),
                )
                .with_layer(self.rid.clone()),
                payload: VideoFrameUnit::H264 {
                    nal_units: vcl_nalus,
                },
            });
        }
        Ok(out)
    }
}

fn fill_test_pattern(w: usize, h: usize, frame_idx: u64, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    const BARS: [(u8, u8, u8); 8] = [
        (235, 128, 128),
        (210, 16, 146),
        (170, 166, 16),
        (145, 54, 34),
        (106, 202, 222),
        (81, 90, 240),
        (41, 240, 110),
        (32, 128, 128),
    ];
    let uv_w = w / 2;
    let bar_w = (w / BARS.len()).max(1);
    let box_sz = (w.min(h) / 6).max(8);
    let max_x = w.saturating_sub(box_sz + 2).max(1);
    let box_x = ((frame_idx as usize) * 8) % max_x;
    let box_y = (h / 2).saturating_sub(box_sz / 2);

    for row in 0..h {
        let row_off = row * w;
        for col in 0..w {
            let in_box =
                row >= box_y && row < box_y + box_sz && col >= box_x && col < box_x + box_sz;
            let (py, pu, pv) = if in_box {
                (235, 64, 212)
            } else {
                BARS[(col / bar_w).min(BARS.len() - 1)]
            };
            y[row_off + col] = py;
            if row % 2 == 0 && col % 2 == 0 {
                let uv_idx = (row / 2) * uv_w + (col / 2);
                u[uv_idx] = pu;
                v[uv_idx] = pv;
            }
        }
    }
}

// Scale the absolute frame number once. Repeatedly adding the integer
// duration would put frame 15 at 499,999,995 ns for a 30 Hz source.
fn video_time_ns(index: u64, rate: NonZeroU32) -> ClientResult<u64> {
    let rate = u128::from(rate.get());
    let ns = (u128::from(index) * Duration::from_secs(1).as_nanos() + rate / 2) / rate;
    u64::try_from(ns)
        .map_err(|_| ClientError::InvalidArgument("synthetic video timestamp overflow".into()))
}

pub fn spawn_synthetic_source(
    args: SyntheticArgs,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    let audio_choice = args.audio.unwrap_or(SyntheticAudioChoice::Opus);
    if args.video == SyntheticVideoChoice::None && audio_choice == SyntheticAudioChoice::None {
        return Err(ClientError::InvalidArgument(
            "synthetic source cannot disable both video and audio".into(),
        ));
    }
    let fps = NonZeroU32::new(args.fps).unwrap_or(NonZeroU32::MIN);
    let layer_specs: Vec<SimulcastSpec> = if args.video == SyntheticVideoChoice::None {
        Vec::new()
    } else if args.simulcast.is_empty() {
        vec![SimulcastSpec {
            rid: String::new(),
            width: args.size.0,
            height: args.size.1,
            bitrate_bps: args.bitrate,
        }]
    } else {
        args.simulcast.clone()
    };

    let mut video_encoders = Vec::with_capacity(layer_specs.len());
    for spec in &layer_specs {
        let rid = if spec.rid.is_empty() {
            None
        } else {
            Some(spec.rid.clone())
        };
        video_encoders.push(LayerEncoder::new(
            rid,
            spec.width,
            spec.height,
            fps.get(),
            args.gop,
            spec.bitrate_bps,
        )?);
    }

    let mut audio_encoder = SyntheticAudioEncoder::open(audio_choice)?;

    let (tx, rx) = mpsc::channel(64);
    let (keyframe_tx, mut keyframe_rx) = mpsc::channel::<Option<String>>(16);

    let stop = cancel.child_token();
    let cancel = stop.clone();
    let task = tokio::task::spawn_blocking(move || -> ClientResult<SourceReport> {
        let started = Instant::now();
        let mut frames_emitted = 0u64;
        let mut next_video_ns = 0u64;
        let mut next_audio_ns = 0u64;
        let mut video_idx = 0u64;
        // Encoder setup already established the audio track. Declare it
        // before the first coded sample starts a downstream probe deadline.
        // In particular, encoding a second simulcast layer can take longer
        // than that deadline. Keep the order and timestamps of all samples.
        let mut audio_config = audio_encoder.as_ref().map(|enc| enc.config_frame(0));
        let mut emit = |frame: MediaFrame| {
            if !frame.is_sequence_header()
                && let Some(config) = audio_config.take()
                && tx.blocking_send(config).is_err()
            {
                return false;
            }
            tx.blocking_send(frame).is_ok()
        };
        let mut phase = 0.0f64;
        let phase_step = audio_encoder
            .as_ref()
            .map_or(0.0, |enc| TAU * 1_000.0 / f64::from(enc.sample_rate()));

        let has_video = !video_encoders.is_empty();
        let has_audio = audio_encoder.is_some();

        loop {
            if cancel.is_cancelled() {
                break;
            }
            while let Ok(req_rid) = keyframe_rx.try_recv() {
                for enc in &mut video_encoders {
                    if req_rid.is_none() || enc.rid == req_rid {
                        enc.encoder.force_intra_frame();
                    }
                }
            }

            let target_ns = match (has_video, has_audio) {
                (true, true) => next_video_ns.min(next_audio_ns),
                (true, false) => next_video_ns,
                (false, true) => next_audio_ns,
                (false, false) => break,
            };

            let target_elapsed = Duration::from_nanos(target_ns);
            let now_elapsed = started.elapsed();
            if target_elapsed > now_elapsed {
                let mut remaining = target_elapsed - now_elapsed;
                while remaining > Duration::ZERO && !cancel.is_cancelled() {
                    let step = remaining.min(Duration::from_millis(20));
                    std::thread::sleep(step);
                    remaining = target_elapsed.saturating_sub(started.elapsed());
                }
                if cancel.is_cancelled() {
                    break;
                }
            }

            if has_video && next_video_ns == target_ns {
                for enc in &mut video_encoders {
                    let frames = enc.encode_frame(video_idx, next_video_ns)?;
                    for f in frames {
                        if matches!(f, MediaFrame::Video { .. }) {
                            frames_emitted += 1;
                        }
                        if !emit(f) {
                            return Ok(SourceReport {
                                kind: "synthetic".into(),
                                target: None,
                                frames_emitted,
                                bytes_received: None,
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                detail: None,
                            });
                        }
                    }
                }
                video_idx = video_idx.checked_add(1).ok_or_else(|| {
                    ClientError::InvalidArgument("synthetic video counter overflow".into())
                })?;
                next_video_ns = video_time_ns(video_idx, fps)?;
                continue;
            }

            if let Some(enc) = &mut audio_encoder {
                let frame = enc.encode_frame(&mut phase, phase_step, next_audio_ns)?;
                frames_emitted += 1;
                if !emit(frame) {
                    break;
                }
                next_audio_ns = next_audio_ns.checked_add(AUDIO_FRAME_NS).ok_or_else(|| {
                    ClientError::InvalidArgument("synthetic audio timestamp overflow".into())
                })?;
            }
        }

        Ok(SourceReport {
            kind: "synthetic".into(),
            target: None,
            frames_emitted,
            bytes_received: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: None,
        })
    });

    Ok(MediaSourceHandle {
        stop,
        rx,
        task,
        capabilities: SourceCapabilities {
            keyframe_tx: Some(keyframe_tx),
            ..Default::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_timeline_hits_exact_gop_boundaries_without_accumulating_roundoff() {
        let rate = NonZeroU32::new(30).unwrap();
        let time = |i| video_time_ns(i, rate).unwrap();
        assert_eq!([time(1), time(2)], [33_333_333, 66_666_667]);
        assert_eq!(
            [time(15), time(30), time(45)],
            [500_000_000, 1_000_000_000, 1_500_000_000]
        );
        assert_eq!(time(30 * 86_400), 86_400_000_000_000);
        assert!(video_time_ns(u64::MAX, rate).is_err());
    }

    #[tokio::test]
    async fn video_only_source_advances_without_an_audio_clock() {
        let mut source = spawn_synthetic_source(
            SyntheticArgs {
                audio: Some(SyntheticAudioChoice::None),
                size: (160, 96),
                fps: 25,
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .unwrap();
        let mut timestamps = Vec::new();
        let progress = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(frame) = source.rx.recv().await {
                if matches!(frame, MediaFrame::Video { .. }) {
                    timestamps.push(frame.get_decode_timestamp_ns());
                    if timestamps.len() == 3 {
                        break;
                    }
                }
            }
        })
        .await;
        source.stop.cancel();
        source.rx.close();
        let report = source.task.await.unwrap().unwrap();
        progress.expect("video-only source stopped making progress");
        assert_eq!(timestamps, [0, 40_000_000, 80_000_000]);
        assert!(report.frames_emitted >= 3);
    }

    #[tokio::test]
    async fn synthetic_source_emits_configs_and_media_frames_for_single_and_simulcast() {
        let cancel = CancellationToken::new();
        let mut handle = spawn_synthetic_source(
            SyntheticArgs {
                simulcast: vec![
                    SimulcastSpec {
                        rid: "l".into(),
                        width: 160,
                        height: 96,
                        bitrate_bps: 150_000,
                    },
                    SimulcastSpec {
                        rid: "h".into(),
                        width: 320,
                        height: 192,
                        bitrate_bps: 400_000,
                    },
                ],
                ..Default::default()
            },
            cancel.clone(),
        )
        .unwrap();

        let mut video_configs = Vec::new();
        let mut audio_configs = 0usize;
        let mut video_layers = Vec::new();
        let mut audio_frames = 0usize;

        while let Some(frame) = handle.rx.recv().await {
            match &frame {
                MediaFrame::VideoConfig { layer_id, .. } => {
                    video_configs.push(layer_id.clone());
                }
                MediaFrame::AudioConfig { .. } => {
                    assert!(video_layers.is_empty() && audio_frames == 0);
                    assert_eq!(frame.get_presentation_timestamp_ns(), 0);
                    audio_configs += 1;
                }
                MediaFrame::Video { frame_info, .. } => {
                    assert_eq!(audio_configs, 1, "Opus must precede the first layer's IDR");
                    assert!(video_configs.contains(&frame_info.layer_id));
                    video_layers.push(frame_info.layer_id.clone());
                }
                MediaFrame::Audio { .. } => {
                    assert_eq!(audio_configs, 1);
                    audio_frames += 1;
                }
                MediaFrame::Metadata { .. } => {}
            }
            if video_layers.len() >= 4 && audio_frames >= 2 {
                cancel.cancel();
                break;
            }
        }
        handle.rx.close();
        let rep = handle.task.await.unwrap().unwrap();
        assert_eq!(audio_configs, 1);
        assert!(video_configs.contains(&Some("l".into())));
        assert!(video_configs.contains(&Some("h".into())));
        assert!(video_layers.contains(&Some("l".into())));
        assert!(video_layers.contains(&Some("h".into())));
        assert!(rep.frames_emitted >= 6);
    }

    #[tokio::test]
    async fn synthetic_voip_audio_codecs_emit_valid_configs_and_20ms_frames() {
        for (choice, expected_codec, expected_rate) in [
            (
                SyntheticAudioChoice::Pcmu,
                AudioCodecCommon::G711MULawLogarithmicPCM,
                SampleRate::Hz8000,
            ),
            (
                SyntheticAudioChoice::Pcma,
                AudioCodecCommon::G711ALawLogarithmicPCM,
                SampleRate::Hz8000,
            ),
            (
                SyntheticAudioChoice::G722,
                AudioCodecCommon::G722,
                SampleRate::Hz16000,
            ),
        ] {
            let cancel = CancellationToken::new();
            let mut handle = spawn_synthetic_source(
                SyntheticArgs {
                    video: SyntheticVideoChoice::None,
                    audio: Some(choice),
                    ..Default::default()
                },
                cancel.clone(),
            )
            .unwrap();
            let mut saw_cfg = false;
            let mut timestamps = Vec::new();
            while let Some(frame) = handle.rx.recv().await {
                match frame {
                    MediaFrame::AudioConfig { audio_format, .. } => {
                        assert_eq!(audio_format.sample_rate, expected_rate);
                        assert_eq!(audio_format.channels, ChannelLayout::Mono);
                        saw_cfg = true;
                    }
                    MediaFrame::Audio {
                        frame_info,
                        payload,
                    } => {
                        assert_eq!(frame_info.codec_id, expected_codec);
                        assert_eq!(frame_info.format.sample_rate, expected_rate);
                        assert_eq!(payload.len(), 160);
                        timestamps.push(frame_info.timestamp_nano);
                        if timestamps.len() == 3 {
                            cancel.cancel();
                            break;
                        }
                    }
                    _ => {}
                }
            }
            handle.rx.close();
            let _ = handle.task.await.unwrap().unwrap();
            assert!(saw_cfg, "expected audio config for {choice:?}");
            assert_eq!(timestamps, [0, 20_000_000, 40_000_000]);
        }
    }
}
