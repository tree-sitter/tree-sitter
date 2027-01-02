use rustc_hash::FxHashSet;

use crate::{
    bitvec::{BitMatrix, BitVec},
    grammars::LexicalGrammar,
    rules::{Symbol, SymbolView, TerminalIndex},
    strpool::StrPool,
    tables::ParseTable,
};

pub struct CoincidentTokenIndex {
    /// Bit `(a, b)` is set iff tokens `a` and `b` are coincident in some parse state.
    row_bits: BitMatrix,
    /// Matrix like [`Self::row_bits`], for [`Self::all_coincident_states_have_word`] checks.
    /// Only populated when `word_token` is a terminal.
    without_word_row_bits: BitMatrix,
}

impl CoincidentTokenIndex {
    #[must_use]
    pub fn new(
        table: &ParseTable,
        lexical_grammar: &LexicalGrammar,
        word_token: Option<Symbol>,
    ) -> Self {
        let n = lexical_grammar.variables.len();
        let word_terminal = word_token.and_then(Symbol::terminal_index).map(usize::from);
        let mut result = Self {
            row_bits: BitMatrix::new(n, n),
            without_word_row_bits: if word_terminal.is_some() {
                BitMatrix::new(n, n)
            } else {
                BitMatrix::default()
            },
        };
        let mut state_bits = BitVec::with_capacity(n);
        let mut terminal_indices = Vec::new();
        // When `word_terminal` is a terminal or `None`, `has_word` is already a bit in
        // `state_bits`, so a single set suffices to deduplicate terminal sets.
        let mut recorded: FxHashSet<BitVec> = FxHashSet::default();
        let mut seen_lists = BitVec::with_capacity(table.symbol_lists.len());
        for state in &table.states {
            let index = state.terminal_entries.symbols().index();
            if !seen_lists.insert(index) {
                continue;
            }

            terminal_indices.clear();
            state_bits.unset_all();
            for s in state.terminal_entries.keys(&table.symbol_lists) {
                if let SymbolView::Terminal(idx) = s.view() {
                    let idx = usize::from(idx);
                    terminal_indices.push(idx);
                    state_bits.set(idx, true);
                }
            }
            if recorded.contains(&state_bits) {
                continue;
            }
            recorded.insert(state_bits.clone());

            let recorded_without_word = word_terminal.is_some_and(|w| !state_bits[w]);
            for &a in &terminal_indices {
                result.row_bits.or_row(a, state_bits.as_slice());
                if recorded_without_word {
                    result
                        .without_word_row_bits
                        .or_row(a, state_bits.as_slice());
                }
            }
        }
        result
    }

    #[must_use]
    pub fn all_coincident_states_have_word(&self, a: TerminalIndex, b: TerminalIndex) -> bool {
        debug_assert!(!self.without_word_row_bits.is_empty());
        !self
            .without_word_row_bits
            .contains(usize::from(a), usize::from(b))
    }

    #[must_use]
    pub fn contains(&self, a: TerminalIndex, b: TerminalIndex) -> bool {
        self.row_bits.contains(usize::from(a), usize::from(b))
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
