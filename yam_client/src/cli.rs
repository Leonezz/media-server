use std::{
    ffi::OsStr,
    net::SocketAddr,
    num::{NonZeroU32, NonZeroU64, ParseFloatError, ParseIntError},
    path::PathBuf,
    time::{Duration, TryFromFloatSecsError},
};

use clap::{
    Args, Parser, Subcommand, ValueEnum,
    builder::TypedValueParser,
    error::{ContextKind, ContextValue, ErrorKind},
};
use thiserror::Error;

// Clap stores the rejected input separately from the parser's typed source.
// Replace only that value so the argument label, exit status and source survive.
#[derive(Clone)]
struct RedactedValue<P>(P);

impl<P: TypedValueParser> TypedValueParser for RedactedValue<P> {
    type Value = P::Value;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<Self::Value, clap::Error> {
        self.0.parse_ref(cmd, arg, value).map_err(|mut error| {
            if error.kind() == ErrorKind::ValueValidation {
                error.insert(
                    ContextKind::InvalidValue,
                    ContextValue::String("<redacted>".into()),
                );
            }
            error
        })
    }
}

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
    about = "Unified multi-protocol media testing CLI for YAMS (RTMP, RTSP, MPEG-TS, HTTP-FLV, HTTP-fMP4, CMAF, HLS, DASH, WebRTC WHIP/WHEP, MoQ, TURN)"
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
    no_low_latency,
    pull_subtitles
);

#[derive(Clone, Args)]
pub struct GlobalOpts {
    /// Output format for reports
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,

    /// Tracing log level written to stderr (trace, debug, info, warn, error)
    #[arg(long, global = true, default_value = "warn")]
    pub log_level: String,

    /// Write redacted WireTap summaries as JSONL (push, pull and pipe).
    /// Only enabled protocol hooks contribute. Raw headers and payloads are excluded.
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
    #[arg(long, global = true, value_parser = RedactedValue(parse_duration), default_value = "10s")]
    pub connect_timeout: Duration,

    /// Idle / read timeout (e.g. `15s`)
    #[arg(long, global = true, value_parser = RedactedValue(parse_duration), default_value = "15s")]
    pub idle_timeout: Duration,

    /// Disable Low-Latency HLS (LL-HLS parts/blocking reload) and LL-DASH CTE mode, pulling standard full segments
    #[arg(long, global = true)]
    pub no_low_latency: bool,

    /// Add RFC 3640 AAC-LC to WHEP client offers using the source AudioSpecificConfig (e.g. 1190)
    #[arg(long, global = true, value_name = "ASC_HEX", value_parser = RedactedValue(parse_whep_aac_config))]
    pub whep_aac_config: Option<Box<webrtc_proto::negotiate::AacHbrParameters>>,

    /// CENC decryption key pair (`<KID_UUID_OR_HEX>:<32_HEX_KEY>`, repeatable)
    #[arg(long = "cenc-key", global = true, value_name = "KID:KEY_HEX", value_parser = RedactedValue(parse_cenc_key_pair))]
    pub cenc_keys: Vec<mp4_adapter::cenc::CencKey>,

    /// Pull companion WebVTT/IMSC1 subtitle renditions for HLS/DASH/MP4 inputs
    #[arg(long, global = true)]
    pub pull_subtitles: bool,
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
            whep_aac_config: None,
            cenc_keys: Vec::new(),
            pull_subtitles: false,
        }
    }
}

