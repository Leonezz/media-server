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
