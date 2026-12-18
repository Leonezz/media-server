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

use analyzer_core::{
    AnalysisSession, AnalyzerError, AnalyzerResult, IndexObserver, IndexPhase, InputFormat,
};
use client_utils::{
    errors::{ClientUtilsError, ClientUtilsResult},
    http::native::NativeHttp1Backend,
    sink::SessionOptions,
    tap::WireTap,
};
use dash_client::{
    client::{DashClient, DashClientConfig},
    errors::DashClientError,
};
use hls_client::{
    client::{HlsClient, HlsClientConfig},
    errors::HlsClientError,
};
use httpfmp4_client::segmented::{
    ResourceBody, ResourceKind, ResourceRequest, ResourceResponse, SegmentSource,
};
use tokio_util::bytes::Bytes;
use url::Url;

use super::{CaptureLimits, CaptureWriter, Feed, IsobmffHttpTap, LiveSessionAccumulator, runtime};

const LIMITS: CaptureLimits = CaptureLimits {
    max_bytes: 512 * 1024 * 1024,
    max_records: 1_000_000,
};

struct RecordingFiles {
    root: PathBuf,
    manifests: HashSet<PathBuf>,
    ranges: Vec<(PathBuf, Range<u64>)>,
    remaining: usize,
}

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

impl RecordingFiles {
    fn resolve(&self, url: &Url) -> io::Result<PathBuf> {
        if url.scheme() != "file" || url.has_host() {
            return Err(invalid(
                "local manifests require local files. Use a live URL for network resources",
            ));
        }
        let child = url
            .to_file_path()
            .map_err(|_| invalid("invalid file URI"))?;
        let outside = || invalid("resource is outside the selected manifest directory");
        if !child.starts_with(&self.root) || child.components().any(|c| c == Component::ParentDir) {
            return Err(outside());
        }
        let path = fs::canonicalize(&child).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "cannot open {} ({e})",
                    child.strip_prefix(&self.root).unwrap().display()
                ),
            )
        })?;
        if !path.starts_with(&self.root) {
            return Err(outside());
        }
        if !path.is_file() {
            return Err(invalid("a manifest resource must be a regular file"));
        }
        Ok(path)
    }
}

impl<T: WireTap> SegmentSource<T> for &mut RecordingFiles {
    type Body = FileBody;

    fn requires_static_manifest(&self) -> bool {
        true
    }

    async fn fetch(
        &mut self,
        request: ResourceRequest<'_>,
        _tap: Arc<Mutex<T>>,
    ) -> ClientUtilsResult<ResourceResponse<FileBody>> {
        let path = self.resolve(request.url)?;
        let slice = match request.kind {
            ResourceKind::Manifest => {
                if !self.manifests.insert(path.clone()) {
                    return Err(invalid("cyclic or repeated local playlist").into());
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
                .ok_or_else(|| invalid("byte range exceeds the local resource"))?;
            file.seek(SeekFrom::Start(slice.offset))?;
            slice.offset..end
        } else {
            0..len
        };
        let count = usize::try_from(range.end - range.start)
            .map_err(|_| invalid("local resource is too large"))?;
        if count == 0 {
            return Err(invalid("empty local resource").into());
        }
        self.remaining = self
            .remaining
            .checked_sub(count)
            .ok_or_else(|| invalid("recording exceeds the 512 MiB local playlist limit"))?;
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

fn parse_error(context: &str, error: impl std::fmt::Display) -> AnalyzerError {
    AnalyzerError::ParseFailed {
        context: context.into(),
        detail: error.to_string(),
    }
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
    let hls = match path.extension().and_then(|s| s.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("m3u8") => true,
        Some(ext) if ext.eq_ignore_ascii_case("mpd") => false,
        _ => return AnalysisSession::open_observed(path, observer),
    };
    observer.checkpoint(IndexPhase::Opening)?;
    let selected = fs::canonicalize(path)?;
    let root = selected
        .parent()
        .ok_or_else(|| invalid("expected a manifest file"))?
        .to_owned();
    let url = Url::from_file_path(&selected).map_err(|_| invalid("invalid local manifest path"))?;
    let mut files = RecordingFiles {
        root,
        manifests: HashSet::new(),
        ranges: Vec::new(),
        remaining: LIMITS.max_bytes,
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let at = Instant::now();
    let mut recording = LiveSessionAccumulator::new(name, InputFormat::Mp4);
    let feed = Arc::new(Feed::new(InputFormat::Mp4, LIMITS, 0));
    let mut sink = CaptureWriter(feed.clone());
    let tap = IsobmffHttpTap::new(CaptureWriter(feed.clone()), true);
    {
        // The segmented driver uses Tokio deadlines. Poll on this worker
        // so cancellation drops the entire pull and every open file here.
        let _entered = runtime().enter();
        let mut pull = std::pin::pin!(async {
            if hls {
                HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
                    session: SessionOptions::ordered(),
                    low_latency: false,
                    ..Default::default()
                })
                .with_tap(tap)
                .pull_with_source(&url, &mut files, &mut sink, None)
                .await
                .map_err(|e| match e {
                    HlsClientError::ClientUtils(ClientUtilsError::Io(e)) => e.into(),
                    HlsClientError::Mp4Adapter(e) => e.into(),
                    e => parse_error("local HLS", e),
                })?;
            } else {
                DashClient::<NativeHttp1Backend>::new(DashClientConfig {
                    session: SessionOptions::ordered(),
                    low_latency: false,
                    ..Default::default()
                })
                .with_tap(tap)
                .pull_with_source(&url, &mut files, &mut sink, None)
                .await
                .map_err(|e| match e {
                    DashClientError::ClientUtils(ClientUtilsError::Io(e)) => e.into(),
                    DashClientError::Mp4Adapter(e) => e.into(),
                    e => parse_error("local DASH", e),
                })?;
            }
            AnalyzerResult::Ok(())
        });
        futures::executor::block_on(std::future::poll_fn(|cx| {
            let result = pull.as_mut().poll(cx);
            let (pending, phase) = {
                let mut inbox = feed.inbox.lock().unwrap();
                if inbox.full {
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
            }
            result
        }))?;
    }
    let frames = feed.inbox.lock().unwrap().frames;
    let session = recording.finish_recording(files.ranges, frames, observer)?;
    observer.checkpoint(IndexPhase::Preparing)?;
    Ok(session)
}