fn parse_whep_aac_config(
    raw: &str,
) -> Result<Box<webrtc_proto::negotiate::AacHbrParameters>, String> {
    const MAX_ASC_BYTES: usize = 256;
    if raw.is_empty()
        || raw.len() > MAX_ASC_BYTES * 2
        || !raw.len().is_multiple_of(2)
        || !raw.bytes().all(|ch| ch.is_ascii_hexdigit())
    {
        return Err("expected hexadecimal AAC AudioSpecificConfig bytes".into());
    }
    let bytes = (0..raw.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&raw[i..i + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "invalid AAC AudioSpecificConfig")?;
    webrtc_proto::negotiate::AacHbrParameters::from_asc(&bytes)
        .map(Box::new)
        .map_err(|_| {
            "expected a complete AAC-LC AudioSpecificConfig for one or two channels up to 48 kHz"
                .into()
        })
}

fn parse_cenc_key_pair(raw: &str) -> Result<mp4_adapter::cenc::CencKey, String> {
    let (kid_raw, key_raw) = raw
        .split_once(':')
        .ok_or_else(|| "expected KID:KEY_HEX".to_owned())?;
    let kid = mp4_adapter::cenc::parse_kid_uuid(kid_raw)
        .map_err(|_| "invalid CENC KID UUID".to_owned())?;
    let key_str = key_raw.trim();
    if key_str.len() != 32 || !key_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("CENC key must be 32 hexadecimal digits".to_owned());
    }
    let bytes = key_str.as_bytes();
    let mut key = [0u8; 16];
    for (i, slot) in key.iter_mut().enumerate() {
        let hi = (bytes[i * 2] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit in CENC key".to_owned())? as u8;
        let lo = (bytes[i * 2 + 1] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit in CENC key".to_owned())? as u8;
        *slot = (hi << 4) | lo;
    }
    Ok(mp4_adapter::cenc::CencKey::new(kid, key))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Push synthetic media, FLV, MP4/fMP4, MPEG-TS, AV02 IVF, VVC Annex B or AV2 OBUs to a compatible ingest protocol
    ///
    /// Targets include RTMP, RTSP, SRT, RIST, CMAF, WHIP, MoQ, or GB/T 28181. Use RTSP, SRT or RIST for raw VVC and CMAF for AV02 IVF or raw AV2.
    ///
    /// WHIP auto-detection negotiates tracks from media samples and configuration.
    /// A new track after negotiation ends the command with webrtc.whip_tracks_changed.
    /// The command does not replay the input or reconnect.
    Push(PushArgs),
    /// Pull media from HTTP-FLV, HTTP-fMP4, MPEG-TS, HLS, DASH, RTMP, RTSP, WHEP, or MoQ with assertions and optional file capture
    Pull(Box<PullArgs>),
    /// Connect an input source (synthetic, FLV/MP4/MPEG-TS/AV02 IVF, VVC Annex B, AV2 OBUs, stdin, or live pull URL) to one or more output sinks
    ///
    /// If an auto-detected WHIP output receives a new track after negotiation,
    /// webrtc.whip_tracks_changed stops all outputs. Existing recording files
    /// are preserved. The command does not reconnect.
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
    Httpts,
    Udpts,
    Rtpts,
    Srt,
    Rist,
    Hls,
    Dash,
    Cmaf,
    Whip,
    Whep,
    MoqQuic,
    MoqWt,
    Gb28181,
    Onvif,
}

/// One access unit (VVC) or temporal unit (AV2) per rational interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    pub numerator: NonZeroU32,
    pub denominator: NonZeroU32,
}

impl std::str::FromStr for FrameRate {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let part = |s: &str| {
            s.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| s.parse::<NonZeroU32>().ok())
                .flatten()
                .ok_or("expected positive integer NUM or NUM/DEN")
        };
        let (num, den) = value.split_once('/').unwrap_or((value, "1"));
        Ok(Self {
            numerator: part(num)?,
            denominator: part(den)?,
        })
    }
}

