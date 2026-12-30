//! Finite FETCH/FILL snapshots. Resolve evidence in Location order; reverse
//! only the group traversal at the wire boundary (§§3.2.1–3.2.3).
use std::{cmp::Reverse, collections::BTreeMap};

use moq_formats::primitives::GroupId;

use super::super::cache::{End, index, last_in, position};
use super::*;
use FetchRangeKind::{Gone, NonExistent, TimedOut, Unknown};
use RequestErrorCode as Code;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::session::objects) struct Extent {
    pub(in crate::session::objects) start: Location,
    pub(in crate::session::objects) end: Location,
}

impl Extent {
    fn first(self, order: GroupOrder) -> Location {
        if order == GroupOrder::Ascending || self.start.group == self.end.group {
            self.start
        } else {
            Location {
                group: self.end.group,
                object: ObjectId(0),
            }
        }
    }

    fn last(self, order: GroupOrder) -> Location {
        if order == GroupOrder::Ascending || self.start.group == self.end.group {
            self.end
        } else {
            last_in(self.start.group)
        }
    }

    fn next(self, at: Location, order: GroupOrder) -> Option<Location> {
        if order == GroupOrder::Ascending {
            return (at < self.end).then(|| position(index(at) + 1));
        }
        if at < last_in(at.group).min(self.end) {
            return Some(position(index(at) + 1));
        }
        (at.group > self.start.group).then(|| {
            Location {
                group: GroupId(at.group.0 - 1),
                object: ObjectId(0),
            }
            .max(self.start)
        })
    }

    fn prior(self, at: Location, order: GroupOrder) -> Option<Location> {
        if order == GroupOrder::Ascending {
            return (at > self.start).then(|| position(index(at) - 1));
        }
        if at.object.0 > 0 && at > self.start {
            return Some(position(index(at) - 1));
        }
        (at.group < self.end.group).then(|| last_in(GroupId(at.group.0 + 1)).min(self.end))
    }

    // One descending wire interval can contain two partial groups and
    // arbitrarily many whole groups. Never iterate over the group ID space.
    fn split(self, first: Location, last: Location) -> impl Iterator<Item = Self> {
        let mut parts = [None; 3];
        if first.group <= last.group {
            parts[0] = Some(Self {
                start: first,
                end: last,
            });
        } else {
            parts[0] = Some(Self {
                start: first,
                end: last_in(first.group).min(self.end),
            });
            if first.group.0 - last.group.0 > 1 {
                parts[1] = Some(Self {
                    start: Location {
                        group: GroupId(last.group.0 + 1),
                        object: ObjectId(0),
                    },
                    end: last_in(GroupId(first.group.0 - 1)),
                });
            }
            parts[2] = Some(Self {
                start: Location {
                    group: last.group,
                    object: ObjectId(0),
                }
                .max(self.start),
                end: last,
            });
        }
        parts.into_iter().flatten()
    }
}

#[derive(Clone)]
enum Evidence {
    Object(Entry, (End, Option<Instant>)),
    Gap(FetchRangeKind),
}

#[derive(Clone)]
struct Span {
    extent: Extent,
    evidence: Evidence,
    expires: Option<Instant>,
}

impl Span {
    fn priority(&self) -> (u8, Option<Reverse<Instant>>) {
        // A second independent gap proof may outlive an earlier overlapping
        // one. For copies of an object the cache already picked the latest.
        let longest = self.expires.map(Reverse);
        match self.evidence {
            Evidence::Object(..) => (0, None),
            Evidence::Gap(NonExistent) => (1, longest),
            Evidence::Gap(Gone) => (2, longest),
            Evidence::Gap(TimedOut | Unknown) => (3, None),
        }
    }
}

pub(in crate::session::objects) struct Coverage {
    window: Extent,
    spans: Vec<Span>,
    attempted: Vec<Extent>,
}

impl Coverage {
    pub(in crate::session::objects) fn new(window: Extent) -> Self {
        Self {
            window,
            spans: Vec::new(),
            attempted: Vec::new(),
        }
    }

