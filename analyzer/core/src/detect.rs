//! Source identity is independent of the available readers and decoders.
use crate::{FrameTime, Key};
use serde::{Serialize, Serializer};

/// Record layout governs byte projection. Different sources can use the
/// same layout and expose different timing fields and export capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RecordLayout {
    Tags,
    Samples,
    Frames,
    StartCodes,
    Elementary,
    #[default]
    Opaque,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Clocks {
    #[default]
    Both,
    Presentation,
    None,
}

/// What the reader can attest about the media bytes in a record.
/// A physical unit can start a picture without ending one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RecordBoundary {
    #[default]
    Unit,
    AccessUnit,
    Fragment,
}

/// A complete description replaces earlier parameter sets. Incremental
/// announcements leave other identifiers active on the same track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ConfigurationUpdate {
    #[default]
    Replace,
    Merge,
}

/// A reader may identify physical inputs to a record's indexed facts.
/// Only use this for a single, contiguous grammar rooted at the record.
/// Other layouts can supply independent lineage without claiming a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RecordSyntax {
    pub target: crate::InspectTarget,
    pub header: Option<wire_codec::FieldSpec>,
    pub body_length: Option<wire_codec::FieldSpec>,
    pub decode_clock: &'static [wire_codec::FieldSpec],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FormatProfile {
    pub label: &'static str,
    pub badge: &'static str,
    pub layout: RecordLayout,
    pub extension: Option<&'static str>,
    pub clocks: Clocks,
    pub boundary: RecordBoundary,
    pub configuration_update: ConfigurationUpdate,
    pub record_syntax: Option<&'static RecordSyntax>,
    pub container_fields: &'static [&'static str],
    pub decode_fields: &'static [&'static str],
    pub presentation_fields: &'static [&'static str],
}

impl FormatProfile {
    pub const fn new(label: &'static str, badge: &'static str) -> Self {
        Self {
            label,
            badge,
            layout: RecordLayout::Opaque,
            extension: None,
            clocks: Clocks::Both,
            boundary: RecordBoundary::Unit,
            configuration_update: ConfigurationUpdate::Replace,
            record_syntax: None,
            container_fields: &[],
            decode_fields: &[],
            presentation_fields: &[],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct InputFormat {
    pub id: Key,
    pub profile: &'static FormatProfile,
}

impl InputFormat {
    pub const UNKNOWN: Self = Self::new("Unknown", &FormatProfile::new("Unknown", "RAW"));
    pub const fn new(name: &'static str, profile: &'static FormatProfile) -> Self {
        Self {
            id: Key::literal(name),
            profile,
        }
    }
    pub const fn layout(self) -> RecordLayout {
        self.profile.layout
    }
    pub const fn uses_start_codes(self) -> bool {
        matches!(self.layout(), RecordLayout::StartCodes)
    }
    pub const fn short_label(self) -> &'static str {
        self.profile.label
    }
    pub fn has_dts(self) -> bool {
        self.profile.clocks == Clocks::Both
    }
    pub fn has_pts(self, time: Option<&FrameTime>) -> bool {
        match self.profile.clocks {
            Clocks::Both => true,
            Clocks::None => false,
            Clocks::Presentation => time.is_some_and(|t| t.checked_micros().is_some()),
        }
    }
}
impl Default for InputFormat {
    fn default() -> Self {
        Self::UNKNOWN
    }
}
impl std::fmt::Debug for InputFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.id.fmt(f)
    }
}
impl Serialize for InputFormat {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.id.serialize(s)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct LiveProtocol {
    pub id: Key,
    pub name: &'static str,
    pub schemes: &'static [&'static str],
    pub format: InputFormat,
    pub strip_transport: bool,
    /// Supports recoverable playback in addition to ordered capture.
    pub live_delivery: bool,
    pub request_keyframe: bool,
}
impl LiveProtocol {
    pub const fn label(self) -> &'static str {
        self.name
    }
    pub const fn supports_strip(self) -> bool {
        self.strip_transport
    }
    pub const fn input_format(self) -> InputFormat {
        self.format
    }
    pub fn accepts_scheme(self, scheme: &str) -> bool {
        self.schemes.contains(&scheme)
    }
}
impl std::fmt::Debug for LiveProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.id.fmt(f)
    }
}
impl Serialize for LiveProtocol {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.id.serialize(s)
    }
}

