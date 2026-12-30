use std::{borrow::Cow, fmt};

use wire_codec::{InspectLabel, ValueInfo, ValueKey, ValueStatus};

// FourCCs arrive on the wire as big-endian integers. Build the lookup
// index at compile time without coupling catalog order to numeric order.
macro_rules! fourcc_table {
    ($ty:ident, $name:literal, [$(($spec:path, $clause:expr)),+ $(,)?], [$($entry:expr),+ $(,)?]) => {
        impl wire_codec::InspectValues for $ty {
            const TABLE: &'static wire_codec::ValueTable = {
                static TABLE: wire_codec::ValueTable = wire_codec::ValueTable::new(
                    $name,
                    &[$($spec.reference(wire_codec::RefRole::ValueTable, $clause)),+],
                    &wire_codec::ValueTable::sorted([$($entry),+]),
                );
                &TABLE
            };
        }
    };
}
pub(crate) use fourcc_table;

/// ISO BMFF 4-byte box / brand / handler identifier (`uint(32)` big-endian).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FourCC(pub [u8; 4]);

impl FourCC {
    pub const fn new(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    pub const fn from_be_u32(val: u32) -> Self {
        Self(val.to_be_bytes())
    }

    pub const fn to_be_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }

    pub const fn as_bytes(&self) -> &[u8; 4] {
        &self.0
    }

    // FourCC fields are read as big-endian integers. Only the display label
    // uses the printable spelling, including significant trailing spaces.
    pub(crate) const fn value(&'static self, summary: &'static str) -> ValueInfo {
        Self::registered(&self.0, summary)
    }

    // Registered codes without a dedicated decoder or public constant.
    pub(crate) const fn registered(code: &'static [u8; 4], summary: &'static str) -> ValueInfo {
        let Ok(label) = std::str::from_utf8(code) else {
            panic!("non-UTF-8 FourCC in a static code table")
        };
        ValueInfo {
            key: ValueKey::Exact(Self(*code).to_be_u32() as u64),
            label,
            summary: Some(summary),
            status: ValueStatus::Assigned,
            refs: &[],
        }
    }

    // Top-level & container boxes
    pub const FTYP: Self = Self(*b"ftyp");
    pub const STYP: Self = Self(*b"styp");
    pub const MOOV: Self = Self(*b"moov");
    pub const MDAT: Self = Self(*b"mdat");
    pub const FREE: Self = Self(*b"free");
    pub const SKIP: Self = Self(*b"skip");
    pub const UUID: Self = Self(*b"uuid");
    pub const PDIN: Self = Self(*b"pdin");
    pub const MVHD: Self = Self(*b"mvhd");
    pub const TRAK: Self = Self(*b"trak");
    pub const TKHD: Self = Self(*b"tkhd");
    pub const TREF: Self = Self(*b"tref");
    pub const TRGR: Self = Self(*b"trgr");
    pub const EDTS: Self = Self(*b"edts");
    pub const ELST: Self = Self(*b"elst");
    pub const MDIA: Self = Self(*b"mdia");
    pub const MDHD: Self = Self(*b"mdhd");
    pub const HDLR: Self = Self(*b"hdlr");
    pub const MINF: Self = Self(*b"minf");
    pub const VMHD: Self = Self(*b"vmhd");
    pub const SMHD: Self = Self(*b"smhd");
    pub const NMHD: Self = Self(*b"nmhd");
    pub const STHD: Self = Self(*b"sthd");
    pub const HMHD: Self = Self(*b"hmhd");
    pub const DINF: Self = Self(*b"dinf");
    pub const DREF: Self = Self(*b"dref");
    pub const ALIS: Self = Self(*b"alis");
    pub const URL_: Self = Self(*b"url ");
    pub const URN_: Self = Self(*b"urn ");
    pub const STBL: Self = Self(*b"stbl");
    pub const MVEX: Self = Self(*b"mvex");
    pub const MEHD: Self = Self(*b"mehd");
    pub const TREX: Self = Self(*b"trex");
    pub const LEVA: Self = Self(*b"leva");
    pub const TREP: Self = Self(*b"trep");
    pub const MOOF: Self = Self(*b"moof");
    pub const MFHD: Self = Self(*b"mfhd");
    pub const TRAF: Self = Self(*b"traf");
    pub const TFHD: Self = Self(*b"tfhd");
    pub const TFDT: Self = Self(*b"tfdt");
    pub const TRUN: Self = Self(*b"trun");
    pub const SIDX: Self = Self(*b"sidx");
    pub const SSIX: Self = Self(*b"ssix");
    pub const PRFT: Self = Self(*b"prft");
    pub const MFRA: Self = Self(*b"mfra");
    pub const TFRA: Self = Self(*b"tfra");
    pub const MFRO: Self = Self(*b"mfro");
    pub const EMSG: Self = Self(*b"emsg");
    pub const UDTA: Self = Self(*b"udta");
    pub const CPRT: Self = Self(*b"cprt");

