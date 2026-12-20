use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rust_i18n::t;
use yams_diagnostics::DiagnosticReport;

fn release(number: &str) -> Release {
    Release {
        tag_name: format!("v{number}"),
        draft: false,
        prerelease: false,
        assets: vec![Asset {
            name: format!("yams-analyzer-v{number}-{OS}-{ARCH}.zip"),
        }],
    }
}

#[test]
fn selects_only_new_stable_releases_with_an_archive_for_this_platform() {
    let current = version("1.2.9").unwrap();
    let mut draft = release("9.0.0");
    draft.draft = true;
    let mut preview = release("8.0.0");
    preview.prerelease = true;
    let mut unrelated = release("99.0.0");
    unrelated.assets[0].name = "yam_client-v99.0.0-linux-x86_64.tar.gz".into();
    let mut other_tag = release("5.0.0");
    other_tag.tag_name = "other-v5.0.0".into();
    let releases = vec![
        draft,
        preview,
        unrelated,
        other_tag,
        release("1.2.10"),
        release("3.0.0-rc.1"),
        release("4.0.0+other"),
        release("1.2.9"),
        release("1.2.2"),
    ];
    let found = newest(releases, &current, true).unwrap();
    assert_eq!(found.version.to_string(), "1.2.10");
    assert_eq!(found.page(), format!("{RELEASES}/tag/v1.2.10"));
    assert_eq!(
        found.asset(CHECKSUMS),
        format!("{RELEASES}/download/v1.2.10/SHA256SUMS")
    );
    assert!(!found.installable);
    assert!(newest(vec![release("1.2.10")], &found.version, true).is_none());
}

#[test]
fn alpha_updates_stay_in_series_and_stable_builds_never_opt_in() {
    let alpha = |number: &str| Release {
        prerelease: true,
        ..release(number)
    };
    let current = version("0.1.0-alpha.1").unwrap();
    let updates = || {
        vec![
            alpha("0.1.0-alpha.10"),
            alpha("0.1.0-alpha.2"),
            alpha("0.2.0-alpha.1"),
            release("0.1.0-alpha.11"),
            alpha("0.1.0"),
        ]
    };
    let found = newest(updates(), &current, true).unwrap();
    assert_eq!(found.version.to_string(), "0.1.0-alpha.10");
    assert_eq!(
        archive_name(&found.version),
        format!("yams-analyzer-v0.1.0-alpha.10-{OS}-{ARCH}.zip")
    );
    assert!(newest(updates(), &version("0.0.9").unwrap(), true).is_none());
    let mut releases = updates();
    releases.push(release("0.1.0"));
    let stable = newest(releases, &current, true).unwrap();
    assert_eq!(stable.version, version("0.1.0").unwrap());
    assert!(newest(updates(), &stable.version, true).is_none());
    assert!(version("0.1.0-alpha.255").is_ok());
    for suffix in [
        "alpha",
        "alpha.0",
        "alpha.01",
        "alpha.256",
        "alpha.1+meta",
        "rc.1",
    ] {
        assert!(version(&format!("0.1.0-{suffix}")).is_err(), "{suffix}");
    }
}

#[test]
fn update_requires_a_trusted_build_and_both_signature_files() {
    let current = version("1.0.0").unwrap();
    for (key, manifest, signed, expected) in [
        (false, true, true, false),
        (true, false, true, false),
        (true, true, false, false),
        (true, true, true, true),
    ] {
        let mut target = release("1.1.0");
        if manifest {
            target.assets.push(Asset {
                name: CHECKSUMS.into(),
            });
        }
        if signed {
            target.assets.push(Asset {
                name: SIGNATURE.into(),
            });
        }
        assert_eq!(
            newest(vec![target], &current, key).unwrap().installable,
            expected
        );
    }
}

#[test]
fn signed_manifest_binds_hash_to_the_exact_target_and_version() {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).unwrap();
    let key = pair.public_key().as_ref().try_into().unwrap();
    let hash = "ab".repeat(32);
    let name = "yams-analyzer-v1.0.2-macos-aarch64.zip";
    let other = "cd".repeat(32);
    let manifest = format!(
        "{other}  yam_client-v1.0.2-linux-aarch64.tar.gz\n{hash}  {name}\n{other}  yams-pages-v1.0.2.tar.gz\n"
    );
    let sig = pair.sign(manifest.as_bytes());
    assert_eq!(
        verify(key, manifest.as_bytes(), sig.as_ref(), name).unwrap(),
        hash
    );
    for wrong in ["v1.0.2", "aarch64", "macos"] {
        assert!(
            verify(
                key,
                manifest.as_bytes(),
                sig.as_ref(),
                &name.replace(wrong, "other")
            )
            .is_err()
        );
    }
    assert!(verify(key, &[], sig.as_ref(), name).is_err());
    assert!(verify(&[0; 32], manifest.as_bytes(), sig.as_ref(), name).is_err());
    let duplicate = manifest.repeat(2);
    assert!(
        verify(
            key,
            duplicate.as_bytes(),
            pair.sign(duplicate.as_bytes()).as_ref(),
            name
        )
        .is_err()
    );
}

