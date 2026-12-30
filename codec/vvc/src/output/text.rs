//! H.274 §8.35.2. Cancellations apply to previous pictures. A new
//! description for the same purpose and ID replaces the previous one,
//! even when the new description applies only to the current picture.
use super::VvcSeiSource;
use crate::{
    VvcCodecResult,
    access::{TextGroup, TextRecord, VvcTextDescriptionUpdate as Update},
};
use codec_h26x::{VvcSeiMessages, VvcTextOperation, VvcTextPurpose};
use std::{collections::BTreeMap, sync::Arc};
use wire_codec::WireCodecError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcTextDescriptionState {
    /// The text is read from the original declaration at `source`.
    Signalled {
        persistent: bool,
        count: u16,
        /// The parser validated the translations but omitted their detail.
        omitted: bool,
    },
    /// Only part of the picture is covered, or distinct declarations
    /// for this key coexist without a defined preference.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcTextDescriptionEntry<T> {
    pub purpose: VvcTextPurpose,
    /// Purpose-scoped text identifier, independent of the picture ID.
    pub id: u16,
    /// Originating declaration. For Unknown this is evidence of the
    /// ambiguity (possibly a partial cancellation), not a chosen text.
    pub source: VvcSeiSource<T>,
    pub state: VvcTextDescriptionState,
}

/// An immutable view at one release. No NALs or strings are retained.
/// Unchanged pages are shared even when another identifier changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcTextDescriptionsOutput<T> {
    /// Released picture, which may differ from an entry's source picture.
    pub id: T,
    local: Option<TextGroup>,
    view: History<T>,
}

type Key = (VvcTextPurpose, u16);
type Entry<T> = VvcTextDescriptionEntry<T>;
type State = VvcTextDescriptionState;

// Each nonempty page covers at most 64 IDs of a single purpose.
// The page directory contains only occupied pages. Neither Arc has
// reserved capacity for all possible IDs or for previously removed IDs.
const PAGE_SIZE: u16 = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Page<T> {
    entries: Arc<[Entry<T>]>,
    // Purpose-wide partial cancellation affects old entries together.
    // Materialize its effects only when a later update edits this page.
    partial: Option<VvcSeiSource<T>>,
}

impl<T: Copy> Page<T> {
    fn key(&self) -> Key {
        let first = self.entries[0];
        (first.purpose, first.id / PAGE_SIZE)
    }

    fn visible(&self, mut entry: Entry<T>) -> Entry<T> {
        if let Some(source) = self.partial {
            entry.source = source;
            entry.state = State::Unknown;
        }
        entry
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct History<T> {
    pages: Arc<[Page<T>]>,
    len: usize,
}

impl<T: Copy> History<T> {
    fn new(pages: Arc<[Page<T>]>) -> Self {
        let len = pages.iter().map(|p| p.entries.len()).sum();
        Self { pages, len }
    }

    fn page(&self, key: Key) -> Option<&Page<T>> {
        let i = self.pages.binary_search_by_key(&key, Page::key).ok()?;
        Some(&self.pages[i])
    }
}

impl<T: Copy> VvcTextDescriptionsOutput<T> {
    /// All local, non-ignored updates, including cancellations. The NAL
    /// index is relative to this picture's entire selected AU.
    pub fn updates(&self) -> impl ExactSizeIterator<Item = Update> + '_ {
        self.local
            .as_ref()
            .map_or(&[][..], TextGroup::records)
            .iter()
            .map(|r| r.local())
    }

    /// Number of effective or uncertain keys. Complete cancellations
    /// remain observable through local updates and remove old keys.
    pub fn len(&self) -> usize {
        self.view.len
    }

    /// A cancellation-only event can have updates and no effective entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn entries(&self) -> impl Iterator<Item = Entry<T>> + '_ {
        self.view
            .pages
            .iter()
            .flat_map(|page| page.entries.iter().map(move |&entry| page.visible(entry)))
    }

