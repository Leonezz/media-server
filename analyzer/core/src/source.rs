use std::{
    fs::File,
    ops::Range,
    path::Path,
    sync::{Arc, OnceLock},
};

use memmap2::MmapOptions;
use tokio_util::bytes::{Bytes, BytesMut};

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
    Contiguous(Bytes),
    Chunks(Arc<Chunks>),
}

#[derive(Debug)]
struct Chunks {
    entries: Vec<(usize, Bytes)>,
    len: usize,
    contiguous: OnceLock<Bytes>,
}

impl Chunks {
    fn locate(&self, offset: usize) -> usize {
        self.entries
            .partition_point(|(start, _)| *start <= offset)
            .saturating_sub(1)
    }

    fn collect(&self, range: Range<usize>) -> Bytes {
        let mut out = BytesMut::with_capacity(range.len());
        for (start, bytes) in &self.entries[self.locate(range.start)..] {
            if *start >= range.end {
                break;
            }
            out.extend_from_slice(
                &bytes[range.start.saturating_sub(*start)..(range.end - start).min(bytes.len())],
            );
        }
        out.freeze()
    }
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
                backing: Backing::Contiguous(Bytes::new()),
            });
        }

        // SAFETY: The file handle stays open while `MmapOptions::map` creates the read-only mapping.
        // Callers are expected not to truncate analyzed capture files underneath a live session.
        let mmap = unsafe { MmapOptions::new().map(&file)? };
        Ok(Self {
            name,
            backing: Backing::Contiguous(Bytes::from_owner(mmap)),
        })
    }

    /// Wrap an in-memory [`Bytes`] buffer.
    pub fn from_bytes(name: impl Into<String>, bytes: Bytes) -> Self {
        Self {
            name: name.into(),
            backing: Backing::Contiguous(bytes),
        }
    }

    #[inline]
    pub fn display_name(&self) -> &str {
        &self.name
    }

    /// Freeze a capture revision by sharing its already completed byte chunks.
    pub fn from_chunks(name: impl Into<String>, mut chunks: Vec<Bytes>) -> Self {
        chunks.retain(|chunk| !chunk.is_empty());
        if chunks.len() <= 1 {
            return Self::from_bytes(name, chunks.pop().unwrap_or_default());
        }
        let mut len = 0;
        let entries = chunks
            .into_iter()
            .map(|chunk| {
                let start = len;
                len += chunk.len();
                (start, chunk)
            })
            .collect();
        Self {
            name: name.into(),
            backing: Backing::Chunks(Arc::new(Chunks {
                entries,
                len,
                contiguous: OnceLock::new(),
            })),
        }
    }

    pub fn len(&self) -> usize {
        match &self.backing {
            Backing::Contiguous(bytes) => bytes.len(),
            Backing::Chunks(chunks) => chunks.len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Request a single contiguous view. Only explicit whole-stream consumers (e.g. export)
    /// or cross-chunk borrowed slices need to materialize the capture.
    pub fn as_slice(&self) -> &[u8] {
        match &self.backing {
            Backing::Contiguous(bytes) => bytes,
            Backing::Chunks(chunks) => chunks
                .contiguous
                .get_or_init(|| chunks.collect(0..chunks.len)),
        }
    }

    fn region(&self, range: &Range<usize>) -> AnalyzerResult<Option<(&Bytes, Range<usize>)>> {
        let total = self.len();
        if range.start > range.end || range.end > total {
            return Err(AnalyzerError::InvalidRange(format!(
                "byte range {}..{} out of bounds (total {total})",
                range.start, range.end
            )));
        }
        Ok(match &self.backing {
            Backing::Contiguous(bytes) => Some((bytes, range.clone())),
            Backing::Chunks(chunks) => {
                let (start, bytes) = &chunks.entries[chunks.locate(range.start)];
                (range.end - start <= bytes.len())
                    .then(|| (bytes, range.start - start..range.end - start))
            }
        })
    }

    pub fn slice(&self, range: Range<usize>) -> AnalyzerResult<&[u8]> {
        match self.region(&range)? {
            Some((bytes, local)) => Ok(&bytes[local]),
            None => Ok(&self.as_slice()[range]),
        }
    }

    /// Most inspection requests share a mapping or one immutable capture chunk.
    /// A cross-chunk request copies just the requested bytes.
    pub fn slice_bytes(&self, range: Range<usize>) -> AnalyzerResult<Bytes> {
        match self.region(&range)? {
            Some((bytes, local)) => Ok(bytes.slice(local)),
            None => match &self.backing {
                Backing::Chunks(chunks) => Ok(chunks.collect(range)),
                Backing::Contiguous(_) => unreachable!("contiguous ranges always fit"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_chunks_handle_boundaries_without_materializing_the_stream() {
        let chunk = Bytes::from_static(b"abcd");
        let source = ByteSource::from_chunks(
            "live",
            vec![
                chunk.clone(),
                Bytes::new(),
                Bytes::from_static(b"ef"),
                Bytes::from_static(b"ghi"),
            ],
        );
        assert_eq!(source.slice_bytes(0..3).unwrap().as_ptr(), chunk.as_ptr());
        assert_eq!(source.slice_bytes(3..8).unwrap().as_ref(), b"defgh");
        assert_eq!(source.slice(4..6).unwrap(), b"ef");
        assert!(source.slice_bytes(9..9).unwrap().is_empty());
        assert!(source.slice_bytes(0..10).is_err());
        let Backing::Chunks(chunks) = &source.backing else {
            panic!()
        };
        assert!(chunks.contiguous.get().is_none());
        assert_eq!(source.as_slice(), b"abcdefghi");
    }
}
