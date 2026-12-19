//! Preview a shared PCM window. Only the device worker opens and drops OS
//! streams. The audio callback reads the window without locks or allocations.
use std::borrow::Cow;
use std::{
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::Duration,
};

use analyzer_decode::AudioContext;
use rodio::{
    ChannelCount, CpalError, CpalErrorKind, DeviceSinkBuilder, DeviceSinkError, MixerDeviceSink,
    SampleRate, Source,
};
use rust_i18n::t;
use yams_diagnostics::{
    ContextError, ContextFrame, Diagnostic, Reason, ResultExt, frame, reason, with_context,
};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub(crate) enum PlaybackError {
    #[error("The audio selection is empty or out of bounds")]
    InvalidRange {
        start: usize,
        end: usize,
        available: usize,
    },
    #[error("Audio preview requires valid mono or stereo samples")]
    InvalidPcm { sample_rate: u32, channels: u16 },
    #[context(from = std::io::Error, diagnostic)]
    #[error("Could not start the audio preview worker")]
    Spawn,
    #[error("The audio preview worker is unavailable")]
    WorkerClosed,
    #[context]
    #[error("Could not open the audio output device")]
    Open,
    #[context]
    #[error("Audio output failed")]
    Output,
}

impl PlaybackError {
    pub(crate) fn user_message(&self) -> Cow<'static, str> {
        match self {
            Self::InvalidRange { .. } => t!("audio_range"),
            Self::InvalidPcm { .. } => t!("audio_pcm"),
            Self::Spawn(_) => t!("audio_spawn"),
            Self::WorkerClosed => t!("audio_closed"),
            Self::Open(_) => t!("audio_open"),
            Self::Output(_) => t!("audio_output"),
        }
    }
}

impl Diagnostic for PlaybackError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::InvalidRange {
                start,
                end,
                available,
            } => reason!(
                "audio.playback.range",
                start = *start,
                end = *end,
                available = *available
            ),
            Self::InvalidPcm {
                sample_rate,
                channels,
            } => reason!(
                "audio.playback.pcm",
                sample_rate = *sample_rate,
                channels = *channels
            ),
            Self::Spawn(error) => error.diagnostic_or("audio.playback.spawn"),
            Self::WorkerClosed => reason!("audio.playback.worker_closed"),
            Self::Open(error) => error.diagnostic_or("audio.playback.open"),
            Self::Output(error) => error.diagnostic_or("audio.playback.output"),
        })
    }
}

// Backend messages can include device names, paths or other private OS details.
fn device_reason(error: &CpalError) -> Reason {
    use CpalErrorKind::*;
    Reason::new(match error.kind() {
        DeviceBusy => "audio.device.busy",
        DeviceChanged => "audio.device.changed",
        DeviceNotAvailable => "audio.device.unavailable",
        HostUnavailable => "audio.device.host_unavailable",
        InvalidInput => "audio.device.invalid_input",
        PermissionDenied => "audio.device.permission_denied",
        RealtimeDenied => "audio.device.realtime_denied",
        ResourceExhausted => "audio.device.resource_exhausted",
        StreamInvalidated => "audio.device.stream_invalidated",
        UnsupportedConfig => "audio.device.unsupported_config",
        UnsupportedOperation => "audio.device.unsupported_operation",
        Xrun => "audio.device.xrun",
        _ => "audio.device.backend",
    })
}

