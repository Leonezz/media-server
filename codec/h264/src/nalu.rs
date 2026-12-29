use std::fmt;

use bytes::Bytes;
use wire_codec::WireSchema;

use crate::{nalu_header::NaluHeader, nalu_type::NALUType};

/// H.264 NAL Unit with wire-native EBSP `body` (`0x00 0x00 0x03` preserved zero-copy).
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "h264_nal_unit", spec = media_standards::H264_V15, syntax = "7.3.1", semantics = "7.4.1")]
pub struct NalUnit {
    /// One-byte NAL unit header carrying reference priority and payload type.
    #[wire(domain = Structure)]
    pub header: NaluHeader,
    /// EBSP excluding the header. The NAL unit type selects the RBSP syntax, and slice headers use the active parameter sets.
    #[wire(domain = Structure)]
    pub body: Bytes,
}

impl NalUnit {
    pub const HEADER_LEN: usize = 1;

    #[inline]
    pub const fn new(header: NaluHeader, body: Bytes) -> Self {
        Self { header, body }
    }

    /// Exact encoded byte length (`1 + body.len()`) in O(1).
    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::HEADER_LEN + self.body.len()
    }
}

/// A restart requires a picture. An open GOP can start with an immediate
/// recovery point (H.264 Annex D), but a gradual refresh needs preroll.
pub fn is_random_access(nal_units: &[NalUnit]) -> bool {
    picture_access(
        nal_units
            .iter()
            .map(|nal| ((), nal.header.nal_unit_type, nal.body.as_ref())),
    )
    .is_some_and(|picture| picture.restart.is_some())
}

/// The first VCL selects the picture. A restart is justified either by
/// that IDR itself or by a verified recovery point in a preceding SEI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureAccess<S> {
    pub first_vcl: S,
    pub restart: Option<S>,
}

/// Each tuple carries the caller's NAL identity, type and headerless EBSP.
/// A borrowed iterator allows indexed samples to retain their physical
/// identities without rebuilding a second vector of NAL units.
pub fn picture_access<'a, S: Copy>(
    units: impl Iterator<Item = (S, NALUType, &'a [u8])> + Clone,
) -> Option<PictureAccess<S>> {
    let (index, (first_vcl, kind, _)) = units
        .clone()
        .enumerate()
        .find(|(_, (_, kind, _))| kind.is_vcl())?;
    let restart = match kind {
        NALUType::IDRSlice => Some(first_vcl),
        NALUType::NonIDRSlice => crate::sei::immediate_recovery(
            units
                .take(index)
                .filter_map(|(id, kind, body)| (kind == NALUType::SEI).then_some((id, body))),
        ),
        _ => None,
    };
    Some(PictureAccess { first_vcl, restart })
}

impl fmt::Debug for NalUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "nal_header: {:?}, payload length: {}",
            self.header,
            self.body.len()
        )
    }
}
