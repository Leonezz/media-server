//! Exercise the diagnostics boundary with real AVCC input, without changing
//! the parser's return type, cursor policy or normal dependencies.

use std::error::Error;

use thiserror::Error;

use wire_codec::{ByteReader, WireCodecError, nalu::split_length_prefixed_nalus};
use yams_diagnostics::{
    ContextError, Diagnostic, DiagnosticReport, Reason, ResultExt, Value, frame, reason,
    with_context,
};

#[derive(Debug, Error)]
enum CodecError {
    #[error("invalid NALU")]
    Wire(#[from] WireCodecError),
}

impl Diagnostic for CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        match *self {
            Self::Wire(WireCodecError::UnexpectedEof {
                needed,
                remaining,
                unit,
            }) => Some(reason!("wire.unexpected_eof", needed, remaining, unit)),
            _ => None,
        }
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
    split_length_prefixed_nalus(&mut reader, width)
        .map_err(CodecError::from)
        .ctx(AdapterError::DecodeVideo, |err| {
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
                unit: "bytes"
            })
        ));
    }
    decode(&[0, 3, 9, 8, 7], 2, 7, 42_000).unwrap();
}
