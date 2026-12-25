//! What Linux keeps with each VMA and Darwin's VM map entries have no place
//! for: the names of anonymous mappings ([`super::vma_names`]) and what a
//! fork does with a range (`MADV_WIPEONFORK`, `MADV_DONTFORK`).
//!
//! Setting one on part of a mapping splits it, a split (mprotect, partial
//! munmap) keeps it on both parts, mremap carries it with the pages, a fork
//! child's mapping has it too, and a new mapping over the range has none.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::fork_state::{Reader, Writer};

/// Ranges by start: their end and value. Ranges never overlap, and adjacent
/// ones with the same value are one (VMAs that merge).
pub(super) struct Ranges<T>(BTreeMap<u64, (u64, T)>);

impl<T: Clone + PartialEq> Ranges<T> {
    /// Gives `[lo, hi)` a value, or takes its values with `None`.
    pub(super) fn set(&mut self, mut lo: u64, mut hi: u64, value: Option<T>) {
        if lo >= hi {
            return;
        }
        // The ranges overlapping [lo, hi), cut to what lies outside it.
        let overlapping: Vec<(u64, u64, T)> = self
            .0
            .range(..hi)
            .rev()
            .take_while(|(_, (end, _))| *end > lo)
            .map(|(&start, (end, v))| (start, *end, v.clone()))
            .collect();
        for (start, end, v) in overlapping {
            self.0.remove(&start);
            if start < lo {
                self.0.insert(start, (lo, v.clone()));
            }
            if end > hi {
                self.0.insert(hi, (end, v));
            }
        }
        let Some(value) = value else { return };
        // Merged with a neighbour of the same value, as `vma_merge` merges.
        if let Some((&start, (end, v))) = self.0.range(..lo).next_back()
            && *end == lo
            && *v == value
        {
            lo = start;
            self.0.remove(&start);
        }
        if let Some((end, v)) = self.0.get(&hi)
            && *v == value
        {
            let end = *end;
            self.0.remove(&hi);
            hi = end;
        }
        self.0.insert(lo, (hi, value));
    }

    /// The ranges in `[lo, hi)`, cut to it, in order.
    pub(super) fn within(&self, lo: u64, hi: u64) -> Vec<(u64, u64, T)> {
        let first = self
            .0
            .range(..lo)
            .next_back()
            .filter(|(_, (end, _))| *end > lo)
            .map_or(lo, |(&start, _)| start);
        self.0
            .range(first..hi)
            .map(|(&start, (end, v))| (start.max(lo), (*end).min(hi), v.clone()))
            .collect()
    }

    fn remap(&mut self, old: u64, old_len: u64, new: u64, new_len: u64, keep_old: bool) {
        let moved = self.within(old, old + old_len.min(new_len));
        let grown = (new_len > old_len)
            .then(|| {
                self.0
                    .range(..old + old_len)
                    .next_back()
                    .filter(|(_, (end, _))| *end >= old + old_len)
                    .map(|(_, (_, v))| v.clone())
            })
            .flatten();
        if !keep_old {
            self.set(old, old + old_len, None);
        }
        self.set(new, new + new_len, None);
        for (start, end, v) in moved {
            self.set(new + (start - old), new + (end - old), Some(v));
        }
        if let Some(v) = grown {
            self.set(new + old_len, new + new_len, Some(v));
        }
    }

    fn save(&self, w: &mut Writer, value: impl Fn(&mut Writer, &T)) {
        w.seq(self.0.iter(), |w, (&start, (end, v))| {
            w.u64(start);
            w.u64(*end);
            value(w, v);
        });
    }

    fn restore(r: &mut Reader, value: impl Fn(&mut Reader) -> T) -> Self {
        let ranges = r.seq(|r| (r.u64(), (r.u64(), value(r))));
        Self(ranges.into_iter().collect())
    }
}

pub(super) struct Attrs {
    pub(super) names: Ranges<Arc<str>>,
    /// `VM_WIPEONFORK`.
    pub(super) wiped: Ranges<()>,
    /// `VM_DONTCOPY`.
    pub(super) not_copied: Ranges<()>,
}

impl Attrs {
    const NONE: Self = Self {
        names: Ranges(BTreeMap::new()),
        wiped: Ranges(BTreeMap::new()),
        not_copied: Ranges(BTreeMap::new()),
    };
}

static ATTRS: Mutex<Attrs> = Mutex::new(Attrs::NONE);

pub(super) fn with<T>(f: impl FnOnce(&mut Attrs) -> T) -> T {
    f(&mut ATTRS.lock().unwrap())
}

/// A new mapping over `[lo, hi)`, or its unmapping: nothing is kept there.
pub(super) fn forget(lo: u64, hi: u64) {
    with(|attrs| {
        attrs.names.set(lo, hi, None);
        attrs.wiped.set(lo, hi, None);
        attrs.not_copied.set(lo, hi, None);
    });
}

/// mremap of `[old, old + old_len)` to `[new, new + new_len)`: the pages
/// keep theirs, and growth takes those of the mapping it extends
/// (`vma_expand`). With `keep_old` (MREMAP_DONTUNMAP) the old range stays
/// mapped, with its own.
pub(super) fn remap(old: u64, old_len: u64, new: u64, new_len: u64, keep_old: bool) {
    with(|attrs| {
        attrs.names.remap(old, old_len, new, new_len, keep_old);
        attrs.wiped.remap(old, old_len, new, new_len, keep_old);
        attrs.not_copied.remap(old, old_len, new, new_len, keep_old);
    });
}

/// execve in place: the new image has none.
pub(super) fn exec_reset() {
    *ATTRS.lock().unwrap() = Attrs::NONE;
}

/// Fork: the child's mappings keep them (`dup_mmap`).
pub(super) fn fork_save(w: &mut Writer) {
    with(|attrs| {
        attrs.names.save(w, |w, name| w.str(name));
        attrs.wiped.save(w, |_, ()| {});
        attrs.not_copied.save(w, |_, ()| {});
    });
}

pub(super) fn fork_restore(r: &mut Reader) {
    *ATTRS.lock().unwrap() = Attrs {
        names: Ranges::restore(r, |r| r.str().into()),
        wiped: Ranges::restore(r, |_| ()),
        not_copied: Ranges::restore(r, |_| ()),
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(names: &Ranges<Arc<str>>) -> Vec<(u64, u64, String)> {
        names
            .0
            .iter()
            .map(|(&s, (e, n))| (s, *e, n.to_string()))
            .collect()
    }

    #[test]
    fn naming_part_of_a_range_splits_and_like_names_merge() {
        let mut m = Ranges(BTreeMap::new());
        m.set(0x1000, 0x5000, Some("a".into()));
        m.set(0x2000, 0x3000, Some("b".into()));
        assert_eq!(
            named(&m),
            [
                (0x1000, 0x2000, "a".into()),
                (0x2000, 0x3000, "b".into()),
                (0x3000, 0x5000, "a".into())
            ]
        );
        m.set(0x2000, 0x3000, Some("a".into()));
        assert_eq!(named(&m), [(0x1000, 0x5000, "a".into())]);
        m.set(0x2000, 0x3000, None);
        assert_eq!(
            named(&m),
            [(0x1000, 0x2000, "a".into()), (0x3000, 0x5000, "a".into())]
        );
    }
}