use crate::{AnalyzerError, AnalyzerResult, ByteSource, IndexObserver};
use std::path::Path;

/// Evidence is ranked independently of installation order. A container
/// signature can look like an elementary start code. An extension outranks
/// a heuristic but can never override a validated signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Evidence {
    #[default]
    None,
    Heuristic,
    Extension,
    Signature,
}

pub type PrefixPublisher<'a, D> =
    dyn FnMut(usize, &mut D, &mut dyn IndexObserver) -> AnalyzerResult<()> + 'a;
pub struct FormatReader<D> {
    pub format: InputFormat,
    pub signature: fn(&[u8]) -> bool,
    pub extension: fn(&str) -> bool,
    pub heuristic: fn(&[u8]) -> bool,
    pub read: Read<D>,
}

impl<D> FormatReader<D> {
    pub const fn new(
        format: InputFormat,
        read: fn(&ByteSource, &mut dyn IndexObserver) -> AnalyzerResult<D>,
    ) -> Self {
        Self {
            format,
            signature: |_| false,
            extension: |_| false,
            heuristic: |_| false,
            read: Read::Whole(read),
        }
    }
    fn probe(&self, bytes: &[u8], ext: Option<&str>) -> Evidence {
        if (self.signature)(bytes) {
            Evidence::Signature
        } else if ext.is_some_and(self.extension) {
            Evidence::Extension
        } else if (self.heuristic)(bytes) {
            Evidence::Heuristic
        } else {
            Evidence::None
        }
    }
}

pub enum Read<D> {
    Whole(fn(&ByteSource, &mut dyn IndexObserver) -> AnalyzerResult<D>),
    Progressive(
        fn(&ByteSource, &mut dyn IndexObserver, &mut PrefixPublisher<'_, D>) -> AnalyzerResult<D>,
    ),
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
#[error("duplicate or reserved reader ID {0}")]
pub struct ReaderConflict(pub Key);

pub struct Readers<'a, D>(&'a [FormatReader<D>]);
impl<'a, D> Readers<'a, D> {
    pub fn try_new(readers: &'a [FormatReader<D>]) -> Result<Self, ReaderConflict> {
        for (i, reader) in readers.iter().enumerate() {
            let key = reader.format.id;
            if key == InputFormat::UNKNOWN.id || readers[..i].iter().any(|r| r.format.id == key) {
                return Err(ReaderConflict(key));
            }
        }
        Ok(Self(readers))
    }
    pub fn formats(&self) -> impl Iterator<Item = InputFormat> + '_ {
        self.0.iter().map(|r| r.format)
    }
    pub fn detect(&self, bytes: &[u8], path: Option<&Path>) -> InputFormat {
        let ext = path
            .and_then(Path::extension)
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);
        let mut best = Evidence::None;
        let mut candidate = InputFormat::UNKNOWN;
        for reader in self.0 {
            let evidence = reader.probe(bytes, ext.as_deref());
            if evidence > best {
                best = evidence;
                candidate = reader.format
            } else if evidence == best {
                candidate = InputFormat::UNKNOWN;
            }
        }
        candidate
    }
    pub fn read(
        &self,
        format: InputFormat,
        source: &ByteSource,
        observer: &mut dyn IndexObserver,
        publish: &mut PrefixPublisher<'_, D>,
    ) -> AnalyzerResult<D> {
        let Some(reader) = self.0.iter().find(|r| r.format == format) else {
            return Err(AnalyzerError::UnsupportedFormat(
                "unrecognized input format".to_owned(),
            ));
        };
        match reader.read {
            Read::Whole(run) => run(source, observer),
            Read::Progressive(run) => run(source, observer, publish),
        }
    }
}
