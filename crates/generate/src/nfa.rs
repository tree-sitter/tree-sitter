use std::{
    cmp::{Ordering, max},
    hash::{BuildHasher as _, Hash, Hasher},
    iter::ExactSizeIterator,
    ops::{Range, RangeInclusive},
};

use hashbrown::{HashTable, hash_table};
use rustc_hash::{FxBuildHasher, FxHashMap};

/// A set of characters represented as a vector of ranges.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct CharacterSet {
    ranges: Vec<Range<u32>>,
}

/// A borrowed [`CharacterSet`].
#[derive(PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct CharacterSlice {
    ranges: [Range<u32>],
}

/// The id of a set in a [`CharacterSetPool`]. Ids are canonical: two ids from the same pool are
/// equal exactly when their sets are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CharacterSetId(u32);

impl CharacterSetId {
    /// The empty set, which every pool has.
    pub const EMPTY: Self = Self(0);
}

/// One set's slice of [`CharacterSetPool::ranges`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CharacterSetSpan {
    start: u32,
    end: u32,
    /// How many characters the set has.
    char_count: u32,
    /// The set's lowest character and one past its highest. Both are 0 for the empty set.
    low: u32,
    high: u32,
    /// The set's hash.
    hash: u64,
}

/// Character sets, each distinct one stored once under a [`CharacterSetId`]. Splitting and
/// joining sets by id is memoized.
#[derive(Clone)]
pub struct CharacterSetPool {
    /// The ranges of every distinct set, concatenated in intern order.
    ranges: Vec<Range<u32>>,
    /// Each set's slice of `ranges`, indexed by id.
    spans: Vec<CharacterSetSpan>,
    /// The ids of every distinct set.
    ids: HashTable<CharacterSetId>,
    /// [`Self::split`]'s results, keyed with the smaller id first.
    split_memo: FxHashMap<(CharacterSetId, CharacterSetId), [CharacterSetId; 3]>,
    /// [`Self::union`]'s results, keyed with the smaller id first.
    union_memo: FxHashMap<(CharacterSetId, CharacterSetId), CharacterSetId>,
}

/// The id of a state in an [`Nfa`], its index in [`Nfa::states`].
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(transparent)]
pub struct NfaStateId(u32);

impl NfaStateId {
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    /// Whether two slices of ids are equal, compared in bulk.
    #[must_use]
    pub fn slices_eq(a: &[Self], b: &[Self]) -> bool {
        Self::as_u32s(a) == Self::as_u32s(b)
    }

    const fn as_u32s(ids: &[Self]) -> &[u32] {
        // SAFETY: `NfaStateId` is a transparent `u32`.
        unsafe { &*(std::ptr::from_ref(ids) as *const [u32]) }
    }
}

impl Hash for NfaStateId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }

    // Hash a slice of ids in one block, like `[u32]` does, instead of id by id.
    fn hash_slice<H: Hasher>(data: &[Self], state: &mut H) {
        u32::hash_slice(Self::as_u32s(data), state);
    }
}

/// A state in an NFA representing a regular grammar.
#[derive(Debug, PartialEq, Eq)]
pub enum NfaState {
    Advance {
        chars: CharacterSetId,
        state_id: NfaStateId,
        is_sep: bool,
        precedence: i32,
    },
    Split(NfaStateId, NfaStateId),
    Accept {
        variable_index: usize,
        precedence: i32,
    },
    /// The end of input. It has no transitions, as the lexer checks for eof separately.
    EndOfInput,
}

#[derive(PartialEq, Eq, Default)]
pub struct Nfa {
    pub states: Vec<NfaState>,
    /// The character sets of the [`NfaState::Advance`] states.
    pub char_sets: CharacterSetPool,
}

#[derive(Debug)]
pub struct NfaCursor<'a> {
    pub(crate) state_ids: Vec<NfaStateId>,
    nfa: &'a Nfa,
    /// The states `reset` has reached, including splits, in the order it reached them.
    reached: Vec<NfaStateId>,
    /// Whether each NFA state is in `reached`.
    is_reached: Vec<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct NfaTransition {
    pub characters: CharacterSetId,
    pub is_separator: bool,
    pub precedence: i32,
    pub states: Vec<NfaStateId>,
}

const END: u32 = char::MAX as u32 + 1;

/// Rewrites a set's ranges as they're read in order: once finished, the ranges that were read
/// are replaced by the ones that were kept.
struct RangeRewriter<'a> {
    /// The ranges of the set being rewritten
    ranges: &'a mut Vec<Range<u32>>,
    /// How many ranges have been kept. They are at the front of [`Self::ranges`].
    kept: usize,
    /// The index of the first range not read yet. Always >= [`Self::kept`].
    read: usize,
}

impl<'a> RangeRewriter<'a> {
    /// Starts reading at `ranges[start]`, keeping the ranges before it where they are.
    const fn new(ranges: &'a mut Vec<Range<u32>>, start: usize) -> Self {
        Self {
            ranges,
            kept: start,
            read: start,
        }
    }

    /// The next range, if any.
    #[inline]
    fn next(&mut self) -> Option<Range<u32>> {
        let range = self.ranges.get(self.read)?.clone();
        self.read += 1;
        Some(range)
    }

    /// Keeps a range, after the ones kept so far.
    #[inline]
    fn keep(&mut self, range: Range<u32>) {
        if self.kept < self.read {
            self.ranges[self.kept] = range;
        } else {
            debug_assert_eq!(self.kept, self.read);
            // Splitting a range can keep more ranges than were read.
            self.ranges.insert(self.kept, range);
            self.read += 1;
        }
        self.kept += 1;
    }

    /// Keeps `current`, the partly read range, if any, and every range not read yet.
    #[inline]
    fn finish(mut self, current: Option<Range<u32>>) {
        if let Some(range) = current {
            self.keep(range);
        }
        debug_assert!(self.kept <= self.read);
        if self.kept < self.read {
            self.ranges.drain(self.kept..self.read);
        }
    }
}

impl CharacterSet {
    /// Create a character set with a single character.
    #[must_use]
    pub const fn empty() -> Self {
        Self { ranges: Vec::new() }
    }

