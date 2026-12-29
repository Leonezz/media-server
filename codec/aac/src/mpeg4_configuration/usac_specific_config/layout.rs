//! Channel order is determined by the configuration, not by the number of
//! channels alone. A dual-mono stream, for example, contains two SCEs.
use super::{ElementType, LayoutIndex, Speaker};
use crate::errors::{AACCodecError, AACCodecResult};
use wire_codec::{BitCursor, BitWrite, EscapedValueWidths, WireSchema};

const CHANNEL_COUNT: EscapedValueWidths = EscapedValueWidths::try_new(5, 8, 16).unwrap();
const SPEAKER_BITS: u32 = 5;

enum Group {
    Single(Speaker),
    Pair(Speaker, Speaker),
    Lfe(Speaker),
    Unassigned,
}

impl Group {
    fn kind(&self) -> ElementType {
        match self {
            Self::Pair(..) => ElementType::Pair,
            Self::Single(_) | Self::Unassigned => ElementType::Single,
            Self::Lfe(_) => ElementType::Lfe,
        }
    }
}

impl LayoutIndex {
    // Table 73. One source for the element order and the speaker mapping.
    fn groups(self) -> &'static [Group] {
        use Group::{Lfe as Low, Pair as P, Single as S, Unassigned};
        use Speaker::*;
        match self {
            Self::Explicit => &[],
            Self::Mono => &[S(FrontCenter)],
            Self::Stereo => &[P(FrontLeft, FrontRight)],
            Self::ThreeFront => &[S(FrontCenter), P(FrontLeft, FrontRight)],
            Self::ThreeFrontRearCenter => {
                &[S(FrontCenter), P(FrontLeft, FrontRight), S(BackCenter)]
            }
            Self::Surround5 => &[
                S(FrontCenter),
                P(FrontLeft, FrontRight),
                P(SurroundLeft, SurroundRight),
            ],
            Self::Surround51 => &[
                S(FrontCenter),
                P(FrontLeft, FrontRight),
                P(SurroundLeft, SurroundRight),
                Low(Lfe),
            ],
            Self::Wide71 => &[
                S(FrontCenter),
                P(FrontLeftCenter, FrontRightCenter),
                P(FrontLeft, FrontRight),
                P(SurroundLeft, SurroundRight),
                Low(Lfe),
            ],
            Self::DualMono => &[Unassigned, Unassigned],
            Self::StereoRearCenter => &[P(FrontLeft, FrontRight), S(BackCenter)],
            Self::Quad => &[P(FrontLeft, FrontRight), P(SurroundLeft, SurroundRight)],
            Self::Surround61 => &[
                S(FrontCenter),
                P(FrontLeft, FrontRight),
                P(SurroundLeft, SurroundRight),
                S(BackCenter),
                Low(Lfe),
            ],
            Self::Surround71 => &[
                S(FrontCenter),
                P(FrontLeft, FrontRight),
                P(SurroundLeft, SurroundRight),
                P(BackLeft, BackRight),
                Low(Lfe),
            ],
            Self::Surround222 => &[
                S(FrontCenter),
                P(FrontLeftCenter, FrontRightCenter),
                P(FrontLeft, FrontRight),
                P(SideLeft, SideRight),
                P(BackLeft, BackRight),
                S(BackCenter),
                Low(Lfe),
                Low(Lfe2),
                S(TopFrontCenter),
                P(TopFrontLeft, TopFrontRight),
                P(TopSideLeft, TopSideRight),
                S(TopCenter),
                P(TopBackLeft, TopBackRight),
                S(TopBackCenter),
                S(BottomFrontCenter),
                P(BottomFrontLeft, BottomFrontRight),
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 8", semantics = "6.1.4")]
#[wire_transient(num_out_channels, doc = "Number of explicitly mapped channels.")]
#[wire_scope(channel, doc = "A speaker position in channel order.")]
pub struct ChannelConfig {
    /// Explicit assignment in bitstream order. Unassigned channels can follow.
    #[wire(values = Speaker)]
    bs_output_channel_pos: Vec<Speaker>,
}

impl ChannelConfig {
    pub fn speakers(&self) -> &[Speaker] {
        &self.bs_output_channel_pos
    }

    pub(super) fn read(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        let f = &Self::F;
        let count = b.escaped_value(f.num_out_channels, CHANNEL_COUNT)?;
        if count > 1 << SPEAKER_BITS {
            return Err(b.field_error(
                f.num_out_channels,
                AACCodecError::InvalidSyntax("too many USAC speaker positions"),
            ));
        }
        let mut positions = Vec::with_capacity(count as usize);
        for i in 0..count {
            let speaker = b.scope_indexed(f.channel, i, |b| {
                b.try_map_bits(f.bs_output_channel_pos, SPEAKER_BITS, |v| {
                    let speaker = Speaker::try_from(v as u8)?;
                    if positions.contains(&speaker) {
                        return Err(AACCodecError::InvalidSyntax(
                            "duplicate USAC speaker position",
                        ));
                    }
                    Ok(speaker)
                })
            })?;
            positions.push(speaker);
        }
        Ok(Self {
            bs_output_channel_pos: positions,
        })
    }

    fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_escaped_value(CHANNEL_COUNT, self.speakers().len() as u32)?;
        for &speaker in self.speakers() {
            w.write_bits(SPEAKER_BITS, u8::from(speaker).into())?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    Predefined(LayoutIndex),
    Explicit(ChannelConfig),
}

impl Layout {
    pub fn index(&self) -> LayoutIndex {
        match self {
            Self::Predefined(index) => *index,
            Self::Explicit(_) => LayoutIndex::Explicit,
        }
    }

    pub fn channels(&self) -> u8 {
        match self {
            Self::Predefined(index) => index.groups().iter().map(|g| g.kind().channels()).sum(),
            Self::Explicit(config) => config.speakers().len() as u8,
        }
    }

    /// Dual mono and channels with no signalled mapping have no speaker.
    pub fn speaker(&self, mut channel: usize) -> Option<Speaker> {
        match self {
            Self::Explicit(config) => config.speakers().get(channel).copied(),
            Self::Predefined(index) => {
                for group in index.groups() {
                    match (group, channel) {
                        (Group::Single(s) | Group::Lfe(s) | Group::Pair(s, _), 0)
                        | (Group::Pair(_, s), 1) => return Some(*s),
                        (Group::Unassigned, 0) => return None,
                        _ => channel -= usize::from(group.kind().channels()),
                    }
                }
                None
            }
        }
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        match self {
            Self::Predefined(_) => 0,
            Self::Explicit(config) => {
                config.bs_output_channel_pos.capacity() * size_of::<Speaker>()
            }
        }
    }

    pub(super) fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bits(5, u8::from(self.index()).into())?;
        if let Self::Explicit(config) = self {
            config.write(w)?;
        }
        Ok(())
    }
}

/// Tracks only the channel elements. Extensions may be interleaved.
pub(super) struct ChannelOrder<'a> {
    layout: &'a Layout,
    groups: usize,
    channels: usize,
}

impl<'a> ChannelOrder<'a> {
    pub(super) fn new(layout: &'a Layout) -> Self {
        Self {
            layout,
            groups: 0,
            channels: 0,
        }
    }

    pub(super) fn accept(&mut self, kind: ElementType) -> AACCodecResult<()> {
        if kind == ElementType::Extension {
            return Ok(());
        }
        let end = self.channels + usize::from(kind.channels());
        match self.layout {
            Layout::Predefined(index) => {
                if index.groups().get(self.groups).map(Group::kind) != Some(kind) {
                    return Err(AACCodecError::InvalidSyntax(
                        "USAC element disagrees with channel layout",
                    ));
                }
            }
            Layout::Explicit(config) => {
                for &speaker in config.speakers().iter().take(end).skip(self.channels) {
                    if matches!(speaker, Speaker::Lfe | Speaker::Lfe2) != (kind == ElementType::Lfe)
                    {
                        return Err(AACCodecError::InvalidSyntax(
                            "USAC LFE speaker and channel disagree",
                        ));
                    }
                }
            }
        }
        self.groups += 1;
        self.channels = end;
        Ok(())
    }

    pub(super) fn finish(&self) -> AACCodecResult<()> {
        // 6.1.4 allows additional channels without an assigned speaker.
        if self.channels == 0 || self.channels < usize::from(self.layout.channels()) {
            return Err(AACCodecError::InvalidSyntax(
                "missing USAC channel elements",
            ));
        }
        Ok(())
    }
}
