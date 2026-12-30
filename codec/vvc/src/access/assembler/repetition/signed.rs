//! H.274 §8.37 defines periods by verification system in AU decoding
//! order. The local layer targets in H.266 D.2.2 are separate from the
//! assignment of verification members. No cryptographic operation is done.
use super::{AuSei, PictureTargets, Source, bit};
use crate::{VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluType, VvcSyntax};
use codec_h26x::{VvcSeiMessages, VvcSignedContentSignal as Signal};
use std::collections::BTreeMap;

mod period;
use period::{Period, State};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VvcSignedContentAssociation {
    /// Incomplete history, projected, scoped or unreadable signalling.
    #[default]
    Unknown,
    /// A reserved initialization is ignored under §8.37.2.2.
    Ignored,
    /// Number of complete source AUs back to the initializer, including
    /// zero for this AU. This is structural evidence only, never a verdict.
    Declared { aus_ago: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcSignedContentUpdate {
    /// Index in the caller's complete AU, including other carrier layers.
    pub nal: usize,
    /// First logical payload byte in this NAL's RBSP.
    pub rbsp_offset: u32,
    pub signal: Signal,
    pub whole_picture: bool,
    pub association: VvcSignedContentAssociation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Event {
    source: Source,
    ordinal: Option<u32>,
    signal: Signal,
    layers: u64,
    whole: u64,
    association: VvcSignedContentAssociation,
    // Known independently of the period start: a first capture can
    // include a continuation DSCI with a definitive signing flag.
    signed_selection: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(super) struct Updates(Vec<Event>);

impl Updates {
    pub(super) fn heap_bytes(&self) -> usize {
        self.0.capacity() * size_of::<Event>()
    }
}

impl PictureTargets {
    pub(in crate::access) fn signed_content_updates(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> impl Iterator<Item = VvcSignedContentUpdate> + '_ {
        let mask = bit(layer);
        self.signed
            .0
            .iter()
            .filter(move |e| e.layers & mask != 0)
            .map(move |e| {
                let (nal, rbsp_offset) = e.source.location(physical);
                VvcSignedContentUpdate {
                    nal,
                    rbsp_offset,
                    signal: e.signal,
                    whole_picture: e.whole & mask != 0,
                    association: e.association,
                }
            })
    }
}

type Checked<T> = Result<T, (usize, VvcCodecError)>;

fn issue(index: usize, reason: &'static str) -> (usize, VvcCodecError) {
    (index, VvcCodecError::picture(reason))
}

// Only 8-bit IDs which have actually occurred have entries. Neither
// URI, UUID, signature nor any previous NAL is retained across AUs.
#[derive(Clone, Default)]
pub(super) struct History {
    periods: BTreeMap<u8, State>,
    anchor: bool,
    incomplete: bool,
}

#[derive(Clone, Copy)]
struct Picture {
    first: usize,
    last: usize,
    inferred: Option<u16>,
}

// Evidence available only after validating the PU boundaries. An external
// extraction boundary can lack the SPS needed for MaxNumSubLrs.
struct Current {
    pictures: BTreeMap<u8, Picture>,
    invalid_selection: u64,
    invalid_verification: bool,
    inclusion: usize,
    eob: Option<usize>,
    starts: bool,
    refresh: bool,
}

impl Current {
    fn new<T>(
        units: &[(VvcNalUnit, T)],
        starts: bool,
        refresh: bool,
        vps: Option<&VvcNalUnit>,
        sps_max_tid: Option<u8>,
        events: &[Event],
    ) -> Self {
        // H.266 D.12.17 and §7.4.3.4 (inferred VPS).
        let sublayers = match vps.map(VvcNalUnit::syntax) {
            Some(VvcSyntax::Vps(v)) => Some(v.vps_max_sublayers_minus1 + 1),
            _ => sps_max_tid.map(|v| v + 1),
        };
        let mut pictures = BTreeMap::new();
        let mut inclusion = units.len();
        let mut eob = None;
        for (i, (n, _)) in units.iter().enumerate() {
            if n.must_discard() {
                continue;
            }
            let h = n.header();
            let kind = h.nal_unit_type;
            if kind.is_vcl() {
                let layer = h.nuh_layer_id;
                let inferred = if layer == VvcLayerId::BASE {
                    Some(0)
                } else {
                    sublayers.map(|count| u16::from(count) * u16::from(layer.get()))
                }
                .map(|base| base + u16::from(h.temporal_id()));
                pictures
                    .entry(layer.get())
                    .or_insert(Picture {
                        first: i,
                        last: i,
                        inferred,
                    })
                    .last = i;
            }
            if kind.is_vcl() || kind.is_parameter_set() || kind == VvcNaluType::PhNut {
                inclusion = inclusion.min(i);
            }
            if kind == VvcNaluType::EobNut {
                eob = Some(i);
            }
        }
        let mut invalid_selection = 0;
        let mut invalid_verification = false;
        for event in events {
            match event.signal {
                Signal::InvalidSelection => invalid_selection |= event.layers,
                Signal::InvalidVerification => invalid_verification = true,
                _ => {}
            }
        }
        Self {
            pictures,
            invalid_selection,
            invalid_verification,
            inclusion,
            eob,
            starts,
            refresh,
        }
    }
}

impl AuSei<'_> {
    pub(super) fn observe_signed(
        &mut self,
        nal: &VvcNalUnit,
        messages: &VvcSeiMessages,
        raw: usize,
        kept: usize,
    ) -> VvcCodecResult<()> {
        for (offset, ordinal, mask, subpictures, signal) in
            messages.signed_content_payloads(nal.header().nuh_layer_id.get())
        {
            let layers = mask & self.layers;
            self.content.charge(1 + layers.count_ones() as usize)?;
            self.targets.signed.0.push(Event {
                source: Source { raw, kept, offset },
                ordinal,
                signal,
                layers,
                whole: if subpictures {
                    layers & self.single
                } else {
                    layers
                },
                association: VvcSignedContentAssociation::Unknown,
                signed_selection: None,
            });
        }
        Ok(())
    }

    pub(in crate::access) fn check_signed_content<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        starts: bool,
        refresh: bool,
        vps: Option<&VvcNalUnit>,
        sps_max_tid: Option<u8>,
        projected: bool,
    ) -> Checked<()> {
        let history = &mut self.nesting.signed;
        let events = &mut self.targets.signed.0;
        if projected {
            // C.6 can remove the initialization or intervening assignments.
            // The source splitter already checked the original members.
            for e in events {
                if let Signal::Initialization(start) = e.signal
                    && start.ignore_reason.is_some()
                {
                    e.association = VvcSignedContentAssociation::Ignored;
                }
            }
            return Ok(());
        }
        if !events.is_empty() || !history.periods.is_empty() {
            let current = Current::new(units, starts, refresh, vps, sps_max_tid, events);
            history.check(&current, events, units)?;
        } else if starts {
            history.incomplete = false;
        }
        history.anchor = refresh || (!starts && history.anchor);
        Ok(())
    }
}

impl History {
    fn check<T>(
        &mut self,
        au: &Current,
        events: &mut [Event],
        units: &[(VvcNalUnit, T)],
    ) -> Checked<()> {
        // A broken initializer cannot identify the old period it superseded.
        // Keep the optional parse diagnostic, without asserting an association.
        let unreadable = events
            .iter()
            .any(|e| matches!(e.signal, Signal::InvalidInitialization));
        if unreadable {
            self.incomplete = true;
            self.periods.clear();
        } else if au.starts {
            self.incomplete = false;
        }
        let mut groups = BTreeMap::<u8, Vec<usize>>::new();
        for id in self.periods.keys() {
            groups.entry(*id).or_default();
        }
        for (i, e) in events.iter().enumerate() {
            if let Some(id) = e.signal.id() {
                groups.entry(id).or_default().push(i);
            }
        }
        for (id, indices) in groups {
            let previous = self.periods.remove(&id);
            if indices.iter().any(|&i| events[i].ordinal.is_none()) {
                // A scalable target is not necessarily the physical PU that
                // contains the wrapper. Retain it for extraction, not as a
                // direct claim about verification membership of the carrier.
                self.periods.insert(id, State::Unknown);
                continue;
            }
            let mut init = None;
            for &i in &indices {
                let event = &events[i];
                if let Signal::Initialization(start) = event.signal {
                    if start.ignore_reason.is_some() {
                        events[i].association = VvcSignedContentAssociation::Ignored;
                        continue;
                    }
                    let raw = event.source.raw;
                    if raw >= au.inclusion {
                        return Err(issue(raw, "DSCI follows a verification inclusion NAL"));
                    }
                    if init.replace((i, start)).is_some() {
                        return Err(issue(raw, "duplicate DSCI system in one AU"));
                    }
                }
            }
            let ignored = indices.iter().find_map(|&i| match events[i].signal {
                Signal::Initialization(start) => start.ignore_reason,
                _ => None,
            });
            let state = if let Some((index, start)) = init {
                let raw = events[index].source.raw;
                if !au.starts && self.anchor && !self.incomplete && previous.is_none() {
                    return Err(issue(raw, "DSCI absent from a previous refresh AU"));
                }
                if indices
                    .iter()
                    .any(|&i| i < index && !matches!(events[i].signal, Signal::Initialization(_)))
                {
                    return Err(issue(raw, "DSCI follows an associated DSCS or DSCV"));
                }
                if let Some(State::Active(period)) = &previous {
                    period.close(raw, start.start)?;
                    if period.ended_here && !start.start {
                        return Err(issue(raw, "DSCI does not restart ended signed content"));
                    }
                } else if previous.is_none() && self.anchor && !self.incomplete && !start.start {
                    return Err(issue(raw, "DSCI does not start new signed content"));
                }
                let origin = start.start || matches!(&previous, Some(State::Active(_)));
                State::Active(Period::new(start, origin))
            } else if let Some(reason) = ignored {
                match reason {
                    codec_h26x::VvcSignedContentIgnore::RetrievalMode => State::Ignored,
                    codec_h26x::VvcSignedContentIgnore::HashMethod => State::Unknown,
                }
            } else if au.starts || au.refresh {
                if let Some(State::Active(period)) = previous {
                    if !au.starts {
                        return Err(issue(au.inclusion, "missing DSCI in refresh AU"));
                    }
                    period.close(au.inclusion, true)?;
                }
                if indices.is_empty() {
                    continue;
                }
                if !self.incomplete {
                    return Err(issue(
                        events[indices[0]].source.raw,
                        "signed content without DSCI in refresh AU",
                    ));
                }
                State::Unknown
            } else if let Some(state) = previous {
                state
            } else if self.anchor && !self.incomplete {
                return Err(issue(
                    events[indices[0]].source.raw,
                    "signed content without DSCI in CVS",
                ));
            } else {
                State::Unknown
            };
            match state {
                State::Active(mut period) => {
                    period.observe(au, &indices, events, units)?;
                    self.periods.insert(id, State::Active(period));
                }
                State::Ignored => {
                    for i in indices {
                        events[i].association = VvcSignedContentAssociation::Ignored;
                    }
                    self.periods.insert(id, state);
                }
                State::Unknown => {
                    self.periods.insert(id, state);
                }
            }
        }
        check_composition(events)
    }
}

fn check_composition(events: &[Event]) -> Checked<()> {
    // §§8.37.2.2 and 8.37.4.2. Direct signed selections must form a
    // prefix in their NAL and cannot share the NAL with any DSCV.
    for group in events.chunk_by(|a, b| a.source.raw == b.source.raw) {
        let mut possible = 0;
        let mut signed = false;
        let mut verification = false;
        for e in group {
            if e.ordinal.is_none() {
                continue;
            }
            if e.signed_selection == Some(true) {
                if e.ordinal != Some(possible) {
                    return Err(issue(
                        e.source.raw,
                        "signed DSCS must precede other SEI messages",
                    ));
                }
                signed = true;
                possible += 1;
            } else if matches!(e.signal, Signal::Selection(_) | Signal::InvalidSelection)
                && e.signed_selection.is_none()
            {
                // §8.37.2.2 also ignores the selections of a reserved
                // retrieval system. They cannot disprove another system's
                // prefix. A known unsigned selection still ends it.
                possible += 1;
            }
            verification |= matches!(e.signal, Signal::Verification(_));
        }
        if signed && verification {
            return Err(issue(
                group[0].source.raw,
                "signed DSCS shares a NAL with DSCV",
            ));
        }
    }
    Ok(())
}
