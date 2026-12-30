//! AV2-ISOBMFF §3.5.1.1 alpha-video declarations. The reference direction
//! is from the auxiliary track to each colour track. Track indices here
//! always refer to the owning MovieBox, not to tkhd.track_ID.

use std::collections::{HashMap, HashSet};

use wire_codec::WireDecode;

use super::{
    Av2PixelInformationBox, Av2SampleEntryKind, HandlerType, MediaHeaderVariant, MovieBox,
    PixelChannelId, SampleEntry, TrackBox,
};
use crate::fourcc::FourCC;

// A small group referenced by many tracks can expand to a quadratic
// number of links. Bound the work and both directions of the index.
const MAX_TARGET_VISITS: usize = 1 << 18;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Av2AlphaRole {
    Auxiliary,
    Colour,
}

/// First reason a declaration cannot establish a unique association.
/// Description indices are one based, as in stsd.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Av2AlphaIssue {
    Handler,
    MediaHeader,
    TrackId,
    MissingPixels { description: u32 },
    InvalidDescription { description: u32 },
    MissingChannel { description: u32 },
    ConflictingChannels { description: u32 },
    MissingReference,
    UnsupportedReference,
    DuplicateReference,
    MissingTarget { id: u32 },
    AmbiguousTarget { id: u32 },
    InvalidTarget { id: u32 },
    MultipleSources,
    InvalidSource,
    ExpansionLimit,
}

/// Includes incomplete declarations so a caller cannot accidentally
/// present a known colour track alone when its alpha is malformed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av2AlphaBinding {
    pub role: Av2AlphaRole,
    pub related_tracks: Vec<usize>,
    pub issue: Option<Av2AlphaIssue>,
}

impl Av2AlphaBinding {
    fn new(role: Av2AlphaRole) -> Self {
        Self {
            role,
            related_tracks: Vec::new(),
            issue: None,
        }
    }

    fn reject(&mut self, issue: Av2AlphaIssue) {
        self.issue.get_or_insert(issue);
    }
}

/// Structural associations only. No assumptions about sample timing,
/// edit lists, decoder support or cross-track picture synchronisation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Av2AlphaInventory {
    tracks: HashMap<usize, Av2AlphaBinding>,
}

impl Av2AlphaInventory {
    pub fn get(&self, track_index: usize) -> Option<&Av2AlphaBinding> {
        self.tracks.get(&track_index)
    }

    fn colour(&mut self, index: usize) -> &mut Av2AlphaBinding {
        self.tracks
            .entry(index)
            .or_insert_with(|| Av2AlphaBinding::new(Av2AlphaRole::Colour))
    }

    fn reject_expansion(&mut self, movie: &MovieBox) {
        for (index, track) in movie.tracks.iter().enumerate() {
            if track.mdia.hdlr.handler_type == HandlerType::Video {
                self.colour(index).reject(Av2AlphaIssue::ExpansionLimit);
            }
        }
        for binding in self.tracks.values_mut() {
            binding.reject(Av2AlphaIssue::ExpansionLimit);
        }
    }

    fn check_sources(&mut self) {
        // A single auxiliary source may describe multiple colour tracks.
        // The inverse is prohibited, including overlap after group expansion.
        let mut conflicts = Vec::new();
        for colour in self.tracks.values_mut() {
            if colour.role == Av2AlphaRole::Colour && colour.related_tracks.len() > 1 {
                colour.reject(Av2AlphaIssue::MultipleSources);
                conflicts.extend_from_slice(&colour.related_tracks);
            }
        }
        for index in conflicts {
            if let Some(source) = self.tracks.get_mut(&index) {
                source.reject(Av2AlphaIssue::MultipleSources);
            }
        }
        let invalid = self
            .tracks
            .values()
            .filter(|b| b.role == Av2AlphaRole::Auxiliary && b.issue.is_some())
            .flat_map(|b| b.related_tracks.iter().copied())
            .collect::<Vec<_>>();
        for index in invalid {
            self.colour(index).reject(Av2AlphaIssue::InvalidSource);
        }
    }
}

