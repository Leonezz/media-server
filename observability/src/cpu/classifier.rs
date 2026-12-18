//! Symbol-to-subsystem classifier for YAMS call-stack profiling.

pub(crate) fn classify_symbol_module(sym: &str) -> Option<(&'static str, &'static str)> {
    if sym.contains("dimpl")
        || sym.contains("aes_gcm")
        || sym.contains("aes::")
        || sym.contains("ctr::")
        || sym.contains("hmac::")
        || sym.contains("sha1::")
        || sym.contains("sha2::")
        || sym.contains("p256::")
    {
        return Some(("crypto", "SRTP / DTLS 加解密 (crypto)"));
    }
    if sym.contains("webrtc_server") || sym.contains("webrtc_formats") {
        return Some(("webrtc", "WebRTC 会话与信令 (webrtc)"));
    }
    if sym.contains("rtp_session") || sym.contains("rtp_formats") || sym.contains("rtp_adapter") {
        return Some(("rtp", "RTP / RTCP 封包与反馈 (rtp)"));
    }
    if sym.contains("rtsp_server") || sym.contains("rtsp_formats") {
        return Some(("rtsp", "RTSP 协议栈 (rtsp)"));
    }
    if sym.contains("rtmp_server") || sym.contains("rtmp_formats") || sym.contains("amf_formats") {
        return Some(("rtmp", "RTMP 协议栈 (rtmp)"));
    }
    // Resolve protocol owners before the encompassing HTTP transport.
    if sym.contains("hls_formats") || sym.contains("http_server::routes::hls::") {
        return Some(("hls", "HLS / LL-HLS 清单与请求"));
    }
    if sym.contains("dash_formats") || sym.contains("http_server::routes::dash::") {
        return Some(("dash", "DASH / LL-DASH 清单与请求"));
    }
    if sym.contains("mp4_formats")
        || sym.contains("mp4_adapter")
        || sym.contains("http_server::sessions::cmaf")
        || sym.contains("http_server::sessions::httpfmp4")
        || sym.contains("http_server::routes::cmaf::")
        || sym.contains("http_server::routes::httpfmp4::")
    {
        return Some(("mp4", "MP4 / CMAF 封装与解封装"));
    }
    if sym.contains("http_server")
        || sym.contains("flv_formats")
        || sym.contains("flv_adapter")
        || sym.contains("axum::")
        || sym.contains("hyper::")
    {
        return Some(("http", "HTTP 传输 / FLV / REST"));
    }
    if sym.contains("moq_server")
        || sym.contains("moq_formats")
        || sym.contains("moq_adapter")
        || sym.contains("quinn_proto")
    {
        return Some(("moq", "MoQ / WebTransport 协议栈 (moq)"));
    }
    if sym.contains("stream_center") {
        return Some(("streamcenter", "StreamCenter 路由与 GOP 缓存"));
    }
    if sym.contains("codec_h264")
        || sym.contains("codec_hevc")
        || sym.contains("codec_vp8")
        || sym.contains("codec_vp9")
        || sym.contains("codec_av1")
        || sym.contains("codec_aac")
        || sym.contains("codec_opus")
        || sym.contains("codec_common")
        || sym.contains("wire_codec")
    {
        return Some(("codec", "音视频编解码与码流解析 (codec)"));
    }
    if sym.contains("stun_server")
        || sym.contains("stun_formats")
        || sym.contains("turn_server")
        || sym.contains("turn_formats")
    {
        return Some(("ice_turn", "STUN / TURN 穿透中继 (ice/turn)"));
    }
    if sym.contains("observability") || sym.contains("metrics") || sym.contains("tracing") {
        return Some(("observability", "可观测性与指标探针 (obs)"));
    }
    if sym.contains("tokio::") || sym.contains("mio::") || sym.contains("socket2::") {
        return Some(("tokio", "Tokio 异步调度与 Socket I/O"));
    }
    None
}

#[test]
fn cmaf_processing_is_distinct_from_transport_and_each_manifest() {
    for (symbol, expected) in [
        ("mp4_adapter::cmaf::CmafSegmenter::push", "mp4"),
        ("mp4_formats::boxes::Movie::decode", "mp4"),
        ("http_server::sessions::cmaf_packager::worker::run", "mp4"),
        ("http_server::sessions::httpfmp4::session::poll_next", "mp4"),
        ("http_server::routes::hls::serve", "hls"),
        ("hls_formats::playlist::MasterPlaylist::to_m3u8", "hls"),
        ("http_server::routes::dash::build_mpd", "dash"),
        ("dash_formats::mpd::Mpd::try_to_xml", "dash"),
        ("http_server::routes::observability::system", "http"),
    ] {
        assert_eq!(
            classify_symbol_module(symbol).map(|m| m.0),
            Some(expected),
            "{symbol}"
        );
    }
}