    pub fn get(&self, purpose: VvcTextPurpose, id: u16) -> Option<Entry<T>> {
        let page = self.view.page((purpose, id / PAGE_SIZE))?;
        let index = page.entries.binary_search_by_key(&id, |v| v.id).ok()?;
        Some(page.visible(page.entries[index]))
    }

    /// Bytes in retained Arc allocations not shared with `previous`.
    /// Use None for a standalone snapshot. Excludes this inline value,
    /// allocator bookkeeping and media bytes in the original AU.
    pub fn additional_bytes(&self, previous: Option<&Self>) -> usize {
        const HEADER: usize = 2 * size_of::<usize>();
        let mut bytes = 0;
        if let Some(local) = &self.local
            && !previous
                .and_then(|p| p.local.as_ref())
                .is_some_and(|p| std::ptr::eq(local.records(), p.records()))
        {
            bytes += HEADER + size_of_val(local.records());
        }
        let prev = previous.map(|p| &p.view);
        if prev.is_some_and(|p| Arc::ptr_eq(&self.view.pages, &p.pages)) {
            return bytes;
        }
        bytes += HEADER + size_of_val(self.view.pages.as_ref());
        for page in self.view.pages.iter() {
            if !prev
                .and_then(|p| p.page(page.key()))
                .is_some_and(|old| Arc::ptr_eq(&old.entries, &page.entries))
            {
                bytes += HEADER + size_of_val(page.entries.as_ref());
            }
        }
        bytes
    }
}

fn source<T>(id: T, update: Update) -> VvcSeiSource<T> {
    VvcSeiSource {
        id,
        nal: update.nal,
        rbsp_offset: update.rbsp_offset,
    }
}

// Equal raw payloads can have different retention or nesting. Prefer
// exact whole-picture detail for equal repetitions. Distinct payloads
// cannot be ordered by NAL position on the same picture.
fn select<T: Copy>(picture: T, group: &[TextRecord], persistent_only: bool) -> Option<Entry<T>> {
    let mut selected = None;
    let mut conflict = false;
    for item in group {
        let u = item.local();
        let VvcTextOperation::Signalled {
            persistent,
            count,
            omitted,
        } = u.signal.operation
        else {
            continue;
        };
        if persistent_only && !persistent {
            continue;
        }
        let rank = (u.whole, !omitted);
        if let Some((old, previous, _)) = selected {
            conflict |= old != item.identity;
            if previous >= rank {
                continue;
            }
        }
        selected = Some((
            item.identity,
            rank,
            Entry {
                purpose: u.signal.purpose,
                id: u.signal.id.expect("a text declaration has an ID"),
                source: source(picture, u),
                state: State::Signalled {
                    persistent,
                    count,
                    omitted,
                },
            },
        ));
    }
    selected.map(|(_, (whole, _), mut entry)| {
        if conflict || !whole {
            entry.state = State::Unknown;
        }
        entry
    })
}

fn set<T>(page: &mut Vec<Entry<T>>, id: u16, value: Option<Entry<T>>) {
    match (page.binary_search_by_key(&id, |v| v.id), value) {
        (Ok(i), Some(v)) => page[i] = v,
        (Err(i), Some(v)) => page.insert(i, v),
        (Ok(i), None) => {
            page.remove(i);
        }
        (Err(_), None) => {}
    }
}

// The assembler sorts by purpose, then by optional ID. Purpose-wide
// cancellations thus always affect the preceding picture, irrespective
// of where the cancellation was sent within the new AU.
fn page_key(record: &TextRecord) -> (VvcTextPurpose, Option<u16>) {
    let signal = record.local().signal;
    (signal.purpose, signal.id.map(|id| id / PAGE_SIZE))
}