    /// Create a character set with a given *inclusive* range of characters.
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "Vec is the backing store for CharacterSet"
    )]
    #[cfg(test)]
    fn from_range(mut first: char, mut last: char) -> Self {
        if first > last {
            std::mem::swap(&mut first, &mut last);
        }
        Self {
            ranges: vec![(first as u32)..(last as u32 + 1)],
        }
    }

    /// Create a character set with a single character.
    #[must_use]
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "Vec is the backing store for CharacterSet"
    )]
    pub fn from_char(c: char) -> Self {
        Self {
            ranges: vec![(c as u32)..(c as u32 + 1)],
        }
    }

    /// Create a character set containing all characters *not* present
    /// in this character set.
    #[must_use]
    pub fn negate(mut self) -> Self {
        let mut i = 0;
        let mut previous_end = 0;
        while i < self.ranges.len() {
            let range = &mut self.ranges[i];
            let start = previous_end;
            previous_end = range.end;
            if start < range.start {
                self.ranges[i] = start..range.start;
                i += 1;
            } else {
                self.ranges.remove(i);
            }
        }
        if previous_end < END {
            self.ranges.push(previous_end..END);
        }
        self
    }

    #[cfg(test)]
    #[must_use]
    pub fn add_char(mut self, c: char) -> Self {
        self.add_int_range(0, c as u32, c as u32 + 1);
        self
    }

    #[must_use]
    pub fn add_range(mut self, start: char, end: char) -> Self {
        self.add_int_range(0, start as u32, end as u32 + 1);
        self
    }

    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn add(mut self, other: &CharacterSlice) -> Self {
        let mut index = 0;
        for range in &other.ranges {
            index = self.add_int_range(index, range.start, range.end);
        }
        self
    }

    pub fn assign(&mut self, other: &CharacterSlice) {
        self.ranges.clear();
        self.ranges.extend_from_slice(&other.ranges);
    }

    fn add_int_range(&mut self, mut i: usize, start: u32, end: u32) -> usize {
        // Regex character classes provide sorted, disjoint ranges.
        if self.ranges.last().is_none_or(|range| range.end < start) {
            let index = self.ranges.len();
            self.ranges.push(start..end);
            return index;
        }
        while i < self.ranges.len() {
            let range = &mut self.ranges[i];
            if range.start > end {
                self.ranges.insert(i, start..end);
                return i;
            }
            if range.end >= start {
                range.end = range.end.max(end);
                range.start = range.start.min(start);

                // Join this range with the next range if needed.
                while i + 1 < self.ranges.len() && self.ranges[i + 1].start <= self.ranges[i].end {
                    self.ranges[i].end = self.ranges[i].end.max(self.ranges[i + 1].end);
                    self.ranges.remove(i + 1);
                }

                return i;
            }
            i += 1;
        }
        self.ranges.push(start..end);
        i
    }

    /// Get the set of characters that are present in both this set
    /// and the other set. Remove those common characters from both
    /// of the operands.
    #[allow(clippy::return_self_not_must_use)]
    pub fn remove_intersection(&mut self, other: &mut Self) -> Self {
        // The ranges before the first overlap stay where they are.
        let Some((left_start, right_start)) = self.first_overlap(other) else {
            return Self::empty();
        };
        let mut intersection = Vec::new();
        let mut left = RangeRewriter::new(&mut self.ranges, left_start);
        let mut right = RangeRewriter::new(&mut other.ranges, right_start);
        let mut left_range = left.next();
        let mut right_range = right.next();
        while let (Some(l), Some(r)) = (&mut left_range, &mut right_range) {
            if l.end <= r.start {
                // [ L ]
                //     [ R ]
                left.keep(l.clone());
                left_range = left.next();
            } else if r.end <= l.start {
                //     [ L ]
                // [ R ]
                right.keep(r.clone());
                right_range = right.next();
            } else {
                // The ranges overlap. Either one can start first, or both together, and either
                // one can end first, or both together. The starts are handled first, then the
                // ends.
                //
                // Up to the later start, the characters are only in the range that starts
                // first, so that part stays in its set.
                //
                // [ L ...            [ L ...
                //   [ R ...    or  [ R ...
                if l.start < r.start {
                    left.keep(l.start..r.start);
                    l.start = r.start;
                } else if r.start < l.start {
                    right.keep(r.start..l.start);
                    r.start = l.start;
                }

                // Both ranges now start together, and up to the earlier end, the characters
                // are in both sets. A range that ends there is used up, so the next range from
                // its set takes its place, and the rest of the other range is compared with it.
                //
                // [ L ]            [ L ]          [  L  ]
                // [  R  ]    or    [ R ]    or    [ R ]
                let end = l.end.min(r.end);
                intersection.push(l.start..end);
                l.start = end;
                r.start = end;
                if l.start == l.end {
                    left_range = left.next();
                }
                if r.start == r.end {
                    right_range = right.next();
                }
            }
        }
        left.finish(left_range);
        right.finish(right_range);
        Self {
            ranges: intersection,
        }
    }

    /// Produces a `CharacterSet` containing every character in `self` that is not present in
    /// `other`.
    #[allow(
        clippy::must_use_candidate,
        clippy::return_self_not_must_use,
        dead_code
    )]
    pub fn difference(mut self, mut other: Self) -> Self {
        self.remove_intersection(&mut other);
        self
    }

    /// Produces a `CharacterSet` containing every character that is in _exactly one_ of `self` or
    /// `other`, but is not present in both sets.
    #[cfg(test)]
    fn symmetric_difference(mut self, mut other: Self) -> Self {
        self.remove_intersection(&mut other);
        self.add(&other)
    }
}

impl Ord for CharacterSet {
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(&**other)
    }
}

impl PartialOrd for CharacterSet {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Debug for CharacterSet {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

impl CharacterSlice {
    const fn new(ranges: &[Range<u32>]) -> &Self {
        // SAFETY: `CharacterSlice` is a transparent `[Range<u32>]`.
        unsafe { &*(std::ptr::from_ref(ranges) as *const Self) }
    }

    /// How many characters the set has.
    #[must_use]
    pub fn char_count(&self) -> usize {
        self.ranges.iter().map(ExactSizeIterator::len).sum()
    }

