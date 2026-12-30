//! Usability information code points for H.264, H.265 and H.274.

/// Sample aspect ratio indicator in AVC and HEVC VUI parameters.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(
    table = "h26x.aspect_ratio_idc",
    spec = media_standards::H264_V15,
    clause = "Table E-1",
    reference(spec = media_standards::H265_V10, clause = "Table E.1", role = value_table)
)]
pub enum AspectRatioIdc {
    /// The sample aspect ratio is unspecified.
    #[inspect(status = unspecified)]
    Unspecified = 0,
    /// Square luma samples.
    #[inspect(label = "1:1")]
    Square = 1,
    #[inspect(label = "12:11")]
    Ratio12_11 = 2,
    #[inspect(label = "10:11")]
    Ratio10_11 = 3,
    #[inspect(label = "16:11")]
    Ratio16_11 = 4,
    #[inspect(label = "40:33")]
    Ratio40_33 = 5,
    #[inspect(label = "24:11")]
    Ratio24_11 = 6,
    #[inspect(label = "20:11")]
    Ratio20_11 = 7,
    #[inspect(label = "32:11")]
    Ratio32_11 = 8,
    #[inspect(label = "80:33")]
    Ratio80_33 = 9,
    #[inspect(label = "18:11")]
    Ratio18_11 = 10,
    #[inspect(label = "15:11")]
    Ratio15_11 = 11,
    #[inspect(label = "64:33")]
    Ratio64_33 = 12,
    #[inspect(label = "160:99")]
    Ratio160_99 = 13,
    #[inspect(label = "4:3")]
    Ratio4_3 = 14,
    #[inspect(label = "3:2")]
    Ratio3_2 = 15,
    #[inspect(label = "2:1")]
    Ratio2_1 = 16,
    /// Reserved sample aspect ratio indicator.
    #[inspect(range = 17..=254, status = reserved)]
    Reserved(u8),
    /// The following sar_width and sar_height specify the sample aspect ratio.
    #[inspect(label = "Extended_SAR")]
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

/// Source video format before encoding in AVC and HEVC.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(
    table = "h26x.video_format",
    spec = media_standards::H264_V15,
    clause = "Table E-2",
    reference(spec = media_standards::H265_V10, clause = "Table E.2", role = value_table),
    reference(spec = media_standards::H265_V10, clause = "Annex E.3.1", role = constraint)
)]
pub enum VideoFormat {
    Component = 0,
    PAL = 1,
    NTSC = 2,
    SECAM = 3,
    MAC = 4,
    #[inspect(status = unspecified)]
    Unspecified = 5,
    #[inspect(status = reserved)]
    Reserved6 = 6,
    #[inspect(status = reserved)]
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

/// Position of a 4:2:0 chroma sample in a two-by-two group of luma samples.
/// Offsets below are measured in luma sample intervals from the top-left centre.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(
    table = "h26x.chroma_sample_loc_type",
    spec = media_standards::H264_V15,
    clause = "Figure E-1",
    reference(spec = media_standards::H265_V10, clause = "Figure E.1", role = value_table),
    reference(spec = media_standards::H265_V10, clause = "Table E.6", role = value_table)
)]
pub enum ChromaSampleLocType {
    /// Left column, midway between rows (0, 0.5).
    Left = 0,
    /// Midway between both columns and both rows (0.5, 0.5).
    Centre = 1,
    /// Co-sited with the top-left luma sample (0, 0).
    TopLeft = 2,
    /// Top row, midway between columns (0.5, 0).
    Top = 3,
    /// Co-sited with the bottom-left luma sample (0, 1).
    BottomLeft = 4,
    /// Bottom row, midway between columns (0.5, 1).
    Bottom = 5,
}

/// H.274 V4 Figure 1 shares the six sample locations of AVC and HEVC.
/// H.274 §7.3 also assigns code 6, including in NNPFC output (§8.28).
pub struct H274ChromaSampleLocType;

