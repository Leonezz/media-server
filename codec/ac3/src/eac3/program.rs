//! Programme membership of a validated set of synchronous E-AC-3 frames.
//! See ETSI TS 102 366 V1.4.1, E.1.3.1.2 and E.2.8.2–4.
use super::{Eac3Frame, Eac3Packet, Eac3StreamType};
use crate::{Ac3Error, Channel, Eac3ChannelLocations, channel::coded_order};

/// A three-bit independent substream ID, scoped to a single track.
/// Dependent IDs restart at zero for each independent programme.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Eac3ProgramId(u8);

impl Eac3ProgramId {
    pub const PRIMARY: Self = Self(0);
    pub const COUNT: u8 = super::SUBSTREAM_COUNT;

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Eac3ProgramId {
    type Error = Ac3Error;
    fn try_from(id: u8) -> Result<Self, Self::Error> {
        if id < Self::COUNT {
            Ok(Self(id))
        } else {
            Err(Ac3Error::ProgramId {
                id,
                max: Self::COUNT - 1,
            })
        }
    }
}

impl From<Eac3ProgramId> for u8 {
    fn from(id: Eac3ProgramId) -> Self {
        id.get()
    }
}

/// Position of a syncframe in its current group. IDs on the wire are
/// three bits and a dependent ID is meaningful only within its parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameAddress {
    pub program: Eac3ProgramId,
    pub dependent: Option<u8>,
}

impl FrameAddress {
    pub(super) fn is_primary(self) -> bool {
        self.program == Eac3ProgramId::PRIMARY && self.dependent.is_none()
    }

    pub(super) fn resolve(kind: Eac3StreamType, id: u8, independent_count: u8) -> Option<Self> {
        Some(match kind {
            Eac3StreamType::Dependent => Self {
                program: Eac3ProgramId(independent_count.checked_sub(1)?),
                dependent: Some(id),
            },
            Eac3StreamType::Independent | Eac3StreamType::Converted => Self {
                program: Eac3ProgramId(id),
                dependent: None,
            },
        })
    }
}

/// One final speaker and its source inside a programme's synchronous group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eac3Route {
    pub channel: Channel,
    /// Zero for the independent frame and one plus the dependent ID otherwise.
    pub frame: usize,
    /// Index before the codec's channel reordering.
    pub coded_channel: usize,
}

/// A borrowed view of one independent programme and only its dependents.
/// The packet parser validated the same topology in every group.
#[derive(Clone, Copy, Debug)]
pub struct Eac3Program<'a> {
    packet: &'a Eac3Packet,
    group_size: usize,
    start: usize,
    count: usize,
}

impl Eac3Packet {
    pub fn programs(&self) -> impl Iterator<Item = Eac3Program<'_>> {
        let frames = self.frames();
        let size = frames[1..]
            .iter()
            .position(Eac3Frame::is_primary)
            .map_or(frames.len(), |i| i + 1);
        frames[..size]
            .chunk_by(|_, next| next.stream_type() == Eac3StreamType::Dependent)
            .scan(0, move |start, group| {
                let program = Eac3Program {
                    packet: self,
                    group_size: size,
                    start: *start,
                    count: group.len(),
                };
                *start += group.len();
                Some(program)
            })
    }

    pub fn program(&self, id: Eac3ProgramId) -> Result<Eac3Program<'_>, Ac3Error> {
        self.programs()
            .nth(usize::from(id.get()))
            .ok_or(Ac3Error::MissingProgram {
                id,
                available: self.independent_substreams(),
            })
    }
}

impl<'a> Eac3Program<'a> {
    pub fn id(self) -> Eac3ProgramId {
        Eac3ProgramId(self.independent().substream_id())
    }

    pub fn independent(self) -> &'a Eac3Frame {
        &self.packet.frames()[self.start]
    }

    /// The frame index in the packet at which this programme first begins.
    pub fn first_frame(self) -> usize {
        self.start
    }

    /// One slice per time interval, in transmission order, with the
    /// independent frame first. Frame indices are relative to the packet.
    pub fn groups(self) -> impl ExactSizeIterator<Item = (usize, &'a [Eac3Frame])> {
        self.packet
            .frames()
            .chunks_exact(self.group_size)
            .enumerate()
            .map(move |(i, frames)| {
                (
                    i * self.group_size + self.start,
                    &frames[self.start..self.start + self.count],
                )
            })
    }

    pub fn dependents(self) -> &'a [Eac3Frame] {
        &self.packet.frames()[self.start + 1..self.start + self.count]
    }

    pub(super) fn additional_locations(self) -> Eac3ChannelLocations {
        Eac3ChannelLocations::from_maps(self.dependents().iter().filter_map(|f| f.bsi().chanmap))
    }

    /// Select unique speakers in native PCM order. A dependent may
    /// replace an independent channel, but two competing dependent
    /// sources have no unambiguous output. Limit rendering to 16 channels
    /// per programme (E.2.8.2), without hiding any frames from inspection.
    pub fn routes(self) -> Result<Vec<Eac3Route>, Ac3Error> {
        const MAX_CHANNELS: usize = 16;
        let mut routes: Vec<Eac3Route> = Vec::new();
        let first = &self.packet.frames()[self.start..self.start + self.count];
        for (frame, stream) in first.iter().enumerate() {
            let bsi = stream.bsi();
            let channels = coded_order(bsi.acmod(), bsi.lfeon, bsi.chanmap);
            for (coded_channel, channel) in channels.into_iter().enumerate() {
                let route = Eac3Route {
                    channel,
                    frame,
                    coded_channel,
                };
                if let Some(old) = routes.iter_mut().find(|old| old.channel == channel) {
                    if old.frame != 0 {
                        return Err(Ac3Error::ConflictingChannel {
                            first: self.start + old.frame,
                            second: self.start + frame,
                            channel,
                        });
                    }
                    *old = route;
                } else {
                    if routes.len() == MAX_CHANNELS {
                        return Err(Ac3Error::ProgramChannels {
                            id: self.id(),
                            max: MAX_CHANNELS,
                        });
                    }
                    routes.push(route);
                }
            }
        }
        routes.sort_unstable_by_key(|route| route.channel);
        Ok(routes)
    }
}
