#![cfg(feature = "macros")]

use std::{
    error::Error,
    io,
    pin::pin,
    task::{Context, Poll, Waker},
};

use thiserror::Error;

use yams_diagnostics::{
    ContextError, DiagnosticReport, ResultExt, SourceLocation, frame, with_context,
};

#[with_context]
#[derive(Debug, Error)]
enum AdapterError {
    #[context]
    #[error("video decode failed")]
    Video,
    #[context]
    #[error("audio decode failed")]
    Audio,
    #[error("multiple {0} tracks")]
    MultipleTracks(&'static str),
    #[error("I/O failed")]
    Io(#[from] io::Error),
}

#[with_context]
#[derive(Debug, Error)]
enum ClientError {
    #[context(from = AdapterError)]
    #[error("adapter failed")]
    Adapter,
    #[cfg(any())]
    #[context(from = MissingType)]
    #[error("optional backend")]
    Disabled,
    #[cfg_attr(all(), cfg(any()))]
    #[context(from = AnotherMissingType)]
    #[error("conditional backend")]
    Conditional,
}

fn check_site(site: SourceLocation, line: u32) {
    assert_eq!(site.file(), file!());
    assert_eq!(site.line(), line);
    assert_ne!(site.column(), 0);
}

fn failure() -> Result<(), io::Error> {
    Err(io::ErrorKind::UnexpectedEof.into())
}

#[test]
fn two_variants_can_wrap_the_same_type_without_losing_their_identity() {
    let at_line = line!() + 1;
    let video = failure().at(AdapterError::Video).unwrap_err();
    assert!(matches!(video, AdapterError::Video(_)));
    let context = video
        .source()
        .unwrap()
        .downcast_ref::<ContextError>()
        .unwrap();
    check_site(context.context().location(), at_line);
    assert_eq!(context.context().operation(), "AdapterError::Video");
    let cause = context
        .source()
        .unwrap()
        .downcast_ref::<io::Error>()
        .unwrap();
    assert_eq!(cause.kind(), io::ErrorKind::UnexpectedEof);

    let ctx_line = line!() + 1;
    let audio = failure().ctx(AdapterError::Audio, |cause| {
        assert_eq!(cause.kind(), io::ErrorKind::UnexpectedEof);
        frame!("decode.audio", rate = 48_000_u32)
    });
    let AdapterError::Audio(context) = audio.unwrap_err() else {
        panic!("expected the audio variant");
    };
    check_site(context.context().location(), ctx_line);
    assert_eq!(context.context().variant(), Some("AdapterError::Audio"));
    assert_eq!(context.context().operation(), "decode.audio");
}

#[test]
fn successful_calls_skip_both_construction_and_projection() {
    let result: Result<u8, io::Error> = Ok(42);
    let result: Result<_, AdapterError> = result.ctx(
        |_| panic!("wrap called on success"),
        |_| panic!("frame built on success"),
    );
    assert_eq!(result.here().unwrap(), 42);
}

#[test]
fn unmarked_variants_and_thiserror_conversions_are_untouched() {
    let result: Result<(), AdapterError> = Err(AdapterError::MultipleTracks("audio"));
    assert!(matches!(
        result.here(),
        Err(AdapterError::MultipleTracks("audio"))
    ));
    let io = AdapterError::from(io::Error::from(io::ErrorKind::Interrupted));
    assert!(matches!(io, AdapterError::Io(_)));
    assert!(io.source().unwrap().is::<io::Error>());
    assert!(DiagnosticReport::capture(&io).frames().is_empty());
}

fn relay(line: &mut u32) -> Result<(), AdapterError> {
    *line = line!() + 1;
    failure().at(AdapterError::Video)?;
    Ok(())
}

fn client(lines: &mut [u32; 3]) -> Result<(), ClientError> {
    let result = relay(&mut lines[0]);
    lines[1] = line!() + 1;
    let result = result.here();
    lines[2] = line!() + 1;
    result?;
    Ok(())
}

#[test]
fn question_mark_only_records_conversions_and_here_preserves_the_error() {
    let mut lines = [0; 3];
    let error = client(&mut lines).unwrap_err();
    let report = DiagnosticReport::capture(&error);
    let [outer, inner] = report.frames() else {
        panic!("unexpected report {report}");
    };
    check_site(inner.location(), lines[0]);
    assert_eq!(inner.propagation().len(), 1);
    check_site(inner.propagation()[0], lines[1]);
    check_site(outer.location(), lines[2]);
    assert_eq!(outer.variant(), Some("ClientError::Adapter"));
    assert!(outer.propagation().is_empty());
}

#[test]
fn await_question_mark_records_the_async_call_site() {
    async fn request(line: &mut u32) -> Result<(), ClientError> {
        let read = async { failure().at(AdapterError::Audio) };
        *line = line!() + 1;
        read.await?;
        Ok(())
    }

    let mut line = 0;
    let error = {
        let mut task = pin!(request(&mut line));
        let Poll::Ready(Err(error)) = task.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("the request should immediately fail");
        };
        error
    };
    let report = DiagnosticReport::capture(&error);
    check_site(report.frames()[0].location(), line);
    assert_eq!(report.frames()[1].operation(), "AdapterError::Audio");
}

#[test]
fn generic_enums_keep_bounds_and_unmarked_fields() {
    #[with_context]
    #[derive(Debug, Error)]
    enum Generic<T>
    where
        T: std::fmt::Debug,
    {
        #[context(from = io::Error)]
        #[error("I/O")]
        Io,
        #[error("other")]
        Other { detail: T },
    }
    let err: Generic<u8> = io::Error::from(io::ErrorKind::TimedOut).into();
    assert!(matches!(err, Generic::Io(_)));
    let mut other = Generic::Other { detail: 5 };
    assert!(yams_diagnostics::HasContext::context_mut(&mut other).is_none());
    assert!(matches!(other, Generic::Other { detail: 5 }));
}