impl SampleEntry {
    /// Also recognizes a damaged description with an unambiguous FourCC
    /// and a protected description via its original format.
    pub fn av2_kind(&self) -> Option<Av2SampleEntryKind> {
        let format = match self {
            Self::Encrypted { sinf, .. } => sinf.frma.data_format,
            _ => self.format(),
        };
        Av2SampleEntryKind::from_fourcc(format)
    }
}

#[derive(Default)]
struct Channels {
    alpha: bool,
    depth: bool,
    colour: bool,
}

impl Channels {
    fn read(pixi: &Av2PixelInformationBox) -> Self {
        let mut result = Self::default();
        for channel in pixi.channels() {
            result.alpha |= channel.channel_idc == PixelChannelId::Alpha;
            result.depth |= channel.channel_idc == PixelChannelId::Depth;
            result.colour |= channel.channel_idc.is_colour();
        }
        result
    }

    fn from_entry(entry: &SampleEntry, description: u32) -> Result<Self, Av2AlphaIssue> {
        let invalid = Av2AlphaIssue::InvalidDescription { description };
        let missing = Av2AlphaIssue::MissingPixels { description };
        match entry {
            SampleEntry::PreservedAv2(source) => Self::from_entry(source.entry(), description),
            SampleEntry::Av2 { pixi, .. } => pixi.as_ref().map(Self::read).ok_or(missing),
            SampleEntry::Encrypted { children, .. } => {
                // CENC protects samples. Direct child properties remain
                // visible and must not be discarded along with the key.
                let mut pixels = children
                    .iter()
                    .filter(|b| b.header.box_type == FourCC::PIXI);
                let raw = pixels.next().ok_or(missing)?;
                if pixels.next().is_some() {
                    return Err(invalid);
                }
                let pixi = Av2PixelInformationBox::decode_exact(raw.payload.clone())
                    .map_err(|_| invalid)?;
                Ok(Self::read(&pixi))
            }
            _ => Err(invalid),
        }
    }
}

fn auxiliary(track: &TrackBox) -> Option<Av2AlphaBinding> {
    let mut binding = Av2AlphaBinding::new(Av2AlphaRole::Auxiliary);
    let mut identified = false;
    let mut unresolved = false;
    for (index, entry) in track.mdia.minf.stbl.stsd.entries.iter().enumerate() {
        if entry.av2_kind().is_none() {
            continue;
        }
        let description = index as u32 + 1;
        match Channels::from_entry(entry, description) {
            Ok(channels) if channels.alpha => {
                identified = true;
                if channels.depth || channels.colour {
                    binding.reject(Av2AlphaIssue::ConflictingChannels { description });
                }
            }
            Ok(channels) => {
                unresolved |= !channels.depth && !channels.colour;
                binding.reject(Av2AlphaIssue::MissingChannel { description });
            }
            Err(issue) => {
                unresolved = true;
                binding.reject(issue);
            }
        }
    }
    let is_auxiliary = track.mdia.hdlr.handler_type == HandlerType::AuxiliaryVideo;
    // auxv alone may be depth or other auxiliary data. Where a link
    // exists but the direct property is absent, protect the target and
    // report the uncertainty instead of asserting an opaque picture.
    if !identified && !(is_auxiliary && unresolved && references(track).next().is_some()) {
        return None;
    }
    if !is_auxiliary {
        binding.reject(Av2AlphaIssue::Handler);
    } else if track
        .mdia
        .minf
        .media_header
        .as_ref()
        .is_some_and(|h| !matches!(h, MediaHeaderVariant::Video(_)))
    {
        binding.reject(Av2AlphaIssue::MediaHeader);
    }
    Some(binding)
}

fn references(track: &TrackBox) -> impl Iterator<Item = &super::TrackReferenceTypeBox> {
    track
        .tref
        .iter()
        .flat_map(|r| &r.references)
        .filter(|r| matches!(r.reference_type, FourCC::CDSC | FourCC::AUXL))
}

