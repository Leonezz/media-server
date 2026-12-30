//! Capture metadata available without linking live clients.
use crate::formats;
use analyzer_core::{InputFormat, Key, LiveProtocol};
pub const HTTP_FLV: LiveProtocol = LiveProtocol {
    id: Key::literal("httpflv"),
    name: "HTTP-FLV",
    schemes: &["http", "https"],
    format: formats::FLV,
    strip_transport: true,
    live_delivery: false,
    request_keyframe: false,
};
pub const HTTP_FMP4: LiveProtocol = LiveProtocol {
    id: Key::literal("httpfmp4"),
    name: "HTTP-fMP4",
    schemes: &["http", "https"],
    format: formats::MP4,
    strip_transport: true,
    live_delivery: false,
    request_keyframe: false,
};
pub const HTTP_TS: LiveProtocol = LiveProtocol {
    id: Key::literal("httpts"),
    name: "HTTP-TS",
    schemes: &["http", "https"],
    format: formats::MPEG_TS,
    strip_transport: true,
    live_delivery: false,
    request_keyframe: false,
};
pub const HLS: LiveProtocol = LiveProtocol {
    id: Key::literal("hls"),
    name: "HLS",
    schemes: &["http", "https"],
    format: formats::MP4,
    strip_transport: true,
    live_delivery: false,
    request_keyframe: false,
};
pub const DASH: LiveProtocol = LiveProtocol {
    id: Key::literal("dash"),
    name: "DASH",
    schemes: &["http", "https"],
    format: formats::MP4,
    strip_transport: true,
    live_delivery: false,
    request_keyframe: false,
};
pub const RTMP: LiveProtocol = LiveProtocol {
    id: Key::literal("rtmp"),
    name: "RTMP",
    schemes: &["rtmp", "rtmps"],
    format: InputFormat::UNKNOWN,
    strip_transport: false,
    live_delivery: false,
    request_keyframe: false,
};
pub const RTSP: LiveProtocol = LiveProtocol {
    id: Key::literal("rtsp"),
    name: "RTSP",
    schemes: &["rtsp", "rtsps"],
    format: formats::RTSP,
    strip_transport: false,
    live_delivery: true,
    request_keyframe: true,
};
pub const MOQ: LiveProtocol = LiveProtocol {
    id: Key::literal("moq"),
    name: "MoQ",
    schemes: &["https", "moq", "moqt", "quic", "wt"],
    format: InputFormat::UNKNOWN,
    strip_transport: false,
    live_delivery: false,
    request_keyframe: true,
};
pub const SRT: LiveProtocol = LiveProtocol {
    id: Key::literal("srt"),
    name: "SRT",
    schemes: &["srt"],
    format: formats::MPEG_TS,
    strip_transport: true,
    live_delivery: false,
    request_keyframe: false,
};
pub const RIST: LiveProtocol = LiveProtocol {
    id: Key::literal("rist"),
    name: "RIST",
    schemes: &["rist"],
    format: formats::MPEG_TS,
    strip_transport: true,
    live_delivery: false,
    request_keyframe: false,
};
pub const WHEP: LiveProtocol = LiveProtocol {
    id: Key::literal("whep"),
    name: "WHEP",
    schemes: &["http", "https"],
    format: InputFormat::UNKNOWN,
    strip_transport: false,
    live_delivery: true,
    request_keyframe: true,
};
