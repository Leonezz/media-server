//! Bounded local VOD archive configuration, streaming temp-file recording, byte-ledger quota
//! enforcement, and typed HLS/DASH VOD manifest rendering.

use std::{
    collections::HashMap,
    io,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::Mutex,
};

use dash_formats::{
    mpd::Mpd,
    types::{
        AdaptationSet, ContentType, DashByteRange, IsoDuration, MpdType, Period, Representation,
        SegmentBase, SegmentInitialization,
    },
};
use hls_formats::{
    playlist::MediaPlaylist,
    types::{ByteRange, EncryptionKey, InitMap, KeyMethod, MediaSegment, PlaylistType},
};
use mp4_adapter::{
    cenc::{CencScheme, format_kid_uuid},
    vod::{CmafVodArchive, VodArchiveLayout, VodCencInfo, VodSegmentMeta, inspect_segment_moof},
};
use stream_types::StreamIdentifier;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, log_failure};

pub const VOD_ARCHIVE_FILENAME: &str = "archive.cmfv";
pub const VOD_HLS_PLAYLIST_FILENAME: &str = "index.m3u8";
pub const VOD_DASH_MPD_FILENAME: &str = "manifest.mpd";
const COPY_BUF_BYTES: usize = 64 * 1024;

/// Single source of truth for safe VOD path components shared by the recorder and HTTP route.
pub fn is_safe_vod_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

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

#[derive(Debug, Default)]
struct VodLedger {
    per_stream: HashMap<StreamIdentifier, u64>,
    reserved_extra: u64,
    committed_total: u64,
}

impl VodLedger {
    fn total_accounted(&self) -> u64 {
        self.committed_total.saturating_add(self.reserved_extra)
    }
}

/// Shared VOD archive storage manager enforcing per-stream net-delta disk budget and path containment.
#[derive(Debug)]
pub struct VodArchiveManager {
    config: VodArchiveConfig,
    ledger: Mutex<VodLedger>,
}

impl VodArchiveManager {
    /// Open a VOD archive manager and reconcile disk usage from existing `<root>/<app>/<stream>/*` files.
    pub fn try_new(config: VodArchiveConfig) -> io::Result<Self> {
        let ledger = scan_existing_ledger(config.canonical_root())?;
        Ok(Self {
            config,
            ledger: Mutex::new(ledger),
        })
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
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_accounted()
    }