    // Track reference types & sample grouping types
    pub const CDSC: Self = Self(*b"cdsc");
    pub const AUXL: Self = Self(*b"auxl");
    pub const MSRC: Self = Self(*b"msrc");
    pub const STER: Self = Self(*b"ster");
    pub const SYNC: Self = Self(*b"sync");
    pub const DPND: Self = Self(*b"dpnd");
    pub const SUBT: Self = Self(*b"subt");
    pub const ROLL: Self = Self(*b"roll");
    /// Stream access point sample group.
    pub const SAP: Self = Self(*b"sap ");
    pub const ESGH: Self = Self(*b"esgh");
    pub const PASR: Self = Self(*b"pasr");
    pub const CASG: Self = Self(*b"casg");
    pub const ILCE: Self = Self(*b"ilce");

    // Sample table boxes
    pub const STSD: Self = Self(*b"stsd");
    pub const STTS: Self = Self(*b"stts");
    pub const CTTS: Self = Self(*b"ctts");
    pub const STSC: Self = Self(*b"stsc");
    pub const STSZ: Self = Self(*b"stsz");
    pub const STZ2: Self = Self(*b"stz2");
    pub const STCO: Self = Self(*b"stco");
    pub const CO64: Self = Self(*b"co64");
    pub const STSS: Self = Self(*b"stss");
    pub const SDTP: Self = Self(*b"sdtp");
    pub const SBGP: Self = Self(*b"sbgp");
    pub const CSGP: Self = Self(*b"csgp");
    pub const SGPD: Self = Self(*b"sgpd");

    // Sample entry formats
    pub const AVC1: Self = Self(*b"avc1");
    pub const AVC3: Self = Self(*b"avc3");
    pub const HVC1: Self = Self(*b"hvc1");
    pub const HEV1: Self = Self(*b"hev1");
    pub const VVC1: Self = Self(*b"vvc1");
    pub const VVI1: Self = Self(*b"vvi1");
    pub const AV01: Self = Self(*b"av01");
    /// Out-of-band AV2 entry and the file brand for both AV2 entry flavours.
    pub const AV02: Self = Self(*b"av02");
    pub const AU02: Self = Self(*b"au02");
    pub const VP08: Self = Self(*b"vp08");
    pub const VP09: Self = Self(*b"vp09");
    pub const MP4A: Self = Self(*b"mp4a");
    pub const AC_3: Self = Self(*b"ac-3");
    pub const DAC3: Self = Self(*b"dac3");
    pub const EC_3: Self = Self(*b"ec-3");
    pub const DEC3: Self = Self(*b"dec3");
    pub const APCO: Self = Self(*b"apco");
    pub const APCS: Self = Self(*b"apcs");
    pub const APCN: Self = Self(*b"apcn");
    pub const APCH: Self = Self(*b"apch");
    pub const AP4H: Self = Self(*b"ap4h");
    pub const AP4X: Self = Self(*b"ap4x");
    pub const ALMO: Self = Self(*b"almo");
    pub const GLBL: Self = Self(*b"glbl");
    pub const OPUS: Self = Self(*b"Opus");
    pub const ENCV: Self = Self(*b"encv");
    pub const ENCA: Self = Self(*b"enca");
    pub const WVTT: Self = Self(*b"wvtt");
    pub const VTTC: Self = Self(*b"vttc");
    pub const VTTE: Self = Self(*b"vtte");
    pub const VTT_C: Self = Self(*b"vttC");
    pub const PAYL: Self = Self(*b"payl");
    pub const IDEN: Self = Self(*b"iden");
    pub const STTG: Self = Self(*b"sttg");
    pub const CTIM: Self = Self(*b"ctim");
    pub const STPP: Self = Self(*b"stpp");
    pub const MIME: Self = Self(*b"mime");

