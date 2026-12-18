//! Stage on the destination volume. No archive-provided path or permission
//! is used. An interrupted install leaves either the old or the new app.
use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Seek, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use super::{Result, UpdateError, VERSION, Version};

const MAX_ARCHIVE: u64 = 256 << 20;
const MAX_EXPANDED: u64 = 512 << 20;
#[cfg(target_os = "macos")]
const BINARY: &str = "Contents/MacOS/yams-analyzer";
#[cfg(target_os = "linux")]
const BINARY: &str = "yams-analyzer";

pub(super) fn replace(reader: impl Read, checksum: &str, version: &Version) -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    replace_at(&exe, reader, checksum, version)
}

fn replace_at(exe: &Path, reader: impl Read, checksum: &str, version: &Version) -> Result<PathBuf> {
    if !exe.ends_with(BINARY) {
        return Err(UpdateError::Manual);
    }
    #[cfg(target_os = "macos")]
    let destination = exe
        .ancestors()
        .nth(3)
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .ok_or(UpdateError::Manual)?;
    #[cfg(target_os = "linux")]
    let destination = exe;

    let parent = destination.parent().ok_or(UpdateError::Manual)?;
    let staging = tempfile::Builder::new()
        .prefix(".analyzer-update-")
        .tempdir_in(parent)?;
    let archive = tempfile::tempfile_in(staging.path())?;
    let mut archive = download(reader, archive, checksum)?;
    let staged = staging
        .path()
        .join(destination.file_name().ok_or(UpdateError::Manual)?);
    #[cfg(target_os = "macos")]
    {
        for path in [
            BINARY,
            "Contents/Info.plist",
            "Contents/Resources/Analyzer.icns",
            "Contents/_CodeSignature/CodeResources",
        ] {
            extract(
                &mut archive,
                &format!("YAMS Analyzer.app/{path}"),
                &staged.join(path),
                path == BINARY,
            )?;
        }
        // Stapler can add a notarization ticket next to the signature folder.
        let ticket = "YAMS Analyzer.app/Contents/CodeResources";
        if archive
            .file_names_raw()
            .any(|name| name == ticket.as_bytes())
        {
            extract(
                &mut archive,
                ticket,
                &staged.join("Contents/CodeResources"),
                false,
            )?;
        }
        let status = Command::new("/usr/bin/codesign")
            .args([
                "--verify",
                "--strict",
                "-R=identifier \"cc.zhuwenq.yams-analyzer\"",
            ])
            .arg(&staged)
            .status()?;
        if !status.success() {
            return Err(UpdateError::Untrusted);
        }
    }
    #[cfg(target_os = "linux")]
    extract(&mut archive, "yams-analyzer/yams-analyzer", &staged, true)?;

    #[cfg(target_os = "macos")]
    let binary = staged.join(BINARY);
    #[cfg(target_os = "linux")]
    let binary = staged.clone();
    check_version(&binary, &version.to_string())?;

    // A second instance might already have installed a newer release.
    let lock = File::open(exe)?;
    lock.try_lock().map_err(|_| UpdateError::Manual)?;
    check_version(exe, VERSION)?;
    exchange(&staged, destination)?;
    Ok(destination.to_owned())
}

fn exchange(staged: &Path, destination: &Path) -> Result<()> {
    renameat_with(CWD, staged, CWD, destination, RenameFlags::EXCHANGE).map_err(io::Error::from)?;
    // The temp directory now owns the old version. The process keeps its
    // mapped executable, and existing analysis sessions continue uninterrupted.
    Ok(())
}

fn check_version(exe: &Path, expected: &str) -> Result<()> {
    let output = Command::new(exe)
        .arg("--version")
        .output()
        .map_err(|_| UpdateError::Package)?;
    if !output.status.success() || output.stdout != format!("YAMS Analyzer {expected}\n").as_bytes()
    {
        return Err(UpdateError::Package);
    }
    Ok(())
}

fn download(mut reader: impl Read, mut file: File, expected: &str) -> Result<ZipArchive<File>> {
    let mut bytes = 0u64;
    let mut hash = Sha256::new();
    let mut block = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut block).map_err(|_| UpdateError::Network)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > MAX_ARCHIVE {
            return Err(UpdateError::Package);
        }
        hash.update(&block[..n]);
        file.write_all(&block[..n])?;
    }
    if format!("{:x}", hash.finalize()) != expected {
        return Err(UpdateError::Untrusted);
    }
    file.rewind()?;
    ZipArchive::new(file).map_err(|_| UpdateError::Package)
}