    /// The characters only in `self`, the characters only in `other`, and the characters in both.
    fn split(&self, other: &Self) -> [CharacterSet; 3] {
        let mut left_only = Vec::new();
        let mut right_only = Vec::new();
        let mut both = Vec::new();
        let mut left_ranges = self.ranges.iter();
        let mut right_ranges = other.ranges.iter();
        let mut left = left_ranges.next().cloned();
        let mut right = right_ranges.next().cloned();
        while let (Some(l), Some(r)) = (&mut left, &mut right) {
            if l.end <= r.start {
                left_only.push(l.clone());
                left = left_ranges.next().cloned();
            } else if r.end <= l.start {
                right_only.push(r.clone());
                right = right_ranges.next().cloned();
            } else {
                if l.start < r.start {
                    left_only.push(l.start..r.start);
                    l.start = r.start;
                } else if r.start < l.start {
                    right_only.push(r.start..l.start);
                    r.start = l.start;
                }
                let end = l.end.min(r.end);
                both.push(l.start..end);
                l.start = end;
                r.start = end;
                if l.start == l.end {
                    left = left_ranges.next().cloned();
                }
                if r.start == r.end {
                    right = right_ranges.next().cloned();
                }
            }
        }
        left_only.extend(left);
        left_only.extend(left_ranges.cloned());
        right_only.extend(right);
        right_only.extend(right_ranges.cloned());
        [
            CharacterSet { ranges: left_only },
            CharacterSet { ranges: right_only },
            CharacterSet { ranges: both },
        ]
    }

    /// The characters in either set.
    fn union(&self, other: &Self) -> CharacterSet {
        // Large sets are often joined with small ones, so each of the smaller set's ranges finds
        // its place in the larger set by a binary search, and the larger set's ranges in between
        // are copied as they are.
        let (mut large, small) = if self.ranges.len() >= other.ranges.len() {
            (&self.ranges, &other.ranges)
        } else {
            (&other.ranges, &self.ranges)
        };
        let mut ranges = Vec::<Range<u32>>::with_capacity(large.len() + small.len());
        for range in small {
            // The larger set's ranges before this one, not touching it.
            let before = large.partition_point(|r| r.end < range.start);
            ranges.extend_from_slice(&large[..before]);
            large = &large[before..];
            // The ones that overlap or touch it are merged into it.
            let touching = large.partition_point(|r| r.start <= range.end);
            let mut range = range.clone();
            if let Some(last) = large[..touching].last() {
                range.start = range.start.min(large[0].start);
                range.end = range.end.max(last.end);
            }
            large = &large[touching..];
            // So is the previous range, if it reaches this one.
            match ranges.last_mut() {
                Some(last) if last.end >= range.start => last.end = last.end.max(range.end),
                _ => ranges.push(range),
            }
        }
        ranges.extend_from_slice(large);
        CharacterSet { ranges }
    }

    /// Orders two sets with the same number of characters, like [`Ord`].
    fn cmp_ranges(&self, other: &Self) -> Ordering {
        for (left_range, right_range) in self.ranges.iter().zip(other.ranges.iter()) {
            let cmp = left_range.len().cmp(&right_range.len());
            if cmp != Ordering::Equal {
                return cmp;
            }

            for (left, right) in left_range.clone().zip(right_range.clone()) {
                let cmp = left.cmp(&right);
                if cmp != Ordering::Equal {
                    return cmp;
                }
            }
        }
        Ordering::Equal
    }

    #[must_use]
    pub fn does_intersect(&self, other: &Self) -> bool {
        self.first_overlap(other).is_some()
    }

    /// The indices of the first range in `self` and the first range in `other` that overlap.
    fn first_overlap(&self, other: &Self) -> Option<(usize, usize)> {
        let mut left_index = 0;
        let mut right_index = 0;
        while let (Some(left), Some(right)) =
            (self.ranges.get(left_index), other.ranges.get(right_index))
        {
            if left.end <= right.start {
                // [ L ]
                //     [ R ]
                left_index += 1;
            } else if left.start >= right.end {
                //     [ L ]
                // [ R ]
                right_index += 1;
            } else {
                return Some((left_index, right_index));
            }
        }
        None
    }

    pub fn char_codes(&self) -> impl Iterator<Item = u32> + '_ {
        self.ranges.iter().flat_map(Clone::clone)
    }

    pub fn chars(&self) -> impl Iterator<Item = char> + '_ {
        self.char_codes().filter_map(char::from_u32)
    }

    #[must_use]
    pub const fn range_count(&self) -> usize {
        self.ranges.len()
    }

    pub fn ranges(&self) -> impl Iterator<Item = RangeInclusive<char>> + '_ {
        self.ranges.iter().filter_map(|range| {
            let start = range.clone().find_map(char::from_u32)?;
            let end = (range.start..range.end).rev().find_map(char::from_u32)?;
            Some(start..=end)
        })
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Get a reduced list of character ranges, assuming that a given
    /// set of characters can be safely ignored.
    #[must_use]
    pub fn simplify_ignoring(&self, ruled_out_characters: &Self) -> CharacterSet {
        let mut prev_range: Option<Range<u32>> = None;
        CharacterSet {
            ranges: self
                .ranges
                .iter()
                .map(|range| Some(range.clone()))
                .chain([None])
                .filter_map(move |range| {
                    if let Some(range) = &range {
                        if ruled_out_characters.contains_codepoint_range(range.clone()) {
                            return None;
                        }

                        if let Some(prev_range) = &mut prev_range
                            && ruled_out_characters
                                .contains_codepoint_range(prev_range.end..range.start)
                        {
                            prev_range.end = range.end;
                            return None;
                        }
                    }

                    let result = prev_range.clone();
                    prev_range = range;
                    result
                })
                .collect(),
        }
    }

    #[must_use]
    pub fn contains_codepoint_range(&self, seek_range: Range<u32>) -> bool {
        let ix = match self.ranges.binary_search_by(|probe| {
            if probe.end <= seek_range.start {
                Ordering::Less
            } else if probe.start > seek_range.start {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }) {
            Ok(ix) | Err(ix) => ix,
        };
        self.ranges
            .get(ix)
            .is_some_and(|range| range.start <= seek_range.start && range.end >= seek_range.end)
    }

    #[must_use]
    pub fn contains(&self, c: char) -> bool {
        self.contains_codepoint_range(c as u32..c as u32 + 1)
    }
}

impl std::ops::Deref for CharacterSet {
    type Target = CharacterSlice;

