use tokio_util::bytes::Bytes;

/// Fixed output of the original 320×192 color bars and moving marker.
/// Two GOPs (5 + 3 pictures), stereo AAC and a deliberately damaged record
/// exercise playback, error propagation and recovery on every host.
pub fn build_decodable_demo_flv_bytes() -> Bytes {
    Bytes::from_static(include_bytes!("demo.flv"))
}

pub fn example() -> analyzer_core::AnalyzerResult<(&'static str, analyzer_core::AnalysisSession)> {
    let demo = analyzer_inputs::demo::http_flv_demo(build_decodable_demo_flv_bytes())?;
    Ok(("demo.flv (built-in HTTP)", demo))
}
