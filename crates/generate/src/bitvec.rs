use std::hash::{Hash, Hasher};

/// A compact 16-byte bit vector backed by `Box<[u64]>`.
/// Token sets are OR'd together many times and doing this at the word level
/// rather than bit-by-bit is much faster.
#[derive(Clone, Default)]
pub struct BitVec {
    words: Box<[u64]>,
}

const _: () = assert!(size_of::<BitVec>() == 16);

impl BitVec {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_capacity(n_bits: usize) -> Self {
        let n_words = n_bits.div_ceil(64);
        Self {
            words: vec![0; n_words].into_boxed_slice(),
        }
    }

    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u64] {
        &self.words
    }

    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u64] {
        &mut self.words
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.words.len() * 64
    }

    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.words.len() == 0
    }

    #[inline]
    #[must_use]
    pub fn get(&self, index: usize) -> Option<bool> {
        let word = *self.words.get(index / 64)?;
        Some((word >> (index % 64)) & 1 != 0)
    }

    #[inline]
    pub fn set(&mut self, index: usize, val: bool) {
        let word_idx = index / 64;
        let bit_idx = index % 64;
        if val {
            self.words[word_idx] |= 1u64 << bit_idx;
        } else {
            self.words[word_idx] &= !(1u64 << bit_idx);
        }
    }

    /// Sets the bit at `index`, returning `true` if it was previously unset.
    #[inline]
    pub fn insert(&mut self, index: usize) -> bool {
        let word = &mut self.words[index / 64];
        let mask = 1u64 << (index % 64);
        let was_unset = *word & mask == 0;
        *word |= mask;
        was_unset
    }

    /// Clears the bit at `index`, returning `true` if it was previously set.
    #[inline]
    pub fn remove(&mut self, index: usize) -> bool {
        let word = &mut self.words[index / 64];
        let mask = 1u64 << (index % 64);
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
        let new_words = new_len.div_ceil(64);
        if new_words == self.words.len() {
            return;
        }
        let mut vec = std::mem::take(&mut self.words).into_vec();
        let old_words = vec.len();
        let fill = if val { !0u64 } else { 0u64 };
        vec.resize(new_words, fill);
        if val && new_words > old_words && !new_len.is_multiple_of(64) {
            let mask = (1u64 << (new_len % 64)) - 1;
            vec[new_words - 1] &= mask;
        }
        self.words = vec.into_boxed_slice();
    }

    /// Word-level OR: self |= other. Returns true if any new bits were set.
    #[inline]
    pub fn insert_all(&mut self, other: &Self) -> bool {
        let other_slice = other.as_slice();
        let other_words = other_slice
            .iter()
            .rposition(|&w| w != 0)
            .map_or(0, |i| i + 1);
        if other_words == 0 {
            return false;
        }
        if other_words > self.words.len() {
            let mut vec = Vec::with_capacity(other_words);
            vec.extend_from_slice(&self.words);
            vec.resize(other_words, 0);
            self.words = vec.into_boxed_slice();
        }
        let mut any_new = 0u64;
        for (sw, &ow) in self.words.iter_mut().zip(&other_slice[..other_words]) {
            let new_bits = ow & !*sw;
            *sw |= ow;
            any_new |= new_bits;
        }
        any_new != 0
    }
}

impl PartialEq for BitVec {
    fn eq(&self, other: &Self) -> bool {
        let a = self.as_slice();
        let b = other.as_slice();
        let max_len = a.len().max(b.len());
        for i in 0..max_len {
            if a.get(i).copied().unwrap_or(0) != b.get(i).copied().unwrap_or(0) {
                return false;
            }
        }
        true
    }
}

impl Eq for BitVec {}

impl Hash for BitVec {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let data = self.as_slice();
        let effective_len = data.iter().rposition(|&w| w != 0).map_or(0, |i| i + 1);
        data[..effective_len].hash(state);
    }
}

impl Ord for BitVec {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let a = self.as_slice();
        let b = other.as_slice();
        let max_len = a.len().max(b.len());
        for i in 0..max_len {
            let aw = a.get(i).copied().unwrap_or(0);
            let bw = b.get(i).copied().unwrap_or(0);
            if aw != bw {
                let first_diff = (aw ^ bw).trailing_zeros();
                return if (aw >> first_diff) & 1 != 0 {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                };
            }
        }
        std::cmp::Ordering::Equal
    }
}

impl PartialOrd for BitVec {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::ops::Index<usize> for BitVec {
    type Output = bool;

    fn index(&self, index: usize) -> &Self::Output {
        const TRUE: bool = true;
        const FALSE: bool = false;
        if (self.as_slice()[index / 64] >> (index % 64)) & 1 != 0 {
            &TRUE
        } else {
            &FALSE
        }
    }
}

/// Iterator that yields only the indices of set bits, skipping zero words
/// entirely and using `trailing_zeros()` within each word.
pub struct SetBitsIter<'a> {
    data: &'a [u64],
    word_idx: usize,
    current_word: u64,
}

impl<'a> SetBitsIter<'a> {
    #[must_use]
    pub fn new(data: &'a [u64]) -> Self {
        Self {
            data,
            word_idx: 0,
            current_word: data.first().copied().unwrap_or(0),
        }
    }
}

impl Iterator for SetBitsIter<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        while self.current_word == 0 {
            self.word_idx += 1;
            if self.word_idx >= self.data.len() {
                return None;
            }
            self.current_word = self.data[self.word_idx];
        }
        let bit = self.current_word.trailing_zeros() as usize;
        self.current_word &= self.current_word - 1; // clear lowest set bit
        Some(self.word_idx * 64 + bit)
    }
}
