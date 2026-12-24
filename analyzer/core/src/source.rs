use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use memmap2::MmapOptions;
use tokio_util::bytes::{Bytes, BytesMut};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    SnapshotVec,
    errors::{AnalyzerError, AnalyzerResult},
};

/// Backing byte buffer for an [`crate::model::AnalysisSession`].
///
/// Uses memory-mapped files (`memmap2`) for local recordings so random-access inspection and
/// zero-copy sample extraction scale to multi-gigabyte captures without eager RAM copies,
/// and supports in-memory [`Bytes`] buffers for unit tests and live/demo fixtures.
#[derive(Clone)]
pub struct ByteSource {
    name: String,
    backing: Backing,
    /// A combined recording has a continuous media address space, but
    /// each manifest, initialization and segment keeps its original offset.
    files: Arc<[FileExtent]>,
}

#[derive(Clone)]
struct FileExtent {
    start: usize,
    path: PathBuf,
    offset: u64,
}

#[derive(Debug, Clone)]
enum Backing {
    Contiguous(Bytes),
    Chunks(Arc<Chunks>),
}

/// An append-only byte index. Offsets exclude the optional per-revision container
/// preamble, so changes to the preamble never require reindexing the stream.
#[derive(Default, Clone)]
pub struct ByteSourceBuilder {
    entries: SnapshotVec<(usize, Bytes)>,
    len: usize,
}

// A byte source can hold HTTP headers and manifests with signed URLs.
// Formatting it must not expose the bytes or materialize an entire stream.
impl std::fmt::Debug for ByteSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteSource")
            .field("len", &self.len())
            .finish()
    }
}

impl std::fmt::Debug for ByteSourceBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByteSourceBuilder")
            .field("len", &self.len())
            .field("chunks", &self.entries.len())
            .finish()
    }
}

impl ByteSourceBuilder {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn push(&mut self, bytes: Bytes) {
        if !bytes.is_empty() {
            let start = self.len;
            self.len += bytes.len();
            self.entries.push((start, bytes));
        }
    }

    /// Freeze the current prefix while sharing previous batches and their offsets.
    pub fn snapshot(&self, name: impl Into<String>, preamble: Bytes) -> ByteSource {
        if self.is_empty() {
            return ByteSource::from_bytes(name, preamble);
        }
        if preamble.is_empty() && self.entries.len() == 1 {
            return ByteSource::from_bytes(name, self.entries[0].1.clone());
        }
        ByteSource {
            name: name.into(),
            files: Arc::default(),
            backing: Backing::Chunks(Arc::new(Chunks {
                preamble,
                body: self.clone(),
                contiguous: OnceLock::new(),
            })),
        }
    }

    fn locate(&self, offset: usize) -> usize {
        self.entries
            .partition_point(|(start, _)| *start <= offset)
            .saturating_sub(1)
    }
}

#[derive(Debug)]
struct Chunks {
    preamble: Bytes,
    body: ByteSourceBuilder,
    contiguous: OnceLock<Bytes>,
}

impl Chunks {
    fn len(&self) -> usize {
        self.preamble.len() + self.body.len()
    }

    fn containing_chunk(&self, offset: usize) -> (usize, &Bytes) {
        let head = self.preamble.len();
        if offset < head {
            return (0, &self.preamble);
        }
        let (start, bytes) = &self.body.entries[self.body.locate(offset - head)];
        (head + start, bytes)
    }

    fn collect(&self, range: Range<usize>) -> Bytes {
        let mut out = BytesMut::with_capacity(range.len());
        let head = self.preamble.len();
        if range.start < head {
            out.extend_from_slice(&self.preamble[range.start..range.end.min(head)]);
        }
        let range = range.start.saturating_sub(head)..range.end.saturating_sub(head);
        for (start, bytes) in self.body.entries.range(self.body.locate(range.start)..) {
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

/// Seek across immutable source chunks without materializing a joined stream.
struct SourceReader<'a> {
    source: &'a ByteSource,
    offset: u64,
}

impl Read for SourceReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.offset >= self.source.len() as u64 {
            return Ok(0);
        }
        let begin = self.offset as usize;
        let count = out.len().min(self.source.len() - begin);
        let data = self
            .source
            .slice_bytes(begin..begin + count)
            .map_err(io::Error::other)?;
        out[..count].copy_from_slice(&data);
        self.offset += count as u64;
        Ok(count)
    }
}

impl Seek for SourceReader<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.offset = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => (self.source.len() as u64).checked_add_signed(n),
            SeekFrom::Current(n) => self.offset.checked_add_signed(n),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid seek offset"))?;
        Ok(self.offset)
    }
}

