use std::{net::SocketAddr, path::PathBuf, time::Duration};

use clap::{Args, Parser, Subcommand, ValueEnum};

// New CLI fields are private by default in Debug. In particular a URL can
// carry secrets in its authority, path, query or fragment, and even parsing
// it for redaction can fail. Select only operational fields here.
macro_rules! debug_options {
    ($name:ident, $($field:ident),+ $(,)?) => {
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    $(.field(stringify!($field), &self.$field))+
                    .finish_non_exhaustive()
            }
        }
    };
}
pub(crate) use debug_options;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "yam_client",
    version,
    about = "Unified multi-protocol media testing CLI for YAMS (RTMP, RTSP, HTTP-FLV, HTTP-fMP4, CMAF, HLS, DASH, WebRTC WHIP/WHEP, MoQ, TURN)"
)]
pub struct ClientCli {
    #[command(flatten)]
    pub global: GlobalOpts,

    #[command(subcommand)]
    pub command: Command,
}

debug_options!(
    GlobalOpts,
    format,
    insecure,
    connect_timeout,
    idle_timeout,
    no_low_latency
);

#[derive(Clone, Args)]
pub struct GlobalOpts {
    /// Output format for reports
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,

    /// Tracing log level written to stderr (trace, debug, info, warn, error)
    #[arg(long, global = true, default_value = "warn")]
    pub log_level: String,

    /// Write WireTap protocol events as JSONL (push, pull and pipe only)
    #[arg(long, global = true, value_name = "PATH")]
    pub tap_out: Option<PathBuf>,

    /// Preemptive HTTP/RTSP Bearer token
    #[arg(long, global = true)]
    pub bearer: Option<String>,

    /// HTTP/RTSP Basic credentials (`user:pass`)
    #[arg(long, global = true, value_name = "USER:PASS")]
    pub basic: Option<String>,

    /// Extra HTTP headers (`Key:Value`, repeatable)
    #[arg(long = "header", global = true, value_name = "KEY:VAL")]
    pub headers: Vec<String>,

    /// Custom CA PEM file for TLS verification
    #[arg(long, global = true, value_name = "PEM_FILE")]
    pub ca_cert: Option<PathBuf>,

    /// Pin MoQ server leaf certificate SHA-256 hex digest (repeatable)
    #[arg(long = "cert-sha256", global = true, value_name = "HEX")]
    pub cert_sha256: Vec<String>,

    /// Auto-fetch MoQ SHA-256 certificate fingerprints from `/rest/v1/server-info`
    #[arg(long, global = true, value_name = "HTTP_URL")]
    pub moq_server_info: Option<String>,

    /// Skip TLS certificate chain verification (local development only)
    #[arg(long, global = true)]
    pub insecure: bool,

    /// Connection timeout (e.g. `10s`, `2500ms`)
    #[arg(long, global = true, value_parser = parse_duration, default_value = "10s")]
    pub connect_timeout: Duration,

    /// Idle / read timeout (e.g. `15s`)
    #[arg(long, global = true, value_parser = parse_duration, default_value = "15s")]
    pub idle_timeout: Duration,

    /// Disable Low-Latency HLS (LL-HLS parts/blocking reload) and LL-DASH CTE mode, pulling standard full segments
    #[arg(long, global = true)]
    pub no_low_latency: bool,
}

