use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::{
    consts::{
        RTMP_CLIENT_KEY, RTMP_CLIENT_KEY_FIRST_HALF, RTMP_HANDSHAKE_SIZE, RTMP_SERVER_KEY,
        RTMP_SERVER_KEY_FIRST_HALF, SHA256_DIGEST_SIZE,
    },
    errors::DigestError,
};

// @see: https://blog.csdn.net/win_lin/article/details/13006803
// @see: https://github.com/harlanc/xiu/blob/master/protocol/rtmp/src/handshake/handshake_client.rs

/// two types of schema for c1s1 random bytes:
/// schema1:
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | key (764 bytes) | digest (764 bytes)  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///
/// schema2:
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | digest (764 bytes) | key (764 bytes)  |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
///
/// where key:
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | {offset} bytes  | public key (128 bytes)  | {764 - offset - 128 - 4} bytes  | offset (4bytes) |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// digest:
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// | offset (4 bytes)  | {offset} bytes  | hash digest (32 bytes)  | {764 - 4 - offset - 32} bytes |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
#[derive(Debug, Clone, Copy)]
enum DigestSchema {
    Schema1,
    Schema2,
}

type DigestResult<T> = Result<T, DigestError>;

fn get_digest_index(random_bytes: &[u8; RTMP_HANDSHAKE_SIZE], schema: DigestSchema) -> usize {
    let mut index: usize = 0;
    match schema {
        DigestSchema::Schema1 => {
            index += random_bytes[772] as usize;
            index += random_bytes[773] as usize;
            index += random_bytes[774] as usize;
            index += random_bytes[775] as usize;
            index %= 728;
            index += 776;
        }
        DigestSchema::Schema2 => {
            index += random_bytes[8] as usize;
            index += random_bytes[9] as usize;
            index += random_bytes[10] as usize;
            index += random_bytes[11] as usize;
            index %= 728;
            index += 12;
        }
    }
    index
}

fn validate_packet_digest_with_key_and_schema(
    random_bytes: &[u8; RTMP_HANDSHAKE_SIZE],
    key: &[u8],
    schema: DigestSchema,
) -> DigestResult<Vec<u8>> {
    let index = get_digest_index(random_bytes, schema);
    let left = &random_bytes[..index];
    let hash_digest = &random_bytes[index..index + SHA256_DIGEST_SIZE];
    let right = &random_bytes[index + SHA256_DIGEST_SIZE..];
    let raw_message = [left, right].concat();
    let digest = make_digest(key, &raw_message)?;
    if &*digest == hash_digest {
        return Ok(digest);
    }
    tracing::debug!(
        "received digest: {:?}, expected digest: {:?}, split at: {}",
        hash_digest,
        digest,
        index,
    );

    Err(DigestError::Invalid)
}

/// Validate FP9 Complex C1 HMAC-SHA256 digest across Schema1/Schema2 using either the standard
/// 30-byte FP9 client partial key (`"Genuine Adobe Flash Player 001"`) or the full 62-byte key.
pub fn validate_c1_digest(random_bytes: &[u8; RTMP_HANDSHAKE_SIZE]) -> DigestResult<Vec<u8>> {
    let fp9_key = RTMP_CLIENT_KEY_FIRST_HALF.as_bytes();
    validate_packet_digest_with_key_and_schema(random_bytes, fp9_key, DigestSchema::Schema1)
        .or_else(|_| {
            validate_packet_digest_with_key_and_schema(random_bytes, fp9_key, DigestSchema::Schema2)
        })
        .or_else(|_| {
            validate_packet_digest_with_key_and_schema(
                random_bytes,
                &RTMP_CLIENT_KEY,
                DigestSchema::Schema1,
            )
        })
        .or_else(|_| {
            validate_packet_digest_with_key_and_schema(
                random_bytes,
                &RTMP_CLIENT_KEY,
                DigestSchema::Schema2,
            )
        })
}

/// Validate FP9 Complex S1 HMAC-SHA256 digest across Schema1/Schema2 using either the standard
/// 36-byte FP9 server partial key (`"Genuine Adobe Flash Media Server 001"`) or the full 68-byte key.
pub fn validate_s1_digest(random_bytes: &[u8; RTMP_HANDSHAKE_SIZE]) -> DigestResult<Vec<u8>> {
    let fp9_key = RTMP_SERVER_KEY_FIRST_HALF.as_bytes();
    validate_packet_digest_with_key_and_schema(random_bytes, fp9_key, DigestSchema::Schema1)
        .or_else(|_| {
            validate_packet_digest_with_key_and_schema(random_bytes, fp9_key, DigestSchema::Schema2)
        })
        .or_else(|_| {
            validate_packet_digest_with_key_and_schema(
                random_bytes,
                &RTMP_SERVER_KEY,
                DigestSchema::Schema1,
            )
        })
        .or_else(|_| {
            validate_packet_digest_with_key_and_schema(
                random_bytes,
                &RTMP_SERVER_KEY,
                DigestSchema::Schema2,
            )
        })
}