    fn validate_and_prepare_dir_sync(&self, stream: &StreamIdentifier) -> io::Result<PathBuf> {
        if !is_safe_vod_name(stream.app()) || !is_safe_vod_name(stream.stream_name()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stream identifier contains characters unsupported by VOD archive storage",
            ));
        }
        let target = self
            .config
            .canonical_root
            .join(stream.app())
            .join(stream.stream_name());
        std::fs::create_dir_all(&target)?;
        let canonical = std::fs::canonicalize(&target)?;
        if !canonical.starts_with(&self.config.canonical_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VOD target directory escaped configured root",
            ));
        }
        Ok(canonical)
    }

    async fn validate_and_prepare_dir(&self, stream: &StreamIdentifier) -> io::Result<PathBuf> {
        if !is_safe_vod_name(stream.app()) || !is_safe_vod_name(stream.stream_name()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stream identifier contains characters unsupported by VOD archive storage",
            ));
        }
        let target = self
            .config
            .canonical_root
            .join(stream.app())
            .join(stream.stream_name());
        tokio::fs::create_dir_all(&target).await?;
        let canonical = tokio::fs::canonicalize(&target).await?;
        if !canonical.starts_with(&self.config.canonical_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VOD target directory escaped configured root",
            ));
        }
        Ok(canonical)
    }

    fn reserve_extra_bytes(&self, amount: u64) -> io::Result<()> {
        if amount == 0 {
            return Ok(());
        }
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let projected = ledger
            .total_accounted()
            .checked_add(amount)
            .ok_or_else(|| io::Error::new(io::ErrorKind::OutOfMemory, "VOD budget overflow"))?;
        if projected > self.config.max_total_bytes.get() {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "VOD archive total byte budget exceeded",
            ));
        }
        ledger.reserved_extra = ledger.reserved_extra.saturating_add(amount);
        Ok(())
    }

    fn reserve_for_stream_with_held(
        &self,
        stream: &StreamIdentifier,
        new_total: u64,
        held_reserved: u64,
    ) -> io::Result<u64> {
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let existing = ledger.per_stream.get(stream).copied().unwrap_or(0);
        let target_extra = new_total.saturating_sub(existing);
        let additional = target_extra.saturating_sub(held_reserved);
        let projected = ledger
            .total_accounted()
            .checked_add(additional)
            .ok_or_else(|| io::Error::new(io::ErrorKind::OutOfMemory, "VOD budget overflow"))?;
        if projected > self.config.max_total_bytes.get() {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "VOD archive total byte budget exceeded",
            ));
        }
        ledger.reserved_extra = ledger.reserved_extra.saturating_add(additional);
        Ok(additional)
    }

    #[cfg(test)]
    fn reserve_for_stream(&self, stream: &StreamIdentifier, new_total: u64) -> io::Result<u64> {
        self.reserve_for_stream_with_held(stream, new_total, 0)
    }

    fn rollback_reservation(&self, extra: u64) {
        if extra == 0 {
            return;
        }
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        ledger.reserved_extra = ledger.reserved_extra.saturating_sub(extra);
    }

    fn commit_stream_bytes(&self, stream: &StreamIdentifier, reserved_extra: u64, new_total: u64) {
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        ledger.reserved_extra = ledger.reserved_extra.saturating_sub(reserved_extra);
        let old = if new_total == 0 {
            ledger.per_stream.remove(stream).unwrap_or(0)
        } else {
            ledger
                .per_stream
                .insert(stream.clone(), new_total)
                .unwrap_or(0)
        };
        ledger.committed_total = ledger
            .committed_total
            .saturating_sub(old)
            .saturating_add(new_total);
    }

    fn reconcile_failed_finalize(
        &self,
        dir: &Path,
        stream: &StreamIdentifier,
        reserved_extra: u64,
        touched_live: bool,
    ) {
        if !touched_live {
            self.rollback_reservation(reserved_extra);
            return;
        }
        match stream_disk_bytes(dir) {
            Ok(actual) => self.commit_stream_bytes(stream, reserved_extra, actual),
            Err(err) => {
                // Preserve the existing ledger entry when disk reconciliation fails rather
                // than silently dropping the stream's accounted bytes to zero.
                log_failure!(
                    WARN,
                    "vod.reconcile_stream_bytes",
                    &err,
                    err.diagnostic_or("vod.reconcile_stream_bytes"),
                    "failed to reconcile VOD stream bytes after finalize failure; preserving existing ledger entry"
                );
                self.rollback_reservation(reserved_extra);
            }
        }
    }

    /// Start streaming finished CMAF segments to a temp file inside `<root>/<app>/<stream>/`.
    pub async fn begin_recording(
        self: &std::sync::Arc<Self>,
        stream: &StreamIdentifier,
    ) -> io::Result<VodRecordingWriter> {
        let dir = self.validate_and_prepare_dir(stream).await?;
        let tmp_path = dir.join(format!(".body.tmp-{}", Uuid::now_v7().simple()));
        let file = tokio::fs::File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&tmp_path)
            .await?;
        Ok(VodRecordingWriter {
            manager: std::sync::Arc::clone(self),
            stream: stream.clone(),
            dir,
            tmp_path: Some(tmp_path),
            file: Some(file),
            metas: Vec::new(),
            body_bytes: 0,
            reserved_bytes: 0,
        })
    }

    /// Convenience helper finalizing an in-memory set of segments via the same layout/quota path.
    pub async fn finalize_cmaf_recording(
        &self,
        stream: &StreamIdentifier,
        init_bytes: tokio_util::bytes::Bytes,
        segments: &[mp4_adapter::vod::VodSegmentInput],
        codecs: Option<&str>,
        mime_type: &str,
        key_uri: Option<&str>,
    ) -> io::Result<()> {
        let archive = CmafVodArchive::finalize(init_bytes, segments)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let playlist = build_hls_byterange_vod_playlist(
            VOD_ARCHIVE_FILENAME,
            archive.init_range,
            &archive.segments,
            archive.cenc.as_ref(),
            key_uri,
        )?;
        let mpd = build_dash_segment_base_mpd(
            VOD_ARCHIVE_FILENAME,
            codecs,
            mime_type,
            archive.init_range,
            archive.index_range,
            archive.duration_ns,
            archive.bytes.len() as u64,
            archive.cenc.as_ref(),
        )?;
        let total = (archive.bytes.len() + playlist.len() + mpd.len()) as u64;
        if total > self.config.max_recording_bytes.get() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "finalized VOD archive exceeds max_recording_bytes",
            ));
        }
        let dir = self.validate_and_prepare_dir_sync(stream)?;
        let reserved_extra = self.reserve_for_stream_with_held(stream, total, 0)?;
        let result = async {
            let archive_tmp = write_temp_file(&dir, VOD_ARCHIVE_FILENAME, &archive.bytes)
                .await
                .map_err(|err| (err, false))?;
            commit_with_manifests(&dir, archive_tmp, playlist.as_bytes(), mpd.as_bytes()).await
        }
        .await;
        match result {
            Ok(()) => {
                self.commit_stream_bytes(stream, reserved_extra, total);
                Ok(())
            }
            Err((err, touched_live)) => {
                self.reconcile_failed_finalize(&dir, stream, reserved_extra, touched_live);
                Err(err)
            }
        }
    }
}

/// Streaming live-to-VOD recorder holding only compact per-segment metadata in memory.
pub struct VodRecordingWriter {
    manager: std::sync::Arc<VodArchiveManager>,
    stream: StreamIdentifier,
    dir: PathBuf,
    tmp_path: Option<PathBuf>,
    file: Option<tokio::fs::File>,
    metas: Vec<VodSegmentMeta>,
    body_bytes: u64,
    reserved_bytes: u64,
}

impl Drop for VodRecordingWriter {
    fn drop(&mut self) {
        self.file.take();
        if let Some(path) = self.tmp_path.take() {
            match std::fs::remove_file(&path) {
                Ok(()) => self.manager.rollback_reservation(self.reserved_bytes),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    self.manager.rollback_reservation(self.reserved_bytes);
                }
                Err(err) => {
                    tracing::warn!(
                        operation = "vod.cleanup_temp",
                        error_kind = ?err.kind(),
                        "failed to remove temporary VOD recording file"
                    );
                }
            }
            self.reserved_bytes = 0;
        } else if self.reserved_bytes > 0 {
            self.manager.rollback_reservation(self.reserved_bytes);
            self.reserved_bytes = 0;
        }
    }
}

