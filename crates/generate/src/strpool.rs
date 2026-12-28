use std::{hash::BuildHasher as _, num::NonZeroU32};

use hashbrown::{HashTable, hash_table::Entry};
use rustc_hash::FxBuildHasher;

/// Interned string id, a 1-based index into the pool's string table
#[derive(Clone, Copy, PartialEq, PartialOrd, Ord, Debug, Eq)]
#[repr(transparent)]
pub struct StrId(NonZeroU32);

crate::impl_u32_slice_hash!(StrId);

impl StrId {
    /// Dense 0-based index (ids are 1-based).
    #[must_use]
    pub const fn index(self) -> usize {
        self.0.get() as usize - 1
    }

    /// The raw 1-based id, for packed encodings where 0 means "none".
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0.get()
    }

    /// Inverse of [`Self::raw`]. Caller must pass a value produced by `raw`.
    ///
    /// # Panics
    ///
    /// Panics if `raw` is 0. The resulting [`StrId`] is not guaranteed to belong
    /// to any particular pool.
    #[must_use]
    pub const fn from_raw(raw: u32) -> Self {
        Self(NonZeroU32::new(raw).unwrap())
    }
}

impl Default for StrId {
    fn default() -> Self {
        StrPool::EMPTY_STR_ID
    }
}

/// An append-only pool containing UTF-8 strings. Supports up to [`u32::MAX`] bytes
/// of unique strings.
#[derive(Clone, Debug)]
pub struct StrPool {
    /// Bytes of _every_ interned string, concatenated in intern order.
    buf: String,
    /// End byte offset in `buf` of each string, preceded by `0`. String `id` spans
    /// `offsets[id.index()]..offsets[id.index() + 1]`.
    offsets: Vec<u32>,
    /// [`StrId`]s of every interned string
    ids: HashTable<StrId>,
}

impl Default for StrPool {
    fn default() -> Self {
        let mut pool = Self {
            buf: String::new(),
            offsets: vec![0],
            ids: HashTable::default(),
        };
        let empty_id = pool.intern("");
        debug_assert_eq!(empty_id, Self::EMPTY_STR_ID);
        let end_id = pool.intern("end");
        debug_assert_eq!(end_id, Self::END_NAME_ID);
        pool
    }
}

impl StrPool {
    pub const EMPTY_STR_ID: StrId = StrId::from_raw(1);
    pub const END_NAME_ID: StrId = StrId::from_raw(2);

    pub fn intern(&mut self, s: &str) -> StrId {
        let Self { buf, offsets, ids } = self;
        let hash = FxBuildHasher.hash_one(s);
        match ids.entry(
            hash,
            |&id| Self::span_str(buf, offsets, id) == s,
            |&id| FxBuildHasher.hash_one(Self::span_str(buf, offsets, id)),
        ) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                // The pool is specialized for use only in the generate crate. A
                // pool that has accumulated more than 4GB of data is not a use
                // case we support.
                let end = buf
                    .len()
                    .checked_add(s.len())
                    .and_then(|end| u32::try_from(end).ok())
                    .unwrap();
                // `offsets` starts with `[0]`, so `offsets.len()` is always >= 1 and equals
                // the next 1-based `StrId`. After bootstrapping `""` (len 0) and `"end"` (len 3),
                // every new string is unique and nonempty, so `offsets.len() <= buf.len() < end`.
                // The checked `end <= u32::MAX` bound therefore proves `raw` does not wrap and
                // stays in `1..=u32::MAX`.
                let raw = offsets.len() as u32;

                // SAFETY: `raw` is in `1..=u32::MAX` by the invariant above.
                let id = StrId(unsafe { NonZeroU32::new_unchecked(raw) });

                buf.push_str(s);
                offsets.push(end);
                entry.insert(id);
                id
            }
        }
    }

    #[must_use]
    pub fn get(&self, s: &str) -> Option<StrId> {
        let hash = FxBuildHasher.hash_one(s);
        self.ids
            .find(hash, |&id| {
                Self::span_str(&self.buf, &self.offsets, id) == s
            })
            .copied()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    #[inline]
    #[must_use]
    pub fn resolve(&self, id: StrId) -> &str {
        Self::span_str(&self.buf, &self.offsets, id)
    }

    #[inline]
    fn span_str<'a>(buf: &'a str, offsets: &[u32], id: StrId) -> &'a str {
        let i = id.index();
        let range = offsets[i] as usize..offsets[i + 1] as usize;
        // SAFETY: Offsets are private and only pushed by `intern`, recording `buf.len()`
        // after appending each complete `&str`. Every adjacent pair is therefore in bounds,
        // ordered, and on UTF-8 boundaries.
        unsafe { buf.get_unchecked(range) }
    }
}
