//! Stateless HMAC-SHA256 SYN-cookie generator and verifier (mitigates UDP amplification).

use std::net::SocketAddr;

use ring::hmac;

const BUCKET_SECS: u64 = 60;

#[derive(Clone)]
pub struct SynCookieGenerator {
    key: hmac::Key,
}

impl SynCookieGenerator {
    pub fn from_secret(secret: &[u8; 32]) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret),
        }
    }

    pub fn random() -> Self {
        let mut secret = [0u8; 32];
        let rng = ring::rand::SystemRandom::new();
        ring::rand::SecureRandom::fill(&rng, &mut secret)
            .expect("OS CSPRNG unavailable for SRT SYN cookie key");
        Self::from_secret(&secret)
    }

    fn compute(&self, peer: SocketAddr, bucket: u64) -> u32 {
        let mut data = Vec::with_capacity(28);
        match peer.ip() {
            std::net::IpAddr::V4(v4) => {
                data.push(4);
                data.extend_from_slice(&v4.octets());
            }
            std::net::IpAddr::V6(v6) => {
                data.push(6);
                data.extend_from_slice(&v6.octets());
            }
        }
        data.extend_from_slice(&peer.port().to_be_bytes());
        data.extend_from_slice(&bucket.to_be_bytes());
        let tag = hmac::sign(&self.key, &data);
        let bytes = tag.as_ref();
        let val = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if val == 0 { 1 } else { val }
    }

    pub fn generate(&self, peer: SocketAddr, unix_secs: u64) -> u32 {
        self.compute(peer, unix_secs / BUCKET_SECS)
    }

    pub fn verify(&self, peer: SocketAddr, cookie: u32, unix_secs: u64) -> bool {
        if cookie == 0 {
            return false;
        }
        let bucket = unix_secs / BUCKET_SECS;
        let cur = self.compute(peer, bucket);
        let prev = self.compute(peer, bucket.saturating_sub(1));
        cookie == cur || cookie == prev
    }
}
