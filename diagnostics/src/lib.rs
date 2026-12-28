//! Typed context at error boundaries, with no runtime or logging dependencies.
//!
//! `#[with_context]` runs before `thiserror`. Mark only the variants that need
//! context. Unmarked fields and conversions retain their original types.
//!
//! ```
//! # #[cfg(feature = "macros")]
//! # {
//! use yams_diagnostics::{with_context, frame, reason, DiagnosticReport, ResultExt};
//!
//! #[with_context]
//! #[derive(Debug, thiserror::Error)]
//! enum DecodeError {
//!     #[context]
//!     #[error("video decode failed")]
//!     Video,
//!     #[context]
//!     #[error("audio decode failed")]
//!     Audio,
//! }
//!
//! #[with_context]
//! #[derive(Debug, thiserror::Error)]
//! enum ClientError {
//!     #[context(from = DecodeError)]
//!     #[error("decode failed")]
//!     Decode,
//! }
//!
//! fn read(track_id: u8) -> Result<(), ClientError> {
//!     let result = Err::<(), _>(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
//!     result.ctx(DecodeError::Video, |_| {
//!         frame!("flv.decode_video", track_id).with_reason(reason!("io.eof"))
//!     })?;
//!     Ok(())
//! }
//!
//! let error = read(7).unwrap_err();
//! let report = DiagnosticReport::capture(&error);
//! assert_eq!(report.code(), "io.eof");
//! assert_eq!(report.frames()[0].variant(), Some("ClientError::Decode"));
//! assert_eq!(report.frames()[1].operation(), "flv.decode_video");
//! # }
//! ```
//!
//! Use `.at(DecodeError::Video)?` for a location alone. `#[context(from = E)]`
//! captures conversions made by `?` (including `.await?`). Use `.here()?` when
//! propagating an existing context within the same error type. When a helper
//! forwards a location, annotate it with `#[track_caller]` and call it directly.
//! A function pointer such as `map_err(Error::from)` loses the caller.
//!
//! To also carry the source's reviewed [`Diagnostic`] through `?`, use
//! `#[context(from = E, diagnostic)]`. For multiple operations with the same
//! source, use [`ResultExt::diagnose`] to choose a variant at the call site.
//! Both use the variant as the operation. Keep [`ResultExt::ctx`] for extra
//! facts such as the actual track or packet number.
//!
//! A leaf constructor can also store [`SourceLocation::caller`] and expose it
//! through [`Reason::with_origin`]. A conversion cannot infer a previous site.
//!
//! Workspace dependencies opt in to `features = ["macros"]` for the enum
//! attribute. [`ContextError`], [`frame!`], [`reason!`] and the report API
//! are always available. Report only explicitly reviewed, non-sensitive facts.
//! A formatted third-party error or an arbitrary outer enum may include secrets.

mod context;
mod fields;
mod report;
mod samples;

pub use samples::{DiagnosticSample, DiagnosticSamples, SampleLevel};

pub use context::{
    Context, ContextError, HasContext, MAX_PROPAGATION_SITES, ResultExt, SourceLocation,
};
pub use fields::{ContextFrame, Diagnostic, Field, MAX_FIELDS, Reason, Value};
pub use report::{
    DiagnosticReport, FailureCount, FailureSink, MAX_CHAIN_DEPTH, causes, find_source, typed_causes,
};

#[cfg(feature = "test-support")]
#[doc(hidden)]
#[macro_export]
macro_rules! __set_test_subscriber {
    ($subscriber:expr) => {{
        static ANCHOR: ::std::sync::OnceLock<::tracing::Dispatch> = ::std::sync::OnceLock::new();
        let _ = ANCHOR.get_or_init(|| {
            ::tracing::Dispatch::new(::tracing::subscriber::NoSubscriber::default())
        });
        let dispatch = ::tracing::Dispatch::new($subscriber);
        ::tracing::dispatcher::set_default(&dispatch)
    }};
}

/// Test-only writer for asserting what a real subscriber emitted. The
/// subscriber is chosen and installed by the test, never by this crate.
#[cfg(feature = "test-support")]
pub mod testing {
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    pub use crate::__set_test_subscriber as set_default;

    #[derive(Clone, Default)]
    pub struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl LogBuffer {
        pub fn writer(&self) -> impl Fn() -> Self + use<> {
            let buffer = self.clone();
            move || buffer.clone()
        }

        pub fn contents(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(feature = "macros")]
/// One source type can have one automatic conversion. Projection is opt-in.
///
/// ```
/// #[yams_diagnostics::with_context]
/// #[derive(Debug, thiserror::Error)]
/// enum Failure {
///     #[context(from = std::io::Error, diagnostic)]
///     #[error("write failed")]
///     Write,
/// }
/// let err = Failure::from(std::io::Error::from(std::io::ErrorKind::WriteZero));
/// assert_eq!(yams_diagnostics::DiagnosticReport::capture(&err).code(), "io.write_zero");
/// ```
///
/// A foreign source without `Diagnostic` requires the location-only form.
///
/// ```compile_fail
/// #[yams_diagnostics::with_context]
/// #[derive(Debug, thiserror::Error)]
/// enum Failure {
///     #[context(from = std::fmt::Error, diagnostic)]
///     #[error("format failed")]
///     Format,
/// }
/// ```
///
/// A transparent wrapper would skip the context in `Error::source`.
///
/// ```compile_fail
/// #[yams_diagnostics::with_context]
/// #[derive(Debug, thiserror::Error)]
/// enum Failure {
///     #[context]
///     #[error(transparent)]
///     Read,
/// }
/// ```
pub use yams_diagnostics_macros::with_context;
