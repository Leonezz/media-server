use std::{fmt, str::FromStr};

use wire_codec::InspectLabel;

use crate::codec::h264::errors::RtpH264Error;

// RFC 6184 defines literal fmtp tokens. Numeric parsing would also accept
// spellings such as "+1" and "01" that the parameter grammar does not use.
macro_rules! packetization_modes {
    ($($(#[$attr:meta])* $mode:ident = $token:tt,)+) => {
        #[derive(Default, Debug, PartialEq, Eq, Clone, Copy, InspectLabel)]
        #[inspect(table = "rtp.h264.packetization_mode", spec = media_standards::RFC6184, clause = "8.1")]
        pub enum PacketizationMode {
            $(
                $(#[$attr])*
                #[inspect(value = $token)]
                $mode,
            )+
        }

        impl FromStr for PacketizationMode {
            type Err = RtpH264Error;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($token => Ok(Self::$mode),)+
                    _ => Err(RtpH264Error::UnknownPacketizationMode),
                }
            }
        }

        impl fmt::Display for PacketizationMode {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(match self {
                    $(Self::$mode => $token,)+
                })
            }
        }
    };
}

packetization_modes! {
    /// Single NAL unit mode. This mode also applies when the parameter is absent.
    #[default]
    SingleNalu = "0",
    /// Non-interleaved mode sends NAL units in decoding order.
    NonInterleaved = "1",
    /// Interleaved mode permits transmission order to differ from decoding order.
    Interleaved = "2",
}
