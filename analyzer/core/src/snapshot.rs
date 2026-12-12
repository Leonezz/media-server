use std::ops::{Index, IndexMut, RangeBounds};

use imbl::Vector;
use serde::Serialize;

/// Dense IDs are offsets into these sequences. A snapshot shares the underlying
/// tree with its producer. Appends or a late link copy only the affected leaves.
/// Use `range(start..)` on a live tail so an iterator never visits the prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SnapshotVec<T>(Vector<T>);

impl<T> Default for SnapshotVec<T> {
    fn default() -> Self {
        Self(Vector::new())
    }
}

impl<T> SnapshotVec<T> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&T> {
        self.0.get(index)
    }

    pub fn first(&self) -> Option<&T> {
        self.0.front()
    }

    pub fn last(&self) -> Option<&T> {
        self.0.back()
    }

    pub fn iter(&self) -> <&Self as IntoIterator>::IntoIter {
        self.into_iter()
    }

    pub fn partition_point(&self, mut pred: impl FnMut(&T) -> bool) -> usize {
        self.0
            .binary_search_by(|item| {
                if pred(item) {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            })
            .expect_err("a partition predicate never reports equality")
    }
}

impl<T: Clone> SnapshotVec<T> {
    pub fn range(&self, range: impl RangeBounds<usize>) -> <&Self as IntoIterator>::IntoIter {
        self.0.focus().narrow(range).into_iter()
    }

    pub(crate) fn split_off(&mut self, at: usize) -> Vec<T> {
        self.0.split_off(at).into_iter().collect()
    }

    pub fn push(&mut self, value: T) {
        self.0.push_back(value);
    }

    pub fn last_mut(&mut self) -> Option<&mut T> {
        self.0.back_mut()
    }

    pub fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut T> + ExactSizeIterator {
        self.0.iter_mut()
    }

    pub(crate) fn tail_mut(&mut self, start: usize) -> impl Iterator<Item = &mut T> {
        self.0.focus_mut().narrow(start..).into_iter()
    }
}

impl<T: Clone> From<Vec<T>> for SnapshotVec<T> {
    fn from(values: Vec<T>) -> Self {
        Self(Vector::from(values))
    }
}

impl<T> Index<usize> for SnapshotVec<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        &self.0[index]
    }
}

impl<T: Clone> IndexMut<usize> for SnapshotVec<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        &mut self.0[index]
    }
}

impl<'a, T> IntoIterator for &'a SnapshotVec<T> {
    type Item = &'a T;
    type IntoIter = <&'a Vector<T> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a, T: Clone> IntoIterator for &'a mut SnapshotVec<T> {
    type Item = &'a mut T;
    type IntoIter = <&'a mut Vector<T> as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}