fn apply<T: Copy>(
    picture: T,
    old: Option<&History<T>>,
    updates: &TextGroup,
) -> (History<T>, History<T>) {
    let mut pages: BTreeMap<Key, Page<T>> = old
        .into_iter()
        .flat_map(|h| h.pages.iter().map(|page| (page.key(), page.clone())))
        .collect();
    let mut temporary = Vec::new();
    for changes in updates
        .records()
        .chunk_by(|a, b| page_key(a) == page_key(b))
    {
        let (purpose, number) = page_key(&changes[0]);
        let Some(number) = number else {
            if changes.iter().any(|r| r.local().whole) {
                pages.retain(|&(p, _), _| p != purpose);
            } else {
                for (_, page) in pages.range_mut((purpose, 0)..=(purpose, u16::MAX)) {
                    page.partial = Some(source(picture, changes[0].local()));
                }
            }
            continue;
        };
        let key = (purpose, number);
        let mut entries: Vec<_> = pages
            .get(&key)
            .into_iter()
            .flat_map(|page| page.entries.iter().map(|&entry| page.visible(entry)))
            .collect();
        let mut transient = Vec::new();
        for group in changes.chunk_by(|a, b| a.local().signal.id == b.local().signal.id) {
            let first = group[0].local();
            let id = first.signal.id.expect("page of text IDs");
            let mut next = select(picture, group, true);
            if next.is_none()
                && !group.iter().any(|r| r.local().whole)
                && entries.binary_search_by_key(&id, |e| e.id).is_ok()
            {
                // A partial transient update or cancellation cannot prove
                // that an older persistent value ended on every subpicture.
                next = Some(Entry {
                    purpose,
                    id,
                    source: source(picture, first),
                    state: State::Unknown,
                });
            }
            set(&mut entries, id, next);
            if group.iter().any(|r| {
                matches!(
                    r.local().signal.operation,
                    VvcTextOperation::Signalled {
                        persistent: false,
                        ..
                    }
                )
            }) {
                transient.push(select(picture, group, false).expect("transient declaration"));
            }
        }
        if entries.is_empty() {
            pages.remove(&key);
        } else {
            pages.insert(
                key,
                Page {
                    entries: Arc::from(entries.as_slice()),
                    partial: None,
                },
            );
        }
        if !transient.is_empty() {
            for value in transient {
                set(&mut entries, value.id, Some(value));
            }
            temporary.push((
                key,
                Page {
                    entries: entries.into(),
                    partial: None,
                },
            ));
        }
    }
    let next = History::new(pages.values().cloned().collect());
    let current = if temporary.is_empty() {
        next.clone()
    } else {
        pages.extend(temporary);
        History::new(pages.into_values().collect())
    };
    (next, current)
}

// Separate limits for pending declarations and persistent keys across
// all layers and retired CLVSs. A frozen page is never empty, so each
// directory is also bounded by the number of live entries. Callers
// retaining released pictures account for their own shared snapshots.
#[derive(Clone, Debug, Default)]
pub(super) struct Budget {
    queued: usize,
    active: usize,
}

fn checked(total: usize) -> VvcCodecResult<usize> {
    const MAX: usize = VvcSeiMessages::MAX_LAYER_TARGETS;
    if total > MAX {
        return Err(WireCodecError::LengthOverflow {
            value: total,
            max: MAX,
        }
        .into());
    }
    Ok(total)
}

impl Budget {
    pub(super) fn queue(&mut self, local: Option<&TextGroup>) -> VvcCodecResult<()> {
        if let Some(local) = local {
            self.queued = checked(self.queued + local.records().len())?;
        }
        Ok(())
    }

    pub(super) fn retire<T>(&mut self, history: Option<History<T>>) {
        if let Some(history) = history {
            self.active -= history.len;
        }
    }

    pub(super) fn release<T: Copy>(
        &mut self,
        id: T,
        local: Option<TextGroup>,
        history: &mut Option<History<T>>,
        out: &mut Vec<VvcTextDescriptionsOutput<T>>,
    ) -> VvcCodecResult<()> {
        let view = if let Some(group) = &local {
            let (next, current) = apply(id, history.as_ref(), group);
            let other = self.active - history.as_ref().map_or(0, |h| h.len);
            self.active = checked(other + next.len)?;
            self.queued -= group.records().len();
            *history = (next.len != 0).then_some(next);
            current
        } else if let Some(old) = history {
            old.clone()
        } else {
            return Ok(());
        };
        out.push(VvcTextDescriptionsOutput { id, local, view });
        Ok(())
    }
}