#[test]
fn download_counts_only_bytes_delivered_to_the_verifier() {
    let progress = Progress::default();
    let mut reader = Download {
        input: &b"abc"[..],
        progress: &progress,
    };
    let mut buffer = [0; 2];
    assert_eq!(reader.read(&mut buffer).unwrap(), 2);
    assert_eq!(progress.bytes(), (2, 0));
    assert_eq!(reader.read(&mut buffer).unwrap(), 1);
    assert_eq!(reader.read(&mut buffer).unwrap(), 0);
    assert_eq!(progress.bytes(), (3, 0));
}

fn checked_report(error: &UpdateError, code: &str) -> DiagnosticReport {
    let report = DiagnosticReport::capture(error);
    assert_eq!(report.code(), code);
    assert!(!report.truncated());
    let location = report.frames()[0].location();
    assert!(location.file().ends_with("update.rs") && location.line() > 0);
    assert!(!format!("{error} {error:?} {report} {}", error.user_message()).contains("PRIVATE"));
    report
}

#[test]
fn invalid_release_metadata_retains_the_parser_and_page_without_peer_text() {
    let data = br#"[{"tag_name":"v1.2.3","draft":"PRIVATE_VALUE"}]"#;
    let Err(error) = release_page(data, 3) else {
        panic!("expected an invalid release");
    };
    assert!(matches!(error, UpdateError::Metadata(_)));
    let cause = find_source::<serde_json::Error>(&error).unwrap();
    assert!(cause.is_data());
    let report = checked_report(&error, "update.json_data").to_string();
    for field in ["page=3", "line=1", &format!("column={}", cause.column())] {
        assert!(report.contains(field), "{report}");
    }
    assert_eq!(error.user_message(), t!("update_metadata"));
    let invalid = version("PRIVATE_VERSION").unwrap_err();
    assert!(find_source::<semver::Error>(&invalid).is_some());
    checked_report(&invalid, "update.invalid_version");
    let preview = version("3.0.0-rc.1").unwrap_err();
    assert!(matches!(
        find_source::<ValidationError>(&preview),
        Some(ValidationError::UnstableVersion)
    ));
    checked_report(&preview, "update.unstable_version");
}

#[test]
fn request_failure_retains_reqwest_without_the_url() {
    // Unsupported URL schemes fail locally, before any request is sent.
    let url = "file:///PRIVATE_PATH?sig=PRIVATE_TOKEN";
    let client = client().unwrap();
    let error = get(&client, url, "signature", 15).unwrap_err();
    assert!(matches!(error, UpdateError::Network(_)));
    let cause = find_source::<reqwest::Error>(&error).unwrap();
    assert!(cause.is_builder());
    assert!(cause.url().is_none());
    let report = checked_report(&error, "update.request_builder").to_string();
    assert!(report.contains("resource=signature") && report.contains("timeout_s=15"));
    assert_eq!(error.user_message(), t!("update_network"));

    let nested = io::Error::other(client.get(url).send().unwrap_err());
    let context = read_context(&nested, "archive", 7);
    assert_eq!(context.reason().unwrap().code(), "update.request_builder");
    assert!(!format!("{context:?}").contains("PRIVATE"));
}

#[test]
fn metadata_limit_and_read_failure_keep_the_committed_prefix() {
    struct InterruptedBody;
    impl Read for InterruptedBody {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "PRIVATE_BODY",
            ))
        }
    }
    let body = &b"abc"[..];
    let error = read_metadata(body.chain(InterruptedBody), "checksums", 8).unwrap_err();
    assert!(matches!(error, UpdateError::Network(_)));
    assert_eq!(
        find_source::<io::Error>(&error).unwrap().kind(),
        io::ErrorKind::ConnectionReset
    );
    let report = checked_report(&error, "io.connection_reset").to_string();
    assert!(report.contains("resource=checksums") && report.contains("received=3"));

    assert_eq!(read_metadata(body, "signature", 3).unwrap(), body);
    let mut input = &b"abcdef"[..];
    let error = read_metadata(&mut input, "signature", 3).unwrap_err();
    assert!(matches!(error, UpdateError::Metadata(_)));
    assert_eq!(input, b"ef");
    let report = checked_report(&error, "update.size_limit").to_string();
    assert!(report.contains("limit=3") && report.contains("bytes=4"));
}

#[test]
fn signature_failure_precedes_manifest_text_validation() {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[7u8; 32]).unwrap();
    let key = pair.public_key().as_ref().try_into().unwrap();
    let manifest = b"PRIVATE\xff";
    let rejected = verify(key, manifest, &[], "archive").unwrap_err();
    assert!(matches!(rejected, UpdateError::Untrusted(_)));
    checked_report(&rejected, "update.signature");

    let error = verify(key, manifest, pair.sign(manifest).as_ref(), "archive").unwrap_err();
    assert!(matches!(error, UpdateError::Metadata(_)));
    let source = find_source::<std::str::Utf8Error>(&error).unwrap();
    assert_eq!(source.valid_up_to(), 7);
    let report = checked_report(&error, "update.manifest_utf8");
    assert!(report.to_string().contains("valid_up_to=7"));
}
