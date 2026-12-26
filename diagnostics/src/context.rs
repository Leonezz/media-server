use std::{error::Error, fmt, panic::Location};

use crate::{ContextFrame, Diagnostic, Field, Reason, fields::is_label};

/// Additional same-type propagation sites retained on a single conversion.
pub const MAX_PROPAGATION_SITES: usize = 8;

/// A source coordinate suitable for export. Absolute build paths lose their
/// directory prefix. Relative paths retain the module path within the workspace.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SourceLocation(&'static Location<'static>);

impl SourceLocation {
    /// Also usable in a leaf error constructor annotated with `#[track_caller]`.
    #[track_caller]
    pub const fn caller() -> Self {
        Self(Location::caller())
    }

    pub fn file(self) -> &'static str {
        source_file(self.0.file())
    }

    pub fn line(self) -> u32 {
        self.0.line()
    }

    pub fn column(self) -> u32 {
        self.0.column()
    }

    /// Match a trailing path suffix while treating `\` and `/` equivalently.
    pub fn ends_with(self, suffix: &str) -> bool {
        fn matches_normalized(file: &[u8], suffix: &[u8]) -> bool {
            if suffix.len() > file.len() {
                return false;
            }
            file[file.len() - suffix.len()..]
                .iter()
                .zip(suffix)
                .all(|(&a, &b)| {
                    let a = if a == b'\\' { b'/' } else { a };
                    let b = if b == b'\\' { b'/' } else { b };
                    a == b
                })
        }
        matches_normalized(self.file().as_bytes(), suffix.as_bytes())
    }
}

fn source_file(path: &'static str) -> &'static str {
    let file = if path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':') {
        path.rsplit(['/', '\\']).next().unwrap_or_default()
    } else {
        path
    };
    if file.is_empty() || file.len() > 256 || file.chars().any(char::is_control) {
        "<unknown>"
    } else {
        file
    }
}

impl fmt::Display for SourceLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = self.file().split('\\');
        if let Some(first) = parts.next() {
            f.write_str(first)?;
            for part in parts {
                f.write_str("/")?;
                f.write_str(part)?;
            }
        }
        write!(f, ":{}:{}", self.line(), self.column())
    }
}

impl fmt::Debug for SourceLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The reportable portion of one error boundary, without any reference to its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    variant: Option<&'static str>,
    frame: Option<ContextFrame>,
    location: SourceLocation,
    propagation: Vec<SourceLocation>,
    truncated: bool,
}

impl Context {
    pub fn variant(&self) -> Option<&'static str> {
        self.variant
    }

    /// A named operation when supplied, otherwise the selected enum variant.
    pub fn operation(&self) -> &'static str {
        self.frame
            .as_ref()
            .map(ContextFrame::operation)
            .or(self.variant)
            .unwrap_or("context")
    }

    pub fn fields(&self) -> &[Field] {
        self.frame.as_ref().map_or(&[], ContextFrame::fields)
    }

    pub fn reason(&self) -> Option<&Reason> {
        self.frame.as_ref().and_then(ContextFrame::reason)
    }

    pub fn location(&self) -> SourceLocation {
        self.location
    }

    /// Same-type `.here()` sites in the order in which they were added.
    pub fn propagation(&self) -> &[SourceLocation] {
        &self.propagation
    }

    pub fn truncated(&self) -> bool {
        self.truncated || self.frame.as_ref().is_some_and(ContextFrame::truncated)
    }
}

// Unsizing the last field keeps the concrete source and its context together
// in one allocation. Error::source exposes E directly for downcasting.
struct Record<E: ?Sized> {
    context: Context,
    source: E,
}

/// One link in the standard error chain. Formatting this link never formats
/// its source. Use `Error::source` for recovery and `DiagnosticReport` for logs.
pub struct ContextError(Box<Record<dyn Error + Send + Sync>>);

impl ContextError {
    #[track_caller]
    pub fn new(source: impl Error + Send + Sync + 'static) -> Self {
        Self::capture(source, None)
    }

    #[track_caller]
    pub fn with_frame(source: impl Error + Send + Sync + 'static, frame: ContextFrame) -> Self {
        Self::capture(source, Some(frame))
    }

    #[track_caller]
    fn capture(source: impl Error + Send + Sync + 'static, frame: Option<ContextFrame>) -> Self {
        Self(Box::new(Record {
            context: Context {
                variant: None,
                frame,
                location: SourceLocation::caller(),
                propagation: Vec::new(),
                truncated: false,
            },
            source,
        }))
    }

    pub fn context(&self) -> &Context {
        &self.0.context
    }

    /// Capture a typed cause's reviewed diagnostic and the selected variant.
    /// Used by `#[context(from = E, diagnostic)]` and [`ResultExt::diagnose`].
    #[track_caller]
    pub fn wrap_diagnostic<D: HasContext>(
        source: impl Error + Send + Sync + Diagnostic + 'static,
        wrap: impl FnOnce(Self) -> D,
    ) -> D {
        let reason = source.diagnostic();
        Self::new(source).bind(wrap, reason)
    }

    /// Bind the selected variant without formatting or inspecting the source.
    pub fn into_variant<D: HasContext>(self, wrap: impl FnOnce(Self) -> D) -> D {
        self.bind(wrap, None)
    }