fn open_context(error: &DeviceSinkError) -> ContextFrame {
    let (stage, reason) = match error {
        DeviceSinkError::NoDevice => ("default_device", reason!("audio.device.unavailable")),
        DeviceSinkError::UnsupportedSampleFormat => {
            ("format", reason!("audio.device.unsupported_format"))
        }
        DeviceSinkError::DefaultSinkConfigError(e) => ("default_config", device_reason(e)),
        DeviceSinkError::SupportedConfigsError(e) => ("supported_configs", device_reason(e)),
        DeviceSinkError::BuildError(e) => ("build", device_reason(e)),
        DeviceSinkError::PlayError(e) => ("play", device_reason(e)),
    };
    frame!("audio.playback.open", stage).with_reason(reason)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ListenChannel {
    #[default]
    Both,
    Left,
    Right,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlaybackStatus {
    Opening,
    Playing(usize),
    Paused(usize),
    Ended,
    Failed,
}

#[derive(Default)]
struct Controls {
    paused: AtomicBool,
    repeat: AtomicBool,
    channel: AtomicU8,
    position: AtomicUsize,
    ended: AtomicBool,
    ready: AtomicBool,
    error: OnceLock<Arc<PlaybackError>>,
}

impl Controls {
    fn fail(&self, error: Arc<PlaybackError>) {
        self.error.get_or_init(|| error);
        self.stop();
    }

    fn stop(&self) {
        self.ended.store(true, Relaxed);
    }

    fn done(&self) -> bool {
        self.ended.load(Relaxed)
    }
}

pub(crate) struct Playback(Arc<Controls>);

impl Playback {
    pub(crate) fn start(
        data: Arc<AudioContext>,
        samples: Range<usize>,
        channel: ListenChannel,
        repeat: bool,
    ) -> Self {
        let this = Self(Arc::default());
        this.set_channel(channel);
        this.set_repeat(repeat);
        this.0.position.store(samples.start, Relaxed);
        let clip = Clip {
            data,
            samples,
            controls: this.0.clone(),
        };
        if let Err(error) = clip.queue() {
            this.0.fail(error);
        }
        this
    }

    // Polling and rendering only read the status. The owner takes the cause
    // once, when this particular audition is retired.
    pub(crate) fn into_failure(self) -> Option<Arc<PlaybackError>> {
        self.0.error.get().cloned()
    }

    pub(crate) fn status(&self) -> PlaybackStatus {
        if self.0.error.get().is_some() {
            return PlaybackStatus::Failed;
        }
        if self.0.done() {
            return PlaybackStatus::Ended;
        }
        if !self.0.ready.load(Relaxed) {
            return PlaybackStatus::Opening;
        }
        let position = self.0.position.load(Relaxed);
        if self.0.paused.load(Relaxed) {
            PlaybackStatus::Paused(position)
        } else {
            PlaybackStatus::Playing(position)
        }
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.0.paused.store(paused, Relaxed);
    }

    pub(crate) fn set_repeat(&self, repeat: bool) {
        self.0.repeat.store(repeat, Relaxed);
    }

    pub(crate) fn set_channel(&self, channel: ListenChannel) {
        self.0.channel.store(channel as u8, Relaxed);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.0.stop();
    }
}

struct Clip {
    data: Arc<AudioContext>,
    samples: Range<usize>,
    controls: Arc<Controls>,
}

impl Clip {
    fn queue(self) -> Result<(), Arc<PlaybackError>> {
        let available = self.data.samples();
        if self.samples.is_empty() || self.samples.end > available {
            return Err(PlaybackError::InvalidRange {
                start: self.samples.start,
                end: self.samples.end,
                available,
            }
            .into());
        }
        if !(1..=2).contains(&self.data.pcm.channels) || self.data.pcm.sample_rate == 0 {
            return Err(PlaybackError::InvalidPcm {
                sample_rate: self.data.pcm.sample_rate,
                channels: self.data.pcm.channels,
            }
            .into());
        }
        static QUEUE: OnceLock<Result<mpsc::Sender<Clip>, Arc<PlaybackError>>> = OnceLock::new();
        let sender = QUEUE.get_or_init(|| start_worker().map_err(Arc::new));
        self.send_to(sender.as_ref().map_err(Arc::clone)?)
    }

    fn send_to(self, sender: &mpsc::Sender<Self>) -> Result<(), Arc<PlaybackError>> {
        // SendError owns the returned Clip. Storing it on Controls would keep
        // both the PCM and a reference back to Controls alive indefinitely.
        sender
            .send(self)
            .map_err(|_| Arc::new(PlaybackError::WorkerClosed))
    }

    fn frame(&self, position: usize) -> [f32; 2] {
        let pcm = &self.data.pcm;
        if pcm.channels == 1 {
            return [pcm.samples[position]; 2];
        }
        [pcm.samples[position * 2], pcm.samples[position * 2 + 1]]
    }
}

fn start_worker() -> Result<mpsc::Sender<Clip>, PlaybackError> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("analyzer-playback".into())
        .spawn(move || run(rx))?;
    Ok(tx)
}

#[derive(Default)]
struct StreamFailure(OnceLock<CpalError>);

impl StreamFailure {
    // Real-time callback: only move the first terminal error into the slot.
    // A missed deadline or denied real-time scheduling leaves CPAL running.
    fn record(&self, error: CpalError) {
        if !matches!(
            error.kind(),
            CpalErrorKind::Xrun | CpalErrorKind::RealtimeDenied
        ) {
            self.0.get_or_init(|| error);
        }
    }

    // The device worker owns teardown, even if the audition already stopped.
    fn stop_failed_output(&self, active: &mut Option<Arc<Controls>>) -> bool {
        let Some(error) = self.0.get() else {
            return false;
        };
        if let Some(current) = active.take().filter(|controls| !controls.done()) {
            let context = frame!("audio.playback.output").with_reason(device_reason(error));
            let failure = ContextError::with_frame(error.clone(), context)
                .into_variant(PlaybackError::Output);
            current.fail(Arc::new(failure));
        }
        true
    }
}

struct Output {
    // Drop the stream before these references on teardown. Even on a tab
    // close, the mixer thread never frees the last copy of the PCM window.
    sink: MixerDeviceSink,
    retained: Vec<Arc<Clip>>,
    error: Arc<StreamFailure>,
}

impl Output {
    fn open() -> Result<Self, PlaybackError> {
        let error = Arc::new(StreamFailure::default());
        let callback = error.clone();
        let mut sink = DeviceSinkBuilder::from_default_device()
            .and_then(|builder| {
                builder
                    .with_error_callback(move |err| callback.record(err))
                    .open_sink_or_fallback()
            })
            .ctx(PlaybackError::Open, open_context)?;
        sink.log_on_drop(false);
        Ok(Self {
            sink,
            retained: Vec::with_capacity(2),
            error,
        })
    }
}

// A single output serves repeated auditions. Release it after a quiet interval
// so the final device buffer has time to drain, including for very short clips.
fn run(rx: mpsc::Receiver<Clip>) {
    let mut output: Option<Output> = None;
    let mut active: Option<Arc<Controls>> = None;
    loop {
        let next = if output.is_some() {
            rx.recv_timeout(Duration::from_millis(150))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        if output
            .as_ref()
            .is_some_and(|o| o.error.stop_failed_output(&mut active))
        {
            output = None;
        }
        if let Some(device) = &mut output {
            device.retained.retain(|clip| Arc::strong_count(clip) > 1);
        }
        let clip = match next {
            Ok(clip) if clip.controls.done() => continue,
            Ok(clip) => clip,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if active.is_none() {
                    output = None;
                } else if active.as_ref().is_some_and(|current| current.done()) {
                    active = None;
                }
                continue;
            }
        };
        if let Some(previous) = active.take() {
            previous.stop();
        }
        // One playing and one retiring clip suffice. A stalled stream
        // must not accumulate arbitrarily many superseded windows.
        if output.as_ref().is_some_and(|o| o.retained.len() >= 2) {
            output = None;
        }
        let device = match &mut output {
            Some(device) => device,
            None => match Output::open() {
                Ok(device) => output.insert(device),
                Err(err) => {
                    clip.controls.fail(Arc::new(err));
                    continue;
                }
            },
        };
        // Opening may have raced a stop, a new selection, or tab closure.
        if clip.controls.done() {
            continue;
        }
        let controls = clip.controls.clone();
        let config = device.sink.config();
        let preview = Preview::new(clip, config.sample_rate(), config.channel_count());
        device.retained.push(preview.clip.clone());
        device.sink.mixer().add(preview);
        controls.ready.store(true, Relaxed);
        active = Some(controls);
    }
}

// Render at the output rate. This keeps conversion inside the cancellation
// gate, avoiding the mixer's eager read-ahead for rate-mismatched sources.
struct Preview {
    clip: Arc<Clip>,
    lowpass: Option<[f32; 49]>,
    rate: SampleRate,
    channels: ChannelCount,
    // Offset in input samples times the output rate. Integer phase prevents
    // accumulated rounding error when a short selection loops for a long time.
    phase: u64,
    right: Option<f32>,
}

impl Preview {
    fn new(clip: Clip, rate: SampleRate, channels: ChannelCount) -> Self {
        let input = clip.data.pcm.sample_rate;
        let lowpass = (input > rate.get()).then(|| {
            // Hann-windowed sinc, with a transition band below output
            // Nyquist. All trigonometry runs once, on the device worker.
            let cutoff = 0.9 * rate.get() as f32 / input as f32;
            let taps: [f32; 49] = std::array::from_fn(|i| {
                let x = (i as f32 - 24.) * std::f32::consts::PI;
                if i == 24 {
                    cutoff
                } else {
                    (cutoff * x).sin() / x * (0.5 + 0.5 * (x / 24.).cos())
                }
            });
            let gain = taps.iter().sum::<f32>();
            taps.map(|tap| tap / gain)
        });
        Self {
            clip: Arc::new(clip),
            lowpass,
            rate,
            channels: channels.min(ChannelCount::new(2).unwrap()),
            phase: 0,
            right: None,
        }
    }

    fn frame(&self, position: usize, repeat: bool) -> [f32; 2] {
        let Some(taps) = &self.lowpass else {
            return self.clip.frame(position);
        };
        let range = &self.clip.samples;
        let mut frame = [0.; 2];
        for (i, tap) in taps.iter().enumerate() {
            let index = position as isize + i as isize - 24;
            let sample = if range.contains(&(index as usize)) {
                index as usize
            } else if repeat {
                range.start
                    + (index - range.start as isize).rem_euclid(range.len() as isize) as usize
            } else {
                index.clamp(range.start as isize, range.end as isize - 1) as usize
            };
            let [l, r] = self.clip.frame(sample);
            frame[0] += tap * l;
            frame[1] += tap * r;
        }
        frame
    }
}

impl Iterator for Preview {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let controls = &self.clip.controls;
        if controls.done() {
            return None;
        }
        if let Some(right) = self.right.take() {
            return Some(right);
        }
        let samples = &self.clip.samples;
        let rate = u64::from(self.rate.get());
        let length = samples.len() as u64 * rate;
        let repeat = controls.repeat.load(Relaxed);
        if self.phase >= length {
            if !repeat {
                controls.stop();
                return None;
            }
            self.phase %= length;
        }
        let position = samples.start + (self.phase / rate) as usize;
        controls.position.store(position, Relaxed);
        if controls.paused.load(Relaxed) {
            if self.channels.get() == 2 {
                self.right = Some(0.);
            }
            return Some(0.);
        }
        let mut frame = self.frame(position, repeat);
        let fraction = self.phase % rate;
        if fraction != 0 && (position + 1 < samples.end || repeat) {
            let next = self.frame(
                if position + 1 < samples.end {
                    position + 1
                } else {
                    samples.start
                },
                repeat,
            );
            let t = fraction as f32 / rate as f32;
            for (sample, next) in frame.iter_mut().zip(next) {
                *sample += (next - *sample) * t;
            }
        }
        self.phase += u64::from(self.clip.data.pcm.sample_rate);
        let channel = controls.channel.load(Relaxed);
        if channel == ListenChannel::Left as u8 {
            frame[1] = frame[0];
        } else if channel == ListenChannel::Right as u8 {
            frame[0] = frame[1];
        }
        // Codec gain may exceed full scale. Limit only the monitor output,
        // leaving the analyzed samples and float WAV export untouched.
        if self.channels.get() == 1 {
            Some(((frame[0] + frame[1]) * 0.5).clamp(-1., 1.))
        } else {
            self.right = Some(frame[1].clamp(-1., 1.));
            Some(frame[0].clamp(-1., 1.))
        }
    }
}

