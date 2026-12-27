//! H.265 Annex D decoded picture hash over the filtered, uncropped planes.
//! A mismatch is diagnostic information, not a DPB transition.

use md5::{Digest, Md5};

use super::{DecodeError, Image, Result};
use crate::picture_hash::{
    ComponentChecksum, ComponentCrc, ComponentDigest, Components, PictureHash,
};

impl Image {
    /// One result per component, in coded order. Compare the original samples
    /// before conformance cropping, matrix conversion or display quantization.
    pub fn verify_picture_hash(
        &self,
        expected: &PictureHash,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Components<bool>> {
        match expected {
            PictureHash::Md5(hashes) => self.compare(hashes, |component| {
                let mut digest = Md5::new();
                self.plane_bytes(component, cancelled, |_, _, bytes| digest.update(bytes))?;
                Ok(ComponentDigest(digest.finalize().into()))
            }),
            PictureHash::Crc(hashes) => self.compare(hashes, |component| {
                let mut crc = 0xffff;
                self.plane_bytes(component, cancelled, |_, _, bytes| {
                    for &byte in bytes {
                        crc = crc_byte(crc, byte);
                    }
                })?;
                Ok(ComponentCrc(crc_byte(crc_byte(crc, 0), 0)))
            }),
            PictureHash::Checksum(hashes) => self.compare(hashes, |component| {
                let mut sum = 0u32;
                let sample_size = self.sample_size();
                self.plane_bytes(component, cancelled, |x, y, bytes| {
                    for (i, sample) in bytes.chunks_exact(sample_size).enumerate() {
                        let p = (x + i) ^ y;
                        let mask = (p ^ (p >> 8)) as u8;
                        for &byte in sample {
                            sum = sum.wrapping_add(u32::from(byte ^ mask));
                        }
                    }
                })?;
                Ok(ComponentChecksum(sum))
            }),
        }
    }

    fn compare<T: Eq>(
        &self,
        hashes: &Components<T>,
        mut compute: impl FnMut(usize) -> Result<T>,
    ) -> Result<Components<bool>> {
        if hashes.as_slice().len() != self.component_count() {
            return Err(DecodeError::HashComponents {
                expected: self.component_count(),
                actual: hashes.as_slice().len(),
            });
        }
        Ok(match hashes {
            Components::Monochrome(y) => Components::Monochrome(compute(0)? == *y),
            Components::Colour([y, cb, cr]) => {
                Components::Colour([compute(0)? == *y, compute(1)? == *cb, compute(2)? == *cr])
            }
        })
    }

    fn sample_size(&self) -> usize {
        if self.bit_depth > 8 { 2 } else { 1 }
    }

    // Stream bounded chunks. No second picture or row-sized allocation.
    // Samples wider than one byte always contribute low byte first.
    fn plane_bytes(
        &self,
        component: usize,
        cancelled: &mut dyn FnMut() -> bool,
        mut update: impl FnMut(usize, usize, &[u8]),
    ) -> Result<()> {
        const CHUNK: usize = 1024;
        let stride = self.stride(component);
        let height = self.height >> self.grid(component).y;
        let plane = &self.planes[component];
        if stride == 0
            || height == 0
            || stride.checked_mul(height) != Some(plane.len())
            || !(8..=16).contains(&self.bit_depth)
        {
            return Err(DecodeError::Invalid("decoded picture hash plane layout"));
        }
        let mut bytes = [0; 2 * CHUNK];
        let width = self.sample_size();
        for (y, row) in plane.chunks_exact(stride).enumerate() {
            if cancelled() {
                return Err(DecodeError::Cancelled);
            }
            for (i, samples) in row.chunks(CHUNK).enumerate() {
                let bytes = &mut bytes[..samples.len() * width];
                if width == 1 {
                    for (out, &value) in bytes.iter_mut().zip(samples) {
                        *out = value as u8;
                    }
                } else {
                    for (out, &value) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
                        *out = value.to_le_bytes();
                    }
                }
                update(i * CHUNK, y, bytes);
            }
        }
        Ok(())
    }
}

// Shift the input bits into the low end, MSB first. The outgoing high
// byte determines all eight feedback steps. Annex D appends 16 zero bits.
fn crc_byte(crc: u16, byte: u8) -> u16 {
    const FEEDBACK: [u16; 256] = {
        let mut table = [0u16; 256];
        let mut i = 0;
        while i < 256 {
            let mut v = (i as u16) << 8;
            let mut bit = 0;
            while bit < 8 {
                v = (v << 1) ^ if v & 0x8000 != 0 { 0x1021 } else { 0 };
                bit += 1;
            }
            table[i] = v;
            i += 1;
        }
        table
    };
    ((crc << 8) | u16::from(byte)) ^ FEEDBACK[usize::from(crc >> 8)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode::Rect, params::HevcChromaFormatIdc};
    use Components::Monochrome;

    fn samples() -> Image {
        let (width, height) = (1025, 257);
        Image {
            width,
            height,
            bit_depth: 12,
            chroma_format: HevcChromaFormatIdc::Monochrome,
            crop: Rect {
                x: 3,
                y: 1,
                width: 1021,
                height: 255,
            },
            video_signal: None,
            planes: [
                (0..width * height)
                    .map(|i| ((i * 1151 + 222) % 4096) as u16)
                    .collect(),
                vec![],
                vec![],
            ],
        }
    }

    #[test]
    fn all_methods_use_uncropped_low_byte_first_samples_across_chunk_and_coordinate_boundaries() {
        // Independently computed over the little-endian raster using hashlib,
        // bit-at-a-time CRC and the per-coordinate Annex D xor mask.
        let image = samples();
        for expected in [
            PictureHash::Md5(Monochrome(ComponentDigest(
                0xb9338d63c526be0932fa7599e3ecc199u128.to_be_bytes(),
            ))),
            PictureHash::Crc(Monochrome(ComponentCrc(49371))),
            PictureHash::Checksum(Monochrome(ComponentChecksum(0x03bd_f166))),
        ] {
            assert_eq!(
                image.verify_picture_hash(&expected, &mut || false).unwrap(),
                Monochrome(true)
            );
        }
        let mut image = image;
        image.planes[0][0] ^= 1;
        let crc = PictureHash::Crc(Monochrome(ComponentCrc(49371)));
        assert_eq!(
            image.verify_picture_hash(&crc, &mut || false).unwrap(),
            Monochrome(false)
        );
    }

    #[test]
    fn cancellation_and_wrong_geometry_are_not_mismatches() {
        let mut image = samples();
        let expected = PictureHash::Crc(Monochrome(ComponentCrc(49371)));
        let mut rows = 0;
        assert!(matches!(
            image.verify_picture_hash(&expected, &mut || {
                rows += 1;
                rows == 3
            }),
            Err(DecodeError::Cancelled)
        ));
        assert_eq!(rows, 3);
        let wrong = PictureHash::Crc(Components::Colour([49371, 0, 0].map(ComponentCrc)));
        assert!(matches!(
            image.verify_picture_hash(&wrong, &mut || panic!("no samples needed")),
            Err(DecodeError::HashComponents {
                expected: 1,
                actual: 3
            })
        ));
        image.planes[0].pop();
        assert!(matches!(
            image.verify_picture_hash(&expected, &mut || false),
            Err(DecodeError::Invalid(_))
        ));
    }
}
