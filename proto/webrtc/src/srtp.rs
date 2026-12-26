//! Re-exported pure-Rust SRTP/SRTCP implementation from `rtp-session` adapted for `dimpl`.

use dimpl::SrtpProfile as DimplSrtpProfile;
pub use rtp_session::srtp::{
    MAX_RTP_TAG_LEN, SrtpContext, SrtpContextPair, SrtpError, SrtpProfile, SrtpResult,
};

/// Convert a negotiated `dimpl::SrtpProfile` into the shared `rtp_session::srtp::SrtpProfile`.
pub fn from_dimpl_profile(profile: DimplSrtpProfile) -> SrtpResult<SrtpProfile> {
    match profile {
        DimplSrtpProfile::AEAD_AES_128_GCM => Ok(SrtpProfile::AeadAes128Gcm),
        DimplSrtpProfile::AEAD_AES_256_GCM => Ok(SrtpProfile::AeadAes256Gcm),
        DimplSrtpProfile::AES128_CM_SHA1_80 => Ok(SrtpProfile::Aes128CmSha1_80),
        _ => Err(SrtpError::Profile),
    }
}

/// Format negotiated `dimpl::SrtpProfile` as its IANA DTLS-SRTP profile string.
pub fn srtp_profile_name(profile: DimplSrtpProfile) -> &'static str {
    from_dimpl_profile(profile).map_or("UNKNOWN_SRTP_PROFILE", SrtpProfile::iana_dtls_name)
}

pub fn from_dimpl_dtls_keying_material(
    keying_material: &[u8],
    profile: DimplSrtpProfile,
    is_server: bool,
) -> SrtpResult<SrtpContextPair> {
    SrtpContextPair::from_dtls_keying_material(
        keying_material,
        from_dimpl_profile(profile)?,
        is_server,
    )
}