impl VodRecordingWriter {
    pub fn has_segments(&self) -> bool {
        !self.metas.is_empty()
    }

    pub async fn append_segment(
        &mut self,
        start_ns: u64,
        duration_ns: u64,
        independent: bool,
        segment_bytes: &[u8],
    ) -> io::Result<()> {
        let seg_len = segment_bytes.len() as u64;
        let next_body = self
            .body_bytes
            .checked_add(seg_len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, "VOD size overflow"))?;
        if next_body > self.manager.config.max_recording_bytes.get() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "VOD recording exceeded max_recording_bytes",
            ));
        }
        let moof = inspect_segment_moof(segment_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.manager.reserve_extra_bytes(seg_len)?;
        self.reserved_bytes = self.reserved_bytes.saturating_add(seg_len);
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("VOD recording writer already closed"))?;
        file.write_all(segment_bytes).await?;
        self.body_bytes = next_body;
        self.metas.push(VodSegmentMeta {
            start_ns,
            duration_ns,
            independent,
            byte_len: seg_len,
            moof,
        });
        Ok(())
    }

    pub async fn finalize(
        mut self,
        init_bytes: &[u8],
        codecs: Option<&str>,
        mime_type: &str,
        key_uri: Option<&str>,
    ) -> io::Result<()> {
        if self.metas.is_empty() {
            return Ok(());
        }
        let layout: VodArchiveLayout = CmafVodArchive::prepare_layout(init_bytes, &self.metas)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let playlist = build_hls_byterange_vod_playlist(
            VOD_ARCHIVE_FILENAME,
            layout.init_range,
            &layout.segments,
            layout.cenc.as_ref(),
            key_uri,
        )?;
        let mpd = build_dash_segment_base_mpd(
            VOD_ARCHIVE_FILENAME,
            codecs,
            mime_type,
            layout.init_range,
            layout.index_range,
            layout.duration_ns,
            layout.total_bytes,
            layout.cenc.as_ref(),
        )?;
        let total = layout
            .total_bytes
            .checked_add(playlist.len() as u64)
            .and_then(|v| v.checked_add(mpd.len() as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, "VOD size overflow"))?;
        if total > self.manager.config.max_recording_bytes.get() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "finalized VOD archive exceeds max_recording_bytes",
            ));
        }

        let additional =
            self.manager
                .reserve_for_stream_with_held(&self.stream, total, self.reserved_bytes)?;
        let tmp_archive = self.dir.join(format!(
            ".{VOD_ARCHIVE_FILENAME}.tmp-{}",
            Uuid::now_v7().simple()
        ));
        let write_archive = async {
            let mut body_file = self
                .file
                .take()
                .ok_or_else(|| io::Error::other("VOD recording writer already closed"))?;
            body_file.flush().await?;
            body_file.seek(io::SeekFrom::Start(0)).await?;

            let mut out = tokio::fs::File::create(&tmp_archive).await?;
            out.write_all(init_bytes).await?;
            out.write_all(&layout.sidx_bytes).await?;
            let mut buf = vec![0u8; COPY_BUF_BYTES];
            loop {
                let n = body_file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).await?;
            }
            out.write_all(&layout.mfra_bytes).await?;
            out.flush().await?;
            out.sync_all().await?;
            drop(out);
            drop(body_file);
            Ok::<(), io::Error>(())
        }
        .await;
        let result = match write_archive {
            Ok(()) => {
                commit_with_manifests(&self.dir, tmp_archive, playlist.as_bytes(), mpd.as_bytes())
                    .await
            }
            Err(err) => {
                remove_if_exists_async(&tmp_archive, "vod.cleanup_archive_temp").await;
                Err((err, false))
            }
        };

        match result {
            Ok(()) => {
                let total_reserved = self.reserved_bytes.saturating_add(additional);
                self.manager
                    .commit_stream_bytes(&self.stream, total_reserved, total);
                self.reserved_bytes = 0;
                Ok(())
            }
            Err((err, touched_live)) => {
                self.manager.reconcile_failed_finalize(
                    &self.dir,
                    &self.stream,
                    additional,
                    touched_live,
                );
                Err(err)
            }
        }
    }
}

fn is_vod_temp_file(name: &str) -> bool {
    name.starts_with(".body.tmp-")
        || name.starts_with(".archive.cmfv.tmp-")
        || name.starts_with(".index.m3u8.tmp-")
        || name.starts_with(".manifest.mpd.tmp-")
}

