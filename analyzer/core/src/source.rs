use std::{fs::File, ops::Range, path::Path, sync::Arc};

use memmap2::{Mmap, MmapOptions};
use tokio_util::bytes::Bytes;

use crate::errors::{AnalyzerError, AnalyzerResult};

/// Backing byte buffer for an [`crate::model::AnalysisSession`].
///
/// Uses memory-mapped files (`memmap2`) for local recordings so random-access inspection and
/// zero-copy sample extraction scale to multi-gigabyte captures without eager RAM copies,
/// and supports in-memory [`Bytes`] buffers for unit tests and live/demo fixtures.
#[derive(Debug, Clone)]
pub struct ByteSource {
    name: String,
    backing: Backing,
}

#[derive(Debug, Clone)]
enum Backing {
    Mmap(Arc<Mmap>),
    Owned(Bytes),
}

impl ByteSource {
    /// Open a file using memory mapping (`mmap`), falling back to an empty owned buffer if 0 bytes.
    pub fn from_file(path: impl AsRef<Path>) -> AnalyzerResult<Self> {
        let path = path.as_ref();
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        if len == 0 {
            return Ok(Self {
                name,
                backing: Backing::Owned(Bytes::new()),
            });
        }

        // SAFETY: The file handle stays open while `MmapOptions::map` creates the read-only mapping.
        // Callers are expected not to truncate analyzed capture files underneath a live session.
        let mmap = unsafe { MmapOptions::new().map(&file)? };
        Ok(Self {
            name,
            backing: Backing::Mmap(Arc::new(mmap)),
        })
    }

    /// Wrap an in-memory [`Bytes`] buffer.
    pub fn from_bytes(name: impl Into<String>, bytes: Bytes) -> Self {
        Self {
            name: name.into(),
            backing: Backing::Owned(bytes),
        }
    }

    #[inline]
    pub fn display_name(&self) -> &str {
        &self.name
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match &self.backing {
            Backing::Mmap(mmap) => &mmap[..],
            Backing::Owned(bytes) => &bytes[..],
        }
    }

    /// Borrow a sub-slice at `range` after bounds validation.
    pub fn slice(&self, range: Range<usize>) -> AnalyzerResult<&[u8]> {
        let total = self.len();
        if range.start > range.end || range.end > total {
            return Err(AnalyzerError::InvalidRange(format!(
                "byte range {}..{} out of bounds (total {total})",
                range.start, range.end
            )));
        }
        Ok(&self.as_slice()[range])
    }

    /// Extract a [`Bytes`] handle for `range` (zero-copy when backed by [`Bytes`]).
    pub fn slice_bytes(&self, range: Range<usize>) -> AnalyzerResult<Bytes> {
        let total = self.len();
        if range.start > range.end || range.end > total {
            return Err(AnalyzerError::InvalidRange(format!(
                "byte range {}..{} out of bounds (total {total})",
                range.start, range.end
            )));
        }
        match &self.backing {
            Backing::Mmap(mmap) => Ok(Bytes::copy_from_slice(&mmap[range])),
            Backing::Owned(bytes) => Ok(bytes.slice(range)),
        }
    }
}