impl Source for Preview {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        self.channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_decode::DecodedAudioChunk;
    use rodio::mixer::{MixerSource, mixer};
    use yams_diagnostics::{DiagnosticReport, find_source};

    fn context(channels: u16) -> Arc<AudioContext> {
        Arc::new(AudioContext {
            start_us: 0,
            pcm: DecodedAudioChunk {
                sample_rate: 24_000,
                channels,
                samples: vec![1., -1., 0.25, -0.5, 0.75, -0.25, 1., -1.],
            },
            spans: vec![],
            channels: vec![],
            columns: 0,
            bins: 0,
            skipped: 0,
        })
    }

    // Only an in-memory mixer consumes samples. No OS output is opened.
    fn memory(data: Arc<AudioContext>, rate: u32, channels: u16) -> (Playback, MixerSource) {
        let handle = Playback(Arc::default());
        let clip = Clip {
            data,
            samples: 1..3,
            controls: handle.0.clone(),
        };
        let rate = SampleRate::new(rate).unwrap();
        let channels = ChannelCount::new(channels).unwrap();
        let (mix, out) = mixer(channels, rate);
        mix.add(Preview::new(clip, rate, channels));
        handle.0.ready.store(true, Relaxed);
        (handle, out)
    }

    #[test]
    fn preview_is_stereo_from_the_first_pair_and_ends_at_exclusive_boundary() {
        let (player, mut out) = memory(context(2), 24_000, 2);
        assert_eq!(out.by_ref().take(2).collect::<Vec<_>>(), [0.25, -0.5]);
        assert_eq!(player.status(), PlaybackStatus::Playing(1));
        player.set_paused(true);
        assert!(out.by_ref().take(1024).all(|v| v == 0.));
        assert_eq!(player.status(), PlaybackStatus::Paused(2));
        player.set_paused(false);
        assert_eq!(out.by_ref().take(2).collect::<Vec<_>>(), [0.75, -0.25]);
        assert_eq!(out.next(), None);
        assert_eq!(player.status(), PlaybackStatus::Ended);
    }

