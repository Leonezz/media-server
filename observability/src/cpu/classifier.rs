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
    if sym.contains("http_server")
        || sym.contains("flv_formats")
        || sym.contains("flv_adapter")
        || sym.contains("axum::")
        || sym.contains("hyper::")
    {
        return Some(("http", "HTTP-FLV / REST 服务 (http)"));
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
