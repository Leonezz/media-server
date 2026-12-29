//! Check active §6.16.13 raw declarations before applying film grain.
//! The first declaration may arrive on a show-existing instruction.

use super::{Av2ChromaFormat, Av2CodedFrame, DecodeError};
use crate::metadata::{
    Av2DecodedFrameHash, Av2HashType, Av2MetadataPayload, Av2MetadataPersistence,
};

pub(super) struct RawHashes<'a> {
    frame: Option<&'a Av2DecodedFrameHash>,
    planes: Option<&'a Av2DecodedFrameHash>,
}

#[cfg(feature = "decode")]
impl super::Picture {
    /// When replay skips the show-existing instruction, check each of
    /// its raw MD5 declarations against this producer before applying grain.
    /// The instruction may supply the first declaration for the picture.
    pub fn checks_redisplay_hashes(&self) -> bool {
        self.check_redisplay_hashes
    }
}

/// The assembler has already applied layer selection, cancellation and
/// replacement. Return `Some` even without a declaration when the decoder
/// must retain the producer's digests for a later show-existing instruction.
pub(super) fn raw_hashes(frame: &Av2CodedFrame) -> Result<Option<RawHashes<'_>>, DecodeError> {
    let prefix = &frame.config().syntax().prefix;
    if !prefix.chroma_format_idc.is_high_chroma() && !super::mlayer::scaled_output(frame) {
        return Ok(None);
    }
    let mut raw = RawHashes {
        frame: None,
        planes: None,
    };
    for source in frame.metadata() {
        let unit = source.unit();
        let Some(Av2MetadataPayload::DecodedFrameHash(hash)) = unit.syntax() else {
            continue;
        };
        // §6.16.13 only defines MD5. Keep reserved declarations as
        // metadata, separate from the MD5s that gate reconstruction.
        if hash.has_grain || matches!(hash.hash_type, Av2HashType::Reserved(_)) {
            continue;
        }
        if source.is_external()
            || source.is_inherited()
            || unit.muh_persistence_idc != Some(Av2MetadataPersistence::None)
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
            assert_eq!(seq.reference_samples(48, 32), full);
            // In 4:2:2 the last chroma column covers one luma sample.
            assert_eq!(seq.reference_samples(5, 3), odd);
        }
    }
}