#[derive(Default)]
struct Address {
    direct: Vec<usize>,
    group: Vec<usize>,
    kind: Option<(FourCC, Option<[u8; 16]>)>,
    conflict: bool,
}

fn addresses(movie: &MovieBox) -> HashMap<u32, Address> {
    let mut addresses = HashMap::<u32, Address>::new();
    for (index, track) in movie.tracks.iter().enumerate() {
        addresses
            .entry(track.tkhd.track_id)
            .or_default()
            .direct
            .push(index);
        for group in track
            .trgr
            .iter()
            .flat_map(|g| &g.groups)
            .filter(|g| g.referenceable)
        {
            let entry = addresses.entry(group.track_group_id).or_default();
            let kind = (group.track_group_type, group.user_type);
            entry.conflict |= *entry.kind.get_or_insert(kind) != kind;
            entry.group.push(index);
        }
    }
    addresses
}

impl Address {
    fn ambiguous(&self) -> bool {
        self.conflict || self.direct.len() > 1 || !self.direct.is_empty() && !self.group.is_empty()
    }
}

impl MovieBox {
    /// Resolve direct IDs and referenceable group IDs per ISO/IEC 14496-12
    /// §8.3.3.3. A direct reference plus a group containing the same track
    /// still establishes one link, unlike two independent alpha sources.
    pub fn av2_alpha(&self) -> Av2AlphaInventory {
        let mut result = Av2AlphaInventory::default();
        let mut sources = Vec::new();
        for (index, track) in self.tracks.iter().enumerate() {
            if let Some(binding) = auxiliary(track) {
                result.tracks.insert(index, binding);
                sources.push(index);
            }
        }
        if sources.is_empty() {
            return result;
        }
        let addresses = addresses(self);
        let mut left = MAX_TARGET_VISITS;
        for index in sources {
            let track = &self.tracks[index];
            let mut source = result
                .tracks
                .remove(&index)
                .expect("identified alpha source");
            let track_id = track.tkhd.track_id;
            if track_id == 0 || addresses[&track_id].ambiguous() {
                source.reject(Av2AlphaIssue::TrackId);
            }
            let mut seen = HashSet::new();
            let mut targets = HashSet::new();
            let mut cdsc = false;
            for reference in references(track) {
                if reference.reference_type != FourCC::CDSC {
                    // auxl is a generic auxiliary reference. It cannot
                    // establish the AV2-specific link by itself.
                    source.reject(Av2AlphaIssue::UnsupportedReference);
                } else if std::mem::replace(&mut cdsc, true) {
                    source.reject(Av2AlphaIssue::DuplicateReference);
                }
                for &id in &reference.track_ids {
                    if !seen.insert((reference.reference_type, id)) {
                        source.reject(Av2AlphaIssue::DuplicateReference);
                        continue;
                    }
                    let Some(address) = addresses.get(&id).filter(|_| id != 0) else {
                        source.reject(Av2AlphaIssue::MissingTarget { id });
                        continue;
                    };
                    if address.ambiguous() {
                        source.reject(Av2AlphaIssue::AmbiguousTarget { id });
                    }
                    for &target in address.direct.iter().chain(&address.group) {
                        let Some(remaining) = left.checked_sub(1) else {
                            result.tracks.insert(index, source);
                            result.reject_expansion(self);
                            return result;
                        };
                        left = remaining;
                        if target == index
                            || self.tracks[target].mdia.hdlr.handler_type != HandlerType::Video
                            || result
                                .get(target)
                                .is_some_and(|b| b.role == Av2AlphaRole::Auxiliary)
                        {
                            source.reject(Av2AlphaIssue::InvalidTarget { id });
                        } else if targets.insert(target) {
                            source.related_tracks.push(target);
                            result.colour(target).related_tracks.push(index);
                        }
                    }
                }
            }
            if !cdsc || source.related_tracks.is_empty() {
                source.reject(Av2AlphaIssue::MissingReference);
            }
            result.tracks.insert(index, source);
        }
        result.check_sources();
        result
    }
}
