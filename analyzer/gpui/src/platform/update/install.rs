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
use yams_diagnostics::{ContextFrame, Diagnostic, Reason, ResultExt, frame, reason};
use zip::{ZipArchive, result::ZipError};

use super::{Result, UpdateError, VERSION, ValidationError, Version};

const MAX_ARCHIVE: u64 = 256 << 20;
const MAX_EXPANDED: u64 = 512 << 20;
#[cfg(target_os = "macos")]
const BINARY: &str = "Contents/MacOS/yams-analyzer";
#[cfg(target_os = "linux")]
const BINARY: &str = "yams-analyzer";

fn file_context(operation: &'static str) -> impl FnOnce(&io::Error) -> ContextFrame {
    move |error| frame!(operation).with_reason(error.diagnostic())
}

fn zip_reason(error: &ZipError) -> Reason {
    match error {
        ZipError::Io(error) => error.diagnostic_or("update.zip_io"),
        ZipError::InvalidArchive(_) => reason!("update.invalid_zip"),
        ZipError::UnsupportedArchive(_) => reason!("update.unsupported_zip"),
        ZipError::FileNotFound => reason!("update.missing_entry"),
        _ => reason!("update.zip"),
    }
}

pub(super) fn replace(reader: impl Read, checksum: &str, version: &Version) -> Result<PathBuf> {
    let exe = std::env::current_exe().ctx(UpdateError::File, file_context("update.executable"))?;
    replace_at(&exe, reader, checksum, version)
}

#[cfg(target_os = "linux")]
pub(super) fn user_managed(exe: &Path) -> bool {
    // dpkg owns the system executable, including when running as root.
    !exe.starts_with("/usr/bin") && !exe.starts_with("/bin")
}

fn replace_at(exe: &Path, reader: impl Read, checksum: &str, version: &Version) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if !user_managed(exe) {
        return Err(ValidationError::UnsupportedInstall).diagnose(UpdateError::Manual);
    }
    if !exe.ends_with(BINARY) {
        return Err(ValidationError::UnsupportedInstall).diagnose(UpdateError::Manual);
    }
    #[cfg(target_os = "macos")]
    let destination = exe
        .ancestors()
        .nth(3)
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .ok_or(ValidationError::UnsupportedInstall)
        .diagnose(UpdateError::Manual)?;
    #[cfg(target_os = "linux")]
    let destination = exe;

    let parent = destination
        .parent()
        .ok_or(ValidationError::UnsupportedInstall)
        .diagnose(UpdateError::Manual)?;
    let staging = tempfile::Builder::new()
        .prefix(".analyzer-update-")
        .tempdir_in(parent)
        .ctx(UpdateError::File, file_context("update.stage"))?;
    let archive = tempfile::tempfile_in(staging.path())
        .ctx(UpdateError::File, file_context("update.temp_file"))?;
    let mut archive = download(reader, archive, checksum)?;
    let staged = staging.path().join(
        destination
            .file_name()
            .ok_or(ValidationError::UnsupportedInstall)
            .diagnose(UpdateError::Manual)?,
    );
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
            // Verification output can include the staging path.
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ctx(UpdateError::File, file_context("update.codesign"))?;
        if !status.success() {
            return Err(ValidationError::CodeSignature).diagnose(UpdateError::Untrusted);
        }
    }
    #[cfg(target_os = "linux")]
    extract(&mut archive, "yams-analyzer/yams-analyzer", &staged, true)?;

    #[cfg(target_os = "macos")]
    let binary = staged.join(BINARY);
    #[cfg(target_os = "linux")]
    let binary = staged.clone();
    check_version(&binary, &version.to_string()).here()?;

    // A second instance might already have installed a newer release.
    let lock = File::open(exe).ctx(UpdateError::File, file_context("update.open_current"))?;
    lock.try_lock().ctx(UpdateError::Manual, |error| {
        frame!("update.lock").with_reason(match error {
            fs::TryLockError::WouldBlock => reason!("update.busy"),
            fs::TryLockError::Error(error) => error.diagnostic_or("update.lock"),
        })
    })?;
    check_version(exe, VERSION).here()?;
    exchange(&staged, destination)?;
    Ok(destination.to_owned())
}