fn stream_disk_bytes(dir: &Path) -> io::Result<u64> {
    // Windows can report a missing child when the parent is a regular file.
    // Only a valid recording directory can confirm that all assets are gone.
    if !std::fs::metadata(dir)?.is_dir() {
        return Err(io::Error::from(io::ErrorKind::NotADirectory));
    }
    let mut stream_bytes = 0u64;
    for filename in [
        VOD_ARCHIVE_FILENAME,
        VOD_HLS_PLAYLIST_FILENAME,
        VOD_DASH_MPD_FILENAME,
    ] {
        match std::fs::metadata(dir.join(filename)) {
            Ok(meta) if meta.is_file() => {
                stream_bytes = stream_bytes.saturating_add(meta.len());
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(stream_bytes)
}

async fn remove_if_exists_async(path: &Path, operation: &'static str) {
    if let Err(rm_err) = tokio::fs::remove_file(path).await
        && rm_err.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            operation,
            error_kind = ?rm_err.kind(),
            "failed to remove VOD file during cleanup"
        );
    }
}

fn scan_existing_ledger(canonical_root: &Path) -> io::Result<VodLedger> {
    let mut ledger = VodLedger::default();
    for app_entry in std::fs::read_dir(canonical_root)? {
        let app_entry = app_entry?;
        if !app_entry.file_type()?.is_dir() {
            continue;
        }
        let app_name = app_entry.file_name();
        let Some(app_str) = app_name.to_str() else {
            continue;
        };
        if !is_safe_vod_name(app_str) {
            continue;
        }
        for stream_entry in std::fs::read_dir(app_entry.path())? {
            let stream_entry = stream_entry?;
            if !stream_entry.file_type()?.is_dir() {
                continue;
            }
            let stream_name = stream_entry.file_name();
            let Some(stream_str) = stream_name.to_str() else {
                continue;
            };
            if !is_safe_vod_name(stream_str) {
                continue;
            }
            let Ok(id) = StreamIdentifier::new(app_str.to_owned(), stream_str.to_owned()) else {
                continue;
            };
            let mut stream_bytes = 0u64;
            for file_entry in std::fs::read_dir(stream_entry.path())? {
                let file_entry = file_entry?;
                let meta = file_entry.metadata()?;
                if meta.is_file() {
                    let fname = file_entry.file_name();
                    let name = fname.to_string_lossy();
                    if is_vod_temp_file(name.as_ref()) {
                        match std::fs::remove_file(file_entry.path()) {
                            Ok(()) => {}
                            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                            Err(err) => return Err(err),
                        }
                    } else if matches!(
                        name.as_ref(),
                        VOD_ARCHIVE_FILENAME | VOD_HLS_PLAYLIST_FILENAME | VOD_DASH_MPD_FILENAME
                    ) {
                        stream_bytes = stream_bytes.saturating_add(meta.len());
                    }
                }
            }
            if stream_bytes > 0 {
                ledger.committed_total = ledger.committed_total.saturating_add(stream_bytes);
                ledger.per_stream.insert(id, stream_bytes);
            }
        }
    }
    Ok(ledger)
}

fn hls_key_from_vod_cenc(cenc: &VodCencInfo, key_uri: Option<&str>) -> EncryptionKey {
    let method = match cenc.init.scheme {
        CencScheme::Cenc => KeyMethod::SampleAesCtr,
        CencScheme::Cbcs => KeyMethod::SampleAes,
    };
    let uri = key_uri
        .map(str::to_owned)
        .unwrap_or_else(|| format!("urn:mpeg:cenc:kid:{}", format_kid_uuid(&cenc.init.kid)));
    EncryptionKey {
        method,
        uri: Some(uri),
        iv: cenc.constant_iv,
        keyformat: Some("urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b".to_owned()),
        keyformat_versions: Some("1".to_owned()),
    }
}

fn reject_control_chars_in_uri(media_uri: &str) -> io::Result<()> {
    if media_uri.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "VOD media URI must not contain control characters",
        ));
    }
    Ok(())
}

