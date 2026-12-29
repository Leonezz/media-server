//! Code points common to the H.264 and H.265 Annex E usability information.

/// ITU-T H.264 and H.265 Table E-1, sample aspect ratio indicator.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectRatioIdc {
    Unspecified = 0,
    Square = 1,
    Ratio12_11 = 2,
    Ratio10_11 = 3,
    Ratio16_11 = 4,
    Ratio40_33 = 5,
    Ratio24_11 = 6,
    Ratio20_11 = 7,
    Ratio32_11 = 8,
    Ratio80_33 = 9,
    Ratio18_11 = 10,
    Ratio15_11 = 11,
    Ratio64_33 = 12,
    Ratio160_99 = 13,
    Ratio4_3 = 14,
    Ratio3_2 = 15,
    Ratio2_1 = 16,
    Reserved(u8),
    ExtendedSAR = 255,
}

impl AspectRatioIdc {
    /// Horizontal and vertical luma sample size, in the same arbitrary
    /// units (Table E-1 and H.274 §§7.3, 8.17.2). A reserved code or
    /// a zero extended dimension does not imply square samples.
    pub fn sample_size(self, extended: Option<(u16, u16)>) -> Option<(u16, u16)> {
        Some(match self {
            Self::Unspecified | Self::Reserved(_) => return None,
            Self::Square => (1, 1),
            Self::Ratio12_11 => (12, 11),
            Self::Ratio10_11 => (10, 11),
            Self::Ratio16_11 => (16, 11),
            Self::Ratio40_33 => (40, 33),
            Self::Ratio24_11 => (24, 11),
            Self::Ratio20_11 => (20, 11),
            Self::Ratio32_11 => (32, 11),
            Self::Ratio80_33 => (80, 33),
            Self::Ratio18_11 => (18, 11),
            Self::Ratio15_11 => (15, 11),
            Self::Ratio64_33 => (64, 33),
            Self::Ratio160_99 => (160, 99),
            Self::Ratio4_3 => (4, 3),
            Self::Ratio3_2 => (3, 2),
            Self::Ratio2_1 => (2, 1),
            Self::ExtendedSAR => return extended.filter(|&(w, h)| w != 0 && h != 0),
        })
    }
}

impl From<u8> for AspectRatioIdc {
    fn from(value: u8) -> Self {
        match value {
            0 => AspectRatioIdc::Unspecified,
            1 => AspectRatioIdc::Square,
            2 => AspectRatioIdc::Ratio12_11,
            3 => AspectRatioIdc::Ratio10_11,
            4 => AspectRatioIdc::Ratio16_11,
            5 => AspectRatioIdc::Ratio40_33,
            6 => AspectRatioIdc::Ratio24_11,
            7 => AspectRatioIdc::Ratio20_11,
            8 => AspectRatioIdc::Ratio32_11,
            9 => AspectRatioIdc::Ratio80_33,
            10 => AspectRatioIdc::Ratio18_11,
            11 => AspectRatioIdc::Ratio15_11,
            12 => AspectRatioIdc::Ratio64_33,
            13 => AspectRatioIdc::Ratio160_99,
            14 => AspectRatioIdc::Ratio4_3,
            15 => AspectRatioIdc::Ratio3_2,
            16 => AspectRatioIdc::Ratio2_1,
            255 => AspectRatioIdc::ExtendedSAR,
            reserved => AspectRatioIdc::Reserved(reserved),
        }
    }
}

impl From<AspectRatioIdc> for u8 {
    fn from(value: AspectRatioIdc) -> Self {
        match value {
            AspectRatioIdc::Unspecified => 0,
            AspectRatioIdc::Square => 1,
            AspectRatioIdc::Ratio12_11 => 2,
            AspectRatioIdc::Ratio10_11 => 3,
            AspectRatioIdc::Ratio16_11 => 4,
            AspectRatioIdc::Ratio40_33 => 5,
            AspectRatioIdc::Ratio24_11 => 6,
            AspectRatioIdc::Ratio20_11 => 7,
            AspectRatioIdc::Ratio32_11 => 8,
            AspectRatioIdc::Ratio80_33 => 9,
            AspectRatioIdc::Ratio18_11 => 10,
            AspectRatioIdc::Ratio15_11 => 11,
            AspectRatioIdc::Ratio64_33 => 12,
            AspectRatioIdc::Ratio160_99 => 13,
            AspectRatioIdc::Ratio4_3 => 14,
            AspectRatioIdc::Ratio3_2 => 15,
            AspectRatioIdc::Ratio2_1 => 16,
            AspectRatioIdc::ExtendedSAR => 255,
            AspectRatioIdc::Reserved(value) => value,
        }
    }
}

/// ITU-T H.264 and H.265 Table E-2, source video format.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
pub enum VideoFormat {
    Component = 0,
    PAL = 1,
    NTSC = 2,
    SECAM = 3,
    MAC = 4,
    Unspecified = 5,
    Reserved6 = 6,
    Reserved7 = 7,
}

impl TryFrom<u8> for VideoFormat {
    type Error = wire_codec::WireCodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(VideoFormat::Component),
            1 => Ok(VideoFormat::PAL),
            2 => Ok(VideoFormat::NTSC),
            3 => Ok(VideoFormat::SECAM),
            4 => Ok(VideoFormat::MAC),
            5 => Ok(VideoFormat::Unspecified),
            6 => Ok(VideoFormat::Reserved6),
            7 => Ok(VideoFormat::Reserved7),
            _ => Err(wire_codec::WireCodecError::InvalidData(
                "H.26x video_format exceeds three bits",
            )),
        }
    }
}

impl From<VideoFormat> for u8 {
    fn from(value: VideoFormat) -> Self {
        match value {
            VideoFormat::Component => 0,
            VideoFormat::PAL => 1,
            VideoFormat::NTSC => 2,
            VideoFormat::SECAM => 3,
            VideoFormat::MAC => 4,
            VideoFormat::Unspecified => 5,
            VideoFormat::Reserved6 => 6,
            VideoFormat::Reserved7 => 7,
        }
    }
}

#[test]
fn aspect_ratio_idc_five_signals_40_by_33() {
    assert_eq!(AspectRatioIdc::from(5), AspectRatioIdc::Ratio40_33);
    assert_eq!(u8::from(AspectRatioIdc::Ratio40_33), 5);
}

#[test]
fn sample_size_distinguishes_extended_unspecified_and_square_samples() {
    let sizes = [
        (1, 1),
        (12, 11),
        (10, 11),
        (16, 11),
        (40, 33),
        (24, 11),
        (20, 11),
        (32, 11),
        (80, 33),
        (18, 11),
        (15, 11),
        (64, 33),
        (160, 99),
        (4, 3),
        (3, 2),
        (2, 1),
    ];
    for code in 0..u8::MAX {
        let expected = (usize::from(code))
            .checked_sub(1)
            .and_then(|i| sizes.get(i).copied());
        assert_eq!(
            AspectRatioIdc::from(code).sample_size(Some((5, 9))),
            expected
        );
    }
    for extended in [None, Some((0, 1)), Some((1, 0)), Some((0, 0))] {
        assert_eq!(AspectRatioIdc::ExtendedSAR.sample_size(extended), None);
    }
    assert_eq!(
        AspectRatioIdc::ExtendedSAR.sample_size(Some((5, 9))),
        Some((5, 9))
    );
}