fn exchange(staged: &Path, destination: &Path) -> Result<()> {
    let exchange = || -> io::Result<()> {
        renameat_with(CWD, staged, CWD, destination, RenameFlags::EXCHANGE)?;
        Ok(())
    };
    exchange().ctx(UpdateError::File, file_context("update.exchange"))?;
    // The temp directory now owns the old version. The process keeps its
    // mapped executable, and existing analysis sessions continue uninterrupted.
    Ok(())
}

fn check_version(exe: &Path, expected: &str) -> Result<()> {
    let output = Command::new(exe)
        .arg("--version")
        .output()
        .ctx(UpdateError::Package, file_context("update.run_version"))?;
    if !output.status.success() || output.stdout != format!("YAMS Analyzer {expected}\n").as_bytes()
    {
        return Err(ValidationError::BinaryVersion).diagnose(UpdateError::Package);
    }
    Ok(())
}

fn download(mut reader: impl Read, mut file: File, expected: &str) -> Result<ZipArchive<File>> {
    let mut bytes = 0u64;
    let mut hash = Sha256::new();
    let mut block = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut block).ctx(UpdateError::Network, |error| {
            super::read_context(error, "archive", bytes)
        })?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > MAX_ARCHIVE {
            return Err(ValidationError::Limit {
                resource: "archive",
                bytes,
                limit: MAX_ARCHIVE,
            })
            .diagnose(UpdateError::Package);
        }
        hash.update(&block[..n]);
        file.write_all(&block[..n])
            .ctx(UpdateError::File, file_context("update.write_archive"))?;
    }
    if format!("{:x}", hash.finalize()) != expected {
        return Err(ValidationError::Checksum).diagnose(UpdateError::Untrusted);
    }
    file.rewind()
        .ctx(UpdateError::File, file_context("update.rewind"))?;
    ZipArchive::new(file).ctx(UpdateError::Package, |error| {
        frame!("update.open_zip", bytes).with_reason(zip_reason(error))
    })
}

