//! Local VOD recordings use the same selection, scheduling and demux as
//! segmented HTTP. The file worker owns all I/O and publishes only at EOF.
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use analyzer_core::{AnalysisSession, AnalyzerError, AnalyzerResult, IndexObserver, IndexPhase};
use client_utils::{
    errors::ClientUtilsResult,
    http::native::NativeHttp1Backend,
    sink::SessionOptions,
    tap::{ManifestKind, WireTap},
};
use dash_client::client::{DashClient, DashClientConfig};
use hls_client::client::{HlsClient, HlsClientConfig};
use httpfmp4_client::segmented::{
    ResourceBody, ResourceKind, ResourceRequest, ResourceResponse, SegmentPurpose, SegmentSource,
};
use tokio_util::bytes::Bytes;
use url::Url;
use yams_diagnostics::{
    ContextFrame, Diagnostic, Reason, ResultExt, SourceLocation, find_source, frame, reason,
};

use super::{CaptureLimits, CaptureWriter, Feed, IsobmffHttpTap, LiveSessionAccumulator, runtime};

const LIMITS: CaptureLimits = CaptureLimits {
    max_bytes: 512 * 1024 * 1024,
    max_records: 1_000_000,
};

struct RecordingFiles {
    root: PathBuf,
    url_root: PathBuf,
    manifests: HashSet<PathBuf>,
    ranges: Vec<(PathBuf, Range<u64>)>,
    current: Option<ResourceKind>,
    requests: usize,
    remaining: usize,
}

// Only opening a resource needs the shared recording budget and range list.
// Each response owns its file cursor and reads without holding the lock.
struct RecordingSource<'a>(Mutex<&'a mut RecordingFiles>);

struct FileBody {
    file: File,
    remaining: usize,
}

impl ResourceBody for FileBody {
    async fn next_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        // Return to the file observer even on cache hits and long playlists.
        tokio::task::yield_now().await;
        let mut bytes = vec![0; self.remaining.min(64 * 1024)];
        self.file.read_exact(&mut bytes)?;
        self.remaining -= bytes.len();
        Ok(Some(bytes.into()))
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

// SegmentSource reports I/O failures. Carry a typed payload for local policy
// rejections instead of formatting a path or a signed manifest URI.
#[derive(Debug, thiserror::Error)]
#[error("local recording resource rejected")]
struct ResourceRejection(Reason);

#[track_caller]
fn reject(reason: Reason) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        ResourceRejection(reason.with_origin(SourceLocation::caller())),
    )
}

impl RecordingFiles {
    fn failure(&self, error: &(impl Diagnostic + std::error::Error + 'static)) -> ContextFrame {
        let cause = match find_source::<ResourceRejection>(error) {
            Some(rejection) => Some(rejection.0.clone()),
            None => error.diagnostic(),
        };
        let context = frame!(
            "recording.read",
            request = self.requests,
            opened = self.ranges.len()
        )
        .with_reason(cause);
        match self.current {
            Some(ResourceKind::Manifest) => context.field("kind", "manifest"),
            Some(ResourceKind::Segment { range }) => {
                let context = context.field("kind", "segment");
                match range {
                    Some(slice) => context
                        .field("offset", slice.offset)
                        .field("length", slice.length),
                    None => context,
                }
            }
            None => context,
        }
    }

    fn resolve(&self, url: &Url) -> io::Result<PathBuf> {
        if url.scheme() != "file" || url.has_host() {
            return Err(reject(reason!("recording.external")));
        }
        let child = url
            .to_file_path()
            .map_err(|_| reject(reason!("recording.invalid_uri")))?;
        let outside = || reject(reason!("recording.outside_root"));
        if !child.starts_with(&self.url_root)
            || child.components().any(|c| c == Component::ParentDir)
        {
            return Err(outside());
        }
        let path = fs::canonicalize(&child)?;
        if !path.starts_with(&self.root) {
            return Err(outside());
        }
        if !path.metadata()?.is_file() {
            return Err(reject(reason!("recording.not_file")));
        }
        Ok(path)
    }

    fn source(&mut self) -> RecordingSource<'_> {
        RecordingSource(Mutex::new(self))
    }

    fn open(
        &mut self,
        request: ResourceRequest<'_>,
    ) -> ClientUtilsResult<ResourceResponse<FileBody>> {
        self.current = Some(request.kind);
        self.requests += 1;
        let path = self.resolve(request.url)?;
        let slice = match request.kind {
            ResourceKind::Manifest => {
                if !self.manifests.insert(path.clone()) {
                    return Err(reject(reason!("recording.cycle")).into());
                }
                None
            }
            ResourceKind::Segment { range } => range,
        };
        let mut file = File::open(&path)?;
        let len = file.metadata()?.len();
        let range = if let Some(slice) = slice {
            let end = slice
                .offset
                .checked_add(slice.length)
                .filter(|&end| end <= len && slice.length != 0)
                .ok_or_else(|| reject(reason!("recording.range", file_bytes = len)))?;
            file.seek(SeekFrom::Start(slice.offset))?;
            slice.offset..end
        } else {
            0..len
        };
        let count = usize::try_from(range.end - range.start)
            .map_err(|_| reject(reason!("recording.byte_limit", file_bytes = len)))?;
        if count == 0 {
            return Err(reject(reason!("recording.empty")).into());
        }
        self.remaining = self.remaining.checked_sub(count).ok_or_else(|| {
            reject(reason!(
                "recording.byte_limit",
                remaining = self.remaining,
                requested = count
            ))
        })?;
        self.ranges.push((path, range));
        let body = FileBody {
            file,
            remaining: count,
        };
        Ok(if slice.is_some() {
            ResourceResponse::Range(body)
        } else {
            ResourceResponse::Complete {
                final_url: request.url.clone(),
                body,
            }
        })
    }
}