impl Default for GlobalOpts {
    fn default() -> Self {
        Self {
            format: OutputFormat::Text,
            log_level: "warn".to_owned(),
            tap_out: None,
            bearer: None,
            basic: None,
            headers: Vec::new(),
            ca_cert: None,
            cert_sha256: Vec::new(),
            moq_server_info: None,
            insecure: false,
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(15),
            no_low_latency: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Push a synthetic, FLV, or MP4/fMP4 media source to RTMP, RTSP, CMAF, WHIP, or MoQ
    Push(PushArgs),
    /// Pull media from HTTP-FLV, HTTP-fMP4, HLS, DASH, RTMP, RTSP, WHEP, or MoQ with assertions and optional file capture
    Pull(PullArgs),
    /// Connect any input source (synthetic, FLV/MP4/stdin, or live pull URL) to one or more output sinks
    Pipe(PipeArgs),
    /// Run a cross-protocol ingest x egress verification matrix against a YAMS server
    Matrix(MatrixArgs),
    /// Verify TURN allocation, permissions, channel binding, and UDP datagram echo
    Turn(TurnArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProtocolChoice {
    Rtmp,
    Rtsp,
    Httpflv,
    Httpfmp4,
    Hls,
    Dash,
    Cmaf,
    Whip,
    Whep,
    MoqQuic,
    MoqWt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PushSourceKind {
    Synthetic,
    Flv,
    Mp4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FileInputFormat {
    Flv,
    Mp4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FileOutputFormat {
    Flv,
    Mp4,
    Fmp4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PaceMode {
    Realtime,
    Asap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FlvOutputMode {
    Standard,
    Enhanced,
    EnhancedModex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RtspTransportMode {
    Tcp,
    Udp,
    UdpFallbackTcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IcePolicyChoice {
    UdpAndTcp,
    UdpOnly,
    TcpOnly,
    RelayOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WhepModeChoice {
    ClientOffer,
    ServerOffer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MoqUnderlayChoice {
    Auto,
    Quic,
    Webtransport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MoqPublishModeChoice {
    Publish,
    Announce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MoqFetchModeChoice {
    Standalone,
    Relative,
    Absolute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum VideoCodecExpect {
    H264,
    Hevc,
    Vp8,
    Vp9,
    Av1,
    Any,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AudioCodecExpect {
    Aac,
    Opus,
    Any,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SyntheticVideoChoice {
    H264,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SyntheticAudioChoice {
    Opus,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulcastSpec {
    pub rid: String,
    pub width: u32,
    pub height: u32,
    pub bitrate_bps: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedLayerSwitch {
    pub after: Duration,
    pub rid: String,
}

#[derive(Debug, Clone, Args)]
pub struct SyntheticArgs {
    /// Synthetic video codec
    #[arg(long = "video", value_enum, default_value_t = SyntheticVideoChoice::H264)]
    pub video: SyntheticVideoChoice,

    /// Synthetic audio codec
    #[arg(long = "audio", value_enum, default_value_t = SyntheticAudioChoice::Opus)]
    pub audio: SyntheticAudioChoice,

    /// Video dimensions (`WxH`)
    #[arg(long, value_parser = parse_size, default_value = "640x360")]
    pub size: (u32, u32),

    /// Target video frame rate
    #[arg(long, default_value_t = 30)]
    pub fps: u32,

    /// Intra-frame (GOP) interval in frames
    #[arg(long, default_value_t = 30)]
    pub gop: u32,

    /// Target video bitrate (e.g. `800k`, `2m`)
    #[arg(long, value_parser = parse_bitrate, default_value = "800k")]
    pub bitrate: u64,

    /// WHIP simulcast layers (`rid:WxH:bitrate,...`, e.g. `l:320x180:300k,m:640x360:800k,h:1280x720:2m`)
    #[arg(long, value_delimiter = ',', value_parser = parse_simulcast_spec)]
    pub simulcast: Vec<SimulcastSpec>,
}

impl Default for SyntheticArgs {
    fn default() -> Self {
        Self {
            video: SyntheticVideoChoice::H264,
            audio: SyntheticAudioChoice::Opus,
            size: (640, 360),
            fps: 30,
            gop: 30,
            bitrate: 800_000,
            simulcast: Vec::new(),
        }
    }
}

debug_options!(
    PushArgs, protocol, source, loop_input, pace, duration, ice_policy
);

#[derive(Clone, Args)]
pub struct PushArgs {
    /// Target ingest URL (`rtmp://`, `rtsp://`, `http(s)://.../cmaf/...`, `http(s)://.../whip/...`, `moqt://`, `https://.../moq`)
    pub target: String,

    /// Override target protocol detection
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolChoice>,

    /// Media input source kind
    #[arg(long, value_enum, default_value_t = PushSourceKind::Synthetic)]
    pub source: PushSourceKind,

    /// File path (FLV, MP4, or fMP4), or `-` for stdin (FLV or streaming fMP4)
    #[arg(short, long, value_name = "PATH_OR_-")]
    pub input: Option<String>,

    /// Loop FLV, MP4, or fMP4 file input
    #[arg(long = "loop")]
    pub loop_input: bool,

    /// Pacing mode for FLV/MP4/fMP4 file or stdin input
    #[arg(long, value_enum, default_value_t = PaceMode::Realtime)]
    pub pace: PaceMode,

    /// Explicit MP4 video track ID (default: first enabled supported video track)
    #[arg(long, value_name = "TRACK_ID")]
    pub video_track: Option<u32>,

    /// Explicit MP4 audio track ID (default: first enabled supported audio track)
    #[arg(long, value_name = "TRACK_ID")]
    pub audio_track: Option<u32>,

    /// Stop pushing after this duration (e.g. `10s`)
    #[arg(long, value_parser = parse_duration)]
    pub duration: Option<Duration>,

    #[command(flatten)]
    pub synthetic: SyntheticArgs,

    /// RTSP transport mode
    #[arg(long, value_enum, default_value_t = RtspTransportMode::Tcp)]
    pub rtsp_transport: RtspTransportMode,

    /// WebRTC ICE transport policy
    #[arg(long, value_enum, default_value_t = IcePolicyChoice::UdpAndTcp)]
    pub ice_policy: IcePolicyChoice,

    /// ICE STUN/TURN server URI (`stun:host:port` or `turn:user:pass@host:port`, repeatable)
    #[arg(long = "ice-server", value_name = "URI")]
    pub ice_servers: Vec<String>,

    /// Trigger a live WebRTC ICE restart after this delay
    #[arg(long, value_parser = parse_duration)]
    pub ice_restart_after: Option<Duration>,

    /// Rebind local UDP socket when performing ICE restart
    #[arg(long)]
    pub ice_restart_rebind: bool,

    /// MoQ underlay selection
    #[arg(long, value_enum, default_value_t = MoqUnderlayChoice::Auto)]
    pub moq_underlay: MoqUnderlayChoice,

    /// MoQ publish signaling mode
    #[arg(long, value_enum, default_value_t = MoqPublishModeChoice::Publish)]
    pub moq_publish_mode: MoqPublishModeChoice,
}

#[derive(Debug, Clone, Args, Default)]
pub struct PullAssertions {
    /// Expected video codec
    #[arg(long, value_enum)]
    pub expect_video: Option<VideoCodecExpect>,

    /// Expected audio codec
    #[arg(long, value_enum)]
    pub expect_audio: Option<AudioCodecExpect>,

    /// Minimum received video frames
    #[arg(long)]
    pub min_video_frames: Option<u64>,

    /// Minimum received audio frames
    #[arg(long)]
    pub min_audio_frames: Option<u64>,

    /// Maximum allowed time-to-first-frame in milliseconds
    #[arg(long)]
    pub max_ttff_ms: Option<u64>,

    /// Fail if media PTS decreases across consecutive frames of the same track
    #[arg(long)]
    pub check_monotonic_pts: bool,
}

debug_options!(
    PullArgs, protocol, discard, duration, max_frames, timeout, ice_policy
);

#[derive(Clone, Args)]
pub struct PullArgs {
    /// Source playback URL (`http(s)://.../*.{flv,mp4,fmp4,m3u8,mpd}`, `rtmp://`, `rtsp://`, `http(s)://.../whep/...`, `moqt://`, `https://.../moq`)
    pub source: String,

    /// Override source protocol detection
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolChoice>,

    /// Optional output file path (`.flv`, `.mp4`, `.m4s`, or `-` for stdout fMP4)
    #[arg(short, long, value_name = "OUTPUT")]
    pub output: Option<PathBuf>,

    /// Override output container format when writing `-o/--output` (default: auto-detect, `-`=fmp4)
    #[arg(long, value_enum)]
    pub out_format: Option<FileOutputFormat>,

    /// FLV muxing mode when writing FLV `-o/--output`
    #[arg(long, value_enum, default_value_t = FlvOutputMode::Enhanced)]
    pub flv_mode: FlvOutputMode,

    /// Discard frames without extra stats formatting (zero-disk benchmark mode)
    #[arg(long)]
    pub discard: bool,

    /// Stop pulling after this duration (e.g. `8s`)
    #[arg(long, value_parser = parse_duration)]
    pub duration: Option<Duration>,

    /// Stop pulling after receiving N media frames
    #[arg(long)]
    pub max_frames: Option<u64>,

    /// Overall pull timeout
    #[arg(long, value_parser = parse_duration)]
    pub timeout: Option<Duration>,

    #[command(flatten)]
    pub assertions: PullAssertions,

    /// RTSP transport mode
    #[arg(long, value_enum, default_value_t = RtspTransportMode::Tcp)]
    pub rtsp_transport: RtspTransportMode,

    /// WHEP SDP signaling mode
    #[arg(long, value_enum, default_value_t = WhepModeChoice::ClientOffer)]
    pub whep_mode: WhepModeChoice,

    /// WebRTC ICE transport policy
    #[arg(long, value_enum, default_value_t = IcePolicyChoice::UdpAndTcp)]
    pub ice_policy: IcePolicyChoice,

    /// ICE STUN/TURN server URI (repeatable)
    #[arg(long = "ice-server", value_name = "URI")]
    pub ice_servers: Vec<String>,

    /// Initial Simulcast/MoQ video layer (`rid` or track name)
    #[arg(long)]
    pub layer: Option<String>,

    /// Switch layer after delay (`<dur>:<rid>`, repeatable)
    #[arg(long = "switch-layer-after", value_parser = parse_timed_layer, value_name = "DUR:RID")]
    pub switch_layer_after: Vec<TimedLayerSwitch>,

    /// Reset to automatic layer selection after delay (WHEP)
    #[arg(long, value_parser = parse_duration)]
    pub auto_layer_after: Option<Duration>,

    /// Request a keyframe after delay
    #[arg(long, value_parser = parse_duration)]
    pub request_keyframe_after: Option<Duration>,

    /// Trigger a live WebRTC ICE restart after delay
    #[arg(long, value_parser = parse_duration)]
    pub ice_restart_after: Option<Duration>,

    /// Rebind local UDP socket when performing ICE restart
    #[arg(long)]
    pub ice_restart_rebind: bool,

    /// MoQ underlay selection
    #[arg(long, value_enum, default_value_t = MoqUnderlayChoice::Auto)]
    pub moq_underlay: MoqUnderlayChoice,

    /// Issue a MoQ FETCH (standalone or in-session relative/absolute joining)
    #[arg(long, value_enum)]
    pub moq_fetch: Option<MoqFetchModeChoice>,
}

debug_options!(
    PipeArgs, in_format, out_format, loop_input, pace, duration, max_frames
);

#[derive(Clone, Args)]
pub struct PipeArgs {
    /// Input source (`synthetic`, `file.flv`, `file.mp4`, `-` for stdin, or live pull URL)
    #[arg(short, long, value_name = "INPUT")]
    pub input: String,

    /// Output destination (`file.flv`, `file.mp4`, `file.m4s`, `-` for stdout fMP4, `stats`, `discard`, or live push URL; repeatable)
    #[arg(short, long = "output", required = true, value_name = "OUTPUT")]
    pub outputs: Vec<String>,

    /// Override container format for local file or stdin (`-`) input (default: auto-detect, stdin=flv)
    #[arg(long, value_enum)]
    pub in_format: Option<FileInputFormat>,

    /// Override container format for local file or stdout (`-`) outputs (default: auto-detect, `-`=fmp4)
    #[arg(long, value_enum)]
    pub out_format: Option<FileOutputFormat>,

    /// Override input URL protocol detection
    #[arg(long, value_enum)]
    pub in_protocol: Option<ProtocolChoice>,

    /// Override output URL protocol detection (applied to URL outputs)
    #[arg(long, value_enum)]
    pub out_protocol: Option<ProtocolChoice>,

    /// Loop FLV or MP4 file input
    #[arg(long = "loop")]
    pub loop_input: bool,

    /// Pacing mode for FLV/MP4 file input
    #[arg(long, value_enum, default_value_t = PaceMode::Realtime)]
    pub pace: PaceMode,

    /// Explicit MP4 video track ID (default: first enabled supported video track)
    #[arg(long, value_name = "TRACK_ID")]
    pub video_track: Option<u32>,

    /// Explicit MP4 audio track ID (default: first enabled supported audio track)
    #[arg(long, value_name = "TRACK_ID")]
    pub audio_track: Option<u32>,

    /// FLV muxing mode when writing `.flv` file outputs
    #[arg(long, value_enum, default_value_t = FlvOutputMode::Enhanced)]
    pub flv_mode: FlvOutputMode,

    /// Stop pipeline after this duration
    #[arg(long, value_parser = parse_duration)]
    pub duration: Option<Duration>,

    /// Stop pipeline after N frames
    #[arg(long)]
    pub max_frames: Option<u64>,

    #[command(flatten)]
    pub synthetic: SyntheticArgs,

    /// RTSP transport mode
    #[arg(long, value_enum, default_value_t = RtspTransportMode::Tcp)]
    pub rtsp_transport: RtspTransportMode,

    /// WHEP SDP signaling mode
    #[arg(long, value_enum, default_value_t = WhepModeChoice::ClientOffer)]
    pub whep_mode: WhepModeChoice,

    /// WebRTC ICE transport policy
    #[arg(long, value_enum, default_value_t = IcePolicyChoice::UdpAndTcp)]
    pub ice_policy: IcePolicyChoice,

    /// ICE STUN/TURN server URI (repeatable)
    #[arg(long = "ice-server", value_name = "URI")]
    pub ice_servers: Vec<String>,

    /// MoQ underlay selection
    #[arg(long, value_enum, default_value_t = MoqUnderlayChoice::Auto)]
    pub moq_underlay: MoqUnderlayChoice,

    /// MoQ publish signaling mode
    #[arg(long, value_enum, default_value_t = MoqPublishModeChoice::Publish)]
    pub moq_publish_mode: MoqPublishModeChoice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MatrixIngest {
    Rtmp,
    Rtsp,
    Whip,
    Cmaf,
    MoqQuic,
    MoqWt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MatrixEgress {
    Httpflv,
    HttpflvStd,
    Httpfmp4,
    Hls,
    Dash,
    Rtmp,
    Rtsp,
    Whep,
    WhepServerOffer,
    MoqQuic,
    MoqWt,
}

debug_options!(MatrixArgs, ingest, egress, include_advanced, case_duration);

#[derive(Clone, Args)]
pub struct MatrixArgs {
    /// Base HTTP URL of the target yam_server (used for `/rest/v1/server-info`, `/rest/v1/streams`, HTTP-FLV, WHIP/WHEP)
    #[arg(long, default_value = "http://127.0.0.1:8000")]
    pub http: String,

    /// Override RTMP port reported by `/rest/v1/server-info`
    #[arg(long)]
    pub rtmp_port: Option<u16>,

    /// Override RTSP port reported by `/rest/v1/server-info`
    #[arg(long)]
    pub rtsp_port: Option<u16>,

    /// Override MoQ UDP port reported by `/rest/v1/server-info`
    #[arg(long)]
    pub moq_port: Option<u16>,

    /// Ingest protocols to test (comma-separated)
    #[arg(
        long,
        value_delimiter = ',',
        value_enum,
        default_values_t = [
            MatrixIngest::Rtmp,
            MatrixIngest::Rtsp,
            MatrixIngest::Whip,
            MatrixIngest::Cmaf,
            MatrixIngest::MoqQuic,
            MatrixIngest::MoqWt,
        ]
    )]
    pub ingest: Vec<MatrixIngest>,

    /// Egress protocols to test (comma-separated)
    #[arg(
        long,
        value_delimiter = ',',
        value_enum,
        default_values_t = [
            MatrixEgress::Httpflv,
            MatrixEgress::HttpflvStd,
            MatrixEgress::Httpfmp4,
            MatrixEgress::Hls,
            MatrixEgress::Dash,
            MatrixEgress::Rtmp,
            MatrixEgress::Rtsp,
            MatrixEgress::Whep,
            MatrixEgress::WhepServerOffer,
            MatrixEgress::MoqQuic,
            MatrixEgress::MoqWt,
        ]
    )]
    pub egress: Vec<MatrixEgress>,

    /// Also run advanced scenarios (WHEP simulcast layer switch, ICE restart, ICE-TCP, MoQ FETCH)
    #[arg(long)]
    pub include_advanced: bool,

    /// Stream name prefix under `live/`
    #[arg(long, default_value = "yam_matrix")]
    pub stream_prefix: String,

    /// Duration of each matrix case
    #[arg(long, value_parser = parse_duration, default_value = "2500ms")]
    pub case_duration: Duration,
}

#[derive(Clone, Args)]
pub struct TurnArgs {
    /// TURN server IP address (`ip:port` or `turn://ip:port`)
    pub server: String,

    /// TURN long-term credential username
    #[arg(long, default_value = "")]
    pub username: String,

    /// TURN long-term credential password
    #[arg(long, default_value = "")]
    pub password: String,

    /// Optional external UDP echo peer address (`ip:port`). When omitted, uses a local UDP echo socket.
    #[arg(long)]
    pub peer: Option<SocketAddr>,

    /// Local UDP bind address for the TURN client socket
    #[arg(long, default_value = "127.0.0.1:0")]
    pub bind: SocketAddr,

    /// Number of UDP relay probe packets to send (at least 1)
    #[arg(long, default_value_t = 5)]
    pub count: usize,

    /// Payload size in bytes per probe packet (8..=65535, including the sequence number)
    #[arg(long, default_value_t = 64)]
    pub payload_bytes: usize,

    /// Timeout for allocation, each probe and final deallocation
    #[arg(long, value_parser = parse_duration, default_value = "10s")]
    pub timeout: Duration,
}

impl std::fmt::Debug for TurnArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnArgs")
            .field("local_echo", &self.peer.is_none())
            .field("count", &self.count)
            .field("payload_bytes", &self.payload_bytes)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("duration cannot be empty".into());
    }
    let dur = if let Some(ms) = trimmed.strip_suffix("ms") {
        let v: u64 = ms
            .trim()
            .parse()
            .map_err(|e| format!("invalid milliseconds '{trimmed}': {e}"))?;
        Duration::from_millis(v)
    } else if let Some(sec) = trimmed.strip_suffix('s') {
        let v: f64 = sec
            .trim()
            .parse()
            .map_err(|e| format!("invalid seconds '{trimmed}': {e}"))?;
        if !v.is_finite() || v < 0.0 {
            return Err(format!("invalid duration '{trimmed}'"));
        }
        Duration::try_from_secs_f64(v).map_err(|_| format!("invalid duration '{trimmed}'"))?
    } else if let Some(min) = trimmed.strip_suffix('m') {
        let v: f64 = min
            .trim()
            .parse()
            .map_err(|e| format!("invalid minutes '{trimmed}': {e}"))?;
        if !v.is_finite() || v < 0.0 {
            return Err(format!("invalid duration '{trimmed}'"));
        }
        Duration::try_from_secs_f64(v * 60.0)
            .map_err(|_| format!("invalid duration '{trimmed}'"))?
    } else {
        let v: f64 = trimmed
            .parse()
            .map_err(|e| format!("invalid duration '{trimmed}': {e}"))?;
        if !v.is_finite() || v < 0.0 {
            return Err(format!("invalid duration '{trimmed}'"));
        }
        Duration::try_from_secs_f64(v).map_err(|_| format!("invalid duration '{trimmed}'"))?
    };
    if dur.is_zero() {
        return Err("duration must be greater than 0".into());
    }
    Ok(dur)
}

pub fn parse_bitrate(s: &str) -> Result<u64, String> {
    let trimmed = s.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("bitrate cannot be empty".into());
    }
    let (num, mult) = if let Some(n) = trimmed.strip_suffix('m') {
        (n, 1_000_000u64)
    } else if let Some(n) = trimmed.strip_suffix('k') {
        (n, 1_000u64)
    } else {
        (trimmed.as_str(), 1u64)
    };
    let val: u64 = num
        .trim()
        .parse()
        .map_err(|e| format!("invalid bitrate '{s}': {e}"))?;
    val.checked_mul(mult)
        .filter(|v| *v > 0)
        .ok_or_else(|| format!("bitrate out of range: '{s}'"))
}

pub fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s
        .trim()
        .split_once('x')
        .or_else(|| s.trim().split_once('X'))
        .ok_or_else(|| format!("expected WxH size, got '{s}'"))?;
    let width: u32 = w
        .trim()
        .parse()
        .map_err(|e| format!("invalid width: {e}"))?;
    let height: u32 = h
        .trim()
        .parse()
        .map_err(|e| format!("invalid height: {e}"))?;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!(
            "width and height must be positive even integers, got {width}x{height}"
        ));
    }
    Ok((width, height))
}

pub fn parse_simulcast_spec(s: &str) -> Result<SimulcastSpec, String> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return Err(format!("expected 'rid:WxH:bitrate', got '{s}'"));
    }
    let rid = parts[0].trim();
    if rid.is_empty() {
        return Err("simulcast rid cannot be empty".into());
    }
    let (width, height) = parse_size(parts[1])?;
    let bitrate_bps = parse_bitrate(parts[2])?;
    Ok(SimulcastSpec {
        rid: rid.to_owned(),
        width,
        height,
        bitrate_bps,
    })
}

pub fn parse_timed_layer(s: &str) -> Result<TimedLayerSwitch, String> {
    let (dur, rid) = s
        .split_once(':')
        .ok_or_else(|| format!("expected '<duration>:<rid>', got '{s}'"))?;
    let after = parse_duration(dur)?;
    let rid = rid.trim();
    if rid.is_empty() {
        return Err("layer rid cannot be empty".into());
    }
    Ok(TimedLayerSwitch {
        after,
        rid: rid.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_only_shows_reviewed_options_across_commands() {
        let endpoint = "https://PRIVATE_USER:PRIVATE_TOKEN@host/PRIVATE_STREAM?sig=PRIVATE_SIG";
        let ice = "turn://PRIVATE_ICE@host";
        for args in [
            vec!["push", endpoint, "--ice-server", ice],
            vec!["pull", endpoint, "--ice-server", ice, "-o", "PRIVATE_FILE"],
            vec![
                "pipe",
                "-i",
                "PRIVATE_INPUT",
                "-o",
                endpoint,
                "--ice-server",
                ice,
            ],
            vec![
                "matrix",
                "--http",
                endpoint,
                "--stream-prefix",
                "PRIVATE_PREFIX",
            ],
            vec![
                "turn",
                "PRIVATE_SERVER",
                "--username",
                "PRIVATE_NAME",
                "--password",
                "PRIVATE_PASS",
            ],
        ] {
            let cli = ClientCli::try_parse_from(
                [
                    "yam_client",
                    "--bearer",
                    "PRIVATE_BEARER",
                    "--basic",
                    "PRIVATE_BASIC",
                    "--header",
                    "Authorization: PRIVATE_AUTH",
                    "--moq-server-info",
                    endpoint,
                    "--tap-out",
                    "PRIVATE_TAP",
                    "--ca-cert",
                    "PRIVATE_CA",
                    "--cert-sha256",
                    "PRIVATE_PIN",
                ]
                .into_iter()
                .chain(args),
            )
            .unwrap();
            let debug = format!("{cli:?} {cli:#?}");
            assert!(!debug.contains("PRIVATE_"), "{debug}");
            assert!(debug.contains("idle_timeout") && debug.contains("connect_timeout"));
        }
    }

    #[test]
    fn parses_push_pull_pipe_matrix_turn() {
        let push = ClientCli::try_parse_from([
            "yam_client",
            "--format",
            "json",
            "push",
            "http://127.0.0.1:8000/webrtc/v1/whip/live/demo",
            "--simulcast",
            "l:320x180:300k,h:1280x720:2m",
            "--ice-restart-after",
            "3s",
            "--ice-restart-rebind",
        ])
        .unwrap();
        assert_eq!(push.global.format, OutputFormat::Json);
        let Command::Push(p) = push.command else {
            panic!();
        };
        assert_eq!(p.synthetic.simulcast.len(), 2);
        assert_eq!(p.synthetic.simulcast[1].bitrate_bps, 2_000_000);
        assert_eq!(p.ice_restart_after, Some(Duration::from_secs(3)));
        assert!(p.ice_restart_rebind);

        let pull = ClientCli::try_parse_from([
            "yam_client",
            "pull",
            "http://127.0.0.1:8000/webrtc/v1/whep/live/demo",
            "--whep-mode",
            "server-offer",
            "--switch-layer-after",
            "1500ms:h",
            "--expect-video",
            "h264",
            "--min-video-frames",
            "30",
            "-o",
            "/tmp/out.mp4",
            "--out-format",
            "mp4",
        ])
        .unwrap();
        let Command::Pull(q) = pull.command else {
            panic!();
        };
        assert_eq!(q.whep_mode, WhepModeChoice::ServerOffer);
        assert_eq!(q.switch_layer_after[0].rid, "h");
        assert_eq!(q.switch_layer_after[0].after, Duration::from_millis(1500));
        assert_eq!(q.assertions.min_video_frames, Some(30));
        assert_eq!(q.out_format, Some(FileOutputFormat::Mp4));

        let pipe = ClientCli::try_parse_from([
            "yam_client",
            "pipe",
            "-i",
            "rtsp://127.0.0.1:8554/live/cam",
            "-o",
            "rtmp://127.0.0.1:1935/live/cam",
            "-o",
            "-",
            "--out-format",
            "fmp4",
        ])
        .unwrap();
        let Command::Pipe(pi) = pipe.command else {
            panic!();
        };
        assert_eq!(pi.outputs.len(), 2);
        assert_eq!(pi.out_format, Some(FileOutputFormat::Fmp4));

        let matrix = ClientCli::try_parse_from([
            "yam_client",
            "matrix",
            "--http",
            "http://127.0.0.1:8000",
            "--ingest",
            "rtmp,whip",
            "--egress",
            "httpflv,whep",
            "--include-advanced",
        ])
        .unwrap();
        let Command::Matrix(m) = matrix.command else {
            panic!();
        };
        assert_eq!(m.ingest, vec![MatrixIngest::Rtmp, MatrixIngest::Whip]);
        assert_eq!(m.egress, vec![MatrixEgress::Httpflv, MatrixEgress::Whep]);
        assert!(m.include_advanced);

        let turn = ClientCli::try_parse_from([
            "yam_client",
            "turn",
            "127.0.0.1:3478",
            "--username",
            "u",
            "--password",
            "p",
            "--count",
            "3",
        ])
        .unwrap();
        let Command::Turn(t) = turn.command else {
            panic!();
        };
        assert_eq!(t.count, 3);

        let mp4_push = ClientCli::try_parse_from([
            "yam_client",
            "push",
            "rtmp://127.0.0.1:1935/live/demo",
            "--source",
            "mp4",
            "-i",
            "demo.mp4",
            "--video-track",
            "1",
            "--audio-track",
            "2",
            "--pace",
            "asap",
        ])
        .unwrap();
        let Command::Push(mp) = mp4_push.command else {
            panic!();
        };
        assert_eq!(mp.source, PushSourceKind::Mp4);
        assert_eq!(mp.input.as_deref(), Some("demo.mp4"));
        assert_eq!(mp.video_track, Some(1));
        assert_eq!(mp.audio_track, Some(2));
        assert_eq!(mp.pace, PaceMode::Asap);

        let mp4_pipe =
            ClientCli::try_parse_from(["yam_client", "pipe", "-i", "demo.mp4", "-o", "stats"])
                .unwrap();
        let Command::Pipe(mpi) = mp4_pipe.command else {
            panic!();
        };
        assert_eq!(mpi.input, "demo.mp4");
        assert_eq!(mpi.outputs, vec!["stats"]);
        assert_eq!(mpi.in_format, None);

        let fmp4_stdin_pipe = ClientCli::try_parse_from([
            "yam_client",
            "pipe",
            "-i",
            "-",
            "--in-format",
            "mp4",
            "-o",
            "stats",
        ])
        .unwrap();
        let Command::Pipe(fpi) = fmp4_stdin_pipe.command else {
            panic!();
        };
        assert_eq!(fpi.input, "-");
        assert_eq!(fpi.in_format, Some(FileInputFormat::Mp4));

        let hls_std = ClientCli::try_parse_from([
            "yam_client",
            "pull",
            "http://127.0.0.1:8000/hls/v1/live/demo/master.m3u8",
            "--no-low-latency",
        ])
        .unwrap();
        assert!(hls_std.global.no_low_latency);
    }

    #[test]
    fn parse_duration_rejects_zero_negative_and_overflow_values() {
        for zero in ["0", "0s", "0.0s", "0ms", "0m"] {
            let err = parse_duration(zero).unwrap_err();
            assert_eq!(err, "duration must be greater than 0", "input={zero}");
        }
        for flag in ["--connect-timeout", "--idle-timeout", "--duration"] {
            assert!(
                ClientCli::try_parse_from([
                    "yam_client",
                    "push",
                    "rtmp://127.0.0.1:1935/live/demo",
                    flag,
                    "0s",
                ])
                .is_err(),
                "CLI must reject {flag} 0s"
            );
        }
        for invalid in ["", "-1s", "NaNs", "infs", "1e100s"] {
            assert!(parse_duration(invalid).is_err(), "input={invalid}");
        }
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
    }
}