    fn deref(&self) -> &CharacterSlice {
        CharacterSlice::new(&self.ranges)
    }
}

impl std::borrow::Borrow<CharacterSlice> for CharacterSet {
    fn borrow(&self) -> &CharacterSlice {
        self
    }
}

impl ToOwned for CharacterSlice {
    type Owned = CharacterSet;

    fn to_owned(&self) -> CharacterSet {
        CharacterSet {
            ranges: self.ranges.to_vec(),
        }
    }
}

impl Ord for CharacterSlice {
    fn cmp(&self, other: &Self) -> Ordering {
        self.char_count()
            .cmp(&other.char_count())
            .then_with(|| self.cmp_ranges(other))
    }
}

impl PartialOrd for CharacterSlice {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Debug for CharacterSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "CharacterSet [")?;
        let mut set = self.to_owned();
        if self.contains(char::MAX) {
            write!(f, "^ ")?;
            set = set.negate();
        }
        for (i, range) in set.ranges().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{range:?}")?;
        }
        write!(f, "]")?;
        Ok(())
    }
}

impl Default for CharacterSetPool {
    fn default() -> Self {
        let mut pool = Self {
            ranges: Vec::new(),
            spans: Vec::new(),
            ids: HashTable::new(),
            split_memo: FxHashMap::default(),
            union_memo: FxHashMap::default(),
        };
        let empty = pool.intern(&CharacterSet::empty());
        debug_assert_eq!(empty, CharacterSetId::EMPTY);
        pool
    }
}

impl PartialEq for CharacterSetPool {
    fn eq(&self, other: &Self) -> bool {
        self.ranges == other.ranges && self.spans == other.spans
    }
}

impl Eq for CharacterSetPool {}

impl CharacterSetPool {
    /// The set with id `id`.
    #[must_use]
    pub fn get(&self, id: CharacterSetId) -> &CharacterSlice {
        Self::slice(&self.ranges, &self.spans, id)
    }

    fn slice<'a>(
        ranges: &'a [Range<u32>],
        spans: &[CharacterSetSpan],
        id: CharacterSetId,
    ) -> &'a CharacterSlice {
        let span = spans[id.0 as usize];
        CharacterSlice::new(&ranges[span.start as usize..span.end as usize])
    }

    /// The id of `set`, adding it if it's new.
    pub fn intern(&mut self, set: &CharacterSlice) -> CharacterSetId {
        let Self {
            ranges, spans, ids, ..
        } = self;
        let hash = FxBuildHasher.hash_one(set);
        match ids.entry(
            hash,
            |&id| Self::slice(ranges, spans, id) == set,
            |&id| spans[id.0 as usize].hash,
        ) {
            hash_table::Entry::Occupied(entry) => *entry.get(),
            hash_table::Entry::Vacant(entry) => {
                let id = CharacterSetId(spans.len() as u32);
                let start = ranges.len() as u32;
                ranges.extend_from_slice(&set.ranges);
                spans.push(CharacterSetSpan {
                    start,
                    end: ranges.len() as u32,
                    char_count: set.char_count() as u32,
                    low: set.ranges.first().map_or(0, |range| range.start),
                    high: set.ranges.last().map_or(0, |range| range.end),
                    hash,
                });
                entry.insert(id);
                id
            }
        }
    }

    /// Splits two sets into the characters only in `left`, the characters only in `right`, and
    /// the characters in both, like [`CharacterSet::remove_intersection`].
    pub fn split(&mut self, left: CharacterSetId, right: CharacterSetId) -> [CharacterSetId; 3] {
        if left == right {
            return [CharacterSetId::EMPTY, CharacterSetId::EMPTY, left];
        }
        // Sets whose characters lie in separate intervals have none in common. This includes
        // the empty set.
        let (left_span, right_span) = (self.spans[left.0 as usize], self.spans[right.0 as usize]);
        if left_span.high <= right_span.low || right_span.high <= left_span.low {
            return [left, right, CharacterSetId::EMPTY];
        }
        let key = (left.min(right), left.max(right));
        let [first_only, second_only, both] = if let Some(&result) = self.split_memo.get(&key) {
            result
        } else {
            let (first, second) = (self.get(key.0), self.get(key.1));
            let result = if first.does_intersect(second) {
                let [first_only, second_only, both] = first.split(second);
                [
                    self.intern(&first_only),
                    self.intern(&second_only),
                    self.intern(&both),
                ]
            } else {
                [key.0, key.1, CharacterSetId::EMPTY]
            };
            self.split_memo.insert(key, result);
            result
        };
        if left < right {
            [first_only, second_only, both]
        } else {
            [second_only, first_only, both]
        }
    }

    /// The characters in either set.
    pub fn union(&mut self, left: CharacterSetId, right: CharacterSetId) -> CharacterSetId {
        if left == right || right == CharacterSetId::EMPTY {
            return left;
        }
        if left == CharacterSetId::EMPTY {
            return right;
        }
        let key = (left.min(right), left.max(right));
        if let Some(&id) = self.union_memo.get(&key) {
            return id;
        }
        let set = self.get(key.0).union(self.get(key.1));
        let id = self.intern(&set);
        self.union_memo.insert(key, id);
        id
    }

    /// Orders two sets like [`CharacterSet`]'s [`Ord`].
    #[must_use]
    pub fn cmp(&self, left: CharacterSetId, right: CharacterSetId) -> Ordering {
        if left == right {
            return Ordering::Equal;
        }
        let left_count = self.spans[left.0 as usize].char_count;
        let right_count = self.spans[right.0 as usize].char_count;
        left_count
            .cmp(&right_count)
            .then_with(|| self.get(left).cmp_ranges(self.get(right)))
    }
}

impl Nfa {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn last_state_id(&self) -> NfaStateId {
        assert_ne!(self.states, [] as [NfaState; 0]);
        NfaStateId(self.states.len() as u32 - 1)
    }

    /// The id of every state, in order.
    pub fn state_ids(&self) -> impl Iterator<Item = NfaStateId> {
        (0..self.states.len() as u32).map(NfaStateId)
    }
}