fn extract(archive: &mut ZipArchive<File>, name: &str, to: &Path, binary: bool) -> Result<()> {
    let entry = archive.by_name(name).map_err(|_| UpdateError::Package)?;
    let size = entry.size();
    if !entry.is_file() || entry.is_symlink() || size == 0 || size > MAX_EXPANDED {
        return Err(UpdateError::Package);
    }
    fs::create_dir_all(to.parent().ok_or(UpdateError::Package)?)?;
    let mut output = File::create_new(to)?;
    let written = io::copy(&mut entry.take(size + 1), &mut output)?;
    if written != size {
        return Err(UpdateError::Package);
    }
    output.set_permissions(Permissions::from_mode(if binary { 0o755 } else { 0o644 }))?;
    output.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::update::{CHECKSUMS, SIGNATURE, archive_name, public_key, verify};
    use std::io::Cursor;
    use zip::{ZipWriter, write::SimpleFileOptions};

    /// Run from the release matrix. The installation target is always a
    /// disposable copy, never the build tree or an existing application.
    #[test]
    #[ignore = "requires the native release archive and its executable"]
    fn release_archive_roundtrip() {
        let package = PathBuf::from(std::env::var_os("YAMS_TEST_ARCHIVE").unwrap());
        let binary = PathBuf::from(std::env::var_os("YAMS_TEST_BINARY").unwrap());
        let target = std::env::var("YAMS_TEST_TARGET_VERSION").unwrap_or_else(|_| VERSION.into());
        let version = Version::parse(&target).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let exe = temp.path().join("Test App.app").join(BINARY);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::copy(binary, &exe).unwrap();
        check_version(&exe, VERSION).unwrap();

        // The release matrix checks its own package before the publish job
        // signs it. A cross-version exercise must use the real signature files
        // beside the archive and the key embedded in the older build.
        let current = Version::parse(VERSION).unwrap();
        let hash = if version == current {
            let mut hash = Sha256::new();
            io::copy(&mut File::open(&package).unwrap(), &mut hash).unwrap();
            format!("{:x}", hash.finalize())
        } else {
            assert!(version > current);
            verify(
                &public_key().expect("cross-version test requires YAMS_ANALYZER_UPDATE_KEY"),
                &fs::read(package.with_file_name(CHECKSUMS)).unwrap(),
                &fs::read(package.with_file_name(SIGNATURE)).unwrap(),
                &archive_name(&version),
            )
            .unwrap()
        };
        let attempt = |v| replace_at(&exe, File::open(&package).unwrap(), &hash, v);
        let other = Version::new(version.major, version.minor, version.patch.wrapping_add(1));
        assert!(matches!(attempt(&other), Err(UpdateError::Package)));
        check_version(&exe, VERSION).unwrap();
        let installed = attempt(&version).unwrap();
        assert!(installed.exists());
        check_version(&exe, &target).unwrap();
        assert_eq!(
            fs::read_dir(installed.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn checksum_rejected_before_parsing_or_touching_destination() {
        let file = tempfile::tempfile().unwrap();
        assert!(matches!(
            download(&b"not a zip"[..], file, &"0".repeat(64)),
            Err(UpdateError::Untrusted)
        ));
    }

    #[test]
    fn only_the_named_regular_file_is_installed() {
        let out = tempfile::tempdir().unwrap();
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in [("app/yams-analyzer", "trusted"), ("../outside", "ignored")] {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let mut archive = download(&bytes[..], tempfile::tempfile().unwrap(), &hash).unwrap();
        let target = out.path().join("staged");
        extract(&mut archive, "app/yams-analyzer", &target, true).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "trusted");
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
        assert!(extract(&mut archive, "app/missing", &target, true).is_err());
        let old = out.path().join("installed");
        fs::write(&old, "previous").unwrap();
        assert!(exchange(&out.path().join("absent"), &old).is_err());
        assert_eq!(fs::read_to_string(&old).unwrap(), "previous");
        exchange(&target, &old).unwrap();
        assert_eq!(fs::read_to_string(old).unwrap(), "trusted");
        assert_eq!(fs::read_to_string(target).unwrap(), "previous");
    }
}
