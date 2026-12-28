//! Public test-only RSA-2048 identity for rsa-dtls-fixture.invalid.
//! The self-signed leaf is a non-CA valid from 2000 through 2099.
//! Its key is public and must never be used outside tests.

use std::{fs, path::PathBuf};

pub(crate) struct RsaFixture {
    pub(crate) dir: PathBuf,
    pub(crate) cert: PathBuf,
    pub(crate) key: PathBuf,
}

impl RsaFixture {
    pub(crate) fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("yams-rsa-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&dir).unwrap();
        let files = Self {
            cert: dir.join("rsa-cert.pem"),
            key: dir.join("rsa-key.pem"),
            dir,
        };
        fs::write(&files.cert, include_bytes!("test-rsa-2048-cert.pem")).unwrap();
        fs::write(&files.key, include_bytes!("test-rsa-2048-key.pem")).unwrap();
        files
    }
}

impl Drop for RsaFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
