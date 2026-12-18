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
use ring::signature;
use semver::Version;
use serde::Deserialize;

pub const VERSION: &str = match option_env!("YAMS_ANALYZER_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
pub const RELEASES: &str = "https://github.com/Leonezz/media-server/releases";
const API: &str = "https://api.github.com/repos/Leonezz/media-server/releases";
const TAG: &str = "v";
const CHECKSUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.sig";

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("无法连接 GitHub，请检查网络后重试")]
    Network,
    #[error("GitHub 请求失败（HTTP {0}）")]
    Request(StatusCode),
    #[error("版本信息无效或不完整")]
    Metadata,
    #[error("安装包签名或校验值不匹配，已取消安装")]
    Untrusted,
    #[error("此版本不支持就地更新，请从发布页下载安装")]
    Manual,
    #[error("安装包内容或版本不正确，已取消安装")]
    Package,
    #[error("无法写入应用目录，请检查权限和磁盘空间（{0}）")]
    File(#[from] io::Error),
}
type Result<T> = std::result::Result<T, UpdateError>;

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

struct Download<'a, R> {
    input: R,
    progress: &'a Progress,
}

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

    fn asset(&self, name: &str) -> String {
        format!("{RELEASES}/download/{TAG}{}/{name}", self.version)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn install(&self, progress: &Progress) -> Result<std::path::PathBuf> {
        if !self.installable || self.version <= version(VERSION)? {
            return Err(UpdateError::Manual);
        }
        let key = public_key().ok_or(UpdateError::Manual)?;
        let client = client()?;
        let checksums = read(&client, &self.asset(CHECKSUMS), 8192)?;
        let sig = read(&client, &self.asset(SIGNATURE), 64)?;
        let name = archive_name(&self.version);
        let expected = verify(&key, &checksums, &sig, &name)?;
        let stream = get(&client, &self.asset(&name), 180)?;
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
        Err(UpdateError::Manual)
    }
}

fn public_key() -> Option<[u8; 32]> {
    let encoded = option_env!("YAMS_ANALYZER_UPDATE_KEY")?;
    STANDARD.decode(encoded).ok()?.try_into().ok()
}

/// Local and preview builds never contact GitHub until explicitly requested.
pub fn automatic() -> bool {
    option_env!("YAMS_ANALYZER_VERSION").is_some() && public_key().is_some()
}

fn archive_name(version: &Version) -> String {
    format!("yams-analyzer-v{version}-{OS}-{ARCH}.zip")
}

fn version(text: &str) -> Result<Version> {
    Version::parse(text)
        .ok()
        .filter(|v| v.pre.is_empty() && v.build.is_empty())
        .ok_or(UpdateError::Metadata)
}

fn newest(releases: Vec<Release>, current: &Version, trusted: bool) -> Option<Update> {
    releases
        .into_iter()
        .filter_map(|release| {
            if release.draft || release.prerelease {
                return None;
            }
            let candidate = version(release.tag_name.strip_prefix(TAG)?).ok()?;
            if &candidate <= current {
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
        let data = read(&client, &url, 4 * 1024 * 1024)?;
        let items: Vec<Release> =
            serde_json::from_slice(&data).map_err(|_| UpdateError::Metadata)?;
        let last = items.len() < 25;
        releases.extend(items);
        if last {
            break;
        }
    }
    Ok(newest(releases, &current, automatic()))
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
        .map_err(|_| UpdateError::Network)
}

fn get(client: &Client, url: &str, seconds: u64) -> Result<reqwest::blocking::Response> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(seconds))
        .send()
        .map_err(|_| UpdateError::Network)?;
    if response.status() != StatusCode::OK {
        return Err(UpdateError::Request(response.status()));
    }
    Ok(response)
}

fn read(client: &Client, url: &str, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    get(client, url, 15)?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UpdateError::Network)?;
    if bytes.len() as u64 > max {
        return Err(UpdateError::Metadata);
    }
    Ok(bytes)
}

fn verify(key: &[u8; 32], manifest: &[u8], sig: &[u8], name: &str) -> Result<String> {
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(manifest, sig)
        .map_err(|_| UpdateError::Untrusted)?;
    let mut hashes = std::str::from_utf8(manifest)
        .map_err(|_| UpdateError::Metadata)?
        .lines()
        .filter_map(|line| line.split_once("  "))
        .filter(|(_, path)| *path == name)
        .map(|(hash, _)| hash);
    let hash = hashes.next().ok_or(UpdateError::Untrusted)?;
    if hashes.next().is_some() || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::Untrusted);
    }
    Ok(hash.to_owned())
}

#[cfg(test)]
mod tests;