    #[test]
    fn repeat_and_channel_solo_change_without_restarting_the_selection() {
        let (player, mut out) = memory(context(2), 24_000, 2);
        player.set_repeat(true);
        player.set_channel(ListenChannel::Left);
        assert_eq!(
            out.by_ref().take(4).collect::<Vec<_>>(),
            [0.25, 0.25, 0.75, 0.75]
        );
        player.set_channel(ListenChannel::Right);
        assert_eq!(out.by_ref().take(2).collect::<Vec<_>>(), [-0.5, -0.5]);
        player.set_repeat(false);
        assert_eq!(out.by_ref().take(2).collect::<Vec<_>>(), [-0.25, -0.25]);
        assert_eq!(out.next(), None);
    }

    #[test]
    fn conversion_and_cancellation_never_read_past_the_window() {
        let (player, mut out) = memory(context(2), 48_000, 2);
        assert_eq!(
            out.by_ref().take(9).collect::<Vec<_>>(),
            [0.25, -0.5, 0.5, -0.375, 0.75, -0.25, 0.75, -0.25]
        );
        assert_eq!(player.status(), PlaybackStatus::Ended);

        let (player, mut out) = memory(context(1), 24_000, 2);
        assert_eq!(out.by_ref().take(2).collect::<Vec<_>>(), [-1., -1.]);
        drop(player);
        assert_eq!(out.next(), None);

        let (player, mut out) = memory(context(2), 24_000, 1);
        assert_eq!(out.next(), Some(-0.125));
        drop(player);
        assert_eq!(out.next(), None);

        let (player, mut out) = memory(context(2), 48_000, 2);
        drop(player);
        assert_eq!(out.next(), None);
    }

