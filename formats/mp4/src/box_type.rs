use std::{borrow::Cow, fmt};

use wire_codec::InspectLabel;

use crate::{fourcc::FourCC, header::BoxHeader};

/// Specification family defining an ISO BMFF / MP4 box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxSpec {
    Iso14496_12,
    Iso14496_14,
    Iso14496_15,
    Iso23009_1,
    Iso23001_7,
    Av1Isobmff,
    Av2Isobmff,
    VpCodecIsobmff,
    OpusIsobmff,
    FlacIsobmff,
    EtsiTs102366,
    Cta861_3,
    QuickTime,
    Unknown,
}

/// Static metadata describing a known [`BoxType`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BoxMeta {
    pub spec: BoxSpec,
    pub is_full_box: bool,
    pub is_container: bool,
}

/// Enumerated standard ISO BMFF / MP4 box types plus `Uuid` and `Unknown` fallbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxType {
    // File & top-level
    Ftyp,
    Styp,
    Pdin,
    Moov,
    Moof,
    Mdat,
    Free,
    Skip,
    Meta,
    Udta,
    Cprt,

    // Movie & track hierarchy (ISO/IEC 14496-12)
    Mvhd,
    Trak,
    Tkhd,
    Tref,
    Edts,
    Elst,
    Mdia,
    Mdhd,
    Hdlr,
    Minf,
    Vmhd,
    Smhd,
    Nmhd,
    Sthd,
    Hmhd,
    Dinf,
    Dref,
    Alias,
    Url,
    Urn,
    Stbl,

    // Sample tables & sample grouping (ISO/IEC 14496-12)
    Stsd,
    Stts,
    Ctts,
    Stsc,
    Stsz,
    Stz2,
    Stco,
    Co64,
    Stss,
    Sdtp,
    Sbgp,
    Sgpd,

    // Movie extends & fragments (ISO/IEC 14496-12 / 23009-1 / 23000-19)
    Mvex,
    Mehd,
    Trex,
    Leva,
    Trep,
    Mfhd,
    Traf,
    Tfhd,
    Tfdt,
    Trun,
    Sidx,
    Ssix,
    Prft,
    Emsg,
    Mfra,
    Tfra,
    Mfro,

    // Sample entries & codec configuration
    Avc1,
    Avc3,
    AvcC,
    Hvc1,
    Hev1,
    HvcC,
    Vvc1,
    Vvi1,
    VvcC,
    Av01,
    Av1C,
    Av02,
    Au02,
    Av2C,
    Au2C,
    Vp08,
    Vp09,
    VpcC,
    Mp4a,
    Esds,
    Opus,
    DOps,
    Flac,
    DfLa,
    Alac,
    Chan,
    Ac3,
    Dac3,
    Ec3,
    Dec3,
    Apco,
    Apcs,
    Apcn,
    Apch,
    Ap4h,
    Ap4x,
    Almo,
    Glbl,
    Wave,

    // Visual, color, HDR, bitrate, and audio layout child boxes
    Pasp,
    Pixi,
    Btrt,
    Colr,
    Clap,
    Clli,
    Mdcv,
    Fiel,
    Chnl,
    Srat,

    // Common encryption / protection (ISO/IEC 23001-7 & 14496-12 §8.12)
    Pssh,
    Sinf,
    Frma,
    Schm,
    Schi,
    Tenc,
    Senc,
    Saiz,
    Saio,
    Encv,
    Enca,

    /// ISO/IEC 14496-12 §4.2 extended UUID box (`uuid` + 16-byte usertype).
    Uuid([u8; 16]),
    /// Unregistered, proprietary, or out-of-scope FourCC.
    Unknown(FourCC),
}

struct BoxCatalogRow {
    box_type: BoxType,
    fourcc: FourCC,
    meta: BoxMeta,
}

const fn row(
    box_type: BoxType,
    fourcc: FourCC,
    spec: BoxSpec,
    is_full_box: bool,
    is_container: bool,
) -> BoxCatalogRow {
    BoxCatalogRow {
        box_type,
        fourcc,
        meta: BoxMeta {
            spec,
            is_full_box,
            is_container,
        },
    }
}

use BoxSpec::*;

