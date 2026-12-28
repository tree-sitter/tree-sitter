//! Compact bit-level containers backed by boxed `u64` word slices.
//!
//! [`BitVec`] supports two usage patterns:
//! - **Fixed-capacity sets** (allocated via [`BitVec::with_capacity`]): use `bits[idx]`,
//!   [`BitVec::set`], [`BitVec::insert`], and [`BitVec::remove`], which panic on OOB accesses.
//! - **Lazily-grown sets** (starting empty via [`BitVec::new`] and grown via [`BitVec::resize`] or
//!   [`BitVec::insert_all`]): use [`BitVec::contains`] / [`BitVec::get`], which treat indices past
//!   the current word length as unset (`false`).
//!
//! [`BitMatrix`] stores a fixed-size 2D grid of bits in a flat `Box<[u64]>` with word-aligned rows.

/// A compact bit vector backed by `Box<[u64]>`.
#[derive(Clone, Default, Eq)]
pub struct BitVec {
    words: Box<[u64]>,
}

const _: () = assert!(size_of::<BitVec>() == 2 * size_of::<usize>());

impl BitVec {
    const WORD_SIZE: usize = 64;

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_capacity(n_bits: usize) -> Self {
        let n_words = n_bits.div_ceil(Self::WORD_SIZE);
        Self {
            words: vec![0; n_words].into_boxed_slice(),
        }
    }

    #[inline]
    #[must_use]
    pub const fn as_slice(&self) -> &[u64] {
        &self.words
    }

    #[inline]
    #[must_use]
    pub const fn as_mut_slice(&mut self) -> &mut [u64] {
        &mut self.words
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.words.len() * Self::WORD_SIZE
    }

    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.words.len() == 0
    }

    #[inline]
    #[must_use]
    pub fn get(&self, index: usize) -> Option<bool> {
        let word = *self.words.get(index / Self::WORD_SIZE)?;
        Some((word >> (index % Self::WORD_SIZE)) & 1 != 0)
    }

    /// Returns whether the bit at `index` is set, treating out-of-bounds indices as `false`.
    #[inline]
    #[must_use]
    pub fn contains(&self, index: usize) -> bool {
        self.get(index).unwrap_or(false)
    }

    /// Iterates the indices of all set bits in ascending order.
    #[inline]
    pub fn iter_ones(&self) -> SetBitsIter<'_> {
        SetBitsIter::new(&self.words)
    }

    #[inline]
    pub const fn set(&mut self, index: usize, val: bool) {
        let word_idx = index / Self::WORD_SIZE;
        let bit_idx = index % Self::WORD_SIZE;
        if val {
            self.words[word_idx] |= 1u64 << bit_idx;
        } else {
            self.words[word_idx] &= !(1u64 << bit_idx);
        }
    }

    /// Sets the bit at `index`, returning `true` if it was previously unset.
    #[inline]
    pub const fn insert(&mut self, index: usize) -> bool {
        let word = &mut self.words[index / Self::WORD_SIZE];
        let mask = 1u64 << (index % Self::WORD_SIZE);
        let was_unset = *word & mask == 0;
        *word |= mask;
        was_unset
    }

    /// Clears the bit at `index`, returning `true` if it was previously set.
    #[inline]
    pub const fn remove(&mut self, index: usize) -> bool {
        let word = &mut self.words[index / Self::WORD_SIZE];
        let mask = 1u64 << (index % Self::WORD_SIZE);
        let was_set = *word & mask != 0;
        *word &= !mask;
        was_set
    }

    /// Unsets every bit, keeping the allocated length.
    #[inline]
    pub fn unset_all(&mut self) {
        self.words.fill(0);
    }

    pub fn resize(&mut self, new_len: usize, val: bool) {
        let new_words = new_len.div_ceil(Self::WORD_SIZE);
        if new_words == self.words.len() {
            return;
        }
        let mut vec = std::mem::take(&mut self.words).into_vec();
        let old_words = vec.len();
        let fill = if val { !0u64 } else { 0u64 };
        vec.resize(new_words, fill);
        if val && new_words > old_words && !new_len.is_multiple_of(Self::WORD_SIZE) {
            let mask = (1u64 << (new_len % Self::WORD_SIZE)) - 1;
            vec[new_words - 1] &= mask;
        }
        self.words = vec.into_boxed_slice();
    }

    /// Word-level OR: self |= other. Returns true if any new bits were set.
    #[inline]
    pub fn insert_all(&mut self, other: &Self) -> bool {
        let other_slice = other.as_slice();
        let other_words = if other_slice.len() > self.words.len() {
            let effective = other_slice
                .iter()
                .rposition(|&w| w != 0)
                .map_or(0, |i| i + 1);
            if effective > self.words.len() {
                let mut vec = Vec::with_capacity(effective);
                vec.extend_from_slice(&self.words);
                vec.resize(effective, 0);
                self.words = vec.into_boxed_slice();
            }
            &other_slice[..effective]
        } else {
            other_slice
        };
        let mut any_new = 0u64;
        for (sw, &ow) in self.words.iter_mut().zip(other_words) {
            let new_bits = ow & !*sw;
            *sw |= ow;
            any_new |= new_bits;
        }
        any_new != 0
    }
}

