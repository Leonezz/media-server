//! Check §6.16.13 raw declarations before applying film grain. High-chroma
//! producers require complete evidence. Reduced and scaled embedded
//! pictures in other layouts can supply optional evidence at redisplay.

use super::{Av2ChromaFormat, Av2CodedFrame, Av2SequenceHeader, DecodeError};
use crate::{
    assembly::Av2Output,
    metadata::{Av2DecodedFrameHash, Av2HashType, Av2MetadataPayload, Av2MetadataPersistence},
};

/// Table 6.2. Horizontal and vertical shifts are independent. Luma always
/// has full resolution, including on a monochrome picture.
#[derive(Clone, Copy)]
pub(super) struct Subsampling {
    pub(super) x: usize,
    pub(super) y: usize,
}

impl Subsampling {
    pub(super) fn plane(chroma: Av2ChromaFormat, component: usize) -> Self {
        match (component, chroma) {
            (0, _) | (_, Av2ChromaFormat::Yuv444) => Self { x: 0, y: 0 },
            (_, Av2ChromaFormat::Yuv422) => Self { x: 1, y: 0 },
            (_, Av2ChromaFormat::Monochrome | Av2ChromaFormat::Yuv420) => Self { x: 1, y: 1 },
        }
    }

    pub(super) fn size(self, (w, h): (u32, u32)) -> (u32, u32) {
        (w.div_ceil(1 << self.x), h.div_ceil(1 << self.y))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RawHashPolicy {
    IfPresent,
    Required,
}

pub(super) struct RawHashes<'a> {
    pub(super) policy: RawHashPolicy,
    frame: Option<&'a Av2DecodedFrameHash>,
    planes: Option<&'a Av2DecodedFrameHash>,
}

/// The bridge cache supports one embedded layer in monochrome or 4:2:0.
/// Other streams use the native reference map and retain digests only
/// when reconstructed samples must be checked again on show-existing.
pub(super) fn keeps_reference_pixels(seq: &Av2SequenceHeader) -> bool {
    seq.prefix.max_mlayer_id == 0 && !high_chroma(seq.prefix.chroma_format_idc)
}

pub(super) fn high_chroma(format: Av2ChromaFormat) -> bool {
    match format {
        Av2ChromaFormat::Monochrome | Av2ChromaFormat::Yuv420 => false,
        Av2ChromaFormat::Yuv422 | Av2ChromaFormat::Yuv444 => true,
    }
}

#[cfg(feature = "decode")]
impl super::Picture {
    /// Whether the producer must supply a complete raw hash for admission.
    pub fn requires_raw_hash(&self) -> bool {
        self.raw_hash_policy == Some(RawHashPolicy::Required)
    }

    /// When replay skips the show-existing instruction, check each of
    /// its raw declarations against this producer before applying grain.
    /// The instruction may supply the first declaration for the picture.
    pub fn checks_redisplay_hashes(&self) -> bool {
        self.raw_hash_policy.is_some()
    }
}

/// The assembler has already applied layer selection, cancellation and
/// replacement. Only one-picture declarations can vouch for this producer.
/// A show-existing instruction can add a check on the selected producer.
pub(super) fn raw_hashes(frame: &Av2CodedFrame) -> Result<Option<RawHashes<'_>>, DecodeError> {
    let prefix = &frame.config().syntax().prefix;
    let policy = if high_chroma(prefix.chroma_format_idc) {
        RawHashPolicy::Required
    } else if super::mlayer::scaled_output(frame) {
        RawHashPolicy::IfPresent
    } else {
        return Ok(None);
    };
    if frame.info().bridge_frame_ref_idx.is_some() {
        return Err(DecodeError::Unsupported("4:2:2 or 4:4:4 bridge picture"));
    }
    let mut raw = RawHashes {
        policy,
        frame: None,
        planes: None,
    };
    for source in frame.metadata() {
        let unit = source.unit();
        let Some(Av2MetadataPayload::DecodedFrameHash(hash)) = unit.syntax() else {
            continue;
        };
        if hash.has_grain {
            continue;
        }
        if source.is_external()
            || source.is_inherited()
            || unit.muh_persistence_idc != Some(Av2MetadataPersistence::None)
            || hash.hash_type != Av2HashType::Md5
            || (hash.per_plane()
                && hash.is_monochrome != (prefix.chroma_format_idc == Av2ChromaFormat::Monochrome))
        {
            return Err(DecodeError::Unsupported(
                "a picture-local raw MD5 must cover every reconstructed plane",
            ));
        }
        let entry = if hash.per_plane() {
            &mut raw.planes
        } else {
            &mut raw.frame
        };
        // is_monochrome only selects the array length in per-plane mode.
        if entry.replace(hash).is_some_and(|earlier| {
            earlier.frame_hash() != hash.frame_hash()
                || earlier.plane_hashes() != hash.plane_hashes()
        }) {
            return Err(DecodeError::Unsupported(
                "conflicting raw decoded frame hashes",
            ));
        }
    }
    if raw.policy == RawHashPolicy::Required
        && frame.output() != Av2Output::ShowExisting
        && raw.frame.is_none()
        && raw.planes.is_none()
    {
        return Err(DecodeError::Unsupported(
            "4:2:2 or 4:4:4 requires a raw decoded frame hash for every producer",
        ));
    }
    Ok(Some(raw))
}

#[cfg(feature = "decode")]
impl RawHashes<'_> {
    pub(super) fn verify(&self, actual: &super::hash::FrameHashes) -> Result<(), DecodeError> {
        for expected in [self.frame, self.planes].into_iter().flatten() {
            actual.verify_required_raw(expected)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::reference_samples;
    use crate::obu::Av2Obu;
    use wire_codec::WireDecode;

    #[test]
    fn charge_both_chroma_planes_in_the_reference_budget() {
        // AVM 1.0.0 single-picture sequence headers, 48×32, 8-bit.
        let yuv422 = [
            0x0d, 4, 0x8e, 2, 0x25, 0x4b, 0xfe, 0x38, 0x77, 0xbb, 0xc8, 0xdc, 0x84, 0x40,
        ];
        let yuv444 = [
            0x0c, 4, 0x92, 6, 0x95, 0x2f, 0xf8, 0xe1, 0xce, 0xef, 0x23, 0x72, 0x11,
        ];
        for (header, full, odd) in [(yuv422.as_slice(), 2048, 22), (yuv444.as_slice(), 3072, 30)] {
            let obu = Av2Obu::decode_exact(header).unwrap();
            let seq = obu.sequence_syntax().unwrap();
            assert_eq!(reference_samples(seq, 48, 32), full);
            // In 4:2:2 the last chroma column covers one luma sample.
            assert_eq!(reference_samples(seq, 5, 3), odd);
        }
    }
}
