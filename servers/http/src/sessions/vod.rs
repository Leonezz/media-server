//! Bounded local VOD archive configuration and atomic live-to-VOD file finalization.

use std::{
    io,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use mp4_adapter::vod::{
    CmafVodArchive, VodSegmentInput, build_dash_segment_base_mpd, build_hls_byterange_vod_playlist,
};
use stream_types::StreamIdentifier;
use uuid::Uuid;

pub const VOD_ARCHIVE_FILENAME: &str = "archive.cmfv";
pub const VOD_HLS_PLAYLIST_FILENAME: &str = "index.m3u8";
pub const VOD_DASH_MPD_FILENAME: &str = "manifest.mpd";

/// Validated configuration for local VOD archive storage and optional live-to-VOD recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VodArchiveConfig {
    canonical_root: PathBuf,
    max_recording_bytes: NonZeroU64,
    max_total_bytes: NonZeroU64,
    record_live_cmaf: bool,
}

impl VodArchiveConfig {
    pub fn try_new(
        root_dir: PathBuf,
        max_recording_bytes: NonZeroU64,
        max_total_bytes: NonZeroU64,
        record_live_cmaf: bool,
    ) -> io::Result<Self> {
        if max_recording_bytes > max_total_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_recording_bytes must not exceed max_total_bytes",
            ));
        }
        std::fs::create_dir_all(&root_dir)?;
        let canonical_root = std::fs::canonicalize(&root_dir)?;
        Ok(Self {
            canonical_root,
            max_recording_bytes,
            max_total_bytes,
            record_live_cmaf,
        })
    }

    #[inline]
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    #[inline]
    pub const fn max_recording_bytes(&self) -> NonZeroU64 {
        self.max_recording_bytes
    }

    #[inline]
    pub const fn max_total_bytes(&self) -> NonZeroU64 {
        self.max_total_bytes
    }

    #[inline]
    pub const fn record_live_cmaf(&self) -> bool {
        self.record_live_cmaf
    }
}

/// Shared VOD archive storage manager enforcing total disk budget and path containment.
#[derive(Debug)]
pub struct VodArchiveManager {
    config: VodArchiveConfig,
    used_bytes: AtomicU64,
}

impl VodArchiveManager {
    pub fn new(config: VodArchiveConfig) -> Self {
        Self {
            config,
            used_bytes: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn config(&self) -> &VodArchiveConfig {
        &self.config
    }

    #[inline]
    pub fn canonical_root(&self) -> &Path {
        self.config.canonical_root()
    }

    #[inline]
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    fn reserve_bytes(&self, amount: u64) -> io::Result<()> {
        let max = self.config.max_total_bytes.get();
        let mut current = self.used_bytes.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(amount).ok_or_else(|| {
                io::Error::new(io::ErrorKind::OutOfMemory, "VOD total budget overflow")
            })?;
            if next > max {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "VOD archive total byte budget exceeded",
                ));
            }
            match self.used_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }

    fn release_bytes(&self, amount: u64) {
        self.used_bytes.fetch_sub(amount, Ordering::AcqRel);
    }

    /// Finalize a recorded CMAF stream into `[ftyp+moov][sidx][moof+mdat...][mfra]`,
    /// `index.m3u8`, and `manifest.mpd` atomically inside `<root>/<app>/<stream>/`.
    pub async fn finalize_cmaf_recording(
        &self,
        stream: &StreamIdentifier,
        init_bytes: tokio_util::bytes::Bytes,
        segments: &[VodSegmentInput],
        codecs: Option<&str>,
        mime_type: &str,
    ) -> io::Result<()> {
        let archive = CmafVodArchive::finalize(init_bytes, segments, 90_000)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let playlist = build_hls_byterange_vod_playlist(VOD_ARCHIVE_FILENAME, &archive);
        let mpd = build_dash_segment_base_mpd(VOD_ARCHIVE_FILENAME, codecs, mime_type, &archive);
        let total = (archive.bytes.len() + playlist.len() + mpd.len()) as u64;
        if total > self.config.max_recording_bytes.get() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "finalized VOD archive exceeds max_recording_bytes",
            ));
        }
        self.reserve_bytes(total)?;

        let dir = self
            .config
            .canonical_root
            .join(stream.app())
            .join(stream.stream_name());
        if let Err(err) = tokio::fs::create_dir_all(&dir).await {
            self.release_bytes(total);
            return Err(err);
        }
        let result = async {
            write_atomic(&dir, VOD_ARCHIVE_FILENAME, &archive.bytes).await?;
            write_atomic(&dir, VOD_HLS_PLAYLIST_FILENAME, playlist.as_bytes()).await?;
            write_atomic(&dir, VOD_DASH_MPD_FILENAME, mpd.as_bytes()).await?;
            Ok::<(), io::Error>(())
        }
        .await;
        if result.is_err() {
            self.release_bytes(total);
        }
        result
    }
}

async fn write_atomic(dir: &Path, filename: &str, data: &[u8]) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let tmp_name = format!(".{filename}.tmp-{}", Uuid::now_v7().simple());
    let tmp_path = dir.join(tmp_name);
    let final_path = dir.join(filename);
    let write_res = async {
        let mut file = tokio::fs::File::create(&tmp_path).await?;
        file.write_all(data).await?;
        file.flush().await?;
        file.sync_all().await?;
        Ok::<(), io::Error>(())
    }
    .await;
    if let Err(err) = write_res {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    if let Err(err) = tokio::fs::rename(&tmp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(())
}