const INPUT_RATE_HELP: &str = "Required for regular VVC Annex B and AV2 OBU files. Supply the exact constant picture rate (for example 25 or 30000/1001). DTS follows decode order, PTS follows display order. Incompatible timing or output counts are rejected.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PushSourceKind {
    Synthetic,
    Flv,
    Mp4,
    Ts,
    Ivf,
    Vvc,
    Av2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FileInputFormat {
    Flv,
    Mp4,
    Ts,
    Ivf,
    Vvc,
    Av2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FileOutputFormat {
    Flv,
    Mp4,
    Fmp4,
    Ts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PaceMode {
    Realtime,
    Asap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FlvOutputMode {
    /// Filter enhanced-only video. Video without an FLV mapping fails in every mode.
    Standard,
    Enhanced,
    EnhancedModex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RtspTransportMode {
    Tcp,
    Udp,
    UdpFallbackTcp,
    UdpMulticast,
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
}

mod moq;
pub use moq::{MoqFillChoice, MoqGroupOrderChoice, MoqPullArgs, MoqPullPlan};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum VideoCodecExpect {
    H264,
    Hevc,
    Vvc,
    Vp8,
    Vp9,
    Av1,
    Av2,
    Any,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AudioCodecExpect {
    Aac,
    Opus,
    Mp3,
    Ac3,
    Eac3,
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
    Pcmu,
    Pcma,
    G722,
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

    /// Synthetic audio codec (defaults to `opus`, or `pcmu` when pushing to `gb28181`)
    #[arg(long = "audio", value_enum)]
    pub audio: Option<SyntheticAudioChoice>,

    /// Video dimensions (`WxH`)
    #[arg(long, value_parser = RedactedValue(parse_size), default_value = "640x360")]
    pub size: (u32, u32),

    /// Target video frame rate
    #[arg(long, default_value_t = 30)]
    pub fps: u32,

    /// Intra-frame (GOP) interval in frames
    #[arg(long, default_value_t = 30)]
    pub gop: u32,

    /// Target video bitrate (e.g. `800k`, `2m`)
    #[arg(long, value_parser = RedactedValue(parse_bitrate), default_value = "800k")]
    pub bitrate: u64,

    /// WHIP simulcast layers (`rid:WxH:bitrate,...`, e.g. `l:320x180:300k,m:640x360:800k,h:1280x720:2m`)
    #[arg(long, value_delimiter = ',', value_parser = RedactedValue(parse_simulcast_spec))]
    pub simulcast: Vec<SimulcastSpec>,
}

impl Default for SyntheticArgs {
    fn default() -> Self {
        Self {
            video: SyntheticVideoChoice::H264,
            audio: None,
            size: (640, 360),
            fps: 30,
            gop: 30,
            bitrate: 800_000,
            simulcast: Vec::new(),
        }
    }
}

const IVF_CLOCK_HELP: &str = "Required only for experimental AV02 IVF files. IVF carries only PTS. \
    Explicitly assign DTS = PTS and supply the last record duration in IVF timebase ticks. \
    Requires strictly increasing PTS and one texture stream starting at a closed keyframe. \
    Each record starts with one temporal delimiter and displays one picture per present embedded layer.";

debug_options!(
    PushArgs, protocol, source, loop_input, pace, duration, ice_policy
);

/// The absence of a CLI option requests automatic selection. An explicit
/// choice must never fall back to a different track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mp4TrackChoice {
    Disabled,
    Id(NonZeroU32),
}

impl std::str::FromStr for Mp4TrackChoice {
    type Err = ParseIntError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "none" {
            Ok(Self::Disabled)
        } else {
            text.parse().map(Self::Id)
        }
    }
}

#[derive(Clone, Args)]
pub struct PushArgs {
    /// Target ingest URL (`rtmp(s)://`, `rtsp(s)://`, `srt://`, `rist://`, `moqt://`, `moq://`, `quic://`, `wt://`, or `http(s)://` with `--protocol`)
    /// GB/T 28181 accepts `sip://host:port?mediaIp=192.0.2.2` to pin a separate media gateway.
    pub target: String,

    /// Media protocol (required for `http://` and `https://` URLs; otherwise derived from scheme)
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolChoice>,

    /// Media input source kind
    #[arg(long, value_enum, default_value_t = PushSourceKind::Synthetic)]
    pub source: PushSourceKind,

    /// File path (FLV, MP4, fMP4, MPEG-TS, AV02 IVF, VVC Annex B or AV2 OBUs), or `-` for stdin (FLV, sequential fast-start MP4, streaming fMP4, or MPEG-TS).
    /// For VVC in MPEG-TS use `--source ts --input sample.ts` with RTSP, SRT, or RIST.
    /// For experimental AV2 with one texture stream use `--protocol cmaf` with `--source mp4` or `--source ivf --ivf-pts-as-dts N`.
    /// For VVC Annex B use `--source vvc --input-rate NUM[/DEN]` with RTSP, SRT or RIST.
    /// For AV2 OBUs use `--source av2 --input-rate NUM[/DEN]` with CMAF.
    /// IVF, VVC and AV2 require regular files, checked in full before publishing.
    #[arg(short, long, value_name = "PATH_OR_-")]
    pub input: Option<String>,

    #[arg(long, value_name = "LAST_DURATION_TICKS", help = IVF_CLOCK_HELP)]
    pub ivf_pts_as_dts: Option<NonZeroU64>,

    #[arg(long, value_name = "NUM[/DEN]", help = INPUT_RATE_HELP, value_parser = RedactedValue(str::parse::<FrameRate>))]
    pub input_rate: Option<FrameRate>,

    /// Loop local file input
    #[arg(long = "loop")]
    pub loop_input: bool,

    /// Pacing mode for file or stdin input
    #[arg(long, value_enum, default_value_t = PaceMode::Realtime)]
    pub pace: PaceMode,

    /// Required MP4 video track ID, or 'none' for audio only. Auto-select by default.
    #[arg(long, value_name = "ID_OR_NONE")]
    pub video_track: Option<Mp4TrackChoice>,

    /// Required MP4 audio track ID, or 'none' for video only. Auto-select by default.
    #[arg(long, value_name = "ID_OR_NONE")]
    pub audio_track: Option<Mp4TrackChoice>,

    /// Stop pushing after this duration (e.g. `10s`)
    #[arg(long, value_parser = RedactedValue(parse_duration))]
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
    #[arg(long, value_parser = RedactedValue(parse_duration))]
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
    /// Check the received video codec. Use RTSP or MPEG-TS for VVC and
    /// HTTP-fMP4, HLS (master playlist), or DASH for experimental AV2.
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
    /// Source playback URL (`rtmp(s)://`, `rtsp(s)://`, `moqt://`, `moq://`, `quic://`, `wt://`, or `http(s)://` with `--protocol`)
    /// For MPEG-TS, use `udp://`, `rtp://` (MP2T), or `http(s)://` with `--protocol httpts`.
    ///
    /// For HTTP-FLV, `flv=standard` rejects incompatible audio even with implicit or explicit `tracks=auto`.
    /// Request `?flv=standard&tracks=video` for AVC only, or `?flv=enhanced` to keep Opus, AC-3 or E-AC-3.
    pub source: String,

    /// Media protocol (required for `http://` and `https://` URLs; otherwise derived from scheme)
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolChoice>,

    /// Optional output file path (`.flv`, `.mp4`, `.m4s`, `.ts`, or `-` for stdout fMP4).
    /// Use `.ts` for VVC and MP4 or fMP4 for AV2.
    #[arg(short, long, value_name = "OUTPUT")]
    pub output: Option<PathBuf>,

    /// Override output container format when writing `-o/--output` (default: auto-detect, `-`=fmp4)
    #[arg(long, value_enum)]
    pub out_format: Option<FileOutputFormat>,

    /// FLV output mode. Standard rejects Opus, AC-3 and E-AC-3. Set the input mode in the URL.
    #[arg(long, value_enum, default_value_t = FlvOutputMode::Enhanced)]
    pub flv_mode: FlvOutputMode,

    /// Discard frames without extra stats formatting (zero-disk benchmark mode)
    #[arg(long)]
    pub discard: bool,

    /// Stop pulling after this duration (e.g. `8s`)
    #[arg(long, value_parser = RedactedValue(parse_duration))]
    pub duration: Option<Duration>,

    /// Stop pulling after receiving N media frames
    #[arg(long)]
    pub max_frames: Option<u64>,

    /// Overall pull timeout
    #[arg(long, value_parser = RedactedValue(parse_duration))]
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
    #[arg(long = "switch-layer-after", value_parser = RedactedValue(parse_timed_layer), value_name = "DUR:RID")]
    pub switch_layer_after: Vec<TimedLayerSwitch>,

    /// Reset to automatic layer selection after delay (WHEP)
    #[arg(long, value_parser = RedactedValue(parse_duration))]
    pub auto_layer_after: Option<Duration>,

    /// Request a keyframe after delay
    #[arg(long, value_parser = RedactedValue(parse_duration))]
    pub request_keyframe_after: Option<Duration>,

    /// Trigger a live WebRTC ICE restart after delay
    #[arg(long, value_parser = RedactedValue(parse_duration))]
    pub ice_restart_after: Option<Duration>,

    /// Rebind local UDP socket when performing ICE restart
    #[arg(long)]
    pub ice_restart_rebind: bool,

    /// MoQ underlay selection
    #[arg(long, value_enum, default_value_t = MoqUnderlayChoice::Auto)]
    pub moq_underlay: MoqUnderlayChoice,

    #[command(flatten)]
    pub moq: MoqPullArgs,
}

debug_options!(
    PipeArgs, in_format, out_format, loop_input, pace, duration, max_frames
);

#[derive(Clone, Args)]
pub struct PipeArgs {
    /// Input source (`synthetic`, `file.flv`, `file.mp4`, `file.ts`, `file.ivf`, `file.vvc`, `file.obu`, `-` for stdin, or live pull URL)
    #[arg(short, long, value_name = "INPUT")]
    pub input: String,

    /// Output destination (`file.flv`, `file.mp4`, `file.m4s`, `file.ts`, `-` for stdout fMP4, `stats`, `discard`, or live push URL; repeatable)
    /// For GB/T 28181, set `mediaIp` on the SIP URL only if the media gateway differs from the SIP host.
    #[arg(short, long = "output", required = true, value_name = "OUTPUT")]
    pub outputs: Vec<String>,

    /// Override the local input container (`.ts` selects MPEG-TS, stdin defaults to FLV).
    /// Use `--in-format ts -i -` for MPEG-TS on stdin,
    /// or `--in-format mp4 -i -` for sequential fast-start MP4 or streaming fMP4.
    /// AV02 IVF requires `--in-format ivf --ivf-pts-as-dts N` and a regular
    /// file. The full file is checked before any output is opened.
    /// Raw VVC Annex B and AV2 OBU files require `--in-format vvc` or `--in-format av2`
    /// and `--input-rate NUM[/DEN]`. VVC accepts TS, RTSP, SRT, RIST, stats and discard.
    /// AV2 and AV02 IVF accept MP4, fMP4, CMAF, stats and discard.
    #[arg(long, value_enum)]
    pub in_format: Option<FileInputFormat>,

    /// Override container format for local file or stdout (`-`) outputs (default: auto-detect, `-`=fmp4)
    #[arg(long, value_enum)]
    pub out_format: Option<FileOutputFormat>,

    /// Input URL protocol (required for `http://` and `https://` input URLs; otherwise derived from scheme)
    #[arg(long, value_enum)]
    pub in_protocol: Option<ProtocolChoice>,

    /// Output URL protocol (required for `http://` and `https://` output URLs; otherwise derived from scheme)
    #[arg(long, value_enum)]
    pub out_protocol: Option<ProtocolChoice>,

    #[arg(long, value_name = "LAST_DURATION_TICKS", help = IVF_CLOCK_HELP)]
    pub ivf_pts_as_dts: Option<NonZeroU64>,

    #[arg(long, value_name = "NUM[/DEN]", help = INPUT_RATE_HELP, value_parser = RedactedValue(str::parse::<FrameRate>))]
    pub input_rate: Option<FrameRate>,

    /// Loop local file input
    #[arg(long = "loop")]
    pub loop_input: bool,

    /// Pacing mode for file or stdin input
    #[arg(long, value_enum, default_value_t = PaceMode::Realtime)]
    pub pace: PaceMode,

    /// Required MP4 video track ID, or 'none' for audio only. Auto-select by default.
    #[arg(long, value_name = "ID_OR_NONE")]
    pub video_track: Option<Mp4TrackChoice>,

    /// Required MP4 audio track ID, or 'none' for video only. Auto-select by default.
    #[arg(long, value_name = "ID_OR_NONE")]
    pub audio_track: Option<Mp4TrackChoice>,

    /// FLV output mode. Standard rejects Opus, AC-3 and E-AC-3.
    /// Use enhanced to keep audio or `--audio-track none` for video-only MP4 input.
    #[arg(long, value_enum, default_value_t = FlvOutputMode::Enhanced)]
    pub flv_mode: FlvOutputMode,

    /// Stop pipeline after this duration
    #[arg(long, value_parser = RedactedValue(parse_duration))]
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
    /// Request the synthetic stream's AVC track only in standard FLV.
    HttpflvStd,
    /// Verify that standard FLV rejects the synthetic Opus track with HTTP 406.
    HttpflvStdRejectAudio,
    Httpfmp4,
    Hls,
    HlsTs,
    Dash,
    /// ISO BMFF live DASH with complete segments, including Layer III audio.
    DashIsoff,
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
            MatrixEgress::HttpflvStdRejectAudio,
            MatrixEgress::Httpfmp4,
            MatrixEgress::Hls,
            MatrixEgress::HlsTs,
            MatrixEgress::Dash,
            MatrixEgress::DashIsoff,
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
    #[arg(long, value_parser = RedactedValue(parse_duration), default_value = "2500ms")]
    pub case_duration: Duration,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum TurnPeerTransport {
    #[default]
    Udp,
    Tcp,
}

#[derive(Clone, Args)]
pub struct TurnArgs {
    /// TURN server address (`ip:port`, `turn:`/`turn://`, or `turns:`/`turns://` with optional `?transport=udp|tcp`)
    pub server: String,

    /// TURN long-term credential username
    #[arg(long, default_value = "")]
    pub username: String,

    /// TURN long-term credential password
    #[arg(long, default_value = "")]
    pub password: String,

    /// Optional external UDP/TCP echo peer address (`ip:port`). When omitted, uses a local echo listener.
    #[arg(long)]
    pub peer: Option<SocketAddr>,

    /// Relayed peer transport (`udp` or RFC 6062 `tcp`)
    #[arg(long, value_enum, default_value_t = TurnPeerTransport::Udp)]
    pub peer_transport: TurnPeerTransport,

    /// Local UDP bind address for the TURN client socket
    #[arg(long, default_value = "127.0.0.1:0")]
    pub bind: SocketAddr,

    /// Number of relay probe packets/messages to send (at least 1)
    #[arg(long, default_value_t = 5)]
    pub count: usize,

    /// Payload size in bytes per probe packet (8..=65535, including the sequence number)
    #[arg(long, default_value_t = 64)]
    pub payload_bytes: usize,

    /// Timeout for allocation, each probe and final deallocation
    #[arg(long, value_parser = RedactedValue(parse_duration), default_value = "10s")]
    pub timeout: Duration,
}

impl std::fmt::Debug for TurnArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnArgs")
            .field("local_echo", &self.peer.is_none())
            .field("peer_transport", &self.peer_transport)
            .field("count", &self.count)
            .field("payload_bytes", &self.payload_bytes)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum DurationParseError {
    #[error("duration cannot be empty")]
    Empty,
    #[error("invalid milliseconds: {0}")]
    Milliseconds(#[from] ParseIntError),
    #[error("invalid seconds: {0}")]
    Seconds(#[source] ParseFloatError),
    #[error("invalid minutes: {0}")]
    Minutes(#[source] ParseFloatError),
    #[error("invalid duration: {0}")]
    Number(#[source] ParseFloatError),
    #[error("invalid duration: {0}")]
    OutOfRange(#[from] TryFromFloatSecsError),
    #[error("duration must be greater than 0")]
    Zero,
    #[error("duration exceeds representable clock range")]
    TooLarge,
}

pub fn parse_duration(s: &str) -> Result<Duration, DurationParseError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(DurationParseError::Empty);
    }
    let dur = if let Some(ms) = trimmed.strip_suffix("ms") {
        Duration::from_millis(ms.trim().parse()?)
    } else {
        let seconds = if let Some(sec) = trimmed.strip_suffix('s') {
            sec.trim().parse().map_err(DurationParseError::Seconds)?
        } else if let Some(min) = trimmed.strip_suffix('m') {
            min.trim()
                .parse::<f64>()
                .map_err(DurationParseError::Minutes)?
                * 60.0
        } else {
            trimmed.parse().map_err(DurationParseError::Number)?
        };
        Duration::try_from_secs_f64(seconds)?
    };
    if dur.is_zero() {
        return Err(DurationParseError::Zero);
    }
    media_core::delivery::validate_duration(dur).map_err(|_| DurationParseError::TooLarge)?;
    Ok(dur)
}

#[derive(Debug, Error)]
pub enum BitrateParseError {
    #[error("bitrate cannot be empty")]
    Empty,
    #[error("invalid bitrate: {0}")]
    Number(#[from] ParseIntError),
    #[error("bitrate out of range: must be greater than 0")]
    Zero,
    #[error("bitrate out of range after scaling by {multiplier}")]
    Overflow { multiplier: u64 },
}

pub fn parse_bitrate(s: &str) -> Result<u64, BitrateParseError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(BitrateParseError::Empty);
    }
    let (num, multiplier) = if let Some(n) = trimmed.strip_suffix(['m', 'M']) {
        (n, 1_000_000)
    } else if let Some(n) = trimmed.strip_suffix(['k', 'K']) {
        (n, 1_000)
    } else {
        (trimmed, 1)
    };
    let val: u64 = num.trim().parse()?;
    if val == 0 {
        return Err(BitrateParseError::Zero);
    }
    val.checked_mul(multiplier)
        .ok_or(BitrateParseError::Overflow { multiplier })
}

#[derive(Debug, Error)]
pub enum SizeParseError {
    #[error("expected WxH size")]
    Syntax,
    #[error("invalid width: {0}")]
    Width(#[source] ParseIntError),
    #[error("invalid height: {0}")]
    Height(#[source] ParseIntError),
    #[error("width and height must be positive even integers")]
    Dimensions,
}

pub fn parse_size(s: &str) -> Result<(u32, u32), SizeParseError> {
    let (w, h) = s
        .trim()
        .split_once('x')
        .or_else(|| s.trim().split_once('X'))
        .ok_or(SizeParseError::Syntax)?;
    let width: u32 = w.trim().parse().map_err(SizeParseError::Width)?;
    let height: u32 = h.trim().parse().map_err(SizeParseError::Height)?;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(SizeParseError::Dimensions);
    }
    Ok((width, height))
}

#[derive(Debug, Error)]
pub enum SimulcastParseError {
    #[error("expected 'rid:WxH:bitrate'")]
    Syntax,
    #[error("simulcast rid cannot be empty")]
    EmptyRid,
    #[error("simulcast size: {0}")]
    Size(#[from] SizeParseError),
    #[error("simulcast bitrate: {0}")]
    Bitrate(#[from] BitrateParseError),
}

pub fn parse_simulcast_spec(s: &str) -> Result<SimulcastSpec, SimulcastParseError> {
    let mut parts = s.split(':');
    let (Some(rid), Some(size), Some(bitrate), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(SimulcastParseError::Syntax);
    };
    let rid = rid.trim();
    if rid.is_empty() {
        return Err(SimulcastParseError::EmptyRid);
    }
    let (width, height) = parse_size(size)?;
    let bitrate_bps = parse_bitrate(bitrate)?;
    Ok(SimulcastSpec {
        rid: rid.to_owned(),
        width,
        height,
        bitrate_bps,
    })
}

#[derive(Debug, Error)]
pub enum TimedLayerParseError {
    #[error("expected '<duration>:<rid>'")]
    Syntax,
    #[error("layer delay: {0}")]
    Duration(#[from] DurationParseError),
    #[error("layer rid cannot be empty")]
    EmptyRid,
}

pub fn parse_timed_layer(s: &str) -> Result<TimedLayerSwitch, TimedLayerParseError> {
    let (dur, rid) = s.split_once(':').ok_or(TimedLayerParseError::Syntax)?;
    let after = parse_duration(dur)?;
    let rid = rid.trim();
    if rid.is_empty() {
        return Err(TimedLayerParseError::EmptyRid);
    }
    Ok(TimedLayerSwitch {
        after,
        rid: rid.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use yams_diagnostics::find_source;

    use super::*;

    #[test]
    fn pull_accepts_vvc_and_av2_without_enabling_synthetic_encoding() {
        let pull = ClientCli::try_parse_from([
            "yam_client",
            "pull",
            "rtsp://127.0.0.1/live/vvc",
            "--expect-video",
            "vvc",
        ])
        .unwrap();
        let Command::Pull(args) = pull.command else {
            unreachable!()
        };
        assert_eq!(args.assertions.expect_video, Some(VideoCodecExpect::Vvc));
        assert_eq!(
            VideoCodecExpect::from_str("av2", false),
            Ok(VideoCodecExpect::Av2)
        );
        for codec in ["vvc", "av2"] {
            assert!(SyntheticVideoChoice::from_str(codec, false).is_err());
        }
    }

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
    fn whep_aac_requires_a_complete_explicit_asc() {
        let parse = |value: &str| {
            ClientCli::try_parse_from([
                "yam_client",
                "pull",
                "http://127.0.0.1/webrtc/v1/whep/live/demo",
                "--whep-aac-config",
                value,
            ])
        };
        for (asc, hz, channels) in [("1190", 48_000, 2), ("1208", 44_100, 1)] {
            let plan = parse(asc).unwrap().global.whep_aac_config.unwrap();
            assert_eq!((plan.clock_rate(), plan.channels()), (hz, channels));
        }
        for bad in ["", "119", "1190ff", "zz", "11", "2B9208", "1111;other"] {
            assert!(parse(bad).is_err(), "{bad}");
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
            "httpflv,hls-ts,dash-isoff,whep",
            "--include-advanced",
        ])
        .unwrap();
        let Command::Matrix(m) = matrix.command else {
            panic!();
        };
        assert_eq!(m.ingest, vec![MatrixIngest::Rtmp, MatrixIngest::Whip]);
        assert_eq!(
            m.egress,
            vec![
                MatrixEgress::Httpflv,
                MatrixEgress::HlsTs,
                MatrixEgress::DashIsoff,
                MatrixEgress::Whep
            ]
        );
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
        assert_eq!(
            mp.video_track,
            Some(Mp4TrackChoice::Id(1.try_into().unwrap()))
        );
        assert_eq!(
            mp.audio_track,
            Some(Mp4TrackChoice::Id(2.try_into().unwrap()))
        );
        assert!("0".parse::<Mp4TrackChoice>().is_err());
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
            "--audio-track",
            "none",
            "-o",
            "stats",
        ])
        .unwrap();
        let Command::Pipe(fpi) = fmp4_stdin_pipe.command else {
            panic!();
        };
        assert_eq!(fpi.input, "-");
        assert_eq!(fpi.audio_track, Some(Mp4TrackChoice::Disabled));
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
        for zero in ["0", "0s", "0.0s", "0ms", "0m", "1e-10s"] {
            let err = parse_duration(zero).unwrap_err();
            assert!(matches!(err, DurationParseError::Zero), "input={zero}");
            assert_eq!(err.to_string(), "duration must be greater than 0");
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
        assert!(matches!(parse_duration(""), Err(DurationParseError::Empty)));
        for invalid in ["-1s", "NaNs", "infs", "1e100s", "1e308m"] {
            let error = parse_duration(invalid).unwrap_err();
            assert!(matches!(error, DurationParseError::OutOfRange(_)));
            assert!(error.source().unwrap().is::<TryFromFloatSecsError>());
        }
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
    }

    #[test]
    fn compound_values_preserve_the_failing_component_and_numeric_source() {
        let size = parse_simulcast_spec("h:2x4294967296:2m").unwrap_err();
        assert!(matches!(
            size,
            SimulcastParseError::Size(SizeParseError::Height(_))
        ));
        assert!(size.source().unwrap().is::<SizeParseError>());
        assert_eq!(
            find_source::<ParseIntError>(&size).unwrap().kind(),
            &std::num::IntErrorKind::PosOverflow
        );
        let rate = parse_simulcast_spec("h:2x2:PRIVATE_RATE").unwrap_err();
        assert!(matches!(
            rate,
            SimulcastParseError::Bitrate(BitrateParseError::Number(_))
        ));
        assert_eq!(
            find_source::<ParseIntError>(&rate).unwrap().kind(),
            &std::num::IntErrorKind::InvalidDigit
        );
        let delay = parse_timed_layer("PRIVATE_TIMEm:PRIVATE_RID").unwrap_err();
        assert!(matches!(
            delay,
            TimedLayerParseError::Duration(DurationParseError::Minutes(_))
        ));
        assert!(find_source::<ParseFloatError>(&delay).is_some());
        assert!(matches!(
            parse_simulcast_spec("rid:2x2:1:extra"),
            Err(SimulcastParseError::Syntax)
        ));
        assert!(matches!(
            parse_simulcast_spec(" :2x2:1"),
            Err(SimulcastParseError::EmptyRid)
        ));
        assert!(matches!(
            parse_timed_layer("1s: "),
            Err(TimedLayerParseError::EmptyRid)
        ));
    }

    #[test]
    fn value_parsers_keep_legal_limits_units_and_delimiters() {
        assert_eq!(parse_duration("1e-9").unwrap(), Duration::from_nanos(1));
        assert_eq!(
            parse_duration("86400000ms").unwrap(),
            Duration::from_millis(86_400_000)
        );
        assert_eq!(parse_duration("3600s").unwrap(), Duration::from_secs(3600));
        assert!(matches!(
            parse_duration("18446744073709551615ms"),
            Err(DurationParseError::TooLarge)
        ));
        assert!(matches!(
            parse_duration("1e18s"),
            Err(DurationParseError::TooLarge)
        ));
        assert_eq!(parse_bitrate("18446744073709551615").unwrap(), u64::MAX);
        assert_eq!(
            parse_bitrate("18446744073709551 K").unwrap(),
            18_446_744_073_709_551_000
        );
        assert!(matches!(
            parse_bitrate("18446744073709552k"),
            Err(BitrateParseError::Overflow { .. })
        ));
        assert!(matches!(parse_bitrate("0m"), Err(BitrateParseError::Zero)));
        assert_eq!(parse_size(" 4294967294 X 2 ").unwrap(), (u32::MAX - 1, 2));
        for size in ["1x2", "2x0"] {
            assert!(matches!(parse_size(size), Err(SizeParseError::Dimensions)));
        }
        let layer = parse_simulcast_spec(" h : 2 X 2 : 1 M ").unwrap();
        assert_eq!(layer.rid, "h");
        assert_eq!(layer.bitrate_bps, 1_000_000);
        let switch = parse_timed_layer(" 0.5m : video:high ").unwrap();
        assert_eq!(switch.after, Duration::from_secs(30));
        assert_eq!(switch.rid, "video:high");
    }

    #[test]
    fn elementary_video_rate_requires_two_positive_exact_integers() {
        let rate = "30000/1001".parse::<FrameRate>().unwrap();
        assert_eq!(
            (rate.numerator.get(), rate.denominator.get()),
            (30_000, 1001)
        );
        assert_eq!("25".parse::<FrameRate>().unwrap().denominator.get(), 1);
        for raw in [
            "",
            "0",
            "0/1",
            "1/0",
            "25/",
            "/2",
            "25/1/1",
            "+30",
            "-4",
            "3.14",
            " 10",
            "4294967296",
            "1/4294967296",
        ] {
            assert!(raw.parse::<FrameRate>().is_err(), "{raw:?}");
        }
    }

    #[test]
    fn clap_value_errors_keep_labels_exit_status_and_sources_without_echoing_input() {
        for (command, flag, value, reason) in [
            (
                "push",
                "--input-rate",
                "PRIVATE_FPS",
                "expected positive integer",
            ),
            (
                "push",
                "--connect-timeout",
                "PRIVATE_TIMEms",
                "invalid milliseconds",
            ),
            ("push", "--duration", "PRIVATE_TIMEs", "invalid seconds"),
            ("push", "--size", "PRIVATE_DIM", "expected WxH"),
            ("push", "--size", "PRIVATE_WIDTHx2", "invalid width"),
            ("push", "--bitrate", "PRIVATE_RATE", "invalid bitrate"),
            (
                "push",
                "--simulcast",
                "l:2x2:1,PRIVATE_RID:2x2:PRIVATE_RATE",
                "invalid bitrate",
            ),
            ("push", "--simulcast", "PRIVATE_LAYER", "rid:WxH:bitrate"),
            (
                "pull",
                "--switch-layer-after",
                "PRIVATE_TIME:PRIVATE_RID",
                "invalid duration",
            ),
            (
                "pull",
                "--switch-layer-after",
                "PRIVATE_LAYER",
                "<duration>:<rid>",
            ),
        ] {
            let error = ClientCli::try_parse_from([
                "yam_client",
                command,
                "https://host/PRIVATE_STREAM",
                flag,
                value,
            ])
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ValueValidation);
            assert_eq!(error.exit_code(), 2);
            assert!(error.use_stderr());
            let message = error.to_string();
            assert!(
                message.contains(flag) && message.contains(reason),
                "{message}"
            );
            if flag == "--switch-layer-after" {
                assert!(message.contains("DUR:RID"));
            }
            for cause in yams_diagnostics::causes(&error) {
                assert!(!format!("{cause} {cause:?} {cause:#?}").contains("PRIVATE_"));
            }
            assert!(matches!(
                error.get(ContextKind::InvalidValue),
                Some(ContextValue::String(value)) if value == "<redacted>"
            ));
            if value.contains("PRIVATE_RATE") {
                assert!(find_source::<BitrateParseError>(&error).is_some());
                assert!(find_source::<ParseIntError>(&error).is_some());
            }
        }
    }
}
