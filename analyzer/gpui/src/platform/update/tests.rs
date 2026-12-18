use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair as _};

fn release(tag: &str) -> Release {
    Release {
        tag_name: tag.into(),
        draft: false,
        prerelease: false,
        assets: vec![],
    }
}

#[test]
fn selects_only_new_stable_analyzer_versions_in_numeric_order() {
    let current = version("1.2.9").unwrap();
    let mut draft = release("analyzer-v9.0.0");
    draft.draft = true;
    let mut preview = release("analyzer-v8.0.0");
    preview.prerelease = true;
    let releases = vec![
        draft,
        preview,
        release("v99.0.0"),
        release("analyzer-v1.2.10"),
        release("analyzer-v3.0.0-rc.1"),
        release("analyzer-v4.0.0+other"),
        release("analyzer-v1.2.9"),
        release("analyzer-v1.2.2"),
    ];
    let found = newest(releases, &current, true).unwrap();
    assert_eq!(found.version.to_string(), "1.2.10");
    assert!(!found.installable);
    assert!(newest(vec![release("analyzer-v1.2.10")], &found.version, true).is_none());
}

#[test]
fn update_requires_a_trusted_build_and_both_signature_files() {
    let current = version("1.0.0").unwrap();
    for (key, signed, expected) in [
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let mut target = release("analyzer-v1.1.0");
        target.assets.push(Asset {
            name: archive_name(&version("1.1.0").unwrap()),
        });
        target.assets.push(Asset {
            name: CHECKSUMS.into(),
        });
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
    let manifest = format!("{hash}  {name}\n");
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