static CATALOG: &[BoxCatalogRow] = &[
    // File & top-level
    row(BoxType::Ftyp, FourCC::FTYP, Iso14496_12, false, false),
    row(BoxType::Styp, FourCC::STYP, Iso14496_12, false, false),
    row(BoxType::Pdin, FourCC::PDIN, Iso14496_12, true, false),
    row(BoxType::Moov, FourCC::MOOV, Iso14496_12, false, true),
    row(BoxType::Moof, FourCC::MOOF, Iso14496_12, false, true),
    row(BoxType::Mdat, FourCC::MDAT, Iso14496_12, false, false),
    row(BoxType::Free, FourCC::FREE, Iso14496_12, false, false),
    row(BoxType::Skip, FourCC::SKIP, Iso14496_12, false, false),
    row(BoxType::Meta, FourCC::META, Iso14496_12, true, true),
    row(BoxType::Udta, FourCC::UDTA, Iso14496_12, false, true),
    row(BoxType::Cprt, FourCC::CPRT, Iso14496_12, true, false),
    // Movie & track hierarchy
    row(BoxType::Mvhd, FourCC::MVHD, Iso14496_12, true, false),
    row(BoxType::Trak, FourCC::TRAK, Iso14496_12, false, true),
    row(BoxType::Tkhd, FourCC::TKHD, Iso14496_12, true, false),
    row(BoxType::Tref, FourCC::TREF, Iso14496_12, false, true),
    row(BoxType::Edts, FourCC::EDTS, Iso14496_12, false, true),
    row(BoxType::Elst, FourCC::ELST, Iso14496_12, true, false),
    row(BoxType::Mdia, FourCC::MDIA, Iso14496_12, false, true),
    row(BoxType::Mdhd, FourCC::MDHD, Iso14496_12, true, false),
    row(BoxType::Hdlr, FourCC::HDLR, Iso14496_12, true, false),
    row(BoxType::Minf, FourCC::MINF, Iso14496_12, false, true),
    row(BoxType::Vmhd, FourCC::VMHD, Iso14496_12, true, false),
    row(BoxType::Smhd, FourCC::SMHD, Iso14496_12, true, false),
    row(BoxType::Nmhd, FourCC::NMHD, Iso14496_12, true, false),
    row(BoxType::Sthd, FourCC::STHD, Iso14496_12, true, false),
    row(BoxType::Hmhd, FourCC::HMHD, Iso14496_12, true, false),
    row(BoxType::Dinf, FourCC::DINF, Iso14496_12, false, true),
    row(BoxType::Dref, FourCC::DREF, Iso14496_12, true, true),
    row(BoxType::Alias, FourCC::ALIS, QuickTime, true, false),
    row(BoxType::Url, FourCC::URL_, Iso14496_12, true, false),
    row(BoxType::Urn, FourCC::URN_, Iso14496_12, true, false),
    row(BoxType::Stbl, FourCC::STBL, Iso14496_12, false, true),
    // Sample tables & sample grouping
    row(BoxType::Stsd, FourCC::STSD, Iso14496_12, true, true),
    row(BoxType::Stts, FourCC::STTS, Iso14496_12, true, false),
    row(BoxType::Ctts, FourCC::CTTS, Iso14496_12, true, false),
    row(BoxType::Stsc, FourCC::STSC, Iso14496_12, true, false),
    row(BoxType::Stsz, FourCC::STSZ, Iso14496_12, true, false),
    row(BoxType::Stz2, FourCC::STZ2, Iso14496_12, true, false),
    row(BoxType::Stco, FourCC::STCO, Iso14496_12, true, false),
    row(BoxType::Co64, FourCC::CO64, Iso14496_12, true, false),
    row(BoxType::Stss, FourCC::STSS, Iso14496_12, true, false),
    row(BoxType::Sdtp, FourCC::SDTP, Iso14496_12, true, false),
    row(BoxType::Sbgp, FourCC::SBGP, Iso14496_12, true, false),
    row(BoxType::Sgpd, FourCC::SGPD, Iso14496_12, true, false),
    // Movie extends & fragments
    row(BoxType::Mvex, FourCC::MVEX, Iso14496_12, false, true),
    row(BoxType::Mehd, FourCC::MEHD, Iso14496_12, true, false),
    row(BoxType::Trex, FourCC::TREX, Iso14496_12, true, false),
    row(BoxType::Leva, FourCC::LEVA, Iso14496_12, true, false),
    row(BoxType::Trep, FourCC::TREP, Iso14496_12, true, false),
    row(BoxType::Mfhd, FourCC::MFHD, Iso14496_12, true, false),
    row(BoxType::Traf, FourCC::TRAF, Iso14496_12, false, true),
    row(BoxType::Tfhd, FourCC::TFHD, Iso14496_12, true, false),
    row(BoxType::Tfdt, FourCC::TFDT, Iso14496_12, true, false),
    row(BoxType::Trun, FourCC::TRUN, Iso14496_12, true, false),
    row(BoxType::Sidx, FourCC::SIDX, Iso14496_12, true, false),
    row(BoxType::Ssix, FourCC::SSIX, Iso14496_12, true, false),
    row(BoxType::Prft, FourCC::PRFT, Iso14496_12, true, false),
    row(BoxType::Emsg, FourCC::EMSG, Iso23009_1, true, false),
    row(BoxType::Mfra, FourCC::MFRA, Iso14496_12, false, true),
    row(BoxType::Tfra, FourCC::TFRA, Iso14496_12, true, false),
    row(BoxType::Mfro, FourCC::MFRO, Iso14496_12, true, false),
    // Sample entries & codec configuration
    row(BoxType::Avc1, FourCC::AVC1, Iso14496_15, false, true),
    row(BoxType::Avc3, FourCC::AVC3, Iso14496_15, false, true),
    row(BoxType::AvcC, FourCC::AVCC, Iso14496_15, false, false),
    row(BoxType::Hvc1, FourCC::HVC1, Iso14496_15, false, true),
    row(BoxType::Hev1, FourCC::HEV1, Iso14496_15, false, true),
    row(BoxType::HvcC, FourCC::HVCC, Iso14496_15, false, false),
    row(BoxType::Vvc1, FourCC::VVC1, Iso14496_15, false, true),
    row(BoxType::Vvi1, FourCC::VVI1, Iso14496_15, false, true),
    // MP4RA links to the MPEG conformance registry. The entire FullBox
    // payload remains opaque, including the version and flags.
    row(BoxType::VvcC, FourCC::VVCC, Iso14496_15, true, false),
    row(BoxType::Av01, FourCC::AV01, Av1Isobmff, false, true),
    row(BoxType::Av1C, FourCC::AV1C, Av1Isobmff, false, false),
    row(BoxType::Av02, FourCC::AV02, Av2Isobmff, false, true),
    row(BoxType::Au02, FourCC::AU02, Av2Isobmff, false, true),
    row(BoxType::Av2C, FourCC::AV2C, Av2Isobmff, false, false),
    row(BoxType::Au2C, FourCC::AU2C, Av2Isobmff, false, false),
    row(BoxType::Vp08, FourCC::VP08, VpCodecIsobmff, false, true),
    row(BoxType::Vp09, FourCC::VP09, VpCodecIsobmff, false, true),
    row(BoxType::VpcC, FourCC::VPCC, VpCodecIsobmff, true, false),
    row(BoxType::Mp4a, FourCC::MP4A, Iso14496_14, false, true),
    row(BoxType::Esds, FourCC::ESDS, Iso14496_14, true, false),
    row(BoxType::Opus, FourCC::OPUS, OpusIsobmff, false, true),
    row(BoxType::DOps, FourCC::DOPS, OpusIsobmff, false, false),
    row(BoxType::Flac, FourCC::FLAC, FlacIsobmff, false, true),
    row(BoxType::DfLa, FourCC::DFLA, FlacIsobmff, true, false),
    // The nested ALACSpecificBox shares the sample entry's FourCC.
    // Only the sample entry reader can distinguish that FullBox by context.
    row(BoxType::Alac, FourCC::ALAC, QuickTime, false, true),
    row(BoxType::Chan, FourCC::CHAN, QuickTime, true, false),
    row(BoxType::Ac3, FourCC::AC_3, EtsiTs102366, false, true),
    row(BoxType::Dac3, FourCC::DAC3, EtsiTs102366, false, false),
    row(BoxType::Ec3, FourCC::EC_3, EtsiTs102366, false, true),
    row(BoxType::Dec3, FourCC::DEC3, EtsiTs102366, false, false),
    row(BoxType::Apco, FourCC::APCO, QuickTime, false, true),
    row(BoxType::Apcs, FourCC::APCS, QuickTime, false, true),
    row(BoxType::Apcn, FourCC::APCN, QuickTime, false, true),
    row(BoxType::Apch, FourCC::APCH, QuickTime, false, true),
    row(BoxType::Ap4h, FourCC::AP4H, QuickTime, false, true),
    row(BoxType::Ap4x, FourCC::AP4X, QuickTime, false, true),
    row(BoxType::Almo, FourCC::ALMO, QuickTime, false, false),
    row(BoxType::Wave, FourCC::WAVE, QuickTime, false, true),
    row(BoxType::Glbl, FourCC::GLBL, QuickTime, false, false),
    // Visual, color, HDR, bitrate, and audio layout child boxes
    row(BoxType::Pasp, FourCC::PASP, Iso14496_12, false, false),
    row(BoxType::Pixi, FourCC::PIXI, Iso14496_12, true, false),
    row(BoxType::Btrt, FourCC::BTRT, Iso14496_12, false, false),
    row(BoxType::Colr, FourCC::COLR, Iso14496_12, false, false),
    row(BoxType::Clap, FourCC::CLAP, Iso14496_12, false, false),
    row(BoxType::Clli, FourCC::CLLI, Cta861_3, false, false),
    row(BoxType::Mdcv, FourCC::MDCV, Cta861_3, false, false),
    row(BoxType::Fiel, FourCC::FIEL, QuickTime, false, false),
    row(BoxType::Chnl, FourCC::CHNL, Iso14496_12, true, false),
    row(BoxType::Srat, FourCC::SRAT, Iso14496_12, true, false),
    // CENC / protection
    row(BoxType::Pssh, FourCC::PSSH, Iso23001_7, true, false),
    row(BoxType::Sinf, FourCC::SINF, Iso14496_12, false, true),
    row(BoxType::Frma, FourCC::FRMA, Iso14496_12, false, false),
    row(BoxType::Schm, FourCC::SCHM, Iso14496_12, true, false),
    row(BoxType::Schi, FourCC::SCHI, Iso14496_12, false, true),
    row(BoxType::Tenc, FourCC::TENC, Iso23001_7, true, false),
    row(BoxType::Senc, FourCC::SENC, Iso23001_7, true, false),
    row(BoxType::Saiz, FourCC::SAIZ, Iso14496_12, true, false),
    row(BoxType::Saio, FourCC::SAIO, Iso14496_12, true, false),
    row(BoxType::Encv, FourCC::ENCV, Iso14496_12, false, true),
    row(BoxType::Enca, FourCC::ENCA, Iso14496_12, false, true),
];

