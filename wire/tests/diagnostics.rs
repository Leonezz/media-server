//! Exercise the diagnostics boundary with real AVCC input, without changing
//! the parser's return type or cursor policy.

use std::error::Error;

use thiserror::Error;

use wire_codec::{ByteReader, WireCodecError, nalu::split_length_prefixed_nalus};
use yams_diagnostics::{
    ContextError, Diagnostic, DiagnosticReport, Reason, ResultExt, Value, frame, with_context,
};

#[derive(Debug, Error)]
enum CodecError {
    #[error("invalid NALU")]
    Wire(#[from] WireCodecError),
}

impl Diagnostic for CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        let Self::Wire(error) = self;
        error.diagnostic()
    }
}

#[with_context]
#[derive(Debug, Error)]
enum AdapterError {
    #[context]
    #[error("video decode failed")]
    DecodeVideo,
}

#[with_context]
#[derive(Debug, Error)]
enum ClientError {
    #[context(from = AdapterError)]
    #[error("adapter failed")]
    Adapter,
}

fn decode(bytes: &[u8], width: u8, track_id: u8, dts_ms: u64) -> Result<(), ClientError> {
    let mut reader = ByteReader::from_slice(bytes);
    let mut decode_sample = || -> Result<(), CodecError> {
        split_length_prefixed_nalus(&mut reader, width)?;
        Ok(())
    };
    decode_sample().ctx(AdapterError::DecodeVideo, |err| {
        frame!(
            "flv.decode_video",
            track_id,
            dts_ms,
            len_bytes = width,
            codec = "avc"
        )
        .with_reason(err.diagnostic())
    })?;
    Ok(())
}

#[test]
fn truncated_nalus_keep_their_track_and_the_original_wire_error() {
    for (bytes, width, track, dts) in [
        (&[4, 9, 8, 7][..], 1, 7, 42_000),
        (&[0, 4, 9, 8, 7][..], 2, 9, 90_000),
    ] {
        let error = decode(bytes, width, track, dts).unwrap_err();
        let report = DiagnosticReport::capture(&error);
        assert!(!report.truncated());
        assert_eq!(report.code(), "wire.unexpected_eof");
        assert_eq!(report.frames().len(), 2);
        assert_eq!(report.frames()[0].operation(), "ClientError::Adapter");
        assert!(
            report
                .to_string()
                .contains("flv.decode_video [AdapterError::DecodeVideo]")
        );
        let video = &report.frames()[1];
        assert_eq!(video.variant(), Some("AdapterError::DecodeVideo"));
        assert_eq!(video.operation(), "flv.decode_video");
        assert_eq!(video.fields()[0].value, Value::from(track));
        assert_eq!(video.fields()[1].value, Value::from(dts));
        assert_eq!(video.fields()[2].value, Value::from(width));
        assert_eq!(video.fields()[3].value, Value::Label("avc"));
        let reason = report.reason().unwrap();
        assert!(reason.origin().unwrap().file().ends_with("byte_reader.rs"));
        assert_eq!(reason.fields()[0].value, Value::Unsigned(4));
        assert_eq!(reason.fields()[1].value, Value::Unsigned(3));
        assert_eq!(reason.fields()[2].value, Value::Label("bytes"));

        assert!(error.source().unwrap().is::<ContextError>());
        let ClientError::Adapter(outer) = error;
        let AdapterError::DecodeVideo(inner) = outer
            .source()
            .unwrap()
            .downcast_ref::<AdapterError>()
            .unwrap();
        let codec = inner.source().unwrap();
        assert!(codec.is::<CodecError>());
        assert!(matches!(
            codec.source().unwrap().downcast_ref::<WireCodecError>(),
            Some(WireCodecError::UnexpectedEof {
                needed: 4,
                remaining: 3,
                unit: "bytes",
                ..
            })
        ));
    }
    decode(&[0, 3, 9, 8, 7], 2, 7, 42_000).unwrap();
}

#[test]
fn eof_captures_its_origin_without_exporting_input() {
    let line = line!() + 1;
    let error = WireCodecError::eof_bits(7, 3);
    let reason = error.diagnostic().unwrap();
    assert_eq!(reason.origin().unwrap().line(), line);
    assert_eq!(reason.fields()[2].value, Value::Label("bits"));
    let malformed = WireCodecError::Malformed("AUTH_PRIVATE".into());
    assert!(!format!("{:?}", malformed.diagnostic()).contains("AUTH_PRIVATE"));
}

#[test]
fn invalid_utf8_exposes_only_the_offset_and_the_utf8_cause() {
    let input = b"PRIVATE\xff";
    let mut reader = ByteReader::new(&input[..]);
    let error = reader.read_utf8(input.len()).unwrap_err();
    let utf8 = yams_diagnostics::find_source::<std::str::Utf8Error>(&error).unwrap();
    assert_eq!(utf8.valid_up_to(), 7);
    let reason = error.diagnostic().unwrap();
    assert_eq!(reason.code(), "wire.invalid_utf8");
    assert_eq!(reason.fields()[0].value, Value::Unsigned(7));
    let detail = format!("{error} {error:?} {reason:?}");
    assert!(!detail.contains("PRIVATE") && !detail.contains("80, 82, 73"));
}