    #[test]
    fn looping_resamples_across_the_selection_edge_and_clips_only_the_output() {
        let mut data = context(2);
        Arc::make_mut(&mut data).pcm.samples[4] = 1.25;
        let (player, mut out) = memory(data.clone(), 48_000, 2);
        player.set_repeat(true);
        assert_eq!(
            out.by_ref().take(10).collect::<Vec<_>>(),
            [
                0.25, -0.5, 0.75, -0.375, 1., -0.25, 0.75, -0.375, 0.25, -0.5
            ]
        );
        assert_eq!(data.pcm.samples[4], 1.25);
        drop(player);
        assert_eq!(out.next(), None);
    }

    #[test]
    fn downsampling_keeps_the_voice_band_and_rejects_ultrasonic_aliases() {
        // 30 kHz would fold back into the audible band at 18 kHz.
        let mut data = context(2);
        let pcm = &mut Arc::make_mut(&mut data).pcm;
        pcm.sample_rate = 96_000;
        pcm.samples = (0..9600)
            .flat_map(|i| {
                let phase = std::f64::consts::TAU * i as f64 / 96_000.;
                [
                    (phase * 1_000.).sin() as f32,
                    (phase * 30_000.).sin() as f32,
                ]
            })
            .collect();
        let preview = Preview::new(
            Clip {
                data,
                samples: 0..9600,
                controls: Arc::default(),
            },
            SampleRate::new(48_000).unwrap(),
            ChannelCount::new(2).unwrap(),
        );
        let retained = preview.clip.clone();
        let out: Vec<_> = preview.collect();
        assert_eq!(Arc::strong_count(&retained), 1);
        assert_eq!(out.len(), 2 * 4800);
        for (i, pair) in out
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .skip(24)
            .take(4752)
        {
            let expected = (std::f64::consts::TAU * i as f64 / 48.).sin() as f32;
            assert!((pair[0] - expected).abs() < 0.005);
            assert!(pair[1].abs() < 0.005);
        }
    }

