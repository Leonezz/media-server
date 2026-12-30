//! Signalled output hashes in AV2 §§5.17.12 and 6.16.13. Validation
//! against cropped samples belongs to the owner of the decoded picture.

use std::fmt;

use wire_codec::{BitCursor, ByteCursor, InspectLabel, WireSchema};

use crate::{
    codes::byte_codes,
    errors::{Av2CodecError, Av2CodecResult},
};

byte_codes! {
    Av2HashType, "hash_type", "av2.hash_type", "6.16.13", {
        0 => Md5, "MD5";
    }
    reserved ReservedHashType, 1..=15;
}

type Digest = [u8; 16];

#[derive(Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_frame_hash", spec = media_standards::AV2, syntax = "5.17.12", semantics = "6.16.13")]
struct FrameDigest {
    /// Sixteen bytes in transmitted order for all planes combined.
    #[wire(domain = Bytes)]
    frame_hash: Digest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Planes {
    Monochrome([Digest; 1]),
    Color([Digest; 3]),
}

#[derive(Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_plane_hashes", spec = media_standards::AV2, syntax = "5.17.12", semantics = "6.16.13")]
#[wire_scope(plane, doc = "One plane in Y, U, V order.")]
struct PlaneDigests {
    /// Sixteen bytes per output plane in transmitted order.
    #[wire(domain = Bytes)]
    plane_hash: Planes,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Digests {
    Frame(FrameDigest),
    Planes(PlaneDigests),
}

/// Byte arrays follow the bitstream's order, including for reserved
/// algorithms. Only hash_type equal to zero specifies a known algorithm.
#[derive(Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_decoded_frame_hash", spec = media_standards::AV2, syntax = "5.17.12", semantics = "6.16.13")]
#[wire_scope(flags, doc = "Hash algorithm, scope and output plane flags.")]
#[wire_transient(per_plane, domain = Flag, doc = "Separate digest per output plane.")]
#[wire_transient(reserved, domain = Reserved, doc = "Reserved bit, required to be zero.")]
pub struct Av2DecodedFrameHash {
    /// Hash algorithm selected by the encoder.
    #[wire(values = Av2HashType)]
    pub hash_type: Av2HashType,
    /// Hash after the grain stage. Legal even when grain is disabled.
    #[wire(domain = Flag)]
    pub has_grain: bool,
    /// Controls the number of entries only in per-plane mode.
    #[wire(domain = Flag)]
    pub is_monochrome: bool,
    #[wire(skip)]
    digests: Digests,
}

impl fmt::Debug for Av2DecodedFrameHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2DecodedFrameHash")
            .field("hash_type", &self.hash_type)
            .field("per_plane", &self.per_plane())
            .field("has_grain", &self.has_grain)
            .field("is_monochrome", &self.is_monochrome)
            .finish_non_exhaustive()
    }
}

impl Av2DecodedFrameHash {
    pub const fn per_plane(&self) -> bool {
        matches!(self.digests, Digests::Planes(_))
    }

    /// Digest of all planes in order, when per_plane is zero.
    pub const fn frame_hash(&self) -> Option<&[u8; 16]> {
        match &self.digests {
            Digests::Frame(frame) => Some(&frame.frame_hash),
            Digests::Planes(_) => None,
        }
    }

    /// One luma digest or three Y, U and V digests, when per_plane is one.
    pub const fn plane_hashes(&self) -> Option<&[[u8; 16]]> {
        match &self.digests {
            Digests::Frame(_) => None,
            Digests::Planes(p) => match &p.plane_hash {
                Planes::Monochrome(y) => Some(y),
                Planes::Color(yuv) => Some(yuv),
            },
        }
    }

    pub(super) fn parse(c: &mut impl ByteCursor) -> Av2CodecResult<Self> {
        let f = Self::F;
        let (hash_type, per_plane, has_grain, is_monochrome) = c
            .msb_fields::<1, _, _, Av2CodecError, _>(f.flags, |b| {
                let kind = b.try_map_bits(f.hash_type, 4, |v| Av2HashType::try_from(v as u8))?;
                let per_plane = b.bit(f.per_plane)?;
                let grain = b.bit(f.has_grain)?;
                let mono = b.bit(f.is_monochrome)?;
                b.try_map_bit(f.reserved, |v| {
                    if v {
                        Err(Av2CodecError::invalid("reserved", v))
                    } else {
                        Ok(())
                    }
                })?;
                Ok((kind, per_plane, grain, mono))
            })?;
        let digests = if per_plane {
            let f = PlaneDigests::F;
            let mut plane = |i| c.scope_indexed(f.plane, i, |c| c.array(f.plane_hash));
            let plane_hash = if is_monochrome {
                Planes::Monochrome([plane(0)?])
            } else {
                Planes::Color([plane(0)?, plane(1)?, plane(2)?])
            };
            Digests::Planes(PlaneDigests { plane_hash })
        } else {
            Digests::Frame(FrameDigest {
                frame_hash: c.array(FrameDigest::F.frame_hash)?,
            })
        };
        Ok(Self {
            hash_type,
            has_grain,
            is_monochrome,
            digests,
        })
    }
}
