//! Marker assignments from ITU-T T.81, Table B.1. The FF prefix and
//! optional fill bytes are separate fields. FF 00 is only data in a scan.
use wire_codec::InspectLabel;

use crate::error::{JpegError, invalid};

pub(super) const PREFIX: u8 = 0xff;
pub(super) const STUFFING: u8 = 0x00;
const RST0: u8 = 0xd0;
const APP0: u8 = 0xe0;
pub(super) const RESTART_COUNT: u8 = 8;

/// A code in one of the assigned marker ranges, validated by Marker::try_from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkerCode<const FAMILY: u8>(u8);

impl<const FAMILY: u8> From<MarkerCode<FAMILY>> for u64 {
    fn from(code: MarkerCode<FAMILY>) -> Self {
        code.0.into()
    }
}

macro_rules! markers {
    ($( $name:ident = $code:tt => $doc:literal, )+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
        #[inspect(table = "jpeg.marker", spec = media_standards::T81_1992, clause = "Table B.1")]
        pub enum Marker {
            $(
                #[doc = $doc]
                #[inspect(value = $code)]
                $name,
            )+
            /// RST0 through RST7 delimit independently coded restart intervals.
            #[inspect(range = 0xd0..=0xd7)]
            Restart(MarkerCode<RST0>),
            /// Application-specific segment, APP0 through APP15.
            #[inspect(range = 0xe0..=0xef)]
            Application(MarkerCode<APP0>),
            /// Reserved for JPEG extensions.
            #[inspect(range = 0xf0..=0xfd, value = 0xc8, status = reserved)]
            Extension(MarkerCode<0xf0>),
            /// Reserved marker with no assigned segment syntax.
            #[inspect(range = 0x02..=0xbf, status = reserved)]
            Reserved(MarkerCode<0x02>),
        }

        impl TryFrom<u8> for Marker {
            type Error = JpegError;
            fn try_from(code:u8) -> Result<Self,Self::Error> {
                Ok(match code {
                    $($code => Self::$name,)+
                    RST0..=0xd7 => Self::Restart(MarkerCode(code)),
                    APP0..=0xef => Self::Application(MarkerCode(code)),
                    0xf0..=0xfd | 0xc8 => Self::Extension(MarkerCode(code)),
                    0x02..=0xbf => Self::Reserved(MarkerCode(code)),
                    STUFFING | PREFIX => return Err(invalid("marker",code)),
                })
            }
        }

        impl From<Marker> for u8 {
            fn from(code: Marker) -> Self {
                match code {
                    $(Marker::$name => $code,)+
                    Marker::Restart(v) => v.0,
                    Marker::Application(v) => v.0,
                    Marker::Extension(v) => v.0,
                    Marker::Reserved(v) => v.0,
                }
            }
        }
    }
}

markers! {
    Tem = 0x01 => "Temporary private use in arithmetic coding.",
    Sof0 = 0xc0 => "Baseline sequential DCT with Huffman coding.",
    Sof1 = 0xc1 => "Extended sequential DCT with Huffman coding.",
    Sof2 = 0xc2 => "Progressive DCT with Huffman coding.",
    Sof3 = 0xc3 => "Lossless process with Huffman coding.",
    Dht = 0xc4 => "Define Huffman tables.",
    Sof5 = 0xc5 => "Differential sequential DCT with Huffman coding.",
    Sof6 = 0xc6 => "Differential progressive DCT with Huffman coding.",
    Sof7 = 0xc7 => "Differential lossless process with Huffman coding.",
    Sof9 = 0xc9 => "Extended sequential DCT with arithmetic coding.",
    Sof10 = 0xca => "Progressive DCT with arithmetic coding.",
    Sof11 = 0xcb => "Lossless process with arithmetic coding.",
    Dac = 0xcc => "Define arithmetic coding conditioning.",
    Sof13 = 0xcd => "Differential sequential DCT with arithmetic coding.",
    Sof14 = 0xce => "Differential progressive DCT with arithmetic coding.",
    Sof15 = 0xcf => "Differential lossless process with arithmetic coding.",
    Soi = 0xd8 => "Start of image.",
    Eoi = 0xd9 => "End of image.",
    Sos = 0xda => "Start of scan.",
    Dqt = 0xdb => "Define quantization tables.",
    Dnl = 0xdc => "Define number of lines.",
    Dri = 0xdd => "Define restart interval.",
    Dhp = 0xde => "Define hierarchical progression.",
    Exp = 0xdf => "Expand reference components.",
    Com = 0xfe => "Comment.",
}

impl Marker {
    pub fn restart_number(self) -> Option<u8> {
        match self {
            Self::Restart(n) => Some(n.0 - RST0),
            _ => None,
        }
    }

    pub fn application_number(self) -> Option<u8> {
        match self {
            Self::Application(n) => Some(n.0 - APP0),
            _ => None,
        }
    }
}
