//! Explicit projections of facts that are safe to expose outside an error chain.

use crate::SourceLocation;

/// Maximum number of fields on each operation or reason.
pub const MAX_FIELDS: usize = 8;

/// Short identifiers only. Do not use credentials, request text or signed URLs
/// as labels, even if they happen to have a static lifetime.
pub(crate) fn is_label(value: &str) -> bool {
    (1..=96).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// Values are deliberately limited to scalars and reviewed static labels.
/// Names and labels accept 1–96 ASCII letters, digits or `_.:-`. Invalid
/// labels and duplicate keys are omitted and set the truncation flag.
/// No implicit conversion from `Display`, `Debug`, `String`, byte slices or
/// borrowed request data is provided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Label(&'static str),
}

macro_rules! values {
    ($variant:ident, $($ty:ty),+) => {$(
        impl From<$ty> for Value {
            fn from(value: $ty) -> Self {
                Self::$variant(value.into())
            }
        }
    )+};
}

values!(Signed, i8, i16, i32, i64);
values!(Unsigned, u8, u16, u32, u64);
values!(Bool, bool);
values!(Label, &'static str);

impl From<usize> for Value {
    fn from(value: usize) -> Self {
        Self::Unsigned(value as u64)
    }
}

impl From<isize> for Value {
    fn from(value: isize) -> Self {
        Self::Signed(value as i64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub key: &'static str,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fields {
    name: &'static str,
    entries: Vec<Field>,
    truncated: bool,
}

impl Fields {
    fn new(name: &'static str) -> Self {
        let valid = is_label(name);
        Self {
            name: if valid { name } else { "unclassified" },
            entries: Vec::new(),
            truncated: !valid,
        }
    }

    fn push(&mut self, key: &'static str, value: Value) {
        if self.entries.len() == MAX_FIELDS
            || !is_label(key)
            || matches!(value, Value::Label(label) if !is_label(label))
            || self.entries.iter().any(|field| field.key == key)
        {
            self.truncated = true;
            return;
        }
        self.entries.push(Field { key, value });
    }
}

/// An optional, explicitly reviewed projection of a typed error. A source
/// that has no safe classification can return `None`.
pub trait Diagnostic {
    fn diagnostic(&self) -> Option<Reason>;

    /// Use a reviewed operation code when the cause has no public projection.
    fn diagnostic_or(&self, code: &'static str) -> Reason {
        self.diagnostic().unwrap_or_else(|| Reason::new(code))
    }
}

/// Project an I/O failure without formatting its path or custom payload.
impl Diagnostic for std::io::Error {
    fn diagnostic(&self) -> Option<Reason> {
        use std::io::ErrorKind;
        let code = match self.kind() {
            ErrorKind::NotFound => "io.not_found",
            ErrorKind::PermissionDenied => "io.permission_denied",
            ErrorKind::AddrInUse => "io.address_in_use",
            ErrorKind::AddrNotAvailable => "io.address_unavailable",
            ErrorKind::ConnectionRefused => "io.connection_refused",
            ErrorKind::ConnectionReset => "io.connection_reset",
            ErrorKind::ConnectionAborted => "io.connection_aborted",
            ErrorKind::BrokenPipe => "io.broken_pipe",
            ErrorKind::TimedOut => "io.timeout",
            ErrorKind::UnexpectedEof => "io.unexpected_eof",
            ErrorKind::WriteZero => "io.write_zero",
            ErrorKind::InvalidData => "io.invalid_data",
            ErrorKind::InvalidInput => "io.invalid_input",
            ErrorKind::StorageFull => "io.storage_full",
            ErrorKind::AlreadyExists => "io.already_exists",
            ErrorKind::NotADirectory => "io.not_a_directory",
            ErrorKind::IsADirectory => "io.is_a_directory",
            ErrorKind::DirectoryNotEmpty => "io.directory_not_empty",
            ErrorKind::ReadOnlyFilesystem => "io.read_only_filesystem",
            ErrorKind::QuotaExceeded => "io.quota_exceeded",
            ErrorKind::FileTooLarge => "io.file_too_large",
            ErrorKind::ResourceBusy => "io.resource_busy",
            ErrorKind::NotConnected => "io.not_connected",
            ErrorKind::HostUnreachable => "io.host_unreachable",
            ErrorKind::NetworkUnreachable => "io.network_unreachable",
            ErrorKind::NetworkDown => "io.network_down",
            ErrorKind::Interrupted => "io.interrupted",
            ErrorKind::WouldBlock => "io.would_block",
            ErrorKind::OutOfMemory => "io.out_of_memory",
            ErrorKind::Unsupported => "io.unsupported",
            _ => "io.failure",
        };
        let reason = Reason::new(code);
        Some(match self.raw_os_error() {
            Some(number) => reason.field("os_code", number),
            None => reason,
        })
    }
}

/// A stable failure code and safe details about the cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    details: Fields,
    origin: Option<SourceLocation>,
}

impl Reason {
    pub fn new(code: &'static str) -> Self {
        Self {
            details: Fields::new(code),
            origin: None,
        }
    }

    #[must_use]
    pub fn field(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.details.push(key, value.into());
        self
    }

    /// Preserve a leaf's construction site independently from the location
    /// where its caller attached context. Leave unset for unknown origins.
    #[must_use]
    pub fn with_origin(mut self, origin: SourceLocation) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn origin(&self) -> Option<SourceLocation> {
        self.origin
    }

    pub fn code(&self) -> &'static str {
        self.details.name
    }

    pub fn fields(&self) -> &[Field] {
        &self.details.entries
    }

    pub fn truncated(&self) -> bool {
        self.details.truncated
    }
}

/// Operation-specific facts, built lazily by [`ResultExt::ctx`](crate::ResultExt::ctx).
/// The propagation site is captured separately, at the call to `ctx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFrame {
    operation: Fields,
    reason: Option<Reason>,
}