    #[test]
    fn invalid_ranges_and_pcm_fail_before_device_access() {
        for samples in [1..1, 3..5] {
            let player = Playback::start(context(2), samples.clone(), ListenChannel::Both, false);
            assert_eq!(player.status(), PlaybackStatus::Failed);
            let error = player.into_failure().unwrap();
            assert!(
                matches!(error.as_ref(), PlaybackError::InvalidRange {start, end, available: 4}
                if (*start..*end) == samples)
            );
        }
        let player = Playback::start(context(3), 0..1, ListenChannel::Both, false);
        let error = player.into_failure().unwrap();
        assert!(matches!(
            error.as_ref(),
            PlaybackError::InvalidPcm { channels: 3, .. }
        ));
        assert_eq!(error.diagnostic().unwrap().code(), "audio.playback.pcm");
    }

    #[test]
    fn a_closed_worker_does_not_retain_the_returned_clip_or_its_controls() {
        let player = Playback(Arc::default());
        let data = context(2);
        let window = Arc::downgrade(&data);
        let controls = Arc::downgrade(&player.0);
        let clip = Clip {
            data,
            samples: 0..2,
            controls: player.0.clone(),
        };
        let (tx, rx) = mpsc::channel();
        drop(rx);
        player.0.fail(clip.send_to(&tx).unwrap_err());
        assert!(window.upgrade().is_none());
        let error = player.into_failure().unwrap();
        assert!(matches!(error.as_ref(), PlaybackError::WorkerClosed));
        assert!(controls.upgrade().is_none());
    }

    #[test]
    fn opening_failures_keep_typed_causes_and_hide_os_messages() {
        let spawn = PlaybackError::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "PRIVATE_THREAD",
        ));
        assert_eq!(
            find_source::<std::io::Error>(&spawn).unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let report = DiagnosticReport::capture(&spawn);
        assert_eq!(report.code(), "io.permission_denied");
        assert_eq!(
            spawn.to_string(),
            "Could not start the audio preview worker"
        );
        assert!(!format!("{spawn:?} {report}").contains("PRIVATE"));

        let device = DeviceSinkError::BuildError(CpalError::with_message(
            CpalErrorKind::DeviceBusy,
            "PRIVATE_DEVICE",
        ));
        let open = Err::<(), _>(device)
            .ctx(PlaybackError::Open, open_context)
            .unwrap_err();
        assert!(matches!(
            find_source::<DeviceSinkError>(&open),
            Some(DeviceSinkError::BuildError(_))
        ));
        assert_eq!(
            find_source::<CpalError>(&open).unwrap().message(),
            Some("PRIVATE_DEVICE")
        );
        let report = DiagnosticReport::capture(&open);
        assert_eq!(report.code(), "audio.device.busy");
        assert!(report.to_string().contains("stage=build"));
        assert_eq!(open.to_string(), "Could not open the audio output device");
        assert!(!format!("{open:?} {report}").contains("PRIVATE"));
    }

    #[test]
    fn only_the_first_terminal_callback_stops_an_active_audition() {
        let (player, mut out) = memory(context(2), 24_000, 2);
        let mut active = Some(player.0.clone());
        let stream = StreamFailure::default();
        for kind in [CpalErrorKind::Xrun, CpalErrorKind::RealtimeDenied] {
            stream.record(CpalError::new(kind));
            assert!(!stream.stop_failed_output(&mut active));
            assert!(out.next().is_some());
        }
        stream.record(CpalError::with_message(
            CpalErrorKind::StreamInvalidated,
            "PRIVATE_BACKEND",
        ));
        stream.record(CpalError::new(CpalErrorKind::DeviceNotAvailable));
        assert!(matches!(player.status(), PlaybackStatus::Playing(_)));
        assert!(stream.stop_failed_output(&mut active));
        assert!(active.is_none());
        assert_eq!(player.status(), PlaybackStatus::Failed);
        assert_eq!(out.next(), None);
        let failure = player.into_failure().unwrap();
        assert!(matches!(failure.as_ref(), PlaybackError::Output(_)));
        assert_eq!(
            find_source::<CpalError>(failure.as_ref())
                .unwrap()
                .message(),
            Some("PRIVATE_BACKEND")
        );
        let report = DiagnosticReport::capture(failure.as_ref());
        assert_eq!(report.code(), "audio.device.stream_invalidated");
        assert_eq!(failure.to_string(), "Audio output failed");
        assert!(!format!("{failure:?} {report}").contains("PRIVATE"));

        let (stopped, _out) = memory(context(2), 24_000, 2);
        let mut active = Some(stopped.0.clone());
        stopped.0.stop();
        assert!(stream.stop_failed_output(&mut active));
        assert!(active.is_none());
        assert_eq!(stopped.status(), PlaybackStatus::Ended);
        assert!(stopped.into_failure().is_none());
    }
}