impl wire_codec::InspectValues for H274ChromaSampleLocType {
    const TABLE: &'static wire_codec::ValueTable = {
        use wire_codec::{RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};

        const LOCATIONS: &[ValueInfo] = ChromaSampleLocType::TABLE.entries();
        const ENTRIES: &[ValueInfo] = &[
            LOCATIONS[0],
            LOCATIONS[1],
            LOCATIONS[2],
            LOCATIONS[3],
            LOCATIONS[4],
            LOCATIONS[5],
            ValueInfo {
                key: ValueKey::Exact(6),
                label: "Unspecified",
                summary: Some("Chroma sample location is unknown or unspecified."),
                status: ValueStatus::Unspecified,
                refs: &[],
            },
        ];
        static TABLE: ValueTable = ValueTable::new(
            "h274.chroma_sample_loc_type",
            &[
                media_standards::H274_V4.reference(RefRole::ValueTable, Some("Figure 1")),
                media_standards::H274_V4.reference(RefRole::ValueTable, Some("7.3")),
            ],
            ENTRIES,
        );
        &TABLE
    };
}

#[test]
fn h274_adds_an_unspecified_chroma_location() {
    use wire_codec::{InspectValues, ValueStatus};
    let h274 = H274ChromaSampleLocType::TABLE;
    assert_eq!(&h274.entries()[..6], ChromaSampleLocType::TABLE.entries());
    assert_eq!(h274.lookup(6).unwrap().status, ValueStatus::Unspecified);
    assert!(h274.lookup(7).is_none());
    assert!(ChromaSampleLocType::TABLE.lookup(6).is_none());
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

#[test]
fn shared_vui_tables_preserve_wire_codes_and_allocation_status() {
    use wire_codec::{InspectLabel, InspectValues, ValueStatus};

    for code in 0..=u8::MAX {
        let aspect = AspectRatioIdc::from(code);
        let entry = AspectRatioIdc::TABLE.lookup(code.into()).unwrap();
        assert_eq!(u8::from(aspect), code);
        assert_eq!(aspect.value_info(), Some(entry));
        assert_eq!(
            entry.status,
            match code {
                0 => ValueStatus::Unspecified,
                17..=254 => ValueStatus::Reserved,
                _ => ValueStatus::Assigned,
            }
        );
    }
    assert_eq!(AspectRatioIdc::TABLE.lookup(5).unwrap().label, "40:33");
    assert_eq!(
        AspectRatioIdc::TABLE.lookup(255).unwrap().label,
        "Extended_SAR"
    );
    assert!(AspectRatioIdc::Reserved(1).value_info().is_none());
    assert!(AspectRatioIdc::TABLE.lookup(256).is_none());
    for code in 0..8u8 {
        let format = VideoFormat::try_from(code).unwrap();
        let entry = VideoFormat::TABLE.lookup(code.into()).unwrap();
        assert_eq!(u8::from(format), code);
        assert_eq!(format.value_info(), Some(entry));
        assert_eq!(
            entry.status,
            match code {
                5 => ValueStatus::Unspecified,
                6 | 7 => ValueStatus::Reserved,
                _ => ValueStatus::Assigned,
            }
        );
    }
    assert!(VideoFormat::TABLE.lookup(8).is_none());
    let loc = ChromaSampleLocType::TABLE;
    for (code, label) in ["Left", "Centre", "TopLeft", "Top", "BottomLeft", "Bottom"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(loc.lookup(code as u64).unwrap().label, label);
    }
    assert!(loc.lookup(6).is_none());
    for table in [AspectRatioIdc::TABLE, VideoFormat::TABLE, loc] {
        for spec in [&media_standards::H264_V15, &media_standards::H265_V10] {
            assert!(
                table
                    .refs
                    .iter()
                    .any(|r| r.spec == spec && r.role == wire_codec::RefRole::ValueTable)
            );
        }
    }
}