impl std::fmt::Debug for Nfa {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(f, "Nfa {{ states: {{")?;
        for (i, state) in self.states.iter().enumerate() {
            writeln!(f, "  {i}: {state:?},")?;
        }
        write!(f, "}} }}")?;
        Ok(())
    }
}

impl<'a> NfaCursor<'a> {
    #[must_use]
    pub fn new(nfa: &'a Nfa, states: Vec<NfaStateId>) -> Self {
        let mut result = Self {
            nfa,
            state_ids: Vec::new(),
            reached: Vec::new(),
            is_reached: vec![false; nfa.states.len()],
        };
        result.reset(states);
        result
    }

    /// Sets the cursor to the given states and every state their splits lead to.
    pub fn reset(&mut self, mut states: Vec<NfaStateId>) {
        // Without a split, the states are their own closure.
        if !states
            .iter()
            .any(|&id| matches!(self.nfa.states[id.index()], NfaState::Split(..)))
        {
            states.sort_unstable();
            states.dedup();
            self.state_ids = states;
            return;
        }
        self.state_ids.clear();
        self.reached.clear();
        for state_id in states {
            self.reach(state_id);
        }
        for i in 0.. {
            let Some(&state_id) = self.reached.get(i) else {
                break;
            };
            if let NfaState::Split(left, right) = self.nfa.states[state_id.index()] {
                self.reach(left);
                self.reach(right);
            } else {
                self.state_ids.push(state_id);
            }
        }
        for &state_id in &self.reached {
            self.is_reached[state_id.index()] = false;
        }
        self.state_ids.sort_unstable();
    }

    fn reach(&mut self, state_id: NfaStateId) {
        if !std::mem::replace(&mut self.is_reached[state_id.index()], true) {
            self.reached.push(state_id);
        }
    }

    pub fn force_reset(&mut self, states: &[NfaStateId]) {
        self.state_ids.clear();
        self.state_ids.extend_from_slice(states);
    }

    pub fn transition_chars(&self) -> impl Iterator<Item = (CharacterSetId, bool)> {
        self.raw_transitions().map(|t| (t.0, t.1))
    }

    #[must_use]
    pub fn transitions(&self, char_sets: &mut CharacterSetPool) -> Vec<NfaTransition> {
        Self::group_transitions(char_sets, self.raw_transitions())
    }

    /// Like [`transitions()`](Self::transitions) but also returns whether any raw NFA transition
    /// is a separator. This is computed in the same pass, avoiding a second
    /// iteration over `state_ids` for callers that need both.
    #[must_use]
    pub fn transitions_and_any_sep(
        &self,
        char_sets: &mut CharacterSetPool,
    ) -> (Vec<NfaTransition>, bool) {
        let mut any_sep = false;
        let result = Self::group_transitions(
            char_sets,
            self.raw_transitions().map(|(chars, is_sep, prec, state)| {
                any_sep |= is_sep;
                (chars, is_sep, prec, state)
            }),
        );
        (result, any_sep)
    }

    fn raw_transitions(&self) -> impl Iterator<Item = (CharacterSetId, bool, i32, NfaStateId)> {
        self.state_ids.iter().filter_map(move |id| {
            if let NfaState::Advance {
                chars,
                state_id,
                precedence,
                is_sep,
            } = &self.nfa.states[id.index()]
            {
                Some((*chars, *is_sep, *precedence, *state_id))
            } else {
                None
            }
        })
    }

    fn group_transitions(
        char_sets: &mut CharacterSetPool,
        iter: impl Iterator<Item = (CharacterSetId, bool, i32, NfaStateId)>,
    ) -> Vec<NfaTransition> {
        let mut result = Vec::<NfaTransition>::new();
        for (mut chars, is_sep, prec, state) in iter {
            let mut i = 0;
            while i < result.len() && chars != CharacterSetId::EMPTY {
                let [left, right, intersection] = char_sets.split(result[i].characters, chars);
                if intersection != CharacterSetId::EMPTY {
                    result[i].characters = left;
                    chars = right;
                    let chars_is_empty = left == CharacterSetId::EMPTY;
                    let mut intersection_states = if chars_is_empty {
                        std::mem::take(&mut result[i].states)
                    } else {
                        result[i].states.clone()
                    };
                    if let Err(j) = intersection_states.binary_search(&state) {
                        intersection_states.insert(j, state);
                    }
                    let intersection_transition = NfaTransition {
                        characters: intersection,
                        is_separator: result[i].is_separator && is_sep,
                        precedence: max(result[i].precedence, prec),
                        states: intersection_states,
                    };
                    if chars_is_empty {
                        result[i] = intersection_transition;
                    } else {
                        // Push to the tail instead of inserting at i (which
                        // would be O(n)). After the split, the new `chars` (C')
                        // and `intersection` (I = A∩C) are disjoint, so when
                        // the loop later reaches I at the tail, splitting (I, C'')
                        // will find nothing in common. The final sort makes
                        // mid-loop ordering irrelevant.
                        result.push(intersection_transition);
                    }
                }
                i += 1;
            }
            if chars != CharacterSetId::EMPTY {
                result.push(NfaTransition {
                    characters: chars,
                    precedence: prec,
                    states: vec![state],
                    is_separator: is_sep,
                });
            }
        }

        let mut i = 0;
        while i < result.len() {
            for j in 0..i {
                if NfaStateId::slices_eq(&result[j].states, &result[i].states)
                    && result[j].is_separator == result[i].is_separator
                    && result[j].precedence == result[i].precedence
                {
                    result[j].characters =
                        char_sets.union(result[j].characters, result[i].characters);
                    result.swap_remove(i);
                    i -= 1;
                    break;
                }
            }
            i += 1;
        }

        result.sort_unstable_by(|a, b| char_sets.cmp(a.characters, b.characters));
        result
    }

