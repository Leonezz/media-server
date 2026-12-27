//! AC-3 bitstream order and Enhanced AC-3 speaker assignments. Available
//! without an inverse transform so that inventory and PCM use one mapping.
use crate::Ac3Error;
use std::borrow::Cow;
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError};

/// Interleaved PCM order. The two programmes in 1+1 mode are not a stereo pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Channel {
    DualMono1,
    DualMono2,
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    BackLeft,
    BackRight,
    FrontLeftOfCenter,
    FrontRightOfCenter,
    BackCenter,
    SideLeft,
    SideRight,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    WideLeft,
    WideRight,
    SurroundDirectLeft,
    SurroundDirectRight,
    LowFrequency2,
    TopSideLeft,
    TopSideRight,
}

impl Channel {
    /// Coded speaker abbreviations in Tables 4.3 and E.1.4.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::DualMono1 => "Ch1",
            Self::DualMono2 => "Ch2",
            Self::FrontLeft => "L",
            Self::FrontRight => "R",
            Self::FrontCenter => "C",
            Self::LowFrequency => "LFE",
            Self::BackLeft => "Lrs",
            Self::BackRight => "Rrs",
            Self::FrontLeftOfCenter => "Lc",
            Self::FrontRightOfCenter => "Rc",
            Self::BackCenter => "Cs",
            Self::SideLeft => "Ls",
            Self::SideRight => "Rs",
            Self::TopCenter => "Ts",
            Self::TopFrontLeft => "Vhl",
            Self::TopFrontCenter => "Vhc",
            Self::TopFrontRight => "Vhr",
            Self::WideLeft => "Lw",
            Self::WideRight => "Rw",
            Self::SurroundDirectLeft => "Lsd",
            Self::SurroundDirectRight => "Rsd",
            Self::LowFrequency2 => "LFE2",
            Self::TopSideLeft => "Lts",
            Self::TopSideRight => "Rts",
        }
    }
}

/// Table 4.3. This ordering also applies to a dependent stream that has
/// no custom map (E.1.3.1.7).
const BED: [&[Channel]; 8] = {
    use Channel::*;
    [
        &[DualMono1, DualMono2],
        &[FrontCenter],
        &[FrontLeft, FrontRight],
        &[FrontLeft, FrontCenter, FrontRight],
        &[FrontLeft, FrontRight, BackCenter],
        &[FrontLeft, FrontCenter, FrontRight, BackCenter],
        &[FrontLeft, FrontRight, SideLeft, SideRight],
        &[FrontLeft, FrontCenter, FrontRight, SideLeft, SideRight],
    ]
};

pub(crate) const fn channel_count(acmod: u8, lfeon: bool) -> u8 {
    BED[acmod as usize].len() as u8 + lfeon as u8
}

pub(crate) fn coded_order(acmod: u8, lfeon: bool, custom: Option<Eac3ChannelMap>) -> Vec<Channel> {
    if let Some(map) = custom {
        return map.channels().collect();
    }
    let mut channels = BED[acmod as usize].to_vec();
    if lfeon {
        channels.push(Channel::LowFrequency);
    }
    channels
}

/// E.1.4 in transmission order, paired with the corresponding mask in
/// F.6.1. A channel pair occupies one bit but two adjacent coded slots.
/// Lts/Rts have no bit in the nine-bit dec3 field.
const LOCATIONS: [(&[Channel], u16); u16::BITS as usize] = {
    use Channel::*;
    [
        (&[FrontLeft], 0),
        (&[FrontCenter], 0),
        (&[FrontRight], 0),
        (&[SideLeft], 0),
        (&[SideRight], 0),
        (&[FrontLeftOfCenter, FrontRightOfCenter], 1 << 0),
        (&[BackLeft, BackRight], 1 << 1),
        (&[BackCenter], 1 << 2),
        (&[TopCenter], 1 << 3),
        (&[SurroundDirectLeft, SurroundDirectRight], 1 << 4),
        (&[WideLeft, WideRight], 1 << 5),
        (&[TopFrontLeft, TopFrontRight], 1 << 6),
        (&[TopFrontCenter], 1 << 7),
        (&[TopSideLeft, TopSideRight], 0),
        (&[LowFrequency2], 1 << 8),
        (&[LowFrequency], 0),
    ]
};

/// The transmitted E.1.3.1.8 map, validated against the coded channel count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Eac3ChannelMap(u16);

impl Eac3ChannelMap {
    pub(crate) fn try_new(bits: u16, expected: u8) -> Result<Self, Ac3Error> {
        let map = Self(bits);
        let actual = map.channels().count() as u8;
        if actual != expected {
            return Err(Ac3Error::ChannelMap {
                map: bits,
                actual,
                expected,
            });
        }
        Ok(map)
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    fn locations(self) -> impl Iterator<Item = (&'static [Channel], u16)> {
        const FIRST: u16 = 1 << (u16::BITS - 1);
        LOCATIONS
            .into_iter()
            .enumerate()
            .filter_map(move |(i, location)| (self.0 & (FIRST >> i) != 0).then_some(location))
    }

    /// The first location corresponds to the first coded channel, before
    /// reordering the decoded samples into PCM order.
    pub fn channels(self) -> impl Iterator<Item = Channel> {
        self.locations()
            .flat_map(|(channels, _)| channels.iter().copied())
    }
}

/// Additional speaker locations declared in EC3SpecificBox (F.6.2.13).
/// This set cannot identify the source substream or a replacement channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eac3ChannelLocations(u16);

impl Eac3ChannelLocations {
    pub(crate) const WIDTH: u32 = 9;

    pub(crate) fn read(b: &mut impl BitCursor, field: FieldSpec) -> Result<Self, WireCodecError> {
        b.try_map_bits(field, Self::WIDTH, |bits| Ok(Self(bits as u16)))
    }

    pub(crate) fn from_maps(maps: impl Iterator<Item = Eac3ChannelMap>) -> Self {
        Self(
            maps.flat_map(Eac3ChannelMap::locations)
                .fold(0, |mask, (_, bit)| mask | bit),
        )
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    pub fn channels(self) -> impl Iterator<Item = Channel> {
        LOCATIONS
            .into_iter()
            .filter(move |(_, bit)| self.0 & bit != 0)
            .flat_map(|(channels, _)| channels.iter().copied())
    }
}

fn labels(channels: impl Iterator<Item = Channel>) -> Option<Cow<'static, str>> {
    let names = channels.map(Channel::symbol).collect::<Vec<_>>();
    (!names.is_empty()).then(|| Cow::Owned(names.join(", ")))
}

impl InspectLabel for Eac3ChannelMap {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        labels(self.channels())
    }
}
impl InspectLabel for Eac3ChannelLocations {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        labels(self.channels())
    }
}
