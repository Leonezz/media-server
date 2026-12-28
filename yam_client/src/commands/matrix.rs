use std::time::{Duration, Instant};

use client_utils::errors::NetworkError;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;
use yams_diagnostics::{ResultExt, frame, typed_causes};

use crate::{
    cli::{
        AudioCodecExpect, GlobalOpts, IcePolicyChoice, MatrixArgs, MatrixEgress, MatrixIngest,
        MoqPublishModeChoice, MoqPullPlan, MoqUnderlayChoice, PullAssertions, RtspTransportMode,
        SimulcastSpec, SyntheticArgs, VideoCodecExpect, WhepModeChoice,
    },
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_fanout_pump,
        sinks::{
            protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            stats::{
                StatsSnapshot, evaluate_assertions, spawn_keyframe_stats_sink, spawn_stats_sink,
            },
        },
        sources::{
            protocol::{
                HlsProbe, LayerProbe, ProtocolPullConfig, PullPurpose, spawn_hls_probe,
                spawn_pull_with_selection,
            },
            synthetic::spawn_synthetic_source,
        },
        validate_timeout,
    },
    tap::ClientTap,
    target::{
        Direction, PreparedTarget, ProtocolKind, build_http_config, fetch_server_info,
        get_json_for_status, http_get_json,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatrixStage {
    Publish,
    Activation,
    Pull,
    Verify,
    PublisherStop,
    Cleanup,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatrixCaseResult {
    pub name: String,
    pub ingest: String,
    pub egress: String,
    pub passed: bool,
    /// The first stage that prevented completion. A failed prerequisite
    /// blocks the case and is not evidence of a downstream protocol error.
    pub stage: Option<MatrixStage>,
    pub introspected: bool,
    pub cleaned_up: bool,
    pub stats: Option<StatsSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playback: Option<serde_json::Value>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
}

impl MatrixCaseResult {
    pub fn blocked(&self) -> bool {
        matches!(
            self.stage,
            Some(MatrixStage::Publish | MatrixStage::Activation)
        )
    }

    fn fail(&mut self, stage: MatrixStage, message: String) {
        self.stage.get_or_insert(stage);
        self.error = case_error([self.error.take(), Some(message)]);
        self.passed = false;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MatrixEntry {
    pub status: &'static str,
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
}

impl MatrixEntry {
    fn failed(error: &ClientError, started: Instant) -> Option<Self> {
        let (status, http_status) = match error {
            ClientError::DiscoveryRequest(_) | ClientError::DiscoveryBody(_)
                if typed_causes::<NetworkError>(error)
                    .any(|e| matches!(e, NetworkError::DialTimeout(_)))
                    || typed_causes::<std::io::Error>(error)
                        .any(|e| e.kind() == std::io::ErrorKind::TimedOut) =>
            {
                ("timed_out", None)
            }
            ClientError::DiscoveryRequest(_) => ("request_failed", None),
            ClientError::DiscoveryTimeout(_) => ("timed_out", None),
            ClientError::DiscoveryStatus { status } => ("rejected", Some(*status)),
            ClientError::DiscoveryBody(_) | ClientError::DiscoveryJson(_) => {
                ("invalid_response", None)
            }
            _ => return None,
        };
        Some(Self {
            status,
            http_status,
            elapsed_ms: elapsed_ms(started),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MatrixReport {
    pub entry: MatrixEntry,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub blocked: usize,
    pub cases: Vec<MatrixCaseResult>,
}

impl MatrixReport {
    fn new(entry: MatrixEntry, cases: Vec<MatrixCaseResult>) -> Self {
        let passed = cases.iter().filter(|c| c.passed).count();
        let blocked = cases.iter().filter(|c| c.blocked()).count();
        let total = cases.len();
        Self {
            entry,
            total,
            passed,
            blocked,
            failed: total - passed - blocked,
            cases,
        }
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

struct MatrixServer<'a> {
    global: &'a GlobalOpts,
    http_base: &'a str,
    host: &'a str,
    rtmp_port: u16,
    rtsp_port: u16,
    moq_port: u16,
    moq_wt_path: &'a str,
}

pub async fn execute(mut global: GlobalOpts, args: MatrixArgs) -> ClientResult<MatrixReport> {
    super::reject_tap_out(&global, "matrix")?;
    validate_timeout("connect_timeout", global.connect_timeout)?;
    validate_timeout("idle_timeout", global.idle_timeout)?;
    let group_budget = matrix_group_budget(args.case_duration, args.egress.len())?;
    if args.include_advanced {
        // Validate the derived restart budget before opening the first stream.
        matrix_group_budget(
            Probe::IceRestart.duration(args.case_duration, global.connect_timeout),
            1,
        )?;
    }
    let http_url = Url::parse(&args.http)?;
    if !matches!(http_url.scheme(), "http" | "https")
        || !http_url.username().is_empty()
        || http_url.password().is_some()
        || http_url.query().is_some()
        || http_url.fragment().is_some()
        || http_url.path() != "/"
    {
        return Err(ClientError::InvalidArgument(
            "matrix --http expects an HTTP(S) origin without credentials, path, query or fragment"
                .into(),
        ));
    }
    let host = http_url
        .host_str()
        .ok_or_else(|| ClientError::InvalidArgument("matrix --http URL missing host".into()))?
        .to_owned();
    let http_scheme = http_url.scheme().to_owned();
    let http_port = http_url.port_or_known_default().unwrap_or(8000);
    let http_base = format!("{http_scheme}://{host}:{http_port}");

    let http_cfg = build_http_config(&global)?;
    let started = Instant::now();
    let server_info = fetch_server_info(&http_base, &http_cfg).await?;

    let entry = MatrixEntry {
        status: "ready",
        http_status: None,
        elapsed_ms: elapsed_ms(started),
    };
    let rtmp_port = args.rtmp_port.unwrap_or(server_info.rtmp.port);
    let rtsp_port = args.rtsp_port.unwrap_or(server_info.rtsp.port);
    let moq_port = args.moq_port.unwrap_or(server_info.moq.port);
    for h in &server_info.moq.cert_sha256_hashes {
        if !global.cert_sha256.contains(h) {
            global.cert_sha256.push(h.clone());
        }
    }

    let server = MatrixServer {
        global: &global,
        http_base: &http_base,
        host: &host,
        rtmp_port,
        rtsp_port,
        moq_port,
        moq_wt_path: &server_info.moq.webtransport_path,
    };
    let mut cases = Vec::new();
    let probes: Vec<_> = args.egress.iter().copied().map(Probe::Playback).collect();
    let mut seq = 0usize;
    for &ingest in &args.ingest {
        seq += 1;
        let stream = format!("{}_{seq}", args.stream_prefix);
        cases.extend(
            server
                .run_group(&stream, ingest, &probes, args.case_duration, group_budget)
                .await,
        );
    }
    if args.include_advanced {
        for (suffix, ingest, probe) in [
            ("sim", MatrixIngest::Whip, Probe::Simulcast),
            ("restart", MatrixIngest::Whip, Probe::IceRestart),
            ("icetcp", MatrixIngest::Whip, Probe::IceTcp),
            ("fetch", MatrixIngest::MoqQuic, Probe::MoqFetch),
        ] {
            seq += 1;
            let stream = format!("{}_{seq}_{suffix}", args.stream_prefix);
            let duration = probe.duration(args.case_duration, global.connect_timeout);
            cases.extend(
                server
                    .run_group(
                        &stream,
                        ingest,
                        &[probe],
                        duration,
                        matrix_group_budget(duration, 1)?,
                    )
                    .await,
            );
        }
    }
    Ok(MatrixReport::new(entry, cases))
}

fn matrix_group_budget(case_duration: Duration, egress_count: usize) -> ClientResult<Duration> {
    validate_timeout("case_duration", case_duration)?;
    let mult = u32::try_from(egress_count)
        .ok()
        .and_then(|n| n.checked_add(2))
        .ok_or_else(|| {
            ClientError::InvalidArgument(
                "case_duration budget overflows representable clock range".into(),
            )
        })?;
    let budget = case_duration
        .checked_mul(mult)
        .and_then(|d| d.checked_add(Duration::from_secs(10)))
        .ok_or_else(|| {
            ClientError::InvalidArgument(
                "case_duration budget overflows representable clock range".into(),
            )
        })?;
    validate_timeout("case_duration", budget)?;
    Ok(budget)
}

fn matrix_synthetic_args() -> SyntheticArgs {
    SyntheticArgs {
        gop: 15,
        ..Default::default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Probe {
    Playback(MatrixEgress),
    Simulcast,
    IceRestart,
    IceTcp,
    MoqFetch,
}

const MAX_TTFF_MS: u64 = 4000;
const LOW_SIZE: (u32, u32) = (160, 96);
const HIGH_SIZE: (u32, u32) = (320, 192);
const LOW_RID: &str = "l";
const HIGH_RID: &str = "h";
const ICE_RESTART_AFTER: Duration = Duration::from_millis(900);
const ICE_RESTART_MEDIA_WINDOW: Duration = Duration::from_millis(1600);

enum PlaybackOutcome {
    Media(AudioCodecExpect),
    RejectionConfirmed,
}

impl Probe {
    fn egress(self) -> MatrixEgress {
        match self {
            Self::Playback(egress) => egress,
            Self::MoqFetch => MatrixEgress::MoqWt,
            Self::Simulcast | Self::IceRestart | Self::IceTcp => MatrixEgress::Whep,
        }
    }

    fn duration(self, requested: Duration, connect_timeout: Duration) -> Duration {
        match self {
            Self::Playback(_) => requested,
            Self::Simulcast => requested.max(Duration::from_millis(2600)),
            // Stop cancels a pending PATCH. Reserve its HTTP deadline in
            // addition to the trigger delay and the nomination/media window.
            Self::IceRestart => requested.max(
                ICE_RESTART_AFTER
                    .saturating_add(connect_timeout)
                    .saturating_add(ICE_RESTART_MEDIA_WINDOW),
            ),
            Self::IceTcp => requested.max(Duration::from_secs(2)),
            Self::MoqFetch => Duration::from_secs(3),
        }
    }

    fn ice_policy(self) -> IcePolicyChoice {
        match self {
            Self::IceTcp => IcePolicyChoice::TcpOnly,
            _ => IcePolicyChoice::UdpAndTcp,
        }
    }

    fn case(self, ingest: MatrixIngest) -> MatrixCaseResult {
        let (name, input, output) = match self {
            Self::Playback(out) => (
                format!("{ingest:?}->{out:?}"),
                format!("{ingest:?}"),
                format!("{out:?}"),
            ),
            Self::Simulcast => (
                "Advanced:SimulcastSwitch".into(),
                "Whip(Simulcast)".into(),
                "Whep(Switch l->h)".into(),
            ),
            Self::IceRestart => (
                "Advanced:IceRestart".into(),
                "Whip".into(),
                "Whep(IceRestart)".into(),
            ),
            Self::IceTcp => (
                "Advanced:IceTcp".into(),
                "Whip(TcpOnly)".into(),
                "Whep(TcpOnly)".into(),
            ),
            Self::MoqFetch => (
                "Advanced:MoqFetch".into(),
                "MoqQuic".into(),
                "MoqWt(StandaloneFetch)".into(),
            ),
        };
        MatrixCaseResult {
            name,
            ingest: input,
            egress: output,
            passed: false,
            stage: None,
            introspected: false,
            cleaned_up: false,
            stats: None,
            publisher: None,
            playback: None,
            error: None,
            elapsed_ms: 0,
        }
    }

    fn verify(self, case: &MatrixCaseResult, audio: AudioCodecExpect) -> Result<(), String> {
        let stats = case.stats.as_ref().ok_or("missing stats snapshot")?;
        if self == Self::MoqFetch {
            if stats.video_frames == 0 {
                return Err("MoQ FETCH returned zero video frames".into());
            }
            return evaluate_assertions(
                stats,
                &PullAssertions {
                    check_monotonic_pts: true,
                    ..Default::default()
                },
            )
            .map_err(|failures| failures.join("; "));
        }
        if self == Self::Simulcast {
            verify_layer_switch(case.playback.as_ref(), stats)?;
        }
        let assertions = PullAssertions {
            expect_video: Some(VideoCodecExpect::H264),
            expect_audio: Some(audio),
            min_video_frames: Some(5),
            min_audio_frames: (!matches!(audio, AudioCodecExpect::None)).then_some(5),
            max_ttff_ms: Some(MAX_TTFF_MS),
            // The matrix generates a Baseline stream with PTS == DTS.
            // General user-provided sources can contain reordered pictures.
            check_monotonic_pts: true,
        };
        evaluate_assertions(stats, &assertions).map_err(|failures| {
            let reason = failures.join("; ");
            if matches!(self, Self::Playback(MatrixEgress::Hls | MatrixEgress::HlsTs))
                && stats.ttff_ms.is_none()
                && let Some(hls) = case.playback.as_ref().and_then(|v| v.get("hls"))
                && hls.get("observation_end").and_then(serde_json::Value::as_str) == Some("window_elapsed")
                && let Some(window) = hls.get("window_ms").and_then(serde_json::Value::as_u64)
                && window < MAX_TTFF_MS
            {
                return format!("HLS observation window ({window}ms) was shorter than the TTFF limit ({MAX_TTFF_MS}ms). TTFF was not measured. {reason}");
            }
            if matches!(self, Self::Playback(MatrixEgress::MoqQuic | MatrixEgress::MoqWt))
                && stats.video_frames == 0 && stats.audio_frames == 0
            {
                let progress = case.playback.as_ref()
                    .and_then(|v| v.pointer("/moq/setup_progress"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown");
                format!("no MoQ media samples observed during playback (setup progress: {progress}). {reason}")
            } else {
                reason
            }
        })?;
        let counter = |path| {
            case.playback
                .as_ref()
                .and_then(|v| v.pointer(path))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default()
        };
        let gaps = counter("/rtp_sequence_gaps");
        if gaps != 0 {
            return Err(format!(
                "RTP playback encountered {gaps} unrepaired sequence gaps"
            ));
        }
        match self {
            Self::Playback(MatrixEgress::MoqQuic | MatrixEgress::MoqWt)
                if counter("/moq/late_objects") > 0 =>
            {
                Err(format!(
                    "MoQ playback discarded {} late objects",
                    counter("/moq/late_objects")
                ))
            }
            Self::IceRestart if counter("/webrtc_ice/restarts_started") == 0 => {
                Err("WHEP did not start the ICE restart".into())
            }
            Self::IceRestart if counter("/webrtc_ice/restarts") == 0 => {
                Err("WHEP did not apply the ICE restart response".into())
            }
            Self::IceRestart if counter("/webrtc_ice/restarts_renominated") == 0 => {
                Err("WHEP did not nominate a pair for the new ICE generation".into())
            }
            Self::IceRestart if counter("/webrtc_ice/restarts_video_delivered") == 0 => {
                Err("WHEP did not deliver new video after ICE restart and nomination".into())
            }
            Self::IceTcp if !tcp_selected(case.playback.as_ref()) => {
                Err("WHEP did not select an ICE TCP pair".into())
            }
            _ => Ok(()),
        }
    }
}

fn verify_layer_switch(
    detail: Option<&serde_json::Value>,
    stats: &StatsSnapshot,
) -> Result<(), String> {
    let fixed = detail.and_then(|d| d.pointer("/webrtc_layers/fixed"));
    let count = |key: &str| {
        fixed
            .and_then(|v| v.get(key))
            .and_then(|v| v.as_u64())
            .unwrap_or_default()
    };
    let started = count("started");
    let confirmed = count("confirmed");
    let delivered = count("video_delivered");
    let previous = stats.previous_keyframe_dimensions;
    let last = stats.last_keyframe_dimensions;
    // Default high-layer media may arrive before the first PATCH. Require
    // the final two distinct keyframe sizes in low-to-high order.
    let missing = if started == 0 {
        "start low selection"
    } else if confirmed == 0 {
        "confirm low selection"
    } else if delivered == 0 {
        "deliver fresh video after low confirmation"
    } else if last != Some(LOW_SIZE) && previous != Some(LOW_SIZE) {
        "observe a low-layer keyframe (160x96) before the final switch"
    } else if started < 2 {
        "start high selection"
    } else if confirmed < 2 {
        "confirm high selection"
    } else if delivered < 2 {
        "deliver fresh video after high confirmation"
    } else if previous != Some(LOW_SIZE) || last != Some(HIGH_SIZE) {
        "observe a high-layer keyframe (320x192) after the low layer"
    } else {
        return Ok(());
    };
    Err(format!(
        "WHEP did not {missing} before the simulcast sample ended"
    ))
}

fn tcp_selected(detail: Option<&serde_json::Value>) -> bool {
    detail
        .and_then(|v| v.pointer("/webrtc_ice/selected_pair/transport"))
        .and_then(serde_json::Value::as_str)
        == Some("tcp")
}

// A duration limit stops the source child token. A publisher cancellation
// stops the parent too, and a worker error can cancel both while draining.
// Read the HLS snapshot only after the pump has reaped every worker.
fn hls_playback_evidence(
    window: Duration,
    probe: HlsProbe,
    cancel: &CancellationToken,
    result: &ClientResult<PipelineReport>,
) -> serde_json::Value {
    let (stopped, progress) = probe.finish();
    let end = match result {
        Err(error) if error.is_cancelled() => "cancelled",
        Err(_) => "pull_failed",
        Ok(_) if cancel.is_cancelled() => "cancelled",
        Ok(_) if stopped => "window_elapsed",
        Ok(_) => "source_ended",
    };
    let mut hls = serde_json::json!({
        "window_ms": window.as_millis(),
        "max_ttff_ms": MAX_TTFF_MS,
        "observation_end": end,
    });
    if let Some(progress) = progress {
        // Allow-list actual engine counts. An absent snapshot is unknown,
        // and a partial segment can produce demux output before it completes.
        hls["playlists_fetched"] = progress.playlists_fetched.into();
        hls["segments_fetched"] = progress.segments_fetched.into();
        hls["parts_fetched"] = progress.parts_fetched.into();
        hls["demux_bytes"] = progress.bytes_received.into();
        hls["demux_units"] = progress.boxes_received.into();
        hls["demux_frames"] = progress.frames_emitted.into();
        hls["demux_media_samples"] = progress.media_samples_received.into();
        for (key, elapsed) in [
            ("first_playlist_ms", progress.first_playlist),
            ("first_media_request_ms", progress.first_media_request),
            ("first_media_complete_ms", progress.first_media_complete),
        ] {
            if let Some(elapsed) = elapsed {
                hls[key] = serde_json::json!(elapsed.as_millis());
            }
        }
    }
    serde_json::json!({ "hls": hls })
}

// Never copy the source/sink report wholesale. Other protocol reports include
// endpoints, and new diagnostic fields must opt into public matrix output.
fn playback_evidence(detail: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let detail = detail?;
    let mut evidence = serde_json::Map::new();
    if let Some(gaps) = super::confirmed_rtp_gaps(detail) {
        evidence.insert("rtp_sequence_gaps".into(), gaps.into());
    }
    if let Some(gaps) = super::webrtc_gap_evidence(detail) {
        evidence.insert("webrtc_rtp_gaps".into(), gaps);
    }
    let detail = detail.as_object()?;
    if let Some(moq) = detail.get("moq").filter(|value| value.is_object()) {
        let mut progress = serde_json::Map::new();
        for key in [
            "setup_progress",
            "late_objects",
            "bytes_sent",
            "bytes_received",
            "frames_delivered",
            "frames_published",
        ] {
            if let Some(value) = moq.get(key) {
                progress.insert(key.into(), value.clone());
            }
        }
        if let Some(first) = super::first_moq_late_object(moq) {
            progress.insert("first_late_object".into(), first);
        }
        if !progress.is_empty() {
            evidence.insert("moq".into(), serde_json::Value::Object(progress));
        }
    }
    for key in [
        "webrtc_ice",
        "webrtc_tracks",
        "webrtc_layers",
        "webrtc_sync",
    ] {
        if let Some(value) = detail.get(key) {
            evidence.insert(key.into(), value.clone());
        }
    }
    (!evidence.is_empty()).then_some(serde_json::Value::Object(evidence))
}

impl MatrixServer<'_> {
    fn publish(
        &self,
        stream: &str,
        ingest: MatrixIngest,
        probe: Probe,
        budget: Duration,
        stop: CancellationToken,
        cancel: CancellationToken,
    ) -> ClientResult<tokio::task::JoinHandle<ClientResult<PipelineReport>>> {
        let (protocol, url) = self.ingest_endpoint(stream, ingest);
        let target = PreparedTarget::parse(&url, Some(protocol), Direction::Push)?;
        let mut synthetic = matrix_synthetic_args();
        if probe == Probe::Simulcast {
            synthetic.simulcast = vec![
                SimulcastSpec {
                    rid: LOW_RID.into(),
                    width: LOW_SIZE.0,
                    height: LOW_SIZE.1,
                    bitrate_bps: 150_000,
                },
                SimulcastSpec {
                    rid: HIGH_RID.into(),
                    width: HIGH_SIZE.0,
                    height: HIGH_SIZE.1,
                    bitrate_bps: 450_000,
                },
            ];
        }
        let simulcast = synthetic.simulcast.clone();
        let source = spawn_synthetic_source(synthetic, stop)?;
        let config = ProtocolPushConfig {
            target,
            global: self.global.clone(),
            rtsp_transport: RtspTransportMode::Tcp,
            ice_policy: probe.ice_policy(),
            ice_servers: Vec::new(),
            ice_restart_after: None,
            ice_restart_rebind: false,
            simulcast,
            moq_underlay: if probe == Probe::MoqFetch {
                MoqUnderlayChoice::Quic
            } else {
                MoqUnderlayChoice::Auto
            },
            moq_publish_mode: MoqPublishModeChoice::Publish,
            keyframe_tx: source.keyframe_tx.clone(),
        };
        let sink = spawn_protocol_push_sink(config, ClientTap::default(), cancel.clone())?;
        Ok(tokio::spawn(run_fanout_pump(
            source,
            vec![sink],
            Some(budget),
            None,
            cancel,
        )))
    }

    async fn playback(
        &self,
        stream: &str,
        probe: Probe,
        duration: Duration,
        cancel: CancellationToken,
        case: &mut MatrixCaseResult,
    ) -> ClientResult<PlaybackOutcome> {
        let (protocol, url, whep_mode, audio) = self.egress_endpoint(stream, probe.egress());
        if probe.egress() == MatrixEgress::HttpflvStdRejectAudio {
            check_standard_flv_rejection(&url, self.global).await?;
            return Ok(PlaybackOutcome::RejectionConfirmed);
        }
        let target = PreparedTarget::parse(&url, Some(protocol), Direction::Pull)?;
        let mut config = ProtocolPullConfig {
            target,
            global: self.global.clone(),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode,
            ice_policy: probe.ice_policy(),
            ice_servers: Vec::new(),
            layer: None,
            switch_layer_after: Vec::new(),
            auto_layer_after: None,
            request_keyframe_after: None,
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq: Default::default(),
            ordered: false,
        };
        match probe {
            Probe::IceRestart => {
                config.ice_restart_after = Some(ICE_RESTART_AFTER);
                config.ice_restart_rebind = true;
            }
            Probe::MoqFetch => {
                config.moq_underlay = MoqUnderlayChoice::Webtransport;
                config.moq = MoqPullPlan::Standalone {
                    track: moq_formats::primitives::FullTrackName::VIDEO_TRACK_NAME.into(),
                    range: moq_client::engine::MoqFetchRange::LatestGroup,
                    order: moq_formats::transport::params::GroupOrder::Ascending,
                };
            }
            _ => {}
        }
        let (purpose, sink) = if probe == Probe::Simulcast {
            let (sink, keyframe) = spawn_keyframe_stats_sink("matrix-stats", LOW_SIZE);
            let sequence = LayerProbe {
                initial: LOW_RID.into(),
                next: HIGH_RID.into(),
                keyframe,
            };
            (PullPurpose::ProbeLayers(sequence), sink)
        } else {
            (PullPurpose::Playback, spawn_stats_sink("matrix-stats"))
        };
        let (source, hls) = if matches!(probe.egress(), MatrixEgress::Hls | MatrixEgress::HlsTs) {
            let (source, hls) = spawn_hls_probe(config, cancel.clone())?;
            (source, Some(hls))
        } else {
            let (source, _) =
                spawn_pull_with_selection(config, ClientTap::default(), cancel.clone(), purpose)?;
            (source, None)
        };
        let result =
            run_fanout_pump(source, vec![sink], Some(duration), None, cancel.clone()).await;
        case.playback = match hls {
            Some(hls) => Some(hls_playback_evidence(duration, hls, &cancel, &result)),
            None => result
                .as_ref()
                .ok()
                .and_then(|report| playback_evidence(report.source.detail.as_ref())),
        };
        case.stats = result?.sinks.into_iter().next().and_then(|s| s.stats);
        Ok(PlaybackOutcome::Media(audio))
    }

    async fn run_group(
        &self,
        stream: &str,
        ingest: MatrixIngest,
        probes: &[Probe],
        duration: Duration,
        budget: Duration,
    ) -> Vec<MatrixCaseResult> {
        let Some(&first) = probes.first() else {
            return Vec::new();
        };
        let started = Instant::now();
        let mut cases: Vec<_> = probes.iter().map(|p| p.case(ingest)).collect();
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        // A publisher abort must not stop a sibling pull before this group
        // observes the publisher's result. Normal shutdown stops only the
        // producer so the protocol sink can finish its handshake.
        let publisher_cancel = cancel.child_token();
        let stop = publisher_cancel.child_token();
        let mut publisher = match self.publish(
            stream,
            ingest,
            first,
            budget,
            stop.clone(),
            publisher_cancel,
        ) {
            Ok(task) => task,
            Err(error) => {
                for case in &mut cases {
                    case.fail(MatrixStage::Publish, error.public_message());
                    case.elapsed_ms = elapsed_ms(started);
                }
                return cases;
            }
        };
        let mut ended = None;
        // FETCH needs a retained keyframe. Ingest counters alone can
        // advance while the first GOP is still in the mix queue.
        let readiness = if probes.contains(&Probe::MoqFetch) {
            StreamCheck::VideoReplay
        } else {
            StreamCheck::Active
        };
        let activation = tokio::select! {
            biased;
            result = &mut publisher => { ended = Some(result); None }
            active = readiness.wait(self.http_base, stream, self.global, Duration::from_secs(6)) => Some(active),
        };
        let mut completed = 0;
        if matches!(activation, Some(Ok(()))) {
            for (probe, case) in probes.iter().copied().zip(&mut cases) {
                case.introspected = true;
                let start = Instant::now();
                let pull_cancel = cancel.child_token();
                let result = {
                    let pull = self.playback(stream, probe, duration, pull_cancel.clone(), case);
                    tokio::pin!(pull);
                    tokio::select! {
                        biased;
                        result = &mut publisher => {
                            ended = Some(result);
                            pull_cancel.cancel();
                            // Drain any started source and sink, even when the
                            // prerequisite terminated during a pull.
                            let _ = pull.await;
                            None
                        }
                        result = &mut pull => Some(result),
                    }
                };
                case.elapsed_ms = elapsed_ms(start);
                let Some(result) = result else {
                    break;
                };
                // A cancelled pull may still return a clean report. Keep its
                // measurements, but only verify a pull that completed first.
                match result {
                    Ok(PlaybackOutcome::Media(audio)) => {
                        if let Err(message) = probe.verify(case, audio) {
                            case.fail(MatrixStage::Verify, message);
                        }
                    }
                    Ok(PlaybackOutcome::RejectionConfirmed) => {}
                    Err(error) => case.fail(MatrixStage::Pull, error.public_message()),
                }
                completed += 1;
            }
        }
        let premature = ended.is_some();
        stop.cancel();
        let result = match ended {
            Some(result) => result,
            None => publisher.await,
        };
        let evidence = match &result {
            Ok(Ok(report)) => {
                playback_evidence(report.sinks.first().and_then(|sink| sink.detail.as_ref()))
            }
            _ => None,
        };
        let publish_error = publisher_error(result).or_else(|| {
            premature.then(|| "publisher ended before the requested cases completed".into())
        });
        let activation_error = activation.and_then(Result::err).map(|e| e.public_message());
        let cleanup_error = StreamCheck::Removed
            .wait(self.http_base, stream, self.global, Duration::from_secs(4))
            .await
            .err()
            .map(|e| e.public_message());

        for (index, case) in cases.iter_mut().enumerate() {
            case.publisher = evidence.clone();
            case.cleaned_up = cleanup_error.is_none();
            if index >= completed {
                if let Some(message) = &publish_error {
                    case.fail(MatrixStage::Publish, message.clone());
                }
                if let Some(message) = &activation_error {
                    case.fail(MatrixStage::Activation, message.clone());
                }
            } else if !premature {
                if let Some(message) = &publish_error {
                    case.fail(MatrixStage::PublisherStop, message.clone());
                } else if first == Probe::IceTcp && !tcp_selected(case.publisher.as_ref()) {
                    case.fail(
                        MatrixStage::Verify,
                        "WHIP did not select an ICE TCP pair".into(),
                    );
                }
            }
            if let Some(message) = &cleanup_error {
                case.fail(MatrixStage::Cleanup, message.clone());
            }
            case.passed = case.stage.is_none();
        }
        cases
    }
}

fn case_error<const N: usize>(errors: [Option<String>; N]) -> Option<String> {
    errors
        .into_iter()
        .flatten()
        .reduce(|a, b| format!("{a}. {b}"))
}

#[test]
fn only_the_restart_probe_reserves_time_for_patch_and_new_media() {
    let requested = Duration::from_secs(3);
    let http = Duration::from_secs(4);
    let duration = Probe::IceRestart.duration(requested, http);
    assert_eq!(
        duration,
        ICE_RESTART_AFTER + http + ICE_RESTART_MEDIA_WINDOW
    );
    assert_eq!(
        Probe::IceRestart.duration(duration + requested, http),
        duration + requested
    );
    for probe in [
        Probe::Playback(MatrixEgress::Whep),
        Probe::Simulcast,
        Probe::IceTcp,
        Probe::MoqFetch,
    ] {
        assert_eq!(probe.duration(requested, http), requested);
    }
    assert!(matrix_group_budget(Probe::IceRestart.duration(requested, Duration::MAX), 1).is_err());
}

#[test]
fn simulcast_reports_the_unfinished_step_and_requires_both_keyframe_sizes() {
    let probe = Probe::Simulcast;
    let mut case = probe.case(MatrixIngest::Whip);
    let high = (320, 192);
    let low = (160, 96);
    for (started, confirmed, delivered, previous, last, reason) in [
        (0, 0, 0, None, high, "start low"),
        (1, 0, 0, None, high, "confirm low"),
        (1, 1, 0, Some(high), low, "video after low"),
        (1, 1, 1, None, high, "low-layer keyframe"),
        (1, 1, 1, Some(high), low, "start high"),
        (2, 1, 1, Some(high), low, "confirm high"),
        (2, 2, 1, Some(low), high, "video after high"),
        (2, 2, 2, None, high, "low-layer keyframe"),
        (2, 2, 2, Some(high), low, "high-layer keyframe"),
        (2, 2, 2, Some(low), high, ""),
    ] {
        case.stats = Some(StatsSnapshot {
            ttff_ms: Some(500),
            video_codec: Some("H264".into()),
            audio_codec: Some("OPUS".into()),
            video_frames: 94,
            video_keyframes: 7,
            audio_frames: 120,
            first_keyframe_dimensions: Some(high),
            previous_keyframe_dimensions: previous,
            last_keyframe_dimensions: Some(last),
            ..Default::default()
        });
        case.playback = playback_evidence(Some(&serde_json::json!({
            "webrtc_layers": { "fixed": {
                "started": started, "confirmed": confirmed, "video_delivered": delivered
            }}
        })));
        let result = probe.verify(&case, AudioCodecExpect::Opus);
        if reason.is_empty() {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert!(error.contains(reason), "expected {reason}, got {error}");
        }
    }
}

#[test]
fn ice_restart_requires_new_nomination_and_post_confirmation_video() {
    let probe = Probe::IceRestart;
    let mut case = probe.case(MatrixIngest::Whip);
    case.stats = Some(StatsSnapshot {
        ttff_ms: Some(562),
        video_codec: Some("H264".into()),
        audio_codec: Some("OPUS".into()),
        video_frames: 92,
        video_keyframes: 7,
        audio_frames: 113,
        ..Default::default()
    });
    // The original, nominated pair may still deliver media while the
    // restart is pending. Neither is evidence about the new generation.
    let mut detail = serde_json::json!({
        "webrtc_ice": { "selected_pair": { "transport": "udp", "nominated": true } }
    });
    for (field, reason) in [
        ("restarts_started", "did not start"),
        ("restarts", "did not apply"),
        ("restarts_renominated", "did not nominate"),
        ("restarts_video_delivered", "did not deliver new video"),
    ] {
        case.playback = playback_evidence(Some(&detail));
        let error = probe.verify(&case, AudioCodecExpect::Opus).unwrap_err();
        assert!(error.contains(reason), "{error}");
        detail["webrtc_ice"][field] = serde_json::json!(1);
    }
    case.playback = playback_evidence(Some(&detail));
    probe.verify(&case, AudioCodecExpect::Opus).unwrap();
}

#[test]
fn matrix_rejects_confirmed_rtp_gaps_without_exposing_transport_addresses() {
    for (egress, detail) in [
        (
            MatrixEgress::Rtsp,
            serde_json::json!({
                "peer_addr": "PRIVATE", "tracks": [
                    {"transport": "PRIVATE", "rtp_sequence_gaps": 1},
                    {"rtp_sequence_gaps": 2}
                ]
            }),
        ),
        (
            MatrixEgress::Whep,
            serde_json::json!({"rtp_sequence_gaps": 3, "peer": "PRIVATE"}),
        ),
    ] {
        let probe = Probe::Playback(egress);
        let mut case = probe.case(MatrixIngest::Rtmp);
        case.stats = Some(StatsSnapshot {
            ttff_ms: Some(12),
            video_codec: Some("H264".into()),
            audio_codec: Some("OPUS".into()),
            video_frames: 150,
            video_keyframes: 10,
            audio_frames: 497,
            ..Default::default()
        });
        case.playback = playback_evidence(Some(&detail));
        assert_eq!(
            case.playback,
            Some(serde_json::json!({"rtp_sequence_gaps":3}))
        );
        assert!(
            probe
                .verify(&case, AudioCodecExpect::Opus)
                .unwrap_err()
                .contains("3 unrepaired")
        );
        let mut text = Vec::new();
        super::write_protocol_detail(&mut text, Some(&detail)).unwrap();
        assert_eq!(text, b"  RTP rtp_sequence_gaps=3\n");
        case.playback = playback_evidence(Some(&serde_json::json!({"rtp_sequence_gaps":0})));
        probe.verify(&case, AudioCodecExpect::Opus).unwrap();
    }
    for missing in [
        serde_json::json!({"tracks":[]}),
        serde_json::json!({"tracks":[{"rtp_sequence_gaps":"PRIVATE"}]}),
    ] {
        assert!(playback_evidence(Some(&missing)).is_none());
    }
}

#[test]
fn webrtc_gap_evidence_is_bounded_and_shared_by_matrix_and_text() {
    let mut detail = serde_json::json!({
        "rtp_sequence_gaps": 1,
        "webrtc_rtp_gaps": {
            "audio": {"events": 0, "last": null, "ssrc": "PRIVATE"},
            "video": {"events": 1, "last": {"expected": 65535, "received": 1, "name": "PRIVATE"}},
            "peer": "PRIVATE"
        }
    });
    let expected = serde_json::json!({
        "audio": {"events": 0, "last": null},
        "video": {"events": 1, "last": {"expected": 65535, "received": 1}}
    });
    let evidence = playback_evidence(Some(&detail)).unwrap();
    assert_eq!(evidence["webrtc_rtp_gaps"], expected);
    assert_eq!(evidence["rtp_sequence_gaps"], 1);
    assert!(!evidence.to_string().contains("PRIVATE"));
    let mut text = Vec::new();
    super::write_protocol_detail(&mut text, Some(&detail)).unwrap();
    assert_eq!(
        String::from_utf8(text).unwrap(),
        format!("  RTP rtp_sequence_gaps=1\n  WebRTC webrtc_rtp_gaps={expected}\n")
    );

    for (path, malformed) in [
        ("/video/last/expected", serde_json::json!(65536)),
        ("/video/last/received", serde_json::json!("PRIVATE")),
        ("/audio/events", serde_json::json!(1)),
        ("/video/events", serde_json::json!(2)),
        ("/video/last", serde_json::Value::Null),
    ] {
        detail["webrtc_rtp_gaps"] = expected.clone();
        *detail["webrtc_rtp_gaps"].pointer_mut(path).unwrap() = malformed;
        let evidence = playback_evidence(Some(&detail)).unwrap();
        assert_eq!(evidence, serde_json::json!({"rtp_sequence_gaps": 1}));
        let mut text = Vec::new();
        super::write_protocol_detail(&mut text, Some(&detail)).unwrap();
        assert_eq!(text, b"  RTP rtp_sequence_gaps=1\n");
    }
}

#[test]
fn matrix_rejects_track_timestamp_regressions_even_with_full_frame_counts() {
    let probe = Probe::Playback(MatrixEgress::MoqQuic);
    let mut case = probe.case(MatrixIngest::Cmaf);
    for (video, audio) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
        case.stats = Some(StatsSnapshot {
            ttff_ms: Some(36),
            video_codec: Some("H264".into()),
            audio_codec: Some("OPUS".into()),
            video_frames: 97,
            video_keyframes: 7,
            audio_frames: 160,
            video_pts_regressions: video,
            audio_pts_regressions: audio,
            ..Default::default()
        });
        let result = probe.verify(&case, AudioCodecExpect::Opus);
        if video + audio == 0 {
            result.unwrap();
            let detail = serde_json::json!({"moq":{"late_objects":2}});
            case.playback = playback_evidence(Some(&detail));
            assert!(
                probe
                    .verify(&case, AudioCodecExpect::Opus)
                    .unwrap_err()
                    .contains("2 late objects")
            );
            case.playback = None;
        } else {
            assert!(result.unwrap_err().contains("non-monotonic PTS"));
        }
    }
    assert!(
        Probe::MoqFetch
            .verify(&case, AudioCodecExpect::None)
            .unwrap_err()
            .contains("non-monotonic PTS")
    );
}

#[test]
fn moq_first_late_evidence_is_bounded_and_redacted_in_matrix_and_text() {
    let mut detail = serde_json::json!({
        "moq": {
            "late_objects": 2,
            "first_late_object": {
                "track": "audio", "alias": 4, "group": 7, "subgroup": null,
                "object": 13, "newer_group": 9,
                "name": "PRIVATE", "payload": "PRIVATE"
            }
        }
    });
    let evidence = playback_evidence(Some(&detail)).unwrap();
    let expected = serde_json::json!({
        "track": "audio", "alias": 4, "group": 7, "subgroup": null,
        "object": 13, "newer_group": 9
    });
    assert_eq!(evidence["moq"]["first_late_object"], expected);
    assert_eq!(evidence["moq"]["late_objects"], 2);
    let mut text = Vec::new();
    super::write_protocol_detail(&mut text, Some(&detail)).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains(&format!("late_objects=2 first_late_object={expected}")));
    assert!(!text.contains("PRIVATE"));
    for key in [
        "track",
        "group",
        "object",
        "subgroup",
        "alias",
        "newer_group",
    ] {
        detail["moq"]["first_late_object"] = expected.clone();
        detail["moq"]["first_late_object"][key] = "PRIVATE".into();
        let evidence = playback_evidence(Some(&detail)).unwrap();
        assert_eq!(evidence["moq"]["late_objects"], 2);
        assert!(evidence["moq"].get("first_late_object").is_none());
    }
}

#[test]
fn moq_control_progress_is_not_media_or_inferred_from_an_absent_report() {
    let probe = Probe::Playback(MatrixEgress::MoqWt);
    let mut case = probe.case(MatrixIngest::Rtsp);
    case.stats = Some(StatsSnapshot::default());
    let verify = |case: &MatrixCaseResult| probe.verify(case, AudioCodecExpect::Opus).unwrap_err();
    assert!(verify(&case).contains("setup progress: unknown"));
    let detail = serde_json::json!({
        "endpoint": "PRIVATE",
        "moq": {
            "setup_progress": "subscribed",
            "bytes_received": 1400,
            "bytes_sent": 1200,
            "frames_delivered": 2,
            "namespace": "PRIVATE"
        }
    });
    case.playback = playback_evidence(Some(&detail));
    let evidence = case.playback.as_ref().unwrap();
    assert!(!evidence.to_string().contains("PRIVATE"));
    assert_eq!(evidence["moq"]["bytes_received"], 1400);
    assert!(verify(&case).contains("setup progress: subscribed"));
}

#[cfg(test)]
mod hls_tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    async fn get(listener: &TcpListener, path: &str) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let mut n = 0;
        while !request[..n].ends_with(b"\r\n\r\n") {
            let count = socket.read(&mut request[n..]).await.unwrap();
            assert_ne!(count, 0);
            n += count;
        }
        assert!(request[..n].starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
        socket
    }

    fn test_server<'a>(global: &'a GlobalOpts, base: &'a str) -> MatrixServer<'a> {
        MatrixServer {
            global,
            http_base: base,
            host: "127.0.0.1",
            rtmp_port: 0,
            rtsp_port: 0,
            moq_port: 0,
            moq_wt_path: "/moq",
        }
    }

    #[tokio::test]
    async fn hls_failure_before_setup_has_no_invented_counters() {
        let global = GlobalOpts {
            headers: vec!["PRIVATE".into()],
            ..Default::default()
        };
        let server = test_server(&global, "http://127.0.0.1");
        let probe = Probe::Playback(MatrixEgress::HlsTs);
        let mut case = probe.case(MatrixIngest::Rtsp);
        let result = server
            .playback(
                "PRIVATE",
                probe,
                Duration::from_secs(3),
                CancellationToken::new(),
                &mut case,
            )
            .await;
        assert!(matches!(result, Err(ClientError::InvalidArgument(_))));
        assert!(case.stats.is_none());
        assert_eq!(
            case.playback,
            Some(serde_json::json!({"hls": {
                "observation_end": "pull_failed", "window_ms": 3000, "max_ttff_ms": 4000
            }}))
        );
    }

    // Leave the actual GET unanswered. Freeze the clock only once the real
    // loopback peer has observed it, so timeouts cannot race socket setup.
    async fn stalled_pull(
        egress: MatrixEgress,
        window: Duration,
        cancel_at_request: bool,
    ) -> (MatrixCaseResult, ClientResult<PlaybackOutcome>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let global = GlobalOpts::default();
        let server = test_server(&global, &base);
        let probe = Probe::Playback(egress);
        let mut case = probe.case(MatrixIngest::Rtsp);
        let cancel = CancellationToken::new();
        let peer = async {
            let socket = if egress == MatrixEgress::HlsTs {
                let mut first = get(&listener, "/hls/v1/live/PRIVATE/index-ts.m3u8").await;
                let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n/PRIVATE.ts?token=SECRET\n#EXT-X-ENDLIST\n";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{playlist}",
                    playlist.len()
                );
                first.write_all(response.as_bytes()).await.unwrap();
                drop(first);
                get(&listener, "/PRIVATE.ts?token=SECRET").await
            } else {
                get(&listener, "/hls/v1/live/PRIVATE/master.m3u8").await
            };
            if cancel_at_request {
                cancel.cancel();
            } else {
                tokio::time::pause();
            }
            socket
        };
        let pull = server.playback("PRIVATE", probe, window, cancel.clone(), &mut case);
        let (_socket, result) =
            tokio::time::timeout(Duration::from_secs(45), async { tokio::join!(peer, pull) })
                .await
                .unwrap();
        let json = serde_json::to_string(&case).unwrap();
        for private in ["PRIVATE", "SECRET", "127.0.0.1", "final_url"] {
            assert!(!json.contains(private), "{json}");
        }
        (case, result)
    }

    #[tokio::test]
    async fn hls_short_window_keeps_setup_evidence_without_measuring_ttff() {
        let (case, result) = stalled_pull(MatrixEgress::Hls, Duration::from_secs(3), false).await;
        result.unwrap();
        let hls = &case.playback.as_ref().unwrap()["hls"];
        assert_eq!(hls["observation_end"], "window_elapsed");
        assert_eq!(hls["window_ms"], 3000);
        assert_eq!(hls["max_ttff_ms"], 4000);
        assert_eq!(hls["playlists_fetched"], 0);
        assert!(hls.get("first_playlist_ms").is_none());
        assert!(hls.get("first_media_request_ms").is_none());
        assert!(case.stats.as_ref().unwrap().ttff_ms.is_none());
        let error = Probe::Playback(MatrixEgress::Hls)
            .verify(&case, AudioCodecExpect::Opus)
            .unwrap_err();
        assert!(error.contains("TTFF was not measured"), "{error}");
        assert!(
            error.contains("expected at least 5 video frames"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn hls_ts_window_keeps_an_unfinished_segment_and_still_fails_verification() {
        let (case, result) = stalled_pull(MatrixEgress::HlsTs, Duration::from_secs(3), false).await;
        result.unwrap();
        let hls = &case.playback.as_ref().unwrap()["hls"];
        assert_eq!(hls["observation_end"], "window_elapsed");
        assert_eq!(hls["playlists_fetched"], 1);
        assert!(hls["first_media_request_ms"].is_u64());
        assert!(hls.get("first_media_complete_ms").is_none());
        assert_eq!(hls["segments_fetched"], 0);
        assert_eq!(hls["demux_media_samples"], 0);
        let error = Probe::Playback(MatrixEgress::HlsTs)
            .verify(&case, AudioCodecExpect::Opus)
            .unwrap_err();
        assert!(error.contains("TTFF was not measured"), "{error}");
    }

    #[tokio::test]
    async fn hls_ts_segment_timeout_keeps_playlist_and_original_pull_error() {
        let (case, result) =
            stalled_pull(MatrixEgress::HlsTs, Duration::from_secs(30), false).await;
        let error = result.err().expect("read timeout");
        assert!(
            matches!(
                error,
                ClientError::Hls(hls_client::errors::HlsClientError::ReadIdleTimeout(_))
            ),
            "{error:?}"
        );
        assert!(case.stats.is_none());
        let hls = &case.playback.as_ref().unwrap()["hls"];
        assert_eq!(hls["observation_end"], "pull_failed");
        assert_eq!(hls["playlists_fetched"], 1);
        assert_eq!(hls["segments_fetched"], 0);
        assert_eq!(hls["demux_bytes"], 0);
        assert!(hls["first_playlist_ms"].is_u64());
        assert!(hls["first_media_request_ms"].is_u64());
        assert!(hls.get("first_media_complete_ms").is_none());
    }

    #[tokio::test]
    async fn hls_ts_cancelled_pull_is_distinct_from_the_observation_limit() {
        let (case, _) = stalled_pull(MatrixEgress::HlsTs, Duration::from_secs(3), true).await;
        let hls = &case.playback.as_ref().unwrap()["hls"];
        assert_eq!(hls["observation_end"], "cancelled");
        assert_eq!(hls["playlists_fetched"], 1);
        assert_eq!(hls["segments_fetched"], 0);
        assert!(hls["first_media_request_ms"].is_u64());
        assert!(hls.get("first_media_complete_ms").is_none());
    }

    #[test]
    fn hls_ttff_and_sample_minima_remain_independent() {
        let probe = Probe::Playback(MatrixEgress::HlsTs);
        for (ttff_ms, videos) in [(4000, 5), (4001, 5), (2000, 1)] {
            let mut case = probe.case(MatrixIngest::Rtsp);
            case.stats = Some(StatsSnapshot {
                ttff_ms: Some(ttff_ms),
                video_codec: Some("H264".into()),
                video_frames: videos,
                ..Default::default()
            });
            let result = probe.verify(&case, AudioCodecExpect::None);
            if ttff_ms > 4000 {
                assert!(result.unwrap_err().contains("got 4001ms"));
            } else if videos < 5 {
                let error = result.unwrap_err();
                assert!(error.contains("expected at least 5 video frames"));
                assert!(!error.contains("TTFF"));
            } else {
                result.unwrap();
            }
        }
    }
}

#[test]
fn publisher_failures_are_visible_even_when_the_pull_also_failed() {
    let cancelled = client_utils::errors::ClientUtilsError::Cancelled.into();
    assert!(publisher_error::<()>(Ok(Err(cancelled))).is_none());
    let failed = publisher_error::<()>(Ok(Err(ClientError::Timeout("draining"))));
    let message = case_error([Some("pull failed".into()), failed]).unwrap();
    assert!(message.contains("pull failed") && message.contains("draining"));
}

#[tokio::test]
async fn publisher_exit_during_playback_blocks_the_case_despite_a_clean_pull_stop() {
    let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let global = GlobalOpts {
        cert_sha256: vec!["01".repeat(32)],
        ..Default::default()
    };
    let server = MatrixServer {
        global: &global,
        http_base: "http://127.0.0.1",
        host: "127.0.0.1",
        rtmp_port: 0,
        rtsp_port: 0,
        moq_port: peer.local_addr().unwrap().port(),
        moq_wt_path: "/moq",
    };
    let probe = Probe::Playback(MatrixEgress::MoqQuic);
    let mut case = probe.case(MatrixIngest::Cmaf);
    case.introspected = true;
    let cancel = CancellationToken::new();
    // Reproduce the publisher-first branch of run_group. Wait for the QUIC
    // Initial so Stop drains a real pull before any media can be received.
    let publisher_exit = async {
        assert!(peer.recv(&mut [0; 2048]).await.unwrap() > 0);
        cancel.cancel();
    };
    let pull = server.playback(
        "stalled",
        probe,
        Duration::from_secs(30),
        cancel.clone(),
        &mut case,
    );
    let (_, drained) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(publisher_exit, pull)
    })
    .await
    .unwrap();
    drained.unwrap();
    assert_eq!(case.stats.as_ref().unwrap().video_frames, 0);
    case.fail(MatrixStage::Publish, "publisher ended".into());
    assert_eq!(case.stage, Some(MatrixStage::Publish));
    assert_eq!(case.error.as_deref(), Some("publisher ended"));
    assert!(case.blocked());
}

fn publisher_error<T>(result: Result<ClientResult<T>, tokio::task::JoinError>) -> Option<String> {
    let error = match result {
        Ok(Ok(_)) => return None,
        Ok(Err(error)) if error.is_cancelled() => return None,
        Ok(Err(error)) => error,
        Err(join) => ClientError::task_failure(join),
    };
    Some(format!("push error: {}", error.public_message()))
}

impl MatrixServer<'_> {
    fn ingest_endpoint(&self, stream: &str, ingest: MatrixIngest) -> (ProtocolKind, String) {
        let Self {
            http_base,
            host,
            rtmp_port,
            rtsp_port,
            moq_port,
            moq_wt_path,
            ..
        } = *self;
        let wt_path = if moq_wt_path.is_empty() {
            "/moq"
        } else {
            moq_wt_path
        };
        match ingest {
            MatrixIngest::Rtmp => (
                ProtocolKind::Rtmp,
                format!("rtmp://{host}:{rtmp_port}/live/{stream}"),
            ),
            MatrixIngest::Rtsp => (
                ProtocolKind::Rtsp,
                format!("rtsp://{host}:{rtsp_port}/live/{stream}"),
            ),
            MatrixIngest::Whip => (
                ProtocolKind::Whip,
                format!("{http_base}/webrtc/v1/whip/live/{stream}"),
            ),
            MatrixIngest::Cmaf => (
                ProtocolKind::Cmaf,
                format!("{http_base}/cmaf/v1/live/{stream}"),
            ),
            MatrixIngest::MoqQuic => (
                ProtocolKind::MoqRawQuic,
                format!("moqt://{host}:{moq_port}{wt_path}/live/{stream}"),
            ),
            MatrixIngest::MoqWt => (
                ProtocolKind::MoqWebTransport,
                format!("https://{host}:{moq_port}{wt_path}/live/{stream}"),
            ),
        }
    }

    fn egress_endpoint(
        &self,
        stream: &str,
        egress: MatrixEgress,
    ) -> (ProtocolKind, String, WhepModeChoice, AudioCodecExpect) {
        let Self {
            http_base,
            host,
            rtmp_port,
            rtsp_port,
            moq_port,
            moq_wt_path,
            ..
        } = *self;
        let wt_path = if moq_wt_path.is_empty() {
            "/moq"
        } else {
            moq_wt_path
        };
        match egress {
            MatrixEgress::Httpflv => (
                ProtocolKind::HttpFlv,
                format!("{http_base}/live_stream/v1/live/{stream}.flv?flv=enhanced"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            // The synthetic stream uses Opus. Standard FLV can carry only its video track.
            MatrixEgress::HttpflvStd => (
                ProtocolKind::HttpFlv,
                format!("{http_base}/live_stream/v1/live/{stream}.flv?flv=standard&tracks=video"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::None,
            ),
            MatrixEgress::HttpflvStdRejectAudio => (
                ProtocolKind::HttpFlv,
                format!("{http_base}/live_stream/v1/live/{stream}.flv?flv=standard&tracks=auto"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::None,
            ),
            MatrixEgress::Httpfmp4 => (
                ProtocolKind::Httpfmp4,
                format!("{http_base}/fmp4/v1/live/{stream}.mp4"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::Hls => (
                ProtocolKind::Hls,
                format!("{http_base}/hls/v1/live/{stream}/master.m3u8"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::HlsTs => (
                ProtocolKind::Hls,
                format!("{http_base}/hls/v1/live/{stream}/index-ts.m3u8"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::Dash => (
                ProtocolKind::Dash,
                format!("{http_base}/dash/v1/live/{stream}/manifest.mpd"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::DashIsoff => (
                ProtocolKind::Dash,
                format!("{http_base}/dash/v1/live/{stream}/manifest-isoff.mpd"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::Rtmp => (
                ProtocolKind::Rtmp,
                format!("rtmp://{host}:{rtmp_port}/live/{stream}"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::Rtsp => (
                ProtocolKind::Rtsp,
                format!("rtsp://{host}:{rtsp_port}/live/{stream}"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::Whep => (
                ProtocolKind::Whep,
                format!("{http_base}/webrtc/v1/whep/live/{stream}"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::WhepServerOffer => (
                ProtocolKind::Whep,
                format!("{http_base}/webrtc/v1/whep/live/{stream}"),
                WhepModeChoice::ServerOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::MoqQuic => (
                ProtocolKind::MoqRawQuic,
                format!("moqt://{host}:{moq_port}{wt_path}/live/{stream}"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
            MatrixEgress::MoqWt => (
                ProtocolKind::MoqWebTransport,
                format!("https://{host}:{moq_port}{wt_path}/live/{stream}"),
                WhepModeChoice::ClientOffer,
                AudioCodecExpect::Opus,
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum StreamCheck {
    Active,
    VideoReplay,
    Removed,
}

impl StreamCheck {
    fn satisfied(self, response: ClientResult<serde_json::Value>) -> ClientResult<bool> {
        // The streams collection is paginated. Only a lookup of this key can
        // confirm that it is gone. Other HTTP errors never count as removal.
        let value = match response {
            Err(ClientError::DiscoveryStatus { status: 404 }) if matches!(self, Self::Removed) => {
                return Ok(true);
            }
            result => result?,
        };
        #[derive(Deserialize)]
        struct Stream {
            snapshot: Frames,
        }
        #[derive(Deserialize)]
        struct Frames {
            video_frames_total: u64,
            audio_frames_total: u64,
            gop_and_sync: Option<Gop>,
        }
        #[derive(Deserialize)]
        struct Gop {
            buffered_video_frames: u64,
        }
        let snapshot = serde_json::from_value::<Stream>(value)
            .at(ClientError::DiscoveryJson)?
            .snapshot;
        let active = snapshot.video_frames_total > 0 && snapshot.audio_frames_total > 0;
        Ok(match self {
            Self::Active => active,
            Self::VideoReplay => {
                active
                    && snapshot
                        .gop_and_sync
                        .is_some_and(|gop| gop.buffered_video_frames > 0)
            }
            Self::Removed => false,
        })
    }

    async fn wait(
        self,
        http_base: &str,
        stream: &str,
        global: &GlobalOpts,
        timeout: Duration,
    ) -> ClientResult<()> {
        let mut attempts = 0u32;
        let result = async {
            let cfg = build_http_config(global)?;
            let mut url = Url::parse(http_base)?;
            url.path_segments_mut()
                .map_err(|()| {
                    ClientError::InvalidArgument("matrix requires an HTTP base URL".into())
                })?
                .extend(["rest", "v1", "streams", "live", stream]);
            let deadline = tokio::time::Instant::now() + timeout;
            let mut failure = None;
            while tokio::time::Instant::now() < deadline {
                attempts += 1;
                let request = http_get_json(url.as_str(), &cfg);
                let response = tokio::time::timeout_at(deadline, request)
                    .await
                    .ctx(ClientError::DiscoveryTimeout, |_| {
                        frame!("matrix.request_timeout")
                    })?;
                // A valid pending snapshot supersedes a transient request error.
                failure = match self.satisfied(response) {
                    Ok(true) => return Ok(()),
                    Ok(false) => None,
                    Err(err) => Some(err),
                };
                let retry = tokio::time::Instant::now() + Duration::from_millis(30);
                tokio::time::sleep_until(retry.min(deadline)).await;
            }
            Err(failure.unwrap_or(ClientError::Timeout("checking stream state")))
        }
        .await;
        result.ctx(ClientError::MatrixProbe, |err| {
            let stage = match self {
                Self::Active => "active",
                Self::VideoReplay => "video_replay",
                Self::Removed => "removed",
            };
            frame!(
                "matrix.observe_stream",
                stage,
                attempts,
                timeout_ms = timeout.as_millis() as u64
            )
            .with_reason(err.reason())
        })
    }
}

async fn check_standard_flv_rejection(url: &str, global: &GlobalOpts) -> ClientResult<()> {
    // A generic 406 (e.g. no matching video) does not verify audio preservation.
    let response =
        get_json_for_status(&Url::parse(url)?, &build_http_config(global)?, 406..=406).await?;
    if response["code"] == "http.flv.standard_audio_unsupported"
        && response["codec"] == codec_common::audio::AudioCodecCommon::OPUS.get_codec_name()
    {
        return Ok(());
    }
    Err(ClientError::AssertionFailed(vec![
        "expected standard FLV to reject Opus with HTTP 406".into(),
    ]))
}

#[tokio::test]
async fn matrix_standard_flv_requires_an_opus_rejection_and_not_just_a_406() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let rejected = r#"{"code":"http.flv.standard_audio_unsupported","codec":"OPUS"}"#;
    for (status, body, accepted) in [
        (406, rejected, true),
        (
            406,
            r#"{"code":"http.flv.standard_audio_unsupported","codec":"AC3"}"#,
            false,
        ),
        (406, r#"{"code":"PRIVATE_OTHER","codec":"OPUS"}"#, false),
        (406, "", false),
        (403, rejected, false),
        (200, rejected, false),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/test.flv", listener.local_addr().unwrap());
        let serve = async {
            let mut reader = BufReader::new(listener.accept().await.unwrap().0);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        };
        let opts = GlobalOpts::default();
        let (_, result) = tokio::join!(serve, check_standard_flv_rejection(&url, &opts));
        assert_eq!(result.is_ok(), accepted, "{status} {body}");
        if let Err(error) = result {
            assert!(!error.public_message().contains("PRIVATE_OTHER"));
        }
    }
}

#[test]
fn discovery_classifies_a_dial_timeout_even_if_it_wins_the_outer_deadline() {
    use client_utils::{dial::DialStage, errors::ClientUtilsError};

    let request_error = |cause| {
        Err::<(), _>(cause)
            .ctx(ClientError::DiscoveryRequest, |_| {
                frame!("client.discovery_request")
            })
            .unwrap_err()
    };
    let error = request_error(ClientUtilsError::Network(NetworkError::DialTimeout(
        DialStage::Connect,
    )));
    let entry = MatrixEntry::failed(&error, Instant::now()).unwrap();
    assert_eq!(entry.status, "timed_out");
    assert_eq!(entry.http_status, None);
    let report = MatrixReport::new(entry, Vec::new());
    assert_eq!((report.total, report.failed, report.blocked), (0, 0, 0));
    let cancelled = request_error(ClientUtilsError::Cancelled);
    assert_eq!(
        MatrixEntry::failed(&cancelled, Instant::now())
            .unwrap()
            .status,
        "request_failed"
    );
}

#[test]
fn matrix_fetch_waits_for_retained_video_after_ingest_starts() {
    let mut response = serde_json::json!({
        "snapshot": {"video_frames_total": 1, "audio_frames_total": 1}
    });
    assert!(StreamCheck::Active.satisfied(Ok(response.clone())).unwrap());
    assert!(
        !StreamCheck::VideoReplay
            .satisfied(Ok(response.clone()))
            .unwrap()
    );
    for buffered in [0, 1] {
        response["snapshot"]["gop_and_sync"] =
            serde_json::json!({"buffered_video_frames": buffered});
        assert_eq!(
            StreamCheck::VideoReplay
                .satisfied(Ok(response.clone()))
                .unwrap(),
            buffered > 0
        );
    }
}

#[test]
fn matrix_cleanup_requires_confirmed_absence_and_preserves_invalid_responses() {
    let active =
        serde_json::json!({"snapshot": {"video_frames_total": 8, "audio_frames_total": 2}});
    assert!(StreamCheck::Active.satisfied(Ok(active.clone())).unwrap());
    assert!(!StreamCheck::Removed.satisfied(Ok(active)).unwrap());
    let status = |status| Err(ClientError::DiscoveryStatus { status });
    assert!(StreamCheck::Removed.satisfied(status(404)).unwrap());
    assert!(StreamCheck::Active.satisfied(status(404)).is_err());
    let denied = StreamCheck::Removed.satisfied(status(403)).unwrap_err();
    assert!(matches!(
        denied,
        ClientError::DiscoveryStatus { status: 403 }
    ));
    let bad = StreamCheck::Removed
        .satisfied(Ok(serde_json::json!({
            "snapshot": { "video_frames_total": "PRIVATE_URL", "audio_frames_total": 0 }
        })))
        .unwrap_err();
    assert!(yams_diagnostics::find_source::<serde_json::Error>(&bad).is_some());
    let combined = case_error([
        Some(bad.public_message()),
        Some("pull failed".into()),
        Some("push failed".into()),
        Some(denied.public_message()),
    ])
    .unwrap();
    for detail in ["client.invalid_json", "pull failed", "push failed", "403"] {
        assert!(combined.contains(detail), "{combined}");
    }
    assert!(!combined.contains("PRIVATE_"));
}

#[tokio::test]
async fn matrix_probe_retries_transient_snapshots_and_bounds_a_stalled_exchange() {
    use client_utils::http::serve_get_responses;
    use tokio::{net::TcpListener, time::timeout};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let path = "/rest/v1/streams/live/PRIVATE%20STREAM";
    let responses: &[(&str, &[u8])] = &[
        (path, b"bad JSON"),
        (
            path,
            br#"{"snapshot":{"video_frames_total":5,"audio_frames_total":0}}"#,
        ),
        (
            path,
            br#"{"snapshot":{"video_frames_total":5,"audio_frames_total":1}}"#,
        ),
    ];
    let opts = GlobalOpts::default();
    let result = timeout(Duration::from_secs(5), async {
        tokio::join!(
            serve_get_responses(listener, responses),
            StreamCheck::Active.wait(&base, "PRIVATE STREAM", &opts, Duration::from_secs(3))
        )
        .1
    })
    .await
    .unwrap();
    result.unwrap();

    // The listening socket never replies. Its I/O timeouts exceed the check's budget.
    let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", stalled.local_addr().unwrap());
    let error = timeout(
        Duration::from_secs(2),
        StreamCheck::Removed.wait(&base, "PRIVATE", &opts, Duration::from_millis(50)),
    )
    .await
    .expect("stream probe must bound an in-flight GET")
    .unwrap_err();
    let message = error.public_message();
    for field in [
        "matrix.observe_stream",
        "stage=removed",
        "attempts=1",
        "client.timeout",
        "timeout_ms=50",
    ] {
        assert!(message.contains(field), "{message}");
    }
    assert!(!message.contains("PRIVATE"));
}

pub async fn run(global: GlobalOpts, args: MatrixArgs) -> ClientResult<()> {
    let format = global.format;
    let started = Instant::now();
    let (report, discovery_error) = match execute(global, args).await {
        Ok(report) => (report, None),
        Err(error) => {
            let Some(entry) = MatrixEntry::failed(&error, started) else {
                return Err(error);
            };
            (MatrixReport::new(entry, Vec::new()), Some(error))
        }
    };
    let output = super::emit_report("matrix", false, format, &report, |out| {
        writeln!(
            out,
            "YAMS Matrix Report (discovery {})  {}/{} passed, {} failed, {} blocked",
            report.entry.status, report.passed, report.total, report.failed, report.blocked
        )?;
        writeln!(
            out,
            "{:<28} {:<8} {:<7} {:<7} {:<8} {:<8} {:<8}",
            "CASE", "STATUS", "INTRO", "CLEAN", "TTFF(ms)", "VIDEO", "AUDIO"
        )?;
        for case in &report.cases {
            let status = if case.passed {
                "PASS"
            } else if case.blocked() {
                "BLOCKED"
            } else {
                "FAIL"
            };
            let ttff = case
                .stats
                .as_ref()
                .and_then(|s| s.ttff_ms)
                .map_or_else(|| "-".into(), |v| v.to_string());
            let vf = case
                .stats
                .as_ref()
                .map_or_else(|| "-".into(), |s| s.video_frames.to_string());
            let af = case
                .stats
                .as_ref()
                .map_or_else(|| "-".into(), |s| s.audio_frames.to_string());
            writeln!(
                out,
                "{:<28} {:<8} {:<7} {:<7} {:<8} {:<8} {:<8}",
                case.name, status, case.introspected, case.cleaned_up, ttff, vf, af
            )?;
            if let Some(err) = &case.error {
                writeln!(out, "  -> error: {err}")?;
            }
            if let Some(hls) = case.playback.as_ref().and_then(|v| v.get("hls")) {
                writeln!(out, "  HLS {hls}")?;
            }
            super::write_webrtc_gaps(out, case.playback.as_ref())?;
            super::write_moq_drops(out, case.playback.as_ref())?;
        }
        Ok(())
    });
    let outcome = if let Some(error) = discovery_error {
        Err(error)
    } else if report.failed > 0 {
        Err(ClientError::MatrixFailed(report.failed))
    } else if report.blocked > 0 {
        Err(ClientError::MatrixBlocked(report.blocked))
    } else {
        Ok(())
    };
    super::finish_report(outcome, output)
}