impl<T: WireTap> SegmentSource<T> for RecordingSource<'_> {
    type Body = FileBody;

    fn purpose(&self) -> SegmentPurpose {
        SegmentPurpose::RecordingInspection
    }

    async fn fetch(
        &self,
        request: ResourceRequest<'_>,
        _tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<ResourceResponse<FileBody>> {
        self.0.lock().unwrap().open(request)
    }
}

const MANIFESTS: &[(&str, ManifestKind)] = &[
    ("m3u8", ManifestKind::HlsPlaylist),
    ("mpd", ManifestKind::DashMpd),
];

/// Local manifest extensions in the same order as recording dispatch.
pub fn recording_manifest_extensions() -> impl Iterator<Item = &'static str> {
    MANIFESTS.iter().map(|&(extension, _)| extension)
}

pub fn open_recording(path: impl AsRef<Path>) -> AnalyzerResult<AnalysisSession> {
    open_recording_observed(path.as_ref(), &mut ())
}

/// Called by the file worker and CLI. Local playlists never fall back to
/// network requests, even for a nested master playlist or an absolute URI.
pub fn open_recording_observed(
    path: &Path,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<AnalysisSession> {
    open_recording_with_options(path, analyzer_inputs::RecordingOptions::default(), observer)
}

/// Apply the same immutable analysis choices to ordinary files and
/// demuxed local playlists. Never reconstruct a published draft from bytes.
pub fn open_recording_with_options(
    path: &Path,
    options: analyzer_inputs::RecordingOptions,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<AnalysisSession> {
    use analyzer_core::RecordingReader;

    let extension = path.extension().and_then(|s| s.to_str());
    let Some(&(_, kind)) = MANIFESTS
        .iter()
        .find(|(ext, _)| extension.is_some_and(|selected| selected.eq_ignore_ascii_case(ext)))
    else {
        return options.open(path, observer);
    };
    observer.checkpoint(IndexPhase::Opening)?;
    let selected = fs::canonicalize(path).ctx(AnalyzerError::RecordingIo, |error| {
        frame!("recording.locate_manifest").with_reason(error.diagnostic())
    })?;
    let root = selected
        .parent()
        .ok_or_else(|| invalid("expected a manifest file"))?
        .to_owned();
    let url = Url::from_file_path(&selected).map_err(|_| invalid("invalid local manifest path"))?;
    let url_root = url
        .to_file_path()
        .ok()
        .and_then(|file| file.parent().map(Path::to_owned))
        .ok_or_else(|| invalid("invalid local manifest path"))?;
    let mut files = RecordingFiles {
        root,
        url_root,
        manifests: HashSet::new(),
        ranges: Vec::new(),
        current: None,
        requests: 0,
        remaining: LIMITS.max_bytes,
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let at = Instant::now();
    let mut recording = LiveSessionAccumulator::recording(name);
    let feed = Arc::new(Feed::new(analyzer_inputs::formats::MP4, LIMITS, 0));
    let mut sink = CaptureWriter(feed.clone());
    let tap = IsobmffHttpTap::new(CaptureWriter(feed.clone()), true);
    {
        // The segmented driver uses Tokio deadlines. Poll on this worker
        // so cancellation drops the entire pull and every open file here.
        let rt = runtime().ctx(AnalyzerError::RecordingRuntime, |error| {
            frame!("recording.runtime").with_reason(error.diagnostic())
        })?;
        let _entered = rt.enter();
        let mut pull = std::pin::pin!(async {
            match kind {
                ManifestKind::HlsPlaylist => {
                    HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
                        session: SessionOptions::ordered(),
                        low_latency: false,
                        ..Default::default()
                    })
                    .with_tap(tap)
                    .pull_with_source(&url, files.source(), &mut sink, None)
                    .await
                    .ctx(AnalyzerError::Manifest, |e| files.failure(e))?;
                }
                ManifestKind::DashMpd => {
                    DashClient::<NativeHttp1Backend>::new(DashClientConfig {
                        session: SessionOptions::ordered(),
                        low_latency: false,
                        ..Default::default()
                    })
                    .with_tap(tap)
                    .pull_with_source(&url, files.source(), &mut sink, None)
                    .await
                    .ctx(AnalyzerError::Manifest, |e| files.failure(e))?;
                }
            }
            AnalyzerResult::Ok(())
        });
        futures::executor::block_on(std::future::poll_fn(|cx| {
            let result = pull.as_mut().poll(cx);
            let (pending, phase) = {
                let mut inbox = feed.inbox.lock().unwrap();
                if inbox.first_rejected.is_some() {
                    return std::task::Poll::Ready(Err(invalid(
                        "recording exceeds the local playlist indexing budget",
                    )
                    .into()));
                }
                (
                    std::mem::take(&mut inbox.pending),
                    IndexPhase::Resources {
                        bytes: inbox.bytes,
                        packets: inbox.packets,
                    },
                )
            };
            observer.checkpoint(phase)?;
            for input in pending {
                input.apply(&mut recording, Some(at));
                recording.check_recording()?;
            }
            result
        }))?;
    }
    let frames = feed.inbox.lock().unwrap().frames;
    let session = recording.finish_recording(files.ranges, frames, options, observer)?;
    observer.checkpoint(IndexPhase::Preparing)?;
    Ok(session)
}
