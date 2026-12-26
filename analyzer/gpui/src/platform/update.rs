//! The GitHub API is used for discovery only. Never execute an asset URL
//! from JSON. The signed checksum binds the archive to its version and CPU.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod install;

use std::{
    env::consts::{ARCH, OS},
    io::{self, Read},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{StatusCode, blocking::Client, redirect};
#[cfg(any(target_os = "macos", target_os = "linux", test))]
use ring::signature;
use rust_i18n::t;
use semver::Version;
use serde::Deserialize;
use yams_diagnostics::{
    ContextFrame, Diagnostic, Reason, ResultExt, SourceLocation, find_source, frame, reason,
    with_context,
};

pub const VERSION: &str = match option_env!("YAMS_ANALYZER_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
pub const RELEASES: &str = "https://github.com/Leonezz/media-server/releases";
const API: &str = "https://api.github.com/repos/Leonezz/media-server/releases";
const TAG: &str = "v";
const CHECKSUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.sig";

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[context]
    #[error("Could not transfer update data")]
    Network,
    #[error("GitHub update request failed (HTTP {status})")]
    Request {
        status: StatusCode,
        resource: &'static str,
        origin: SourceLocation,
    },
    #[context]
    #[error("Invalid or incomplete release metadata")]
    Metadata,
    #[context]
    #[error("Update verification failed")]
    Untrusted,
    #[context]
    #[error("The update requires manual installation")]
    Manual,
    #[context]
    #[error("Invalid update archive or application version")]
    Package,
    #[context]
    #[error("Could not access the application or staging files")]
    File,
}
type Result<T> = std::result::Result<T, UpdateError>;

impl UpdateError {
    pub(crate) fn user_message(&self) -> String {
        match self {
            Self::Network(_) => t!("update_network"),
            Self::Request { status, .. } => {
                t!("update_request", status = status.as_str())
            }
            Self::Metadata(_) => t!("update_metadata"),
            Self::Untrusted(_) => t!("update_untrusted"),
            Self::Manual(_) => t!("update_manual"),
            Self::Package(_) => t!("update_package"),
            Self::File(_) => t!("update_file"),
        }
        .into_owned()
    }
}

impl Diagnostic for UpdateError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Request {
                status,
                resource,
                origin,
            } => Some(
                reason!(
                    "update.http_status",
                    resource = *resource,
                    status = status.as_u16()
                )
                .with_origin(*origin),
            ),
            Self::Network(source)
            | Self::Metadata(source)
            | Self::Untrusted(source)
            | Self::Manual(source)
            | Self::Package(source)
            | Self::File(source) => source.diagnostic(),
        }
    }
}

// Validation failures carry only facts derived from trusted policy and counts.
// Lower-level I/O and parser failures retain their own types instead.
#[derive(Debug, thiserror::Error)]
#[error("Update validation failed")]
enum ValidationError {
    UnstableVersion,
    UnsupportedInstall,
    KeyLength(usize),
    Limit {
        resource: &'static str,
        bytes: u64,
        limit: u64,
    },
    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    Signature(ring::error::Unspecified),
    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    ChecksumEntry,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Checksum,
    #[cfg(target_os = "macos")]
    CodeSignature,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    BinaryVersion,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    ArchiveEntry,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    EntrySize {
        expected: u64,
        written: u64,
    },
}

impl Diagnostic for ValidationError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::UnstableVersion => reason!("update.unstable_version"),
            Self::UnsupportedInstall => reason!("update.manual"),
            Self::KeyLength(bytes) => reason!("update.key_length", bytes),
            Self::Limit {
                resource,
                bytes,
                limit,
            } => reason!("update.size_limit", resource, bytes, limit),
            #[cfg(any(target_os = "macos", target_os = "linux", test))]
            Self::Signature(ring::error::Unspecified) => reason!("update.signature"),
            #[cfg(any(target_os = "macos", target_os = "linux", test))]
            Self::ChecksumEntry => reason!("update.checksum_entry"),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::Checksum => reason!("update.checksum"),
            #[cfg(target_os = "macos")]
            Self::CodeSignature => reason!("update.code_signature"),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::BinaryVersion => reason!("update.binary_version"),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::ArchiveEntry => reason!("update.archive_entry"),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::EntrySize { expected, written } => {
                reason!("update.entry_size", expected, written)
            }
        })
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub version: Version,
    pub installable: bool,
}

