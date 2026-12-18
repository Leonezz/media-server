use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair as _};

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