impl BoxType {
    /// Classify a decoded [`BoxHeader`], preserving `user_type` for `uuid` boxes.
    pub fn from_header(header: &BoxHeader) -> Self {
        if header.box_type == FourCC::UUID
            && let Some(uuid) = header.user_type
        {
            return Self::Uuid(uuid);
        }
        Self::from_fourcc(header.box_type)
    }

    /// Map a 4-byte [`FourCC`] into the strongly-typed box catalog.
    pub fn from_fourcc(fourcc: FourCC) -> Self {
        CATALOG
            .iter()
            .find(|r| r.fourcc == fourcc)
            .map(|r| r.box_type)
            .unwrap_or(Self::Unknown(fourcc))
    }

    /// Return the 4-byte wire [`FourCC`] identifier for this box type.
    pub fn fourcc(&self) -> FourCC {
        match self {
            Self::Uuid(_) => FourCC::UUID,
            Self::Unknown(cc) => *cc,
            other => CATALOG
                .iter()
                .find(|r| r.box_type == *other)
                .map(|r| r.fourcc)
                .unwrap_or(FourCC::FREE),
        }
    }

    /// Static specification, FullBox, and container metadata for this box type.
    pub fn meta(&self) -> BoxMeta {
        match self {
            Self::Uuid(_) | Self::Unknown(_) => BoxMeta {
                spec: BoxSpec::Unknown,
                is_full_box: false,
                is_container: false,
            },
            other => CATALOG
                .iter()
                .find(|r| r.box_type == *other)
                .map(|r| r.meta)
                .unwrap_or(BoxMeta {
                    spec: BoxSpec::Unknown,
                    is_full_box: false,
                    is_container: false,
                }),
        }
    }
}

impl From<FourCC> for BoxType {
    #[inline]
    fn from(value: FourCC) -> Self {
        Self::from_fourcc(value)
    }
}

impl From<BoxType> for FourCC {
    #[inline]
    fn from(value: BoxType) -> Self {
        value.fourcc()
    }
}

impl fmt::Display for BoxType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uuid(uuid) => {
                write!(f, "uuid(")?;
                for b in uuid {
                    write!(f, "{b:02x}")?;
                }
                write!(f, ")")
            }
            _ => write!(f, "{}", self.fourcc()),
        }
    }
}

impl InspectLabel for BoxType {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(self.to_string()))
    }
}