    fn bind<D: HasContext>(self, wrap: impl FnOnce(Self) -> D, reason: Option<Reason>) -> D {
        let mut error = wrap(self);
        if let Some((variant, source)) = error.context_mut() {
            let context = &mut source.0.context;
            if let Some(reason) = reason {
                context.frame = Some(ContextFrame::new(variant).with_reason(reason));
            }
            if is_label(variant) {
                context.variant = Some(variant);
            } else {
                context.truncated = true;
            }
        }
        error
    }
}

/// This frame's reviewed projection only. Use [`crate::DiagnosticReport`]
/// to select the deepest reason from the full source chain.
impl Diagnostic for ContextError {
    fn diagnostic(&self) -> Option<Reason> {
        self.context().reason().cloned()
    }
}

impl Error for ContextError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0.source)
    }
}

impl fmt::Debug for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.context().fmt(f)
    }
}

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at {}",
            self.context().operation(),
            self.context().location()
        )
    }
}

/// Access the context carried by the current variant. Generated by
/// `#[with_context]`. Unmarked variants return `None`.
pub trait HasContext {
    fn context_mut(&mut self) -> Option<(&'static str, &mut ContextError)>;
}

impl HasContext for ContextError {
    fn context_mut(&mut self) -> Option<(&'static str, &mut ContextError)> {
        Some(("ContextError", self))
    }
}

/// Add context only on failure. Pass a marked tuple variant as `wrap`.
pub trait ResultExt<T, E>: Sized {
    /// Choose a variant and remember the caller without constructing a frame.
    #[track_caller]
    fn at<D: HasContext>(self, wrap: impl FnOnce(ContextError) -> D) -> Result<T, D>
    where
        E: Error + Send + Sync + 'static;

    /// Choose a variant and attach the cause's reviewed reason at this site.
    #[track_caller]
    fn diagnose<D: HasContext>(self, wrap: impl FnOnce(ContextError) -> D) -> Result<T, D>
    where
        E: Error + Send + Sync + Diagnostic + 'static;

    /// Inspect the typed cause and construct a frame only on the error path.
    #[track_caller]
    fn ctx<D: HasContext>(
        self,
        wrap: impl FnOnce(ContextError) -> D,
        frame: impl FnOnce(&E) -> ContextFrame,
    ) -> Result<T, D>
    where
        E: Error + Send + Sync + 'static;

    /// Preserve the exact error type and append a location to its current
    /// context, if present. Ordinary same-type `?` has no conversion hook.
    #[track_caller]
    fn here(self) -> Self
    where
        E: HasContext;
}

impl<T, E> ResultExt<T, E> for Result<T, E> {
    fn at<D: HasContext>(self, wrap: impl FnOnce(ContextError) -> D) -> Result<T, D>
    where
        E: Error + Send + Sync + 'static,
    {
        match self {
            Ok(value) => Ok(value),
            Err(source) => Err(ContextError::new(source).into_variant(wrap)),
        }
    }

    fn diagnose<D: HasContext>(self, wrap: impl FnOnce(ContextError) -> D) -> Result<T, D>
    where
        E: Error + Send + Sync + Diagnostic + 'static,
    {
        match self {
            Ok(value) => Ok(value),
            Err(source) => Err(ContextError::wrap_diagnostic(source, wrap)),
        }
    }

    fn ctx<D: HasContext>(
        self,
        wrap: impl FnOnce(ContextError) -> D,
        frame: impl FnOnce(&E) -> ContextFrame,
    ) -> Result<T, D>
    where
        E: Error + Send + Sync + 'static,
    {
        match self {
            Ok(value) => Ok(value),
            Err(source) => {
                let frame = frame(&source);
                Err(ContextError::with_frame(source, frame).into_variant(wrap))
            }
        }
    }

    fn here(mut self) -> Self
    where
        E: HasContext,
    {
        if let Err(error) = &mut self
            && let Some((_, source)) = error.context_mut()
        {
            let context = &mut source.0.context;
            if context.propagation.len() == MAX_PROPAGATION_SITES {
                context.truncated = true;
            } else {
                context.propagation.push(SourceLocation::caller());
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::source_file;

    #[test]
    fn paths_do_not_disclose_build_directories() {
        assert_eq!(source_file("/Users/alice/src/decode.rs"), "decode.rs");
        assert_eq!(source_file(r"C:\Users\alice\decode.rs"), "decode.rs");
        assert_eq!(
            source_file("adapters/flv/src/video.rs"),
            "adapters/flv/src/video.rs"
        );
        assert_eq!(source_file("name\nforge.rs"), "<unknown>");
    }

    #[test]
    fn normalizes_windows_separators_for_display_and_suffix_matching() {
        fn format_normalized(path: &'static str) -> String {
            let mut out = String::new();
            let mut parts = source_file(path).split('\\');
            if let Some(first) = parts.next() {
                out.push_str(first);
                for part in parts {
                    out.push('/');
                    out.push_str(part);
                }
            }
            out
        }
        assert_eq!(
            format_normalized(r"yam_server\src\config.rs"),
            "yam_server/src/config.rs"
        );
        let loc = super::SourceLocation::caller();
        assert!(loc.ends_with("diagnostics/src/context.rs"));
        assert!(loc.ends_with(r"diagnostics\src\context.rs"));
        assert!(!loc.ends_with("other/src/context.rs"));
    }
}