impl ContextFrame {
    pub fn new(operation: &'static str) -> Self {
        Self {
            operation: Fields::new(operation),
            reason: None,
        }
    }

    #[must_use]
    pub fn field(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.operation.push(key, value.into());
        self
    }

    #[must_use]
    pub fn with_reason(mut self, reason: impl Into<Option<Reason>>) -> Self {
        self.reason = reason.into();
        self
    }

    pub fn operation(&self) -> &'static str {
        self.operation.name
    }

    pub fn fields(&self) -> &[Field] {
        &self.operation.entries
    }

    pub fn reason(&self) -> Option<&Reason> {
        self.reason.as_ref()
    }

    pub fn truncated(&self) -> bool {
        self.operation.truncated || self.reason.as_ref().is_some_and(Reason::truncated)
    }
}

/// Build an operation from shorthand fields and named expressions.
///
/// ```
/// use yams_diagnostics::{frame, reason, Value};
/// let track_id = 7_u8;
/// let operation = frame!("flv.decode_video", track_id, dts_ms = 42_000_u64)
///     .with_reason(reason!("wire.eof", needed = 4_usize, remaining = 3_usize));
/// assert_eq!(operation.fields()[0].value, Value::Unsigned(7));
/// ```
///
/// ```compile_fail
/// let request = String::from("unreviewed input");
/// let _ = yams_diagnostics::frame!("http.read", request);
/// ```
#[macro_export]
macro_rules! frame {
    ($operation:expr $(, $key:ident $(= $value:expr)?) * $(,)?) => {
        $crate::ContextFrame::new($operation)
            $(.field(::core::stringify!($key), $crate::frame!(@value $key $(= $value)?)))*
    };
    (@value $key:ident) => { $key };
    (@value $key:ident = $value:expr) => { $value };
}

/// Build a [`Reason`] with the same field syntax as [`frame!`].
#[macro_export]
macro_rules! reason {
    ($code:expr $(, $key:ident $(= $value:expr)?) * $(,)?) => {
        $crate::Reason::new($code)
            $(.field(::core::stringify!($key), $crate::frame!(@value $key $(= $value)?)))*
    };
}