fn extract(archive: &mut ZipArchive<File>, name: &str, to: &Path, binary: bool) -> Result<()> {
    let entry = archive.by_name(name).ctx(UpdateError::Package, |error| {
        frame!("update.zip_entry", binary).with_reason(zip_reason(error))
    })?;
    let size = entry.size();
    if !entry.is_file() || entry.is_symlink() || size == 0 {
        return Err(ValidationError::ArchiveEntry).diagnose(UpdateError::Package);
    }
    if size > MAX_EXPANDED {
        return Err(ValidationError::Limit {
            resource: "entry",
            bytes: size,
            limit: MAX_EXPANDED,
        })
        .diagnose(UpdateError::Package);
    }
    let parent = to
        .parent()
        .ok_or(ValidationError::ArchiveEntry)
        .diagnose(UpdateError::Package)?;
    fs::create_dir_all(parent).ctx(UpdateError::File, file_context("update.create_directory"))?;
    let mut output =
        File::create_new(to).ctx(UpdateError::File, file_context("update.create_entry"))?;
    let written = io::copy(&mut entry.take(size + 1), &mut output)
        .ctx(UpdateError::File, file_context("update.extract"))?;
    if written != size {
        return Err(ValidationError::EntrySize {
            expected: size,
            written,
        })
        .diagnose(UpdateError::Package);
    }
    output
        .set_permissions(Permissions::from_mode(if binary { 0o755 } else { 0o644 }))
        .ctx(UpdateError::File, file_context("update.permissions"))?;
    output
        .sync_all()
        .ctx(UpdateError::File, file_context("update.sync"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::update::{CHECKSUMS, SIGNATURE, archive_name, public_key, verify};
    use std::io::Cursor;
    use yams_diagnostics::{DiagnosticReport, find_source};
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[cfg(target_os = "linux")]
    #[test]
    fn system_packages_are_left_to_the_package_manager() {
        for path in ["/usr/bin/yams-analyzer", "/bin/yams-analyzer"] {
            let exe = Path::new(path);
            assert!(!user_managed(exe));
            assert!(matches!(
                replace_at(exe, io::empty(), "", &Version::new(1, 0, 0)),
                Err(UpdateError::Manual(_))
            ));
        }
        assert!(user_managed(Path::new(
            "/home/test/.local/bin/yams-analyzer"
        )));
    }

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
        #[cfg(target_os = "macos")]
        let exe = {
            // Hardened runtime binds the executable to Info.plist. Copying
            // just the Mach-O makes macOS kill it before --version can run.
            let app = binary.ancestors().nth(3).unwrap();
            assert_eq!(app.join(BINARY), binary);
            let installed = temp.path().join("Test App.app");
            assert!(
                Command::new("/usr/bin/ditto")
                    .arg(app)
                    .arg(&installed)
                    .status()
                    .unwrap()
                    .success()
            );
            installed.join(BINARY)
        };
        #[cfg(target_os = "linux")]
        let exe = {
            let installed = temp.path().join(BINARY);
            fs::copy(binary, &installed).unwrap();
            installed
        };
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
        assert!(matches!(attempt(&other), Err(UpdateError::Package(_))));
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
            Err(UpdateError::Untrusted(_))
        ));
    }

    #[test]
    fn invalid_archive_and_missing_binary_keep_their_causes_without_paths_or_bytes() {
        let bytes = b"PRIVATE_ARCHIVE not a valid zip file";
        let hash = format!("{:x}", Sha256::digest(bytes));
        let Err(error) = download(&bytes[..], tempfile::tempfile().unwrap(), &hash) else {
            panic!("expected an invalid archive");
        };
        assert!(matches!(error, UpdateError::Package(_)));
        assert!(find_source::<ZipError>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.frames()[0].operation(), "update.open_zip");
        assert!(report.frames()[0].location().file().ends_with("install.rs"));
        assert!(
            !format!("{error} {error:?} {report} {}", error.user_message()).contains("PRIVATE")
        );

        let dir = tempfile::tempdir().unwrap();
        let error = check_version(&dir.path().join("PRIVATE_BINARY"), VERSION).unwrap_err();
        assert!(matches!(error, UpdateError::Package(_)));
        assert_eq!(
            find_source::<io::Error>(&error).unwrap().kind(),
            io::ErrorKind::NotFound
        );
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "io.not_found");
        assert_eq!(report.frames()[0].operation(), "update.run_version");
        assert!(
            !format!("{error} {error:?} {report} {}", error.user_message()).contains("PRIVATE")
        );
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
        let err = extract(&mut archive, "app/PRIVATE_MISSING", &target, true).unwrap_err();
        assert!(matches!(
            find_source::<ZipError>(&err),
            Some(ZipError::FileNotFound)
        ));
        assert_eq!(
            DiagnosticReport::capture(&err).code(),
            "update.missing_entry"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "trusted");
        let old = out.path().join("installed");
        fs::write(&old, "previous").unwrap();
        let err = exchange(&out.path().join("absent"), &old).unwrap_err();
        assert!(matches!(err, UpdateError::File(_)));
        assert!(find_source::<io::Error>(&err).is_some());
        assert_eq!(
            DiagnosticReport::capture(&err).frames()[0].operation(),
            "update.exchange"
        );
        assert_eq!(fs::read_to_string(&old).unwrap(), "previous");
        exchange(&target, &old).unwrap();
        assert_eq!(fs::read_to_string(old).unwrap(), "trusted");
        assert_eq!(fs::read_to_string(target).unwrap(), "previous");
    }
}