/// Sign an unsigned 1536-byte C1 packet with the standard 30-byte FP9 client key (`Schema1`),
/// returning both the signed 1536-byte C1 wire block and its 32-byte C1 digest (used to verify S2).
pub fn sign_c1_complex(
    c1_unsigned: &[u8; RTMP_HANDSHAKE_SIZE],
) -> DigestResult<([u8; RTMP_HANDSHAKE_SIZE], [u8; SHA256_DIGEST_SIZE])> {
    let fp9_key = RTMP_CLIENT_KEY_FIRST_HALF.as_bytes();
    let index = get_digest_index(c1_unsigned, DigestSchema::Schema1);
    let left_part = &c1_unsigned[..index];
    let right_part = &c1_unsigned[index + SHA256_DIGEST_SIZE..];
    let digest_vec = make_c1s1_digest(fp9_key, left_part, right_part)?;
    let mut c1_digest = [0u8; SHA256_DIGEST_SIZE];
    c1_digest.copy_from_slice(&digest_vec);

    let mut signed = *c1_unsigned;
    signed[index..index + SHA256_DIGEST_SIZE].copy_from_slice(&c1_digest);
    Ok((signed, c1_digest))
}

/// Verify an S2 packet's trailing 32-byte HMAC-SHA256 signature against `HMAC(RTMP_SERVER_KEY, c1_digest)`.
pub fn verify_s2_complex(
    s2_bytes: &[u8; RTMP_HANDSHAKE_SIZE],
    c1_digest: &[u8; SHA256_DIGEST_SIZE],
) -> DigestResult<()> {
    let s2_key = make_digest(&RTMP_SERVER_KEY, c1_digest)?;
    let prefix = &s2_bytes[..RTMP_HANDSHAKE_SIZE - SHA256_DIGEST_SIZE];
    let actual_sig = &s2_bytes[RTMP_HANDSHAKE_SIZE - SHA256_DIGEST_SIZE..];
    let expected_sig = make_digest(&s2_key, prefix)?;
    if expected_sig.as_slice() == actual_sig {
        Ok(())
    } else {
        Err(DigestError::Invalid)
    }
}

/// Sign a 1536-byte C2 packet's trailing 32 bytes with `HMAC(HMAC(RTMP_CLIENT_KEY, s1_digest), c2[..1504])`.
pub fn sign_c2_complex(
    c2_unsigned: &[u8; RTMP_HANDSHAKE_SIZE],
    s1_digest: &[u8],
) -> DigestResult<[u8; RTMP_HANDSHAKE_SIZE]> {
    let c2_key = make_digest(&RTMP_CLIENT_KEY, s1_digest)?;
    let prefix = &c2_unsigned[..RTMP_HANDSHAKE_SIZE - SHA256_DIGEST_SIZE];
    let sig = make_digest(&c2_key, prefix)?;
    let mut signed = *c2_unsigned;
    signed[RTMP_HANDSHAKE_SIZE - SHA256_DIGEST_SIZE..].copy_from_slice(&sig);
    Ok(signed)
}

pub fn make_digest(key: &[u8], message: &[u8]) -> DigestResult<Vec<u8>> {
    let mut hmac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC can take key of any size");
    hmac.update(message);
    let result = hmac.finalize().into_bytes();
    if result.len() != SHA256_DIGEST_SIZE {
        return Err(DigestError::WrongLength {
            length: result.len(),
        });
    }

    Ok(Vec::from(result.as_slice()))
}

pub fn make_message(key: &[u8], bytes: &[u8; RTMP_HANDSHAKE_SIZE]) -> DigestResult<Vec<u8>> {
    let index = get_digest_index(bytes, DigestSchema::Schema1);
    let left_part = &bytes[..index];
    let right_part = &bytes[index + SHA256_DIGEST_SIZE..];
    let digest = make_c1s1_digest(key, left_part, right_part)?;
    Ok([left_part, digest.as_slice(), right_part].concat())
}

pub fn make_c1s1_digest(key: &[u8], left_part: &[u8], right_part: &[u8]) -> DigestResult<Vec<u8>> {
    let message = [left_part, right_part].concat();
    make_digest(key, &message)
}
