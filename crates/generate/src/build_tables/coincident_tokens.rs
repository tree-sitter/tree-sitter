use rustc_hash::FxHashSet;

use crate::{
    grammars::LexicalGrammar,
    rules::{Symbol, SymbolView, TerminalIndex},
    strpool::StrPool,
    tables::ParseTable,
};

pub struct CoincidentTokenIndex {
    /// Word-aligned per-row bitsets. Row `a` spans `[a * row_words .. (a+1) * row_words]`.
    /// Bit `b` is set iff tokens `a` and `b` are coincident in the some parse state.
    row_bits: Vec<u64>,
    /// Rows like [`Self::row_bits`], for [`Self::all_coincident_states_have_word`] checks.
    /// Only populated when `word_token` is a terminal.
    without_word_row_bits: Vec<u64>,
    row_words: usize,
}

impl CoincidentTokenIndex {
    #[must_use]
    pub fn new(
        table: &ParseTable,
        lexical_grammar: &LexicalGrammar,
        word_token: Option<Symbol>,
    ) -> Self {
        let n = lexical_grammar.variables.len();
        let row_words = n.div_ceil(64);
        let word_terminal = word_token.and_then(Symbol::terminal_index).map(usize::from);
        let mut result = Self {
            row_bits: vec![0u64; n * row_words],
            without_word_row_bits: if word_terminal.is_some() {
                vec![0u64; n * row_words]
            } else {
                Vec::new()
            },
            row_words,
        };
        let mut state_bits = vec![0u64; row_words];
        let mut terminal_indices = Vec::new();
        // When `word_terminal` is a terminal or `None`, `has_word` is already a bit in
        // `state_bits`, so a single set suffices to deduplicate terminal sets.
        let mut recorded: FxHashSet<Vec<u64>> = FxHashSet::default();
        let mut seen_lists = vec![0_u64; table.symbol_lists.len().div_ceil(64)];
        for state in &table.states {
            let index = state.terminal_entries.symbols().index();
            let word = &mut seen_lists[index / 64];
            let mask = 1 << (index % 64);
            if *word & mask != 0 {
                continue;
            }
            *word |= mask;

            terminal_indices.clear();
            state_bits.fill(0);
            for s in state.terminal_entries.keys(&table.symbol_lists) {
                if let SymbolView::Terminal(idx) = s.view() {
                    let idx = usize::from(idx);
                    terminal_indices.push(idx);
                    state_bits[idx / 64] |= 1u64 << (idx % 64);
                }
            }
            if recorded.contains(state_bits.as_slice()) {
                continue;
            }
            recorded.insert(state_bits.clone());

            let recorded_without_word =
                word_terminal.is_some_and(|w| state_bits[w / 64] & (1u64 << (w % 64)) == 0);
            for &a in &terminal_indices {
                let row = a * row_words..(a + 1) * row_words;
                Self::add_to_row(&mut result.row_bits[row.clone()], &state_bits);
                if recorded_without_word {
                    Self::add_to_row(&mut result.without_word_row_bits[row], &state_bits);
                }
            }
        }
        result
    }

    #[must_use]
    pub fn all_coincident_states_have_word(&self, a: TerminalIndex, b: TerminalIndex) -> bool {
        debug_assert_ne!(self.without_word_row_bits, [] as [u64; 0]);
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
