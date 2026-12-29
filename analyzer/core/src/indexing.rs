//! Cooperative indexing. Only completed records may be published. A reader
//! decides where a prefix is valid and handles its own format-specific pairing.
use crate::{AnalysisSession, AnalyzerResult};
use std::path::Path;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum IndexPhase {
    #[default]
    Opening,
    Reading {
        offset: usize,
        bytes: usize,
    },
    /// A local playlist has no trustworthy total before resolving its children.
    Resources {
        bytes: usize,
        packets: usize,
    },
    Packets {
        processed: usize,
        count: usize,
    },
    Linking {
        processed: usize,
        count: usize,
    },
    Diagnostics,
    Preparing,
}

pub trait IndexObserver {
    /// Called as soon as the reader identifies a pair, before indexing its
    /// combined source. A subsequent error belongs to the pair.
    fn paired(&mut self, _primary: &Path) -> AnalyzerResult<()> {
        Ok(())
    }

    fn checkpoint(&mut self, _phase: IndexPhase) -> AnalyzerResult<()> {
        Ok(())
    }

    /// Called at complete record boundaries. Implementations should bound how
    /// many projections they request over the course of one recording.
    fn wants_prefix(
        &mut self,
        _end: usize,
        _bytes: usize,
        _records: usize,
        _last: Option<(crate::TrackId, i64)>,
    ) -> bool {
        false
    }

    fn publish(&mut self, _session: AnalysisSession) -> AnalyzerResult<()> {
        Ok(())
    }
}
impl IndexObserver for () {}

/// A file picker may accept either order. Explicit initialization and
/// media paths must be checked before any stream-specific selection.
pub enum PairSelection<'a> {
    Detect,
    Explicit(&'a Path),
    Recognized,
}

impl PairSelection<'_> {
    pub fn invalid() -> crate::AnalyzerError {
        crate::AnalyzerError::InvalidRange(
            "expected an initialization file followed by a separate media fragment".into(),
        )
    }
}

impl IndexObserver for PairSelection<'_> {
    fn paired(&mut self, primary: &Path) -> AnalyzerResult<()> {
        if let Self::Explicit(expected) = *self
            && primary != expected
        {
            return Err(Self::invalid());
        }
        *self = Self::Recognized;
        Ok(())
    }
}

/// Selected by the composition root. A negative pair probe leaves both inputs
/// available for independent opening. A positive probe identifies the primary path.
pub trait RecordingReader: Send + Sync {
    fn open(
        &self,
        path: &Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<AnalysisSession>;

    fn pair<'a>(
        &self,
        _first: &'a Path,
        _second: &'a Path,
        _observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<Option<(&'a Path, AnalysisSession)>> {
        Ok(None)
    }
}
