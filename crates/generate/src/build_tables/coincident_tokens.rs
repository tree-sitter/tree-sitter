use rustc_hash::FxHashSet;

use crate::{
    grammars::LexicalGrammar,
    rules::{Symbol, SymbolView, TerminalIndex},
    strpool::StrPool,
    tables::ParseTable,
};

pub struct CoincidentTokenIndex {
    /// Flat bitset for fast [`contains()`](Self::contains) checks. Indexed as `a * n + b`
    /// (both `(a,b)` and `(b,a)` bits are set, so no min/max normalization needed).
    contains_bits: Vec<u64>,
    /// Flat biset for fast [`Self::all_coincident_states_have_word`] checks.
    /// Bit `(a, b)` is set iff tokens `a` and `b` are coincident in some parse state
    /// where the grammar's word token is _not_ a valid lookahead. Allows for fast
    /// answers to "do all states containing this pair also contain the word token?".
    without_word_bits: Vec<u64>,
    /// Word-aligned per-row bitsets for vectorized intersection checks.
    /// Row `a` spans `[a * row_words .. (a+1) * row_words]`.
    /// Bit `b` is set iff tokens `a` and `b` are coincident in some parse state.
    pub(crate) row_bits: Vec<u64>,
    n: usize,
}

impl<'a> CoincidentTokenIndex {
    #[must_use]
    pub fn new(
        table: &ParseTable,
        lexical_grammar: &'a LexicalGrammar,
        word_token: Option<Symbol>,
    ) -> Self {
        let n = lexical_grammar.variables.len();
        let row_words = n.div_ceil(64);
        let mut result = Self {
            n,
            contains_bits: vec![0u64; (n * n).div_ceil(64)],
            without_word_bits: vec![0u64; (n * n).div_ceil(64)],
            row_bits: vec![0u64; n * row_words],
        };
        // Pre-collect terminal indices up front rather than continuously recomputing within the
        // loop below.
        let mut terminal_indices = Vec::new();
        // The index only records which terminals share some state, so a state adds nothing if a
        // state with the same terminals was already recorded, with/without the word token.
        let mut recorded_with_word = FxHashSet::default();
        let mut recorded_without_word = FxHashSet::default();
        let mut seen_lists = vec![0_u64; table.symbol_lists.len().div_ceil(64)];
        for state in &table.states {
            {
                let index = state.terminal_entries.symbols().index();
                let word = &mut seen_lists[index / 64];
                let mask = 1 << (index % 64);
                let was_seen = *word & mask != 0;
                *word |= mask;
                if was_seen {
                    continue;
                }
            }
            terminal_indices.clear();
            terminal_indices.extend(
                state
                    .terminal_entries
                    .keys(&table.symbol_lists)
                    .iter()
                    .filter_map(|s| match s.view() {
                        SymbolView::Terminal(index) => Some(u32::from(index)),
                        _ => None,
                    }),
            );
            terminal_indices.sort_unstable();
            let has_word = word_token
                .is_some_and(|w| state.terminal_entries.contains_key(&table.symbol_lists, w));
            let recorded = if has_word {
                &mut recorded_with_word
            } else {
                &mut recorded_without_word
            };
            if recorded.contains(terminal_indices.as_slice()) {
                continue;
            }
            recorded.insert(terminal_indices.clone());
            for (i, &a) in terminal_indices.iter().enumerate() {
                for &b in &terminal_indices[i..] {
                    let (a, b) = (a as usize, b as usize);
                    // Set both (a,b) and (b,a) bits so `contains()` needs
                    // no min/max normalization.
                    let ab = a * n + b;
                    let ba = b * n + a;
                    result.contains_bits[ab / 64] |= 1u64 << (ab % 64);
                    result.contains_bits[ba / 64] |= 1u64 << (ba % 64);
                    if !has_word {
                        result.without_word_bits[ab / 64] |= 1u64 << (ab % 64);
                        result.without_word_bits[ba / 64] |= 1u64 << (ba % 64);
                    }
                    // Also populate the word-aligned row bitsets.
                    result.row_bits[a * row_words + b / 64] |= 1u64 << (b % 64);
                    result.row_bits[b * row_words + a / 64] |= 1u64 << (a % 64);
                }
            }
        }
        result
    }

    #[must_use]
    pub fn all_coincident_states_have_word(&self, a: TerminalIndex, b: TerminalIndex) -> bool {
        let bit_index = usize::from(a) * self.n + usize::from(b);
        self.without_word_bits[bit_index / 64] & (1u64 << (bit_index % 64)) == 0
    }

    #[must_use]
    pub fn contains(&self, a: TerminalIndex, b: TerminalIndex) -> bool {
        let bit_index = usize::from(a) * self.n + usize::from(b);
        self.contains_bits[bit_index / 64] & (1u64 << (bit_index % 64)) != 0
    }
}

#[expect(dead_code, reason = "Debugging aid")]
pub struct CoincidentTokenIndexDisplay<'a>(CoincidentTokenIndex, &'a LexicalGrammar, StrPool);

impl std::fmt::Debug for CoincidentTokenIndexDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "CoincidentTokenIndex {{")?;
        for i in 0..self.0.n {
            let mut coincident = Vec::new();
            for j in 0..self.0.n {
                if self
                    .0
                    .contains(TerminalIndex::new(i as u32), TerminalIndex::new(j as u32))
                {
                    coincident.push(self.2.resolve(self.1.variables[j].name));
                }
            }
            if !coincident.is_empty() {
                writeln!(
                    f,
                    "  {}: {:?},",
                    self.2.resolve(self.1.variables[i].name),
                    coincident
                )?;
            }
        }
        write!(f, "}}")?;
        Ok(())
    }
}
