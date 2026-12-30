//! Immutable output snapshots. Pages contain up to 64 *present* IDs, not
//! ranges of the 32-bit identifier space. No strings or model bytes survive.
use super::Item;
use crate::output::VvcSeiSource;
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcNeuralFilterState<T> {
    /// Both sources are declarations, not proof of post-processing.
    Activated {
        persistent: bool,
        base: VvcSeiSource<T>,
        /// Absent when the base itself was activated.
        update: Option<VvcSeiSource<T>>,
    },
    /// Applies at this output only. The ID is then removed.
    Cancelled,
    /// Partial coverage, missing history or uncertain output applicability.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcNeuralFilterEntry<T> {
    pub target_id: u32,
    /// The 211 declaration, including a local cancellation or a declaration
    /// of uncertain coverage. Resolve in the source picture's entire AU.
    pub source: VvcSeiSource<T>,
    pub state: VvcNeuralFilterState<T>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcNeuralFiltersOutput<T> {
    /// Picture released by the DPB. An inherited declaration keeps its own ID.
    pub id: T,
    pub(super) view: View<T>,
}

impl<T: Copy> VvcNeuralFiltersOutput<T> {
    pub fn len(&self) -> usize {
        self.view.len
    }
    pub fn is_empty(&self) -> bool {
        self.view.len == 0
    }

    /// In increasing target ID order. An unchanged view is shared.
    pub fn entries(&self) -> impl Iterator<Item = &VvcNeuralFilterEntry<T>> + '_ {
        self.view
            .pages
            .iter()
            .flat_map(|p| p.iter().map(|item| &item.value))
    }
    pub fn get(&self, target_id: u32) -> Option<&VvcNeuralFilterEntry<T>> {
        self.view.get(target_id).map(|i| &i.value)
    }

    /// Retained Arc allocations not shared with the preceding snapshot,
    /// excluding allocator bookkeeping and the original AU.
    pub fn additional_bytes(&self, previous: Option<&Self>) -> usize {
        const HEADER: usize = 2 * size_of::<usize>();
        let pages = &self.view.pages;
        let old = previous.map(|v| &v.view);
        if old.is_some_and(|v| Arc::ptr_eq(&v.pages, pages)) {
            return 0;
        }
        let mut bytes = HEADER + size_of_val(pages.as_ref());
        for p in pages.iter() {
            let id = p[0].value.target_id;
            if !old
                .and_then(|v| v.page(id))
                .is_some_and(|q| Arc::ptr_eq(p, q))
            {
                bytes += HEADER + size_of_val(p.as_ref());
            }
        }
        bytes
    }
}

const WIDTH: usize = 64;
type Page<T> = Arc<[Item<T>]>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct View<T> {
    pages: Arc<[Page<T>]>,
    pub(super) len: usize,
}

impl<T> Default for View<T> {
    fn default() -> Self {
        Self {
            pages: Arc::default(),
            len: 0,
        }
    }
}

struct Pages<T> {
    directory: Vec<Page<T>>,
    buffer: Vec<Item<T>>,
}

impl<T: Copy> Pages<T> {
    fn push(&mut self, item: Item<T>) {
        self.buffer.push(item);
        if self.buffer.len() == WIDTH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.buffer.is_empty() {
            let page = std::mem::take(&mut self.buffer).into();
            self.page(page);
        }
    }

    fn page(&mut self, page: Page<T>) {
        // Adjacent pages always hold more than WIDTH entries together,
        // including after a run of cancellations. Bound the directory by
        // the live key count rather than by the number of past changes.
        if let Some(last) = self.directory.last_mut()
            && last.len() + page.len() <= WIDTH
        {
            *last = last.iter().chain(page.iter()).copied().collect();
        } else {
            self.directory.push(page);
        }
    }
}

impl<T: Copy> View<T> {
    fn page(&self, id: u32) -> Option<&Page<T>> {
        self.pages.get(
            self.pages
                .partition_point(|p| p[0].value.target_id <= id)
                .checked_sub(1)?,
        )
    }
    pub(super) fn get(&self, id: u32) -> Option<&Item<T>> {
        let p = self.page(id)?;
        p.binary_search_by_key(&id, |item| item.value.target_id)
            .ok()
            .map(|i| &p[i])
    }

    pub(super) fn edit(&self, edits: BTreeMap<u32, Option<Item<T>>>) -> Self {
        if edits.is_empty() {
            return self.clone();
        }
        let mut next = Pages {
            directory: Vec::new(),
            buffer: Vec::new(),
        };
        let mut changes = edits.into_iter().peekable();
        for page in self.pages.iter() {
            while let Some((_, item)) = changes.next_if(|(id, _)| *id < page[0].value.target_id) {
                if let Some(item) = item {
                    next.push(item);
                }
            }
            if !changes
                .peek()
                .is_some_and(|(id, _)| *id <= page.last().expect("nonempty page").value.target_id)
            {
                next.flush();
                next.page(page.clone());
                continue;
            }
            for &old in page.iter() {
                let key = old.value.target_id;
                while let Some((_, item)) = changes.next_if(|(id, _)| *id < key) {
                    if let Some(item) = item {
                        next.push(item);
                    }
                }
                if let Some((_, item)) = changes.next_if(|(id, _)| *id == key) {
                    if let Some(item) = item {
                        next.push(item);
                    }
                } else {
                    next.push(old);
                }
            }
        }
        for item in changes.filter_map(|(_, v)| v) {
            next.push(item);
        }
        next.flush();
        let len = next.directory.iter().map(|p| p.len()).sum();
        Self {
            pages: next.directory.into(),
            len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn neural_sparse_view_reuses_untouched_pages_and_forgets_cancelled_ids() {
        let item = |id: u32| Item {
            value: VvcNeuralFilterEntry {
                target_id: id * 10_000,
                source: VvcSeiSource {
                    id: 0u8,
                    nal: 2,
                    rbsp_offset: 7,
                },
                state: VvcNeuralFilterState::Unknown,
            },
            target: None,
        };
        let edits = (0..2048)
            .map(|i| {
                let a = item(i);
                (a.value.target_id, Some(a))
            })
            .collect();
        let first = VvcNeuralFiltersOutput {
            id: 0,
            view: View::default().edit(edits),
        };
        let mut changed = item(64);
        changed.value.source.id = 1;
        let mut next = VvcNeuralFiltersOutput {
            id: 1,
            view: first.view.edit([(640_000, Some(changed))].into()),
        };
        assert!(next.additional_bytes(Some(&first)) < next.additional_bytes(None) / 8);
        assert_eq!(first.get(640_000).unwrap().source.id, 0);
        assert_eq!(next.get(640_000).unwrap().source.id, 1);
        let remove = next
            .entries()
            .filter(|i| i.target_id % 640_000 != 0)
            .map(|i| (i.target_id, None))
            .collect();
        next.view = next.view.edit(remove);
        assert_eq!(next.len(), 32);
        assert_eq!(next.view.pages.len(), 1);
        let remove = next.entries().map(|i| (i.target_id, None)).collect();
        next.view = next.view.edit(remove);
        assert!(next.is_empty() && next.view.pages.is_empty());
    }
}
