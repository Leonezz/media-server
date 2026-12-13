use std::{borrow::Cow, fmt};

use wire_codec::InspectLabel;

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

    // Top-level & container boxes
    pub const FTYP: Self = Self(*b"ftyp");
    pub const STYP: Self = Self(*b"styp");
    pub const MOOV: Self = Self(*b"moov");
    pub const MDAT: Self = Self(*b"mdat");
    pub const FREE: Self = Self(*b"free");
    pub const SKIP: Self = Self(*b"skip");
    pub const UUID: Self = Self(*b"uuid");
    pub const MVHD: Self = Self(*b"mvhd");
    pub const TRAK: Self = Self(*b"trak");
    pub const TKHD: Self = Self(*b"tkhd");
    pub const EDTS: Self = Self(*b"edts");
    pub const ELST: Self = Self(*b"elst");
    pub const MDIA: Self = Self(*b"mdia");
    pub const MDHD: Self = Self(*b"mdhd");
    pub const HDLR: Self = Self(*b"hdlr");
    pub const MINF: Self = Self(*b"minf");
    pub const VMHD: Self = Self(*b"vmhd");
    pub const SMHD: Self = Self(*b"smhd");
    pub const DINF: Self = Self(*b"dinf");
    pub const STBL: Self = Self(*b"stbl");
    pub const MVEX: Self = Self(*b"mvex");
    pub const MEHD: Self = Self(*b"mehd");
    pub const TREX: Self = Self(*b"trex");
    pub const MOOF: Self = Self(*b"moof");
    pub const MFHD: Self = Self(*b"mfhd");
    pub const TRAF: Self = Self(*b"traf");
    pub const TFHD: Self = Self(*b"tfhd");
    pub const TFDT: Self = Self(*b"tfdt");
    pub const TRUN: Self = Self(*b"trun");
    pub const SIDX: Self = Self(*b"sidx");
    pub const MFRA: Self = Self(*b"mfra");
    pub const TFRA: Self = Self(*b"tfra");
    pub const MFRO: Self = Self(*b"mfro");
    pub const EMSG: Self = Self(*b"emsg");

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

    // Sample entry formats
    pub const AVC1: Self = Self(*b"avc1");
    pub const AVC3: Self = Self(*b"avc3");
    pub const HVC1: Self = Self(*b"hvc1");
    pub const HEV1: Self = Self(*b"hev1");
    pub const AV01: Self = Self(*b"av01");
    pub const VP08: Self = Self(*b"vp08");
    pub const VP09: Self = Self(*b"vp09");
    pub const MP4A: Self = Self(*b"mp4a");
    pub const OPUS: Self = Self(*b"Opus");

    // Codec configuration & auxiliary child boxes
    pub const AVCC: Self = Self(*b"avcC");
    pub const HVCC: Self = Self(*b"hvcC");
    pub const AV1C: Self = Self(*b"av1C");
    pub const VPCC: Self = Self(*b"vpcC");
    pub const ESDS: Self = Self(*b"esds");
    pub const DOPS: Self = Self(*b"dOps");
    pub const PASP: Self = Self(*b"pasp");
    pub const BTRT: Self = Self(*b"btrt");
    pub const COLR: Self = Self(*b"colr");

    // Handler types
    pub const VIDE: Self = Self(*b"vide");
    pub const SOUN: Self = Self(*b"soun");
    pub const HINT: Self = Self(*b"hint");
    pub const META: Self = Self(*b"meta");

    // Common brands
    pub const ISOM: Self = Self(*b"isom");
    pub const ISO2: Self = Self(*b"iso2");
    pub const ISO5: Self = Self(*b"iso5");
    pub const ISO6: Self = Self(*b"iso6");
    pub const MP41: Self = Self(*b"mp41");
    pub const MP42: Self = Self(*b"mp42");
    pub const CMFC: Self = Self(*b"cmfc");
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