    pub(in crate::session::objects) fn object(
        &mut self,
        at: Location,
        entry: Entry,
        expires: Option<Instant>,
        boundary: (End, Option<Instant>),
    ) {
        if (self.window.start..=self.window.end).contains(&at) {
            self.spans.push(Span {
                extent: Extent { start: at, end: at },
                evidence: Evidence::Object(entry, boundary),
                expires,
            });
        }
    }

    pub(in crate::session::objects) fn gap(
        &mut self,
        start: Location,
        end: Location,
        kind: FetchRangeKind,
        expires: Option<Instant>,
    ) {
        let extent = Extent {
            start: start.max(self.window.start),
            end: end.min(self.window.end),
        };
        if extent.start <= extent.end {
            self.spans.push(Span {
                extent,
                evidence: Evidence::Gap(kind),
                expires,
            });
        }
    }

    // Available copies win over Gone, even if a new live stream opened
    // while an upstream FETCH was in flight (§2.1.2). The cache has already
    // checked object identities and contradictory non-existence evidence.
    fn resolve(&mut self) {
        self.spans.sort_by_key(Span::priority);
        let mut selected: BTreeMap<Location, Span> = BTreeMap::new();
        for span in self.spans.drain(..) {
            let mut start = span.extent.start;
            let end = span.extent.end;
            loop {
                if let Some((_, prior)) = selected.range(..=start).next_back()
                    && prior.extent.end >= start
                {
                    if prior.extent.end >= end {
                        break;
                    }
                    start = position(index(prior.extent.end) + 1);
                    continue;
                }
                let stop = selected
                    .range(start..=end)
                    .next()
                    .map_or(end, |(&at, _)| position(index(at) - 1));
                if stop == end {
                    selected.insert(
                        start,
                        Span {
                            extent: Extent { start, end },
                            ..span
                        },
                    );
                    break;
                }
                selected.insert(
                    start,
                    Span {
                        extent: Extent { start, end: stop },
                        ..span.clone()
                    },
                );
                start = position(index(stop) + 1);
            }
        }
        self.spans = selected.into_values().collect();
    }

    pub(in crate::session::objects) fn refresh(
        &mut self,
        mut cache: Self,
        now: Instant,
    ) -> Result<(), Code> {
        self.spans
            .retain(|span| span.expires.is_none_or(|until| until > now));
        cache.spans.append(&mut self.spans);
        // An initial cache hit can expire while a different hole is being
        // fetched. Offer it upstream once, without retrying a previously
        // requested range whose response had a zero or short lifetime.
        for &extent in &self.attempted {
            cache.gap(extent.start, extent.end, Unknown, None);
        }
        self.spans = cache.spans;
        self.resolve();
        let bytes = self
            .spans
            .iter()
            .map(|span| match &span.evidence {
                Evidence::Object((record, raw), _) => record_bytes(record, raw),
                _ => 0,
            })
            .sum::<usize>();
        if self.spans.len() > MAX_RECORDS * 3
            || bytes
                + self.spans.capacity() * size_of::<Span>()
                + self.attempted.capacity() * size_of::<Extent>()
                > MAX_BYTES
        {
            return Err(Code::ExcessiveLoad);
        }
        Ok(())
    }

    /// A known published ID may be unavailable, but cannot be absent or
    /// follow a proven end of its group or track.
    pub(in crate::session::objects) fn contradicts(&self, largest: Location) -> bool {
        self.spans.iter().any(|span| {
            let Extent { start, end } = span.extent;
            match &span.evidence {
                Evidence::Object(_, (End::Track, _)) => end < largest,
                Evidence::Object(_, (End::Group, _)) => end.group == largest.group && end < largest,
                Evidence::Gap(NonExistent) => (start..=end).contains(&largest),
                _ => false,
            }
        })
    }

    pub(in crate::session::objects) fn missing(&self, order: GroupOrder) -> Option<Extent> {
        let mut next = Some(self.window.start);
        let mut missed = None;
        for span in &self.spans {
            let Some(start) = next else { break };
            if start < span.extent.start {
                let end = position(index(span.extent.start) - 1);
                if order == GroupOrder::Ascending {
                    return Some(Extent { start, end });
                }
                if missed.is_none_or(|previous: Extent| previous.end.group < end.group) {
                    missed = Some(Extent { start, end });
                }
            }
            next =
                (span.extent.end < self.window.end).then(|| position(index(span.extent.end) + 1));
        }
        if let Some(start) = next
            && missed.is_none_or(|previous| previous.end.group < self.window.end.group)
        {
            return Some(Extent {
                start,
                end: self.window.end,
            });
        }
        missed
    }