/// Build an RFC 8216 HLS VOD `#EXT-X-BYTERANGE` playlist using typed `hls_formats` validation.
pub fn build_hls_byterange_vod_playlist(
    media_uri: &str,
    init_range: (u64, u64),
    segments: &[mp4_adapter::vod::VodSegmentRange],
    cenc: Option<&VodCencInfo>,
    key_uri: Option<&str>,
) -> io::Result<String> {
    reject_control_chars_in_uri(media_uri)?;
    let target_duration = segments
        .iter()
        .map(|s| s.duration_ns.div_ceil(1_000_000_000))
        .max()
        .unwrap_or(1)
        .max(1);
    let init_len = init_range
        .1
        .checked_sub(init_range.0)
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid init byte range"))?;
    let init_map = InitMap {
        uri: media_uri.to_owned(),
        byte_range: Some(ByteRange {
            length: init_len,
            offset: Some(init_range.0),
        }),
    };
    let enc_key = cenc.map(|c| hls_key_from_vod_cenc(c, key_uri));
    let media_segments = segments
        .iter()
        .enumerate()
        .map(|(idx, seg)| MediaSegment {
            sequence: idx as u64,
            duration: ((seg.duration_ns as f64) / 1_000_000_000.0).max(0.001),
            title: None,
            uri: media_uri.to_owned(),
            byte_range: Some(ByteRange {
                length: seg.byte_len,
                offset: Some(seg.byte_offset),
            }),
            discontinuity: false,
            gap: false,
            program_date_time: None,
            init_map: (idx == 0).then(|| init_map.clone()),
            keys: if idx == 0 {
                enc_key.clone().into_iter().collect()
            } else {
                Vec::new()
            },
            parts: Vec::new(),
        })
        .collect();
    let playlist = MediaPlaylist {
        version: Some(7),
        target_duration,
        media_sequence: 0,
        discontinuity_sequence: None,
        playlist_type: Some(PlaylistType::Vod),
        independent_segments: segments.iter().all(|s| s.independent),
        server_control: None,
        part_inf: None,
        skip: None,
        init_map: None,
        date_ranges: Vec::new(),
        segments: media_segments,
        trailing_keys: Vec::new(),
        trailing_init_map: None,
        trailing_discontinuity: false,
        trailing_parts: Vec::new(),
        preload_hints: Vec::new(),
        rendition_reports: Vec::new(),
        end_list: true,
    };
    playlist
        .try_to_m3u8()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Build a static ISO/IEC 23009-1 On-Demand DASH MPD using typed `dash_formats` XML escaping.
#[allow(clippy::too_many_arguments)]
pub fn build_dash_segment_base_mpd(
    media_uri: &str,
    codecs: Option<&str>,
    mime_type: &str,
    init_range: (u64, u64),
    index_range: (u64, u64),
    duration_ns: u64,
    total_bytes: u64,
    cenc: Option<&VodCencInfo>,
) -> io::Result<String> {
    reject_control_chars_in_uri(media_uri)?;
    let dur_ms = (duration_ns / 1_000_000).max(1);
    let dur_s = (dur_ms as f64) / 1000.0;
    let bandwidth = if dur_s > 0.0 {
        ((total_bytes as f64) * 8.0 / dur_s).round().max(1.0) as u64
    } else {
        1_000_000
    };
    let content_protections = cenc
        .map(|meta| super::cmaf_packager::dash_content_protections(&meta.init))
        .unwrap_or_default();
    let content_type = if mime_type.starts_with("audio/") {
        ContentType::Audio
    } else {
        ContentType::Video
    };
    let mpd = Mpd {
        mpd_type: MpdType::Static,
        profiles: "urn:mpeg:dash:profile:isoff-on-demand:2011".to_owned(),
        min_buffer_time: IsoDuration::from_millis(2_000),
        media_presentation_duration: Some(IsoDuration::from_millis(dur_ms)),
        availability_start_time: None,
        publish_time: None,
        minimum_update_period: None,
        time_shift_buffer_depth: None,
        suggested_presentation_delay: None,
        base_url: None,
        service_descriptions: Vec::new(),
        utc_timings: Vec::new(),
        periods: vec![Period {
            id: Some("p0".to_owned()),
            start: Some(IsoDuration::from_millis(0)),
            duration: None,
            base_url: None,
            segment_base: None,
            segment_template: None,
            service_descriptions: Vec::new(),
            event_streams: Vec::new(),
            adaptation_sets: vec![AdaptationSet {
                id: Some(1),
                content_type: Some(content_type),
                mime_type: Some(mime_type.to_owned()),
                codecs: None,
                frame_rate: None,
                audio_sampling_rate: None,
                audio_channel_configurations: Vec::new(),
                content_protections,
                roles: Vec::new(),
                inband_event_streams: Vec::new(),
                segment_alignment: Some(true),
                start_with_sap: Some(1),
                lang: None,
                base_url: None,
                segment_base: None,
                segment_template: None,
                representations: vec![Representation {
                    id: "r0".to_owned(),
                    bandwidth,
                    codecs: codecs.map(str::to_owned),
                    mime_type: Some(mime_type.to_owned()),
                    width: None,
                    height: None,
                    frame_rate: None,
                    audio_sampling_rate: None,
                    audio_channel_configurations: Vec::new(),
                    content_protections: Vec::new(),
                    inband_event_streams: Vec::new(),
                    base_url: Some(media_uri.to_owned()),
                    segment_base: Some(SegmentBase {
                        timescale: None,
                        presentation_time_offset: None,
                        index_range: Some(DashByteRange {
                            start: index_range.0,
                            end: index_range.1,
                        }),
                        index_range_exact: Some(true),
                        initialization: Some(SegmentInitialization {
                            source_url: None,
                            range: Some(DashByteRange {
                                start: init_range.0,
                                end: init_range.1,
                            }),
                        }),
                    }),
                    segment_template: None,
                }],
            }],
        }],
    };
    mpd.try_to_xml()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

async fn write_temp_file(dir: &Path, filename: &str, data: &[u8]) -> io::Result<PathBuf> {
    let tmp_name = format!(".{filename}.tmp-{}", Uuid::now_v7().simple());
    let tmp_path = dir.join(tmp_name);
    let write_res = async {
        let mut file = tokio::fs::File::create(&tmp_path).await?;
        file.write_all(data).await?;
        file.flush().await?;
        file.sync_all().await?;
        Ok::<(), io::Error>(())
    }
    .await;
    if let Err(err) = write_res {
        remove_if_exists_async(&tmp_path, "vod.cleanup_temp").await;
        return Err(err);
    }
    Ok(tmp_path)
}

async fn backup_existing_file(final_path: &Path, backup_path: &Path) -> io::Result<bool> {
    match tokio::fs::symlink_metadata(final_path).await {
        Ok(meta) if meta.is_file() => match tokio::fs::hard_link(final_path, backup_path).await {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                tokio::fs::rename(final_path, backup_path).await?;
                Ok(true)
            }
            Err(err) => Err(err),
        },
        Ok(_) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Stage both manifest temp files before replacing any live file, back up any existing
/// regular files, and restore/unlink in reverse order if a later rename fails.
async fn commit_with_manifests(
    dir: &Path,
    archive_tmp: PathBuf,
    playlist: &[u8],
    mpd: &[u8],
) -> Result<(), (io::Error, bool)> {
    let playlist_tmp = match write_temp_file(dir, VOD_HLS_PLAYLIST_FILENAME, playlist).await {
        Ok(path) => path,
        Err(err) => {
            remove_if_exists_async(&archive_tmp, "vod.cleanup_archive_temp").await;
            return Err((err, false));
        }
    };
    let mpd_tmp = match write_temp_file(dir, VOD_DASH_MPD_FILENAME, mpd).await {
        Ok(path) => path,
        Err(err) => {
            remove_if_exists_async(&playlist_tmp, "vod.cleanup_temp").await;
            remove_if_exists_async(&archive_tmp, "vod.cleanup_archive_temp").await;
            return Err((err, false));
        }
    };

    let staged = [
        (VOD_ARCHIVE_FILENAME, archive_tmp),
        (VOD_HLS_PLAYLIST_FILENAME, playlist_tmp),
        (VOD_DASH_MPD_FILENAME, mpd_tmp),
    ];
    let mut committed: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(staged.len());
    let mut iter = staged.into_iter();
    while let Some((filename, tmp_path)) = iter.next() {
        let final_path = dir.join(filename);
        let backup_path = dir.join(format!(".{filename}.bak-{}", Uuid::now_v7().simple()));
        let has_backup = match backup_existing_file(&final_path, &backup_path).await {
            Ok(backed_up) => backed_up,
            Err(err) => {
                rollback_committed(committed).await;
                remove_if_exists_async(&tmp_path, "vod.cleanup_temp").await;
                for (_, rem) in iter {
                    remove_if_exists_async(&rem, "vod.cleanup_temp").await;
                }
                return Err((err, true));
            }
        };
        if has_backup {
            committed.push((final_path.clone(), Some(backup_path)));
        }
        if let Err(err) = tokio::fs::rename(&tmp_path, &final_path).await {
            rollback_committed(committed).await;
            remove_if_exists_async(&tmp_path, "vod.cleanup_temp").await;
            for (_, rem) in iter {
                remove_if_exists_async(&rem, "vod.cleanup_temp").await;
            }
            return Err((err, true));
        }
        if !has_backup {
            committed.push((final_path, None));
        }
    }

    for (_, backup) in committed {
        if let Some(backup_path) = backup {
            remove_if_exists_async(&backup_path, "vod.cleanup_backup").await;
        }
    }
    Ok(())
}

async fn rollback_committed(mut committed: Vec<(PathBuf, Option<PathBuf>)>) {
    while let Some((final_path, backup)) = committed.pop() {
        match backup {
            Some(backup_path) => {
                if let Err(err) = tokio::fs::rename(&backup_path, &final_path).await {
                    tracing::warn!(
                        operation = "vod.restore_backup",
                        error_kind = ?err.kind(),
                        "failed to restore previous VOD file after finalize failure"
                    );
                }
            }
            None => remove_if_exists_async(&final_path, "vod.cleanup_live").await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use mp4_adapter::cenc::{CencInitMetadata, CencScheme, common_pssh};
    use mp4_adapter::vod::VodSegmentRange;
    use mp4_formats::{fourcc::FourCC, header::encode_box};

    #[test]
    fn vod_manifests_escape_xml_reject_m3u8_injection_and_emit_cenc() {
        let segs = [VodSegmentRange {
            start_ns: 0,
            duration_ns: 2_000_000_000,
            independent: true,
            byte_offset: 100,
            byte_len: 500,
        }];
        let common = common_pssh(&[[0xAA; 16]]);
        let mut other = common.clone();
        other.system_id = *Uuid::parse_str("00112233-4455-4677-8899-aabbccddeeff")
            .unwrap()
            .as_bytes();
        other.data = tokio_util::bytes::Bytes::from_static(b"test system");
        let headers = [common, other];
        let cenc = VodCencInfo {
            init: CencInitMetadata::try_new(CencScheme::Cenc, [0xAA; 16], &headers).unwrap(),
            constant_iv: None,
        };

        // Injection payloads with quotes or CRLF are rejected by HLS; CRLF is rejected by DASH.
        for bad_uri in ["a\"b.cmfv", "a\r\nb.cmfv"] {
            assert!(
                build_hls_byterange_vod_playlist(bad_uri, (0, 99), &segs, Some(&cenc), None)
                    .is_err()
            );
        }
        assert!(
            build_dash_segment_base_mpd(
                "a\r\nb.cmfv",
                Some("avc1.42c01e"),
                "video/mp4",
                (0, 99),
                (100, 149),
                2_000_000_000,
                600,
                Some(&cenc),
            )
            .is_err()
        );

        // `&` and `<` escape cleanly in DASH XML and roundtrip through both parsers.
        let special = "archive.cmfv?a=1&b=<tag>";
        let m3u8 =
            build_hls_byterange_vod_playlist(special, (0, 99), &segs, Some(&cenc), None).unwrap();
        assert!(m3u8.contains("#EXT-X-KEY:METHOD=SAMPLE-AES-CTR"));
        assert!(hls_formats::parser::parse_playlist(&m3u8).is_ok());

        let mpd = build_dash_segment_base_mpd(
            special,
            Some("avc1.42c01e"),
            "video/mp4",
            (0, 99),
            (100, 149),
            2_000_000_000,
            600,
            Some(&cenc),
        )
        .unwrap();
        assert!(mpd.contains("archive.cmfv?a=1&amp;b=&lt;tag&gt;"));
        assert!(mpd.contains("ContentProtection"));
        let parsed = dash_formats::parser::parse_mpd(&mpd).unwrap();
        let descriptors = &parsed.periods[0].adaptation_sets[0].content_protections;
        assert_eq!(descriptors.len(), 3);
        assert_eq!(
            descriptors[0].scheme_id_uri,
            "urn:mpeg:dash:mp4protection:2011"
        );
        for (descriptor, header) in descriptors[1..].iter().zip(&headers) {
            assert_eq!(
                descriptor.scheme_id_uri,
                format!("urn:uuid:{}", Uuid::from_bytes(header.system_id))
            );
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(descriptor.pssh.as_deref().unwrap())
                .unwrap();
            assert_eq!(
                bytes.as_slice(),
                encode_box(FourCC::PSSH, header).unwrap().as_ref()
            );
        }
        assert_eq!(
            parsed.periods[0].adaptation_sets[0].representations[0]
                .base_url
                .as_deref(),
            Some(special)
        );
    }

    #[tokio::test]
    async fn vod_ledger_reconciles_startup_tracks_overwrite_delta_and_rejects_unsafe_names() {
        let dir = std::env::temp_dir().join(format!("yams-vod-test-{}", Uuid::now_v7().simple()));
        let stream_dir = dir.join("live").join("show1");
        std::fs::create_dir_all(&stream_dir).unwrap();
        std::fs::write(stream_dir.join(VOD_ARCHIVE_FILENAME), vec![0u8; 400]).unwrap();
        std::fs::write(stream_dir.join(VOD_HLS_PLAYLIST_FILENAME), vec![0u8; 50]).unwrap();
        std::fs::write(stream_dir.join(VOD_DASH_MPD_FILENAME), vec![0u8; 50]).unwrap();

        let cfg = VodArchiveConfig::try_new(
            dir.clone(),
            NonZeroU64::new(600).unwrap(),
            NonZeroU64::new(700).unwrap(),
            true,
        )
        .unwrap();
        let mgr = std::sync::Arc::new(VodArchiveManager::try_new(cfg).unwrap());
        assert_eq!(mgr.used_bytes(), 500);

        // Overwriting an existing 500B stream with a 550B recording only needs +50B net delta.
        let sid = StreamIdentifier::new("live".into(), "show1".into()).unwrap();
        let extra = mgr.reserve_for_stream(&sid, 550).unwrap();
        assert_eq!(extra, 50);
        mgr.commit_stream_bytes(&sid, extra, 550);
        assert_eq!(mgr.used_bytes(), 550);

        // Unsafe stream names rejected consistently before creating any directory/file.
        let unsafe_sid = StreamIdentifier::new("live".into(), "bad name".into()).unwrap();
        assert!(mgr.begin_recording(&unsafe_sid).await.is_err());
        assert!(!dir.join("live").join("bad name").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_cmaf_init_and_segment() -> (tokio_util::bytes::Bytes, Vec<u8>) {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{
                VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig,
            },
        };
        use media_core::MediaFrame;
        use mp4_adapter::cmaf::{CmafEvent, CmafSegmenter, CmafSegmenterConfig};

        let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
            expect_audio: false,
            min_segment_duration_ns: 0,
            part_target_duration_ns: 1_000_000_000,
            ..Default::default()
        })
        .unwrap();
        seg.push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(Vp8VideoConfig {
                width: Some(320),
                height: Some(180),
                ..Vp8VideoConfig::default()
            })),
            layer_id: None,
        })
        .unwrap();
        let mut events = seg
            .push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::new(0, 0),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: crate::vp8_sample(true, (320, 180)),
                },
            })
            .unwrap();
        events.extend(seg.finish().unwrap());
        let init = events
            .iter()
            .find_map(|e| match e {
                CmafEvent::Init(i) => Some(i.bytes.clone()),
                _ => None,
            })
            .unwrap();
        let body = events
            .into_iter()
            .find_map(|e| match e {
                CmafEvent::Segment(s) => Some(s.raw_moof_mdat.to_vec()),
                _ => None,
            })
            .unwrap();
        (init, body)
    }

    #[tokio::test]
    async fn vod_tracks_temp_bytes_cleans_orphans_and_rolls_back_renamed_archive_on_manifest_error()
    {
        let (init, seg) = sample_cmaf_init_and_segment();
        let dir = std::env::temp_dir().join(format!("yams-vod-budget-{}", Uuid::now_v7().simple()));
        let orphan_dir = dir.join("live").join("orphan");
        std::fs::create_dir_all(&orphan_dir).unwrap();
        let orphan_body = orphan_dir.join(".body.tmp-stale");
        let orphan_arch = orphan_dir.join(".archive.cmfv.tmp-stale");
        std::fs::write(&orphan_body, vec![0u8; 256]).unwrap();
        std::fs::write(&orphan_arch, vec![0u8; 128]).unwrap();

        // Budget allows one active writer segment + finalized archive, NOT two concurrent writers.
        let max_total = (seg.len() as u64) * 2 - 1;
        let max_rec = max_total;
        let cfg = VodArchiveConfig::try_new(
            dir.clone(),
            NonZeroU64::new(max_rec).unwrap(),
            NonZeroU64::new(max_total).unwrap(),
            true,
        )
        .unwrap();
        let mgr = std::sync::Arc::new(VodArchiveManager::try_new(cfg).unwrap());
        assert!(!orphan_body.exists());
        assert!(!orphan_arch.exists());
        assert_eq!(mgr.used_bytes(), 0);

        // 1. Active .body.tmp-* bytes count against max_total_bytes.
        let sid_a = StreamIdentifier::new("live".into(), "a".into()).unwrap();
        let sid_b = StreamIdentifier::new("live".into(), "b".into()).unwrap();
        let mut wa = mgr.begin_recording(&sid_a).await.unwrap();
        wa.append_segment(0, 1_000_000_000, true, &seg)
            .await
            .unwrap();
        assert_eq!(mgr.used_bytes(), seg.len() as u64);

        let mut wb = mgr.begin_recording(&sid_b).await.unwrap();
        let err = wb
            .append_segment(0, 1_000_000_000, true, &seg)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(mgr.used_bytes(), seg.len() as u64);
        drop(wb);
        drop(wa);
        assert_eq!(mgr.used_bytes(), 0);

        // 2. Finalize failure on manifest.mpd unlinks renamed archive.cmfv & index.m3u8 and resets ledger.
        let big_cfg = VodArchiveConfig::try_new(
            dir.clone(),
            NonZeroU64::new(64 * 1024).unwrap(),
            NonZeroU64::new(64 * 1024).unwrap(),
            true,
        )
        .unwrap();
        let big_mgr = std::sync::Arc::new(VodArchiveManager::try_new(big_cfg).unwrap());
        let sid_fail = StreamIdentifier::new("live".into(), "fail".into()).unwrap();
        let fail_dir = dir.join("live").join("fail");
        let mut wf = big_mgr.begin_recording(&sid_fail).await.unwrap();
        wf.append_segment(0, 1_000_000_000, true, &seg)
            .await
            .unwrap();
        // Force manifest.mpd atomic rename to fail after archive.cmfv and index.m3u8 succeed.
        std::fs::create_dir_all(fail_dir.join(VOD_DASH_MPD_FILENAME)).unwrap();
        let err = wf
            .finalize(&init, Some("avc1.64000a"), "video/mp4", None)
            .await
            .unwrap_err();
        assert!(err.kind() != io::ErrorKind::InvalidData, "{err:?}");
        assert!(!fail_dir.join(VOD_ARCHIVE_FILENAME).exists());
        assert!(!fail_dir.join(VOD_HLS_PLAYLIST_FILENAME).exists());
        assert_eq!(big_mgr.used_bytes(), 0);

        // 3. Finalize succeeds when budget holds only the finalized archive (no double-counting).
        let sid_ok = StreamIdentifier::new("live".into(), "ok".into()).unwrap();
        let mut wok = big_mgr.begin_recording(&sid_ok).await.unwrap();
        wok.append_segment(0, 1_000_000_000, true, &seg)
            .await
            .unwrap();
        wok.finalize(&init, Some("avc1.64000a"), "video/mp4", None)
            .await
            .unwrap();
        let ok_dir = dir.join("live").join("ok");
        let disk_total = stream_disk_bytes(&ok_dir).unwrap();
        assert_eq!(big_mgr.used_bytes(), disk_total);

        // 4. Overwriting an existing archive restores prior archive.cmfv and manifest.mpd if index.m3u8 rename fails.
        let prev_archive = std::fs::read(ok_dir.join(VOD_ARCHIVE_FILENAME)).unwrap();
        let prev_mpd = std::fs::read(ok_dir.join(VOD_DASH_MPD_FILENAME)).unwrap();
        let prev_playlist = ok_dir.join(VOD_HLS_PLAYLIST_FILENAME);
        let prev_playlist_len = std::fs::metadata(&prev_playlist).unwrap().len();
        std::fs::remove_file(&prev_playlist).unwrap();
        std::fs::create_dir(&prev_playlist).unwrap();
        let expected_after_rm = disk_total - prev_playlist_len;
        big_mgr.commit_stream_bytes(&sid_ok, 0, expected_after_rm);
        let mut w_overwrite = big_mgr.begin_recording(&sid_ok).await.unwrap();
        w_overwrite
            .append_segment(0, 1_000_000_000, true, &seg)
            .await
            .unwrap();
        assert!(
            w_overwrite
                .finalize(&init, Some("avc1.64000a"), "video/mp4", None)
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(ok_dir.join(VOD_ARCHIVE_FILENAME)).unwrap(),
            prev_archive
        );
        assert_eq!(
            std::fs::read(ok_dir.join(VOD_DASH_MPD_FILENAME)).unwrap(),
            prev_mpd
        );
        assert_eq!(big_mgr.used_bytes(), expected_after_rm);

        // 5. If stream_disk_bytes fails during failed-finalize reconciliation, existing ledger bytes are preserved.
        let missing_dir = dir.join("live").join("missing-as-file");
        std::fs::write(&missing_dir, b"not-a-dir").unwrap();
        let sid_keep = StreamIdentifier::new("live".into(), "keep".into()).unwrap();
        big_mgr.commit_stream_bytes(&sid_keep, 0, 123);
        let extra = big_mgr.reserve_for_stream(&sid_keep, 200).unwrap();
        assert_eq!(extra, 77);
        assert_eq!(big_mgr.used_bytes(), expected_after_rm + 200);
        assert_eq!(
            stream_disk_bytes(&missing_dir).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        big_mgr.reconcile_failed_finalize(&missing_dir, &sid_keep, extra, true);
        assert_eq!(big_mgr.used_bytes(), expected_after_rm + 123);
        assert_eq!(
            big_mgr.ledger.lock().unwrap().per_stream.get(&sid_keep),
            Some(&123)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