    pub fn completions(&self) -> impl Iterator<Item = (usize, i32)> + '_ {
        self.state_ids.iter().filter_map(move |state_id| {
            if let NfaState::Accept {
                variable_index,
                precedence,
            } = self.nfa.states[state_id.index()]
            {
                Some((variable_index, precedence))
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_adding_ranges() {
        let mut set = CharacterSet::empty()
            .add_range('c', 'm')
            .add_range('q', 's');

        // within existing range
        set = set.add_char('d');
        assert_eq!(
            set,
            CharacterSet::empty()
                .add_range('c', 'm')
                .add_range('q', 's')
        );

        // at end of existing range
        set = set.add_char('m');
        assert_eq!(
            set,
            CharacterSet::empty()
                .add_range('c', 'm')
                .add_range('q', 's')
        );

        // adjacent to end of existing range
        set = set.add_char('n');
        assert_eq!(
            set,
            CharacterSet::empty()
                .add_range('c', 'n')
                .add_range('q', 's')
        );

        // filling gap between existing ranges
        set = set.add_range('o', 'p');
        assert_eq!(set, CharacterSet::empty().add_range('c', 's'));

        set = CharacterSet::empty()
            .add_range('c', 'f')
            .add_range('i', 'l')
            .add_range('n', 'r');
        set = set.add_range('d', 'o');
        assert_eq!(set, CharacterSet::empty().add_range('c', 'r'));
    }

    #[test]
    fn test_adding_sorted_ranges() {
        let expected = (0..4096).map(|i| (4 * i)..(4 * i + 2)).collect::<Vec<_>>();
        let mut set = CharacterSet::empty();
        for range in &expected {
            set = set.add_range(
                char::from_u32(range.start).unwrap(),
                char::from_u32(range.end - 1).unwrap(),
            );
        }
        assert_eq!(set.ranges, expected);

        // A touching range must still merge with the tail, not be appended.
        let end = expected.last().unwrap().end;
        set = set.add_range(char::from_u32(end).unwrap(), char::MAX);
        assert_eq!(set.range_count(), expected.len());
        assert_eq!(set.ranges.last().unwrap().end, END);
    }

    #[test]
    fn test_adding_sets() {
        let set1 = CharacterSet::empty()
            .add_range('c', 'f')
            .add_range('i', 'l');
        let set2 = CharacterSet::empty().add_range('b', 'g').add_char('h');
        assert_eq!(
            set1.add(&set2),
            CharacterSet::empty()
                .add_range('b', 'g')
                .add_range('h', 'l')
        );
    }

    #[test]
    fn test_group_transitions() {
        #[derive(Debug, PartialEq)]
        struct Expected {
            characters: CharacterSet,
            is_separator: bool,
            precedence: i32,
            states: Vec<NfaStateId>,
        }

        let table = [
            // overlapping character classes
            (
                vec![
                    (CharacterSet::empty().add_range('a', 'f'), false, 0, 1),
                    (CharacterSet::empty().add_range('d', 'i'), false, 1, 2),
                ],
                vec![
                    Expected {
                        characters: CharacterSet::empty().add_range('a', 'c'),
                        is_separator: false,
                        precedence: 0,
                        states: vec![NfaStateId(1)],
                    },
                    Expected {
                        characters: CharacterSet::empty().add_range('d', 'f'),
                        is_separator: false,
                        precedence: 1,
                        states: vec![NfaStateId(1), NfaStateId(2)],
                    },
                    Expected {
                        characters: CharacterSet::empty().add_range('g', 'i'),
                        is_separator: false,
                        precedence: 1,
                        states: vec![NfaStateId(2)],
                    },
                ],
            ),
            // large character class followed by many individual characters
            (
                vec![
                    (CharacterSet::empty().add_range('a', 'z'), false, 0, 1),
                    (CharacterSet::empty().add_char('d'), false, 0, 2),
                    (CharacterSet::empty().add_char('i'), false, 0, 3),
                    (CharacterSet::empty().add_char('f'), false, 0, 4),
                ],
                vec![
                    Expected {
                        characters: CharacterSet::empty().add_char('d'),
                        is_separator: false,
                        precedence: 0,
                        states: vec![NfaStateId(1), NfaStateId(2)],
                    },
                    Expected {
                        characters: CharacterSet::empty().add_char('f'),
                        is_separator: false,
                        precedence: 0,
                        states: vec![NfaStateId(1), NfaStateId(4)],
                    },
                    Expected {
                        characters: CharacterSet::empty().add_char('i'),
                        is_separator: false,
                        precedence: 0,
                        states: vec![NfaStateId(1), NfaStateId(3)],
                    },
                    Expected {
                        characters: CharacterSet::empty()
                            .add_range('a', 'c')
                            .add_char('e')
                            .add_range('g', 'h')
                            .add_range('j', 'z'),
                        is_separator: false,
                        precedence: 0,
                        states: vec![NfaStateId(1)],
                    },
                ],
            ),
            // negated character class followed by an individual character
            (
                vec![
                    (CharacterSet::empty().add_char('0'), false, 0, 1),
                    (CharacterSet::empty().add_char('b'), false, 0, 2),
                    (
                        CharacterSet::empty().add_range('a', 'f').negate(),
                        false,
                        0,
                        3,
                    ),
                    (CharacterSet::empty().add_char('c'), false, 0, 4),
                ],
                vec![
                    Expected {
                        characters: CharacterSet::empty().add_char('0'),
                        precedence: 0,
                        states: vec![NfaStateId(1), NfaStateId(3)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::empty().add_char('b'),
                        precedence: 0,
                        states: vec![NfaStateId(2)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::empty().add_char('c'),
                        precedence: 0,
                        states: vec![NfaStateId(4)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::empty()
                            .add_range('a', 'f')
                            .add_char('0')
                            .negate(),
                        precedence: 0,
                        states: vec![NfaStateId(3)],
                        is_separator: false,
                    },
                ],
            ),
            // multiple negated character classes
            (
                vec![
                    (CharacterSet::from_char('a'), false, 0, 1),
                    (CharacterSet::from_range('a', 'c').negate(), false, 0, 2),
                    (CharacterSet::from_char('g'), false, 0, 6),
                    (CharacterSet::from_range('d', 'f').negate(), false, 0, 3),
                    (CharacterSet::from_range('g', 'i').negate(), false, 0, 4),
                    (CharacterSet::from_char('g'), false, 0, 5),
                ],
                vec![
                    Expected {
                        characters: CharacterSet::from_char('a'),
                        precedence: 0,
                        states: vec![NfaStateId(1), NfaStateId(3), NfaStateId(4)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::from_char('g'),
                        precedence: 0,
                        states: vec![NfaStateId(2), NfaStateId(3), NfaStateId(5), NfaStateId(6)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::from_range('b', 'c'),
                        precedence: 0,
                        states: vec![NfaStateId(3), NfaStateId(4)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::from_range('h', 'i'),
                        precedence: 0,
                        states: vec![NfaStateId(2), NfaStateId(3)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::from_range('d', 'f'),
                        precedence: 0,
                        states: vec![NfaStateId(2), NfaStateId(4)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::from_range('a', 'i').negate(),
                        precedence: 0,
                        states: vec![NfaStateId(2), NfaStateId(3), NfaStateId(4)],
                        is_separator: false,
                    },
                ],
            ),
            // disjoint characters with same state
            (
                vec![
                    (CharacterSet::from_char('a'), false, 0, 1),
                    (CharacterSet::from_char('b'), false, 0, 2),
                    (CharacterSet::from_char('c'), false, 0, 1),
                    (CharacterSet::from_char('d'), false, 0, 1),
                    (CharacterSet::from_char('e'), false, 0, 2),
                ],
                vec![
                    Expected {
                        characters: CharacterSet::empty().add_char('b').add_char('e'),
                        precedence: 0,
                        states: vec![NfaStateId(2)],
                        is_separator: false,
                    },
                    Expected {
                        characters: CharacterSet::empty().add_char('a').add_range('c', 'd'),
                        precedence: 0,
                        states: vec![NfaStateId(1)],
                        is_separator: false,
                    },
                ],
            ),
        ];

        for (i, row) in table.iter().enumerate() {
            let mut char_sets = CharacterSetPool::default();
            let raw = row
                .0
                .iter()
                .map(|(chars, is_sep, prec, id)| {
                    (char_sets.intern(chars), *is_sep, *prec, NfaStateId(*id))
                })
                .collect::<Vec<_>>();
            let transitions = NfaCursor::group_transitions(&mut char_sets, raw.into_iter())
                .into_iter()
                .map(|t| Expected {
                    characters: char_sets.get(t.characters).to_owned(),
                    is_separator: t.is_separator,
                    precedence: t.precedence,
                    states: t.states,
                })
                .collect::<Vec<_>>();
            assert_eq!(transitions, row.1, "row {i}");
        }
    }

    #[test]
    fn test_character_set_intersection_difference_ops() {
        struct Row {
            left: CharacterSet,
            right: CharacterSet,
            left_only: CharacterSet,
            right_only: CharacterSet,
            intersection: CharacterSet,
        }

        let rows = [
            // [ L ]
            //     [ R ]
            Row {
                left: CharacterSet::from_range('a', 'f'),
                right: CharacterSet::from_range('g', 'm'),
                left_only: CharacterSet::from_range('a', 'f'),
                right_only: CharacterSet::from_range('g', 'm'),
                intersection: CharacterSet::empty(),
            },
            // [ L ]
            //   [ R ]
            Row {
                left: CharacterSet::from_range('a', 'f'),
                right: CharacterSet::from_range('c', 'i'),
                left_only: CharacterSet::from_range('a', 'b'),
                right_only: CharacterSet::from_range('g', 'i'),
                intersection: CharacterSet::from_range('c', 'f'),
            },
            // [  L  ]
            //   [ R ]
            Row {
                left: CharacterSet::from_range('a', 'f'),
                right: CharacterSet::from_range('d', 'f'),
                left_only: CharacterSet::from_range('a', 'c'),
                right_only: CharacterSet::empty(),
                intersection: CharacterSet::from_range('d', 'f'),
            },
            // [   L   ]
            //   [ R ]
            Row {
                left: CharacterSet::from_range('a', 'm'),
                right: CharacterSet::from_range('d', 'f'),
                left_only: CharacterSet::empty()
                    .add_range('a', 'c')
                    .add_range('g', 'm'),
                right_only: CharacterSet::empty(),
                intersection: CharacterSet::from_range('d', 'f'),
            },
            // [    L    ]
            //         [R]
            Row {
                left: CharacterSet::from_range(',', '/'),
                right: CharacterSet::from_char('/'),
                left_only: CharacterSet::from_range(',', '.'),
                right_only: CharacterSet::empty(),
                intersection: CharacterSet::from_char('/'),
            },
            // [    L    ]
            //         [R]
            Row {
                left: CharacterSet::from_range(',', '/'),
                right: CharacterSet::from_char('/'),
                left_only: CharacterSet::from_range(',', '.'),
                right_only: CharacterSet::empty(),
                intersection: CharacterSet::from_char('/'),
            },
            // [ L1 ] [ L2 ]
            //    [  R  ]
            Row {
                left: CharacterSet::empty()
                    .add_range('a', 'e')
                    .add_range('h', 'l'),
                right: CharacterSet::from_range('c', 'i'),
                left_only: CharacterSet::empty()
                    .add_range('a', 'b')
                    .add_range('j', 'l'),
                right_only: CharacterSet::from_range('f', 'g'),
                intersection: CharacterSet::empty()
                    .add_range('c', 'e')
                    .add_range('h', 'i'),
            },
            // [       L       ]
            //   [R1]    [R2]
            Row {
                left: CharacterSet::from_range('a', 'm'),
                right: CharacterSet::empty()
                    .add_range('c', 'd')
                    .add_range('h', 'i'),
                left_only: CharacterSet::empty()
                    .add_range('a', 'b')
                    .add_range('e', 'g')
                    .add_range('j', 'm'),
                right_only: CharacterSet::empty(),
                intersection: CharacterSet::empty()
                    .add_range('c', 'd')
                    .add_range('h', 'i'),
            },
            // [L1] [L2] [L3] [L4] [L5]
            // [R1]      [R2]
            Row {
                left: CharacterSet::empty()
                    .add_range('a', 'b')
                    .add_range('d', 'e')
                    .add_range('g', 'h')
                    .add_range('j', 'k')
                    .add_range('m', 'n'),
                right: CharacterSet::empty()
                    .add_range('a', 'b')
                    .add_range('g', 'h'),
                left_only: CharacterSet::empty()
                    .add_range('d', 'e')
                    .add_range('j', 'k')
                    .add_range('m', 'n'),
                right_only: CharacterSet::empty(),
                intersection: CharacterSet::empty()
                    .add_range('a', 'b')
                    .add_range('g', 'h'),
            },
            // [L1] [ L2 ]
            //        [R]
            Row {
                left: CharacterSet::empty()
                    .add_range('a', 'b')
                    .add_range('d', 'f'),
                right: CharacterSet::from_range('e', 'f'),
                left_only: CharacterSet::empty()
                    .add_range('a', 'b')
                    .add_range('d', 'd'),
                right_only: CharacterSet::empty(),
                intersection: CharacterSet::from_range('e', 'f'),
            },
        ];

        for (i, row) in rows.iter().enumerate() {
            let mut left = row.left.clone();
            let mut right = row.right.clone();
            assert_eq!(
                left.remove_intersection(&mut right),
                row.intersection,
                "row {i}a: {:?} && {:?}",
                row.left,
                row.right
            );
            assert_eq!(
                left, row.left_only,
                "row {i}a: {:?} - {:?}",
                row.left, row.right
            );
            assert_eq!(
                right, row.right_only,
                "row {i}a: {:?} - {:?}",
                row.right, row.left
            );

            let mut left = row.left.clone();
            let mut right = row.right.clone();
            assert_eq!(
                right.remove_intersection(&mut left),
                row.intersection,
                "row {i}b: {:?} && {:?}",
                row.left,
                row.right
            );
            assert_eq!(
                left, row.left_only,
                "row {i}b: {:?} - {:?}",
                row.left, row.right
            );
            assert_eq!(
                right, row.right_only,
                "row {i}b: {:?} - {:?}",
                row.right, row.left
            );

            assert_eq!(
                row.left.clone().difference(row.right.clone()),
                row.left_only,
                "row {i}b: {:?} -- {:?}",
                row.left,
                row.right
            );

            let symm_difference = row.left_only.clone().add(&row.right_only);
            assert_eq!(
                row.left.clone().symmetric_difference(row.right.clone()),
                symm_difference,
                "row {i}b: {:?} ~~ {:?}",
                row.left,
                row.right
            );
        }
    }

    #[test]
    fn test_character_set_does_intersect() {
        let (a, b) = (CharacterSet::empty(), CharacterSet::empty());
        assert!(!a.does_intersect(&b));
        assert!(!b.does_intersect(&a));

        let (a, b) = (
            CharacterSet::empty().add_char('a'),
            CharacterSet::empty().add_char('a'),
        );
        assert!(a.does_intersect(&b));
        assert!(b.does_intersect(&a));

        let (a, b) = (
            CharacterSet::empty().add_char('b'),
            CharacterSet::empty().add_char('a').add_char('c'),
        );
        assert!(!a.does_intersect(&b));
        assert!(!b.does_intersect(&a));

        let (a, b) = (
            CharacterSet::from_char('b'),
            CharacterSet::from_range('a', 'c'),
        );
        assert!(a.does_intersect(&b));
        assert!(b.does_intersect(&a));

        let (a, b) = (
            CharacterSet::from_char('b'),
            CharacterSet::from_range('a', 'c').negate(),
        );
        assert!(!a.does_intersect(&b));
        assert!(!b.does_intersect(&a));

        let (a, b) = (
            CharacterSet::from_char('a').negate(),
            CharacterSet::from_char('a').negate(),
        );
        assert!(a.does_intersect(&b));
        assert!(b.does_intersect(&a));

        let (a, b) = (
            CharacterSet::from_char('c'),
            CharacterSet::from_char('a').negate(),
        );
        assert!(a.does_intersect(&b));
        assert!(b.does_intersect(&a));

        let (a, b) = (
            CharacterSet::from_range('c', 'f'),
            CharacterSet::from_char('f'),
        );
        assert!(a.does_intersect(&b));
        assert!(b.does_intersect(&a));
    }

    #[test]
    #[expect(
        clippy::single_range_in_vec_init,
        reason = "test data intentionally uses single-element ranges"
    )]
    fn test_character_set_simplify_ignoring() {
        struct Row {
            chars: Vec<char>,
            ruled_out_chars: Vec<char>,
            expected_ranges: Vec<Range<char>>,
        }

        let table = [
            Row {
                chars: vec!['a'],
                ruled_out_chars: vec![],
                expected_ranges: vec!['a'..'a'],
            },
            Row {
                chars: vec!['a', 'b', 'c', 'e', 'z'],
                ruled_out_chars: vec![],
                expected_ranges: vec!['a'..'c', 'e'..'e', 'z'..'z'],
            },
            Row {
                chars: vec!['a', 'b', 'c', 'e', 'h', 'z'],
                ruled_out_chars: vec!['d', 'f', 'g'],
                expected_ranges: vec!['a'..'h', 'z'..'z'],
            },
            Row {
                chars: vec!['a', 'b', 'c', 'g', 'h', 'i'],
                ruled_out_chars: vec!['d', 'j'],
                expected_ranges: vec!['a'..'c', 'g'..'i'],
            },
            Row {
                chars: vec!['c', 'd', 'e', 'g', 'h'],
                ruled_out_chars: vec!['a', 'b', 'c', 'd', 'e', 'f'],
                expected_ranges: vec!['g'..'h'],
            },
            Row {
                chars: vec!['I', 'N'],
                ruled_out_chars: vec!['A', 'I', 'N', 'Z'],
                expected_ranges: vec![],
            },
        ];

        for Row {
            chars,
            ruled_out_chars,
            expected_ranges,
        } in &table
        {
            let ruled_out_chars = ruled_out_chars
                .iter()
                .fold(CharacterSet::empty(), |set, c| set.add_char(*c));
            let mut set = CharacterSet::empty();
            for c in chars {
                set = set.add_char(*c);
            }
            let actual = set.simplify_ignoring(&ruled_out_chars);
            let expected = expected_ranges
                .iter()
                .fold(CharacterSet::empty(), |set, range| {
                    set.add_range(range.start, range.end)
                });
            assert_eq!(
                actual, expected,
                "chars: {chars:?}, ruled out chars: {ruled_out_chars:?}"
            );
        }
    }
}