    pub(in crate::session::objects) fn include(
        &mut self,
        cache: &mut Cache,
        extent: Extent,
        order: GroupOrder,
        result: FetchResult,
        now: Instant,
    ) -> Result<(), Code> {
        if self.attempted.len() == MAX_RECORDS {
            return Err(Code::ExcessiveLoad);
        }
        self.attempted.push(extent);
        // A different matching publisher can have a smaller Largest Object.
        // Its FIN says nothing about locations above its own snapshot.
        let extent = Extent {
            end: result.largest.unwrap_or(extent.end).min(extent.end),
            ..extent
        };
        result
            .remember(cache, now)
            .map_err(|_| Code::MalformedTrack)?;
        let mut cursor = Some(extent.first(order));
        let mut last_body = None;
        let mut gap = |spans: &mut Self,
                       first: Location,
                       last: Location,
                       kind,
                       expires|
         -> Result<(), Code> {
            for part in extent.split(first, last) {
                if matches!(kind, NonExistent | Gone) {
                    cache
                        .remember_gap(part, kind, expires)
                        .map_err(|_| Code::MalformedTrack)?;
                }
                spans.gap(part.start, part.end, kind, expires);
            }
            Ok(())
        };
        for (i, (record, raw)) in result.records.into_iter().enumerate() {
            let expires = result
                .expiry
                .as_ref()
                .and_then(|times| times.deadline(i, &record));
            if let Some(at) = fetch_record_location(&record) {
                let first = cursor.ok_or(Code::MalformedTrack)?;
                match record {
                    FetchObjectRecord::EndOfRange { kind, .. } => {
                        gap(self, first, at, kind, expires)?;
                        last_body = None;
                    }
                    _ => {
                        if first != at {
                            gap(
                                self,
                                first,
                                extent.prior(at, order).ok_or(Code::MalformedTrack)?,
                                NonExistent,
                                expires,
                            )?;
                        }
                        self.object(at, (record, raw), expires, (End::Open, None));
                        last_body = Some(at);
                    }
                }
                cursor = extent.next(at, order);
            } else {
                let at = last_body.take().ok_or(Code::MalformedTrack)?;
                let Some(Span {
                    evidence: Evidence::Object(_, boundary),
                    ..
                }) = self.spans.last_mut()
                else {
                    return Err(Code::MalformedTrack);
                };
                let through = if matches!(record, FetchObjectRecord::EndOfTrack)
                    && order == GroupOrder::Ascending
                {
                    extent.end
                } else {
                    last_in(at.group).min(extent.end)
                };
                *boundary = if matches!(record, FetchObjectRecord::EndOfTrack) {
                    (End::Track, expires)
                } else {
                    (End::Group, expires)
                };
                if at < through {
                    self.gap(position(index(at) + 1), through, NonExistent, expires);
                }
                cursor = extent.next(through, order);
            }
        }
        if let Some(first) = cursor {
            // A clean FIN proves the trailing default gap, including a
            // header-only response. Interrupted fetches have explicit gaps.
            let expires = match result.expiry {
                Some(Expiry::Origin {
                    finished_at,
                    duration,
                    ..
                }) => finished_at.and_then(|at| at.checked_add(duration)),
                _ => None,
            };
            gap(self, first, extent.last(order), NonExistent, expires)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::session::objects) fn earliest_expiry(&self) -> Option<Instant> {
        self.spans
            .iter()
            .flat_map(|span| {
                let end = match &span.evidence {
                    Evidence::Object(_, (_, expires)) => *expires,
                    _ => None,
                };
                span.expires.into_iter().chain(end)
            })
            .min()
    }

    pub(in crate::session::objects) fn finish(
        mut self,
        order: GroupOrder,
        largest: Option<Location>,
        properties: Vec<RawKeyValuePair>,
        fallback: FetchRangeKind,
    ) -> Result<FetchResult, Code> {
        // Fill only the complement: an interrupted upstream request cannot
        // overwrite either an earlier proof or the cached tail.
        self.gap(self.window.start, self.window.end, fallback, None);
        self.resolve();
        if order == GroupOrder::Descending {
            let mut ordered = Vec::with_capacity(self.spans.len());
            for span in self.spans {
                let Extent { start, end } = span.extent;
                if start.group == end.group {
                    ordered.push(span);
                    continue;
                }
                // A run of whole groups needs only one end-of-range record.
                ordered.push(Span {
                    extent: Extent {
                        start,
                        end: last_in(start.group),
                    },
                    ..span.clone()
                });
                if end.group.0 - start.group.0 > 1 {
                    let first = Location {
                        group: GroupId(end.group.0 - 1),
                        object: ObjectId(0),
                    };
                    ordered.push(Span {
                        extent: Extent {
                            start: first,
                            end: last_in(GroupId(start.group.0 + 1)),
                        },
                        ..span.clone()
                    });
                }
                ordered.push(Span {
                    extent: Extent {
                        start: Location {
                            group: end.group,
                            object: ObjectId(0),
                        },
                        end,
                    },
                    ..span
                });
            }
            ordered.sort_unstable_by_key(|part| {
                (Reverse(part.extent.start.group), part.extent.start.object)
            });
            self.spans = ordered;
        }

        let mut records = Vec::new();
        let mut deadlines = Vec::new();
        let mut skip_tail = None;
        for span in self.spans {
            let end = span.extent.end;
            match span.evidence {
                Evidence::Gap(kind) => {
                    if kind == NonExistent && skip_tail == Some(end.group) {
                        continue;
                    }
                    records.push((FetchObjectRecord::EndOfRange { kind, end }, Bytes::new()));
                    deadlines.push(span.expires);
                }
                Evidence::Object(entry, (boundary, until)) => {
                    records.push(entry);
                    deadlines.push(span.expires);
                    let marker = match boundary {
                        End::Open => continue,
                        End::Track => FetchObjectRecord::EndOfTrack,
                        End::Group => FetchObjectRecord::EndOfGroup,
                    };
                    records.push((marker, Bytes::new()));
                    deadlines.push(until);
                    skip_tail = Some(end.group);
                }
            }
        }
        let mut result = FetchResult::cached(largest, properties, records)?;
        if deadlines.iter().any(Option::is_some) {
            result.expiry = Some(Expiry::Merged {
                end: self.window.end,
                deadlines,
                fin: None,
            });
        } else {
            result.compact();
        }
        if result.retained_bytes() > MAX_BYTES {
            return Err(Code::ExcessiveLoad);
        }
        Ok(result)
    }
}

impl FetchResult {
    /// After the last freshness check, omit non-existence markers implied
    /// by an object or FIN, keeping only boundaries before other gap types.
    pub(in crate::session::objects) fn compact(&mut self) {
        let mut deadlines = self.start_deadlines();
        let fin = self.fin_deadline();
        let mut pending = None;
        let mut kept = 0;
        for index in 0..self.records.len() {
            // Once a marker is omitted the *next* record (or FIN) carries
            // its non-existence proof as well as its own evidence.
            if let Some(&Some(until)) = deadlines.get(index) {
                pending = Some(pending.map_or(until, |prior: Instant| prior.min(until)));
            }
            if matches!(
                self.records[index].0,
                FetchObjectRecord::EndOfRange {
                    kind: NonExistent,
                    ..
                }
            ) && !matches!(
                self.records.get(index + 1).map(|r| &r.0),
                Some(FetchObjectRecord::EndOfRange {
                    kind: Gone | Unknown | TimedOut,
                    ..
                })
            ) {
                continue;
            }
            self.records.swap(kept, index);
            if let Some(deadline) = deadlines.get_mut(kept) {
                *deadline = pending.take();
            }
            kept += 1;
        }
        self.records.truncate(kept);
        if let Some(expiry) = self.expiry.take() {
            deadlines.truncate(kept);
            self.expiry = Some(Expiry::Merged {
                end: expiry.end(),
                deadlines,
                fin: fin.into_iter().chain(pending).min(),
            });
        }
    }
}