    // Codec configuration & visual/audio auxiliary child boxes
    pub const AVCC: Self = Self(*b"avcC");
    pub const HVCC: Self = Self(*b"hvcC");
    pub const VVCC: Self = Self(*b"vvcC");
    pub const AV1C: Self = Self(*b"av1C");
    pub const AV2C: Self = Self(*b"av2C");
    pub const AU2C: Self = Self(*b"au2C");
    pub const VPCC: Self = Self(*b"vpcC");
    pub const WAVE: Self = Self(*b"wave");
    pub const ESDS: Self = Self(*b"esds");
    pub const DOPS: Self = Self(*b"dOps");
    pub const PASP: Self = Self(*b"pasp");
    pub const PIXI: Self = Self(*b"pixi");
    pub const BTRT: Self = Self(*b"btrt");
    pub const COLR: Self = Self(*b"colr");
    pub const CLAP: Self = Self(*b"clap");
    pub const CLLI: Self = Self(*b"clli");
    pub const MDCV: Self = Self(*b"mdcv");
    pub const FIEL: Self = Self(*b"fiel");
    pub const SRAT: Self = Self(*b"srat");
    pub const CHNL: Self = Self(*b"chnl");
    pub const NCLX: Self = Self(*b"nclx");
    pub const NCLC: Self = Self(*b"nclc");
    pub const RICC: Self = Self(*b"rICC");
    pub const PROF: Self = Self(*b"prof");

    // CENC / protection boxes (ISO/IEC 23001-7 & 14496-12 §8.12)
    pub const PSSH: Self = Self(*b"pssh");
    pub const SINF: Self = Self(*b"sinf");
    pub const FRMA: Self = Self(*b"frma");
    pub const SCHM: Self = Self(*b"schm");
    pub const SCHI: Self = Self(*b"schi");
    pub const TENC: Self = Self(*b"tenc");
    pub const SENC: Self = Self(*b"senc");
    pub const SAIZ: Self = Self(*b"saiz");
    pub const SAIO: Self = Self(*b"saio");
    pub const CENC: Self = Self(*b"cenc");
    pub const CBCS: Self = Self(*b"cbcs");
    pub const CBC1: Self = Self(*b"cbc1");
    pub const CENS: Self = Self(*b"cens");

    // Handler types
    pub const VIDE: Self = Self(*b"vide");
    pub const AUXV: Self = Self(*b"auxv");
    pub const SOUN: Self = Self(*b"soun");
    pub const HINT: Self = Self(*b"hint");
    pub const META: Self = Self(*b"meta");
    pub const SBTL: Self = Self(*b"sbtl");
    pub const TEXT: Self = Self(*b"text");

    // Common brands
    pub const ISOM: Self = Self(*b"isom");
    pub const ISO2: Self = Self(*b"iso2");
    pub const ISO5: Self = Self(*b"iso5");
    pub const ISO6: Self = Self(*b"iso6");
    pub const MP41: Self = Self(*b"mp41");
    pub const MP42: Self = Self(*b"mp42");
    pub const CMFC: Self = Self(*b"cmfc");
    pub const CMF2: Self = Self(*b"cmf2");
    pub const CMFF: Self = Self(*b"cmff");
    pub const CMFL: Self = Self(*b"cmfl");
    pub const CMFS: Self = Self(*b"cmfs");
    pub const DASH: Self = Self(*b"dash");
    pub const MSDH: Self = Self(*b"msdh");
    pub const MSIX: Self = Self(*b"msix");
    pub const QT: Self = Self(*b"qt  ");
}

impl From<[u8; 4]> for FourCC {
    #[inline]
    fn from(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }
}

impl From<FourCC> for [u8; 4] {
    #[inline]
    fn from(value: FourCC) -> Self {
        value.0
    }
}

impl fmt::Display for FourCC {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            // Safe because all bytes are printable ASCII.
            let s = std::str::from_utf8(&self.0).unwrap_or("????");
            f.write_str(s)
        } else {
            write!(
                f,
                "0x{:02x}{:02x}{:02x}{:02x}",
                self.0[0], self.0[1], self.0[2], self.0[3]
            )
        }
    }
}

impl fmt::Debug for FourCC {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FourCC({self})")
    }
}

impl InspectLabel for FourCC {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(self.to_string()))
    }
}