impl PartialEq for BitVec {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let a = self.as_slice();
        let b = other.as_slice();
        let common = a.len().min(b.len());
        a[..common] == b[..common]
            && a[common..].iter().all(|&w| w == 0)
            && b[common..].iter().all(|&w| w == 0)
    }
}

impl std::hash::Hash for BitVec {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let data = self.as_slice();
        let effective_len = data.iter().rposition(|&w| w != 0).map_or(0, |i| i + 1);
        data[..effective_len].hash(state);
    }
}

impl Ord for BitVec {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let a = self.as_slice();
        let b = other.as_slice();
        let common = a.len().min(b.len());
        for (&aw, &bw) in a[..common].iter().zip(&b[..common]) {
            if aw != bw {
                let first_diff = (aw ^ bw).trailing_zeros();
                return if (aw >> first_diff) & 1 != 0 {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                };
            }
        }
        if a[common..].iter().any(|&w| w != 0) {
            std::cmp::Ordering::Greater
        } else if b[common..].iter().any(|&w| w != 0) {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }
}

impl PartialOrd for BitVec {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::ops::Index<usize> for BitVec {
    type Output = bool;

    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        if (self.as_slice()[index / Self::WORD_SIZE] >> (index % Self::WORD_SIZE)) & 1 != 0 {
            &true
        } else {
            &false
        }
    }
}

/// A compact fixed-size 2D bit matrix backed by a flat `Box<[u64]>` with word-aligned rows.
#[derive(Clone, Default)]
pub struct BitMatrix {
    rows: Box<[u64]>,
    row_words: usize,
}

impl BitMatrix {
    const WORD_SIZE: usize = 64;

    #[must_use]
    pub fn new(row_count: usize, col_count: usize) -> Self {
        let row_words = col_count.div_ceil(Self::WORD_SIZE);
        Self {
            rows: vec![0; row_count * row_words].into_boxed_slice(),
            row_words,
        }
    }

    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    #[inline]
    pub const fn insert(&mut self, row: usize, col: usize) {
        self.rows[row * self.row_words + col / Self::WORD_SIZE] |= 1u64 << (col % Self::WORD_SIZE);
    }

    #[inline]
    #[must_use]
    pub const fn contains(&self, row: usize, col: usize) -> bool {
        let word = self.rows[row * self.row_words + col / Self::WORD_SIZE];
        (word >> (col % Self::WORD_SIZE)) & 1 != 0
    }

    #[inline]
    #[must_use]
    pub fn row(&self, row: usize) -> &[u64] {
        let start = row * self.row_words;
        &self.rows[start..start + self.row_words]
    }

    /// Word-level OR: `row |= bits`.
    #[inline]
    pub fn or_row(&mut self, row: usize, bits: &[u64]) {
        let start = row * self.row_words;
        for (word, &bits_word) in self.rows[start..start + self.row_words]
            .iter_mut()
            .zip(bits)
        {
            *word |= bits_word;
        }
    }

    /// Returns whether any bit set in `row` is also set in `bits`.
    #[inline]
    #[must_use]
    pub fn row_intersects(&self, row: usize, bits: &[u64]) -> bool {
        self.row(row).iter().zip(bits).any(|(&r, &b)| r & b != 0)
    }
}

/// Iterator that yields only the indices of set bits.
pub struct SetBitsIter<'a> {
    rest: &'a [u64],
    word_base: usize,
    current_word: u64,
}

impl<'a> SetBitsIter<'a> {
    #[inline]
    #[must_use]
    pub const fn new(data: &'a [u64]) -> Self {
        match data.split_first() {
            Some((&first, rest)) => Self {
                rest,
                word_base: 0,
                current_word: first,
            },
            None => Self {
                rest: &[],
                word_base: 0,
                current_word: 0,
            },
        }
    }
}

impl Iterator for SetBitsIter<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        while self.current_word == 0 {
            let (&word, rest) = self.rest.split_first()?;
            self.rest = rest;
            self.word_base += BitVec::WORD_SIZE;
            self.current_word = word;
        }
        let bit = self.current_word.trailing_zeros() as usize;
        self.current_word &= self.current_word - 1; // clear lowest set bit
        Some(self.word_base + bit)
    }

    #[inline]
    fn fold<B, F>(self, mut accum: B, mut f: F) -> B
    where
        F: FnMut(B, Self::Item) -> B,
    {
        let mut word = self.current_word;
        let mut base = self.word_base;
        while word != 0 {
            let bit = word.trailing_zeros() as usize;
            word &= word - 1;
            accum = f(accum, base + bit);
        }
        for &w in self.rest {
            base += BitVec::WORD_SIZE;
            let mut word = w;
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                accum = f(accum, base + bit);
            }
        }
        accum
    }
}