/// The UI reads these counters on its existing resource tick. A large
/// transfer does not enqueue a GPUI event for every network chunk.
#[derive(Default)]
pub struct Progress {
    received: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    pub fn bytes(&self) -> (u64, u64) {
        (
            self.received.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
struct Download<'a, R> {
    input: R,
    progress: &'a Progress,
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
impl<R: Read> Read for Download<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buffer)?;
        self.progress
            .received
            .fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl Update {
    pub fn page(&self) -> String {
        format!("{RELEASES}/tag/{TAG}{}", self.version)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    fn asset(&self, name: &str) -> String {
        format!("{RELEASES}/download/{TAG}{}/{name}", self.version)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn install(&self, progress: &Progress) -> Result<std::path::PathBuf> {
        if !self.installable || self.version <= version(VERSION)? {
            return Err(ValidationError::UnsupportedInstall).diagnose(UpdateError::Manual);
        }
        let key = public_key()?;
        let client = client()?;
        let checksums = read(&client, &self.asset(CHECKSUMS), "checksums", 8192)?;
        let sig = read(&client, &self.asset(SIGNATURE), "signature", 64)?;
        let name = archive_name(&self.version);
        let expected = verify(&key, &checksums, &sig, &name)?;
        let stream = get(&client, &self.asset(&name), "archive", 180)?;
        progress.total.store(
            stream.content_length().unwrap_or_default(),
            Ordering::Relaxed,
        );
        install::replace(
            Download {
                input: stream,
                progress,
            },
            &expected,
            &self.version,
        )
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn install(&self, _: &Progress) -> Result<std::path::PathBuf> {
        Err(ValidationError::UnsupportedInstall).diagnose(UpdateError::Manual)
    }
}

fn public_key() -> Result<[u8; 32]> {
    let encoded = option_env!("YAMS_ANALYZER_UPDATE_KEY")
        .ok_or(ValidationError::UnsupportedInstall)
        .diagnose(UpdateError::Manual)?;
    STANDARD
        .decode(encoded)
        .ctx(UpdateError::Manual, |_| {
            frame!("update.key").with_reason(reason!("update.key_encoding"))
        })?
        .try_into()
        .map_err(|bytes: Vec<u8>| ValidationError::KeyLength(bytes.len()))
        .diagnose(UpdateError::Manual)
}

/// Local and preview builds never contact GitHub until explicitly requested.
pub fn automatic() -> bool {
    #[cfg(target_os = "linux")]
    if !std::env::current_exe().is_ok_and(|exe| install::user_managed(&exe)) {
        return false;
    }
    option_env!("YAMS_ANALYZER_VERSION").is_some() && public_key().is_ok()
}

fn archive_name(version: &Version) -> String {
    format!("yams-analyzer-v{version}-{OS}-{ARCH}.zip")
}

fn version(text: &str) -> Result<Version> {
    let parsed = Version::parse(text).ctx(UpdateError::Metadata, |_| {
        frame!("update.version").with_reason(reason!("update.invalid_version"))
    })?;
    let alpha = parsed
        .pre
        .as_str()
        .strip_prefix("alpha.")
        .is_some_and(|n| n.parse::<u8>().is_ok_and(|build| build > 0));
    if !parsed.build.is_empty() || (!parsed.pre.is_empty() && !alpha) {
        return Err(ValidationError::UnstableVersion).diagnose(UpdateError::Metadata);
    }
    Ok(parsed)
}

fn newest(releases: Vec<Release>, current: &Version, trusted: bool) -> Option<Update> {
    releases
        .into_iter()
        .filter_map(|release| {
            if release.draft {
                return None;
            }
            let candidate = version(release.tag_name.strip_prefix(TAG)?).ok()?;
            let candidate_is_alpha = !candidate.pre.is_empty();
            if &candidate <= current || release.prerelease != candidate_is_alpha {
                return None;
            }
            // Only follow alphas of the installed series. Installing its stable
            // release returns the user to stable updates exclusively.
            if release.prerelease
                && (current.pre.is_empty()
                    || (current.major, current.minor, current.patch)
                        != (candidate.major, candidate.minor, candidate.patch))
            {
                return None;
            }
            let has = |name: &str| release.assets.iter().any(|a| a.name == name);
            // A shared YAMS tag may have no desktop build for this platform.
            if !has(&archive_name(&candidate)) {
                return None;
            }
            let installable = trusted && has(CHECKSUMS) && has(SIGNATURE);
            Some(Update {
                version: candidate,
                installable,
            })
        })
        .max_by(|a, b| a.version.cmp(&b.version))
}

pub fn check() -> Result<Option<Update>> {
    let client = client()?;
    let current = version(VERSION)?;
    let mut releases = Vec::new();
    // Do not use /latest: the repository also publishes other binaries.
    for page in 1..=4 {
        let url = format!("{API}?per_page=25&page={page}");
        let data = read(&client, &url, "releases", 4 * 1024 * 1024)?;
        let items = release_page(&data, page)?;
        let last = items.len() < 25;
        releases.extend(items);
        if last {
            break;
        }
    }
    Ok(newest(releases, &current, automatic()))
}

fn release_page(data: &[u8], page: u8) -> Result<Vec<Release>> {
    serde_json::from_slice(data).ctx(UpdateError::Metadata, |error| {
        use serde_json::error::Category;
        let code = match error.classify() {
            Category::Io => "update.json_io",
            Category::Syntax => "update.json_syntax",
            Category::Data => "update.json_data",
            Category::Eof => "update.json_eof",
        };
        frame!("update.releases", page, bytes = data.len()).with_reason(reason!(
            code,
            line = error.line(),
            column = error.column()
        ))
    })
}

fn network_reason(error: &reqwest::Error) -> Reason {
    Reason::new(if error.is_timeout() {
        "update.timeout"
    } else if error.is_connect() {
        "update.connect"
    } else if error.is_builder() {
        "update.request_builder"
    } else {
        "update.transport"
    })
}

fn client() -> Result<Client> {
    Client::builder()
        .https_only(true)
        .user_agent(format!("YAMS-Analyzer/{VERSION}"))
        .connect_timeout(Duration::from_secs(8))
        .redirect(redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() < 5
                && url.scheme() == "https"
                && matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "api.github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(reqwest::Error::without_url)
        .ctx(UpdateError::Network, |error| {
            frame!("update.client").with_reason(network_reason(error))
        })
}

fn get(
    client: &Client,
    url: &str,
    resource: &'static str,
    seconds: u64,
) -> Result<reqwest::blocking::Response> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(seconds))
        .send()
        .map_err(reqwest::Error::without_url)
        .ctx(UpdateError::Network, |error| {
            frame!("update.request", resource, timeout_s = seconds)
                .with_reason(network_reason(error))
        })?;
    if response.status() != StatusCode::OK {
        return Err(UpdateError::Request {
            status: response.status(),
            resource,
            origin: SourceLocation::caller(),
        });
    }
    Ok(response)
}

fn read_context(error: &io::Error, resource: &'static str, received: u64) -> ContextFrame {
    // Blocking body reads can carry a reqwest timeout inside io::Error.
    let reason = find_source::<reqwest::Error>(error)
        .map(network_reason)
        .or_else(|| error.diagnostic());
    frame!("update.read", resource, received).with_reason(reason)
}

fn read(client: &Client, url: &str, resource: &'static str, max: u64) -> Result<Vec<u8>> {
    read_metadata(get(client, url, resource, 15)?, resource, max)
}

fn read_metadata(reader: impl Read, resource: &'static str, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(max + 1)
        .read_to_end(&mut bytes)
        .ctx(UpdateError::Network, |error| {
            read_context(error, resource, bytes.len() as u64)
        })?;
    if bytes.len() as u64 > max {
        return Err(ValidationError::Limit {
            resource,
            bytes: bytes.len() as u64,
            limit: max,
        })
        .diagnose(UpdateError::Metadata);
    }
    Ok(bytes)
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn verify(key: &[u8; 32], manifest: &[u8], sig: &[u8], name: &str) -> Result<String> {
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(manifest, sig)
        .map_err(ValidationError::Signature)
        .diagnose(UpdateError::Untrusted)?;
    let mut hashes = std::str::from_utf8(manifest)
        .ctx(UpdateError::Metadata, |error| {
            frame!("update.checksums").with_reason(reason!(
                "update.manifest_utf8",
                valid_up_to = error.valid_up_to()
            ))
        })?
        .lines()
        .filter_map(|line| line.split_once("  "))
        .filter(|(_, path)| *path == name)
        .map(|(hash, _)| hash);
    let hash = hashes
        .next()
        .ok_or(ValidationError::ChecksumEntry)
        .diagnose(UpdateError::Untrusted)?;
    if hashes.next().is_some() || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ValidationError::ChecksumEntry).diagnose(UpdateError::Untrusted);
    }
    Ok(hash.to_owned())
}

#[cfg(test)]
mod tests;
