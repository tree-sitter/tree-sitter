use rustc_hash::FxHashSet;

use crate::{
    grammars::LexicalGrammar,
    rules::{Symbol, SymbolView, TerminalIndex},
    strpool::StrPool,
    tables::ParseTable,
};

pub struct CoincidentTokenIndex {
    /// Word-aligned per-row bitsets, for [`contains()`](Self::contains) and intersection
    /// checks. Row `a` spans `[a * row_words .. (a+1) * row_words]`. Bit `b` is set iff
    /// tokens `a` and `b` are coincident in some parse state.
    pub(crate) row_bits: Vec<u64>,
    /// Rows like [`Self::row_bits`], for [`Self::all_coincident_states_have_word`] checks.
    /// Bit `b` of row `a` is set iff tokens `a` and `b` are coincident in some parse state
    /// where the grammar's word token is _not_ a valid lookahead. Allows for fast
    /// answers to "do all states containing this pair also contain the word token?".
    without_word_row_bits: Vec<u64>,
    row_words: usize,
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
            row_bits: vec![0u64; n * row_words],
            without_word_row_bits: vec![0u64; n * row_words],
            row_words,
        };
        // The terminals of the state being recorded, as a row.
        let mut state_bits = vec![0u64; row_words];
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
            // Every pair of the state's terminals is coincident: each terminal's row gets all
            // of them.
            state_bits.fill(0);
            for &a in &terminal_indices {
                state_bits[a as usize / 64] |= 1u64 << (a % 64);
            }
            for &a in &terminal_indices {
                let row = a as usize * row_words..(a as usize + 1) * row_words;
                Self::add_to_row(&mut result.row_bits[row.clone()], &state_bits);
                if !has_word {
                    Self::add_to_row(&mut result.without_word_row_bits[row], &state_bits);
                }
            }
        }
        result
    }

    #[must_use]
    pub fn all_coincident_states_have_word(&self, a: TerminalIndex, b: TerminalIndex) -> bool {
        !self.has_bit(&self.without_word_row_bits, a, b)
    }

    #[must_use]
    pub fn contains(&self, a: TerminalIndex, b: TerminalIndex) -> bool {
        self.has_bit(&self.row_bits, a, b)
    }

    /// Sets the bits of `bits` in `row`.
    fn add_to_row(row: &mut [u64], bits: &[u64]) {
        for (word, &bits_word) in row.iter_mut().zip(bits) {
            *word |= bits_word;
        }
    }

    /// Whether bit `b` of row `a` is set.
    fn has_bit(&self, rows: &[u64], a: TerminalIndex, b: TerminalIndex) -> bool {
        let b = usize::from(b);
        rows[usize::from(a) * self.row_words + b / 64] & (1u64 << (b % 64)) != 0
    }
}

#[expect(dead_code, reason = "Debugging aid")]
pub struct CoincidentTokenIndexDisplay<'a>(CoincidentTokenIndex, &'a LexicalGrammar, StrPool);

impl std::fmt::Debug for CoincidentTokenIndexDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "CoincidentTokenIndex {{")?;
        let n = self.1.variables.len();
        for i in 0..n {
            let mut coincident = Vec::new();
            for j in 0..n {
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
