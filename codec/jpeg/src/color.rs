//! Interpret colour separately from the coded components. APP markers
//! are optional in T.81 and do not affect entropy reconstruction.
use std::ops::Range;
use wire_codec::{ByteCursor, InspectLabel, WireSchema};

use crate::{JpegImage, JpegResult, SegmentData};

const ADOBE: &[u8; 5] = b"Adobe";
const JFIF_MAJOR: u8 = 1;
const YCBCR_IDS: [u8; 3] = [1, 2, 3];

/// An unrecognized Adobe transform with its original code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherTransform(u8);

impl From<OtherTransform> for u64 {
    fn from(code: OtherTransform) -> Self {
        Self::from(code.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "jpeg.adobe_transform", spec = media_standards::LIBJPEG_COLOR_312)]
pub enum AdobeTransform {
    #[inspect(value = 0)]
    Direct,
    #[inspect(value = 1)]
    YCbCr,
    #[inspect(value = 2)]
    Ycck,
    #[inspect(range = 3..=255, status = reserved)]
    Other(OtherTransform),
}

impl From<u8> for AdobeTransform {
    fn from(code: u8) -> Self {
        match code {
            0 => Self::Direct,
            1 => Self::YCbCr,
            2 => Self::Ycck,
            code => Self::Other(OtherTransform(code)),
        }
    }
}

impl From<AdobeTransform> for u8 {
    fn from(value: AdobeTransform) -> Self {
        match value {
            AdobeTransform::Direct => 0,
            AdobeTransform::YCbCr => 1,
            AdobeTransform::Ycck => 2,
            AdobeTransform::Other(v) => v.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::LIBJPEG_MARKER_312)]
#[wire_transient(identifier, doc = "Five-byte Adobe APP14 identifier.")]
pub struct Adobe {
    /// Version stored in the marker, commonly 100 or 101.
    pub version: u16,
    /// First application-defined flags word.
    pub flags0: u16,
    /// Second application-defined flags word.
    pub flags1: u16,
    /// Transform between input colour and JPEG components.
    #[wire(values = AdobeTransform)]
    pub transform: AdobeTransform,
    /// Vendor data after the known Adobe prefix, in image bytes.
    pub extension: Range<usize>,
}

impl Adobe {
    pub(super) const APP: u8 = 14;

    pub(super) fn matches(c: &impl ByteCursor) -> bool {
        let mut bytes = [0; ADOBE.len()];
        c.peek_up_to(&mut bytes) == bytes.len() && &bytes == ADOBE
    }

    pub(super) fn read(c: &mut impl ByteCursor, start: usize) -> JpegResult<Self> {
        let f = Self::F;
        let len = c.remaining();
        c.array::<{ ADOBE.len() }>(f.identifier)?;
        let version = c.u16_be(f.version)?;
        let flags0 = c.u16_be(f.flags0)?;
        let flags1 = c.u16_be(f.flags1)?;
        let transform = c.try_map_u8(f.transform, |v| {
            Ok::<_, crate::JpegError>(AdobeTransform::from(v))
        })?;
        let extension = start + (len - c.remaining())..start + len;
        if !extension.is_empty() {
            c.advance(f.extension, extension.len())?;
        }
        Ok(Self {
            version,
            flags0,
            flags1,
            transform,
            extension,
        })
    }
}

/// A three-channel interpretation keeps the declaration distinct from
/// the common component-ID convention in untagged DCT images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorInterpretation {
    Grayscale,
    JfifYCbCr,
    AdobeYCbCr,
    AdobeRgb,
    AdobeCmyk,
    AdobeYcck,
    ConventionalYCbCr,
    RgbIdentifiers,
}

impl JpegImage {
    /// Follow T.871 §§6.2–6.3 and the named libjpeg-turbo DCT conventions.
    /// No default for an unrecognized layout, transform or conflicting tags.
    pub fn color(&self) -> Option<ColorInterpretation> {
        use ColorInterpretation as Color;
        let mut jfif = false;
        let mut adobe = None;
        let mut scanned = false;
        for (i, seg) in self.segments().iter().enumerate() {
            match &seg.data {
                SegmentData::Jfif(h) if i == 1 && h.major == JFIF_MAJOR => jfif = true,
                SegmentData::Adobe(h) if !scanned && adobe.is_none() => adobe = Some(h.transform),
                SegmentData::Jfif(_) | SegmentData::Adobe(_) => return None,
                SegmentData::Scan { .. } => scanned = true,
                _ => {}
            }
        }
        match self.frame().components.as_slice() {
            [_] if matches!(adobe, None | Some(AdobeTransform::Direct)) => Some(Color::Grayscale),
            [a, b, c] => {
                let ids = [a.id, b.id, c.id];
                let rgb = ids == *b"RGB";
                match (jfif, adobe) {
                    (true, None | Some(AdobeTransform::YCbCr)) if !rgb => Some(Color::JfifYCbCr),
                    (false, Some(AdobeTransform::Direct)) => Some(Color::AdobeRgb),
                    (false, Some(AdobeTransform::YCbCr)) if !rgb => Some(Color::AdobeYCbCr),
                    (false, None) if rgb => Some(Color::RgbIdentifiers),
                    (false, None) if ids == YCBCR_IDS => Some(Color::ConventionalYCbCr),
                    _ => None,
                }
            }
            [_, _, _, _] if !jfif => match adobe {
                Some(AdobeTransform::Direct) => Some(Color::AdobeCmyk),
                Some(AdobeTransform::Ycck) => Some(Color::AdobeYcck),
                _ => None,
            },
            _ => None,
        }
    }
}