impl ByteSource {
    pub fn reader(&self) -> impl Read + Seek + '_ {
        SourceReader {
            source: self,
            offset: 0,
        }
    }

    /// Open a file using memory mapping (`mmap`), falling back to an empty owned buffer if 0 bytes.
    pub fn from_file(path: impl AsRef<Path>) -> AnalyzerResult<Self> {
        let path = path.as_ref();
        let file = File::open(path).ctx(AnalyzerError::RecordingIo, |error| {
            frame!("recording.open").with_reason(error.diagnostic())
        })?;
        let len = file
            .metadata()
            .ctx(AnalyzerError::RecordingIo, |error| {
                frame!("recording.metadata").with_reason(error.diagnostic())
            })?
            .len();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        if len == 0 {
            return Ok(Self {
                name,
                files: Arc::default(),
                backing: Backing::Contiguous(Bytes::new()),
            });
        }

        // SAFETY: The file handle stays open while `MmapOptions::map` creates the read-only mapping.
        // Callers are expected not to truncate analyzed capture files underneath a live session.
        let mmap = unsafe { MmapOptions::new().map(&file) }
            .ctx(AnalyzerError::RecordingIo, |error| {
                frame!("recording.map", bytes = len).with_reason(error.diagnostic())
            })?;
        Ok(Self {
            name,
            files: Arc::default(),
            backing: Backing::Contiguous(Bytes::from_owner(mmap)),
        })
    }

    /// Wrap an in-memory [`Bytes`] buffer.
    pub fn from_bytes(name: impl Into<String>, bytes: Bytes) -> Self {
        Self {
            name: name.into(),
            files: Arc::default(),
            backing: Backing::Contiguous(bytes),
        }
    }

    #[inline]
    pub fn display_name(&self) -> &str {
        &self.name
    }

    /// Attach the file ranges in the same order as they were read. A
    /// partial map must not label unrelated bytes as belonging to a file.
    pub fn with_file_ranges(
        mut self,
        ranges: impl IntoIterator<Item = (PathBuf, Range<u64>)>,
    ) -> AnalyzerResult<Self> {
        let mut start = 0usize;
        let mut files = Vec::new();
        let invalid =
            || AnalyzerError::InvalidRange("file ranges do not cover the recording".into());
        for (path, range) in ranges {
            let length = range
                .end
                .checked_sub(range.start)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n != 0)
                .ok_or_else(invalid)?;
            files.push(FileExtent {
                start,
                path,
                offset: range.start,
            });
            start = start.checked_add(length).ok_or_else(invalid)?;
        }
        if start != self.len() {
            return Err(invalid());
        }
        self.files = files.into();
        Ok(self)
    }

    pub fn input_files(&self) -> impl Iterator<Item = &PathBuf> {
        self.files.iter().map(|file| &file.path)
    }

    /// Translate a byte in a composite source into its original file address.
    pub fn file_position(&self, byte: usize) -> Option<(&Path, u64)> {
        if byte >= self.len() {
            return None;
        }
        let i = self.files.partition_point(|file| file.start <= byte);
        let file = self.files.get(i.checked_sub(1)?)?;
        Some((&file.path, file.offset + (byte - file.start) as u64))
    }

    /// File coordinates for presentation. Keep subdirectories so sibling
    /// renditions with identical segment names are distinguishable. An
    /// explicit init/fragment pair may cross unrelated directories.
    pub fn relative_file_position(&self, byte: usize) -> Option<(&Path, u64)> {
        let (file, offset) = self.file_position(byte)?;
        let name = self
            .files
            .first()?
            .path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .and_then(|dir| file.strip_prefix(dir).ok())
            .or_else(|| file.file_name().map(Path::new))?;
        Some((name, offset))
    }

    /// Freeze a capture revision by sharing its already completed byte chunks.
    pub fn from_chunks(name: impl Into<String>, chunks: Vec<Bytes>) -> Self {
        let mut builder = ByteSourceBuilder::default();
        for chunk in chunks {
            builder.push(chunk);
        }
        builder.snapshot(name, Bytes::new())
    }

    pub fn len(&self) -> usize {
        match &self.backing {
            Backing::Contiguous(bytes) => bytes.len(),
            Backing::Chunks(chunks) => chunks.len(),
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
                .get_or_init(|| chunks.collect(0..chunks.len())),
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
                let (start, bytes) = chunks.containing_chunk(range.start);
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

    /// Verify wire-to-source mappings without copying a packet or flattening
    /// the capture when it straddles several published chunks.
    pub fn matches_at(&self, mut start: usize, mut expected: &[u8]) -> bool {
        if start > self.len() || expected.len() > self.len() - start {
            return false;
        }
        match &self.backing {
            Backing::Contiguous(bytes) => &bytes[start..start + expected.len()] == expected,
            Backing::Chunks(chunks) => {
                while !expected.is_empty() {
                    let (base, chunk) = chunks.containing_chunk(start);
                    let suffix = &chunk[start - base..];
                    let count = suffix.len().min(expected.len());
                    if suffix.as_ptr() != expected.as_ptr() && suffix[..count] != expected[..count]
                    {
                        return false;
                    }
                    expected = &expected[count..];
                    start += count;
                }
                true
            }
        }
    }

    /// Join only the indicated parts, in decode order. Check the total
    /// before allocating, and keep the contiguous case zero-copy.
    pub fn gather_bytes(&self, ranges: &[Range<usize>], limit: usize) -> AnalyzerResult<Bytes> {
        let invalid =
            || AnalyzerError::InvalidRange("Invalid or oversized sample fragments".into());
        let size = ranges.iter().try_fold(0_usize, |sum, range| {
            if range.end > self.len() || range.start > range.end {
                return Err(invalid());
            }
            sum.checked_add(range.len())
                .filter(|&total| total <= limit)
                .ok_or_else(invalid)
        })?;
        if let [range] = ranges {
            return self.slice_bytes(range.clone());
        }
        let mut bytes = Vec::with_capacity(size);
        for range in ranges {
            bytes.extend_from_slice(self.slice(range.clone())?);
        }
        Ok(bytes.into())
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
    fn combined_files_keep_their_own_offsets_even_inside_a_single_chunk() {
        let make = || ByteSource::from_bytes("clip", Bytes::from_static(b"abcdefgh"));
        let source = make()
            .with_file_ranges([
                ("list".into(), 0..3),
                ("media".into(), 73..76),
                ("media".into(), 11..13),
            ])
            .unwrap();
        assert_eq!(source.file_position(2), Some((Path::new("list"), 2)));
        assert_eq!(source.file_position(3), Some((Path::new("media"), 73)));
        assert_eq!(source.file_position(7), Some((Path::new("media"), 12)));
        assert!(source.file_position(8).is_none());
        for size in [0, 7, 9] {
            assert!(make().with_file_ranges([("bad".into(), 0..size)]).is_err());
        }
    }

    #[test]
    fn capture_revisions_share_the_index_and_preserve_their_preambles() {
        let mut builder = ByteSourceBuilder::default();
        assert!(builder.snapshot("empty", Bytes::new()).is_empty());
        assert_eq!(
            builder
                .snapshot("header", Bytes::from_static(b"only"))
                .as_slice(),
            b"only"
        );

        for _ in 0..4096 {
            builder.push(Bytes::from_static(b"abc"));
        }
        let old = builder.snapshot("capture", Bytes::from_static(b"A"));
        builder.push(Bytes::new());
        builder.push(Bytes::from_static(b"de"));
        let new = builder.snapshot("capture", Bytes::from_static(b"BC"));
        let (Backing::Chunks(a), Backing::Chunks(b)) = (&old.backing, &new.backing) else {
            panic!("expected chunked capture snapshots");
        };
        // Compare the actual descriptor addresses, not just the underlying byte data.
        assert!(std::ptr::eq(&a.body.entries[0], &b.body.entries[0]));
        assert_eq!(old.len(), 1 + 4096 * 3);
        assert_eq!(new.len(), 2 + 4096 * 3 + 2);
        assert_eq!(old.slice_bytes(0..5).unwrap().as_ref(), b"Aabca");
        assert_eq!(new.slice_bytes(1..6).unwrap().as_ref(), b"Cabca");
        assert_eq!(new.slice(2..5).unwrap(), b"abc");
        assert_eq!(
            new.slice_bytes(new.len() - 6..new.len()).unwrap().as_ref(),
            b"cabcde"
        );
        assert!(new.slice_bytes(new.len()..new.len()).unwrap().is_empty());
        assert!(old.slice_bytes(old.len()..new.len()).is_err());
        assert!(a.contiguous.get().is_none());
        assert!(b.contiguous.get().is_none());
    }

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
        assert!(source.matches_at(3, b"defgh"));
        assert!(!source.matches_at(3, b"defgX"));
        assert!(!source.matches_at(5, b"fghij"));
        assert!(!source.matches_at(usize::MAX, b"x"));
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
