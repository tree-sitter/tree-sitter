use std::{
    cmp::Ordering,
    hash::{BuildHasher as _, Hash, Hasher},
};

use hashbrown::{HashTable, hash_table};
use log::debug;
use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{coincident_tokens::CoincidentTokenIndex, token_conflicts::TokenConflictMap};
use crate::{
    grammars::{LexicalGrammar, SyntaxGrammar},
    nfa::{CharacterSet, CharacterSetId, CharacterSetPool, NfaCursor, NfaState, NfaStateId},
    rules::{Symbol, SymbolView, TerminalIndex, TokenSet},
    strpool::StrPool,
    tables::{AdvanceAction, LexState, LexStateId, LexTable, ParseStateId, ParseTable},
};

pub const LARGE_CHARACTER_RANGE_COUNT: usize = 8;

pub struct LexTables {
    pub main_lex_table: LexTable,
    pub keyword_lex_table: LexTable,
    pub large_character_sets: Vec<(Option<Symbol>, CharacterSet)>,
    /// The tokens that some lex state can return with separators at their start, where other lex
    /// states skip those separators.
    pub tokens_lexed_with_separators: TokenSet,
    pub char_sets: CharacterSetPool,
}

pub fn build_lex_table(
    parse_table: &mut ParseTable,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    keywords: &TokenSet,
    coincident_token_index: &CoincidentTokenIndex,
    token_conflict_map: &TokenConflictMap,
    str_pool: &StrPool,
) -> LexTables {
    // The sets that building creates go into a copy of the NFA's pool, where the NFA's ids stay
    // valid.
    let mut char_sets = lexical_grammar.nfa.char_sets.clone();
    let mut keyword_lex_table = if syntax_grammar.word_token.is_some() {
        let mut builder = LexTableBuilder::new(lexical_grammar, &mut char_sets);
        builder.add_state_for_tokens(keywords, str_pool);
        builder.table
    } else {
        LexTable::default()
    };

    let empty_tokens = EmptyTokens::new(lexical_grammar);
    let incompatible_bits = build_incompatible_bits(
        lexical_grammar.variables.len(),
        token_conflict_map,
        coincident_token_index,
    );

    let mut parse_state_ids_by_token_set = Vec::<(TokenSet, Vec<ParseStateId>)>::new();
    // A token set that was seen before goes to the group that took it before.
    let mut group_ids_by_token_set = FxHashMap::<TokenSet, usize>::default();
    for (i, state) in parse_table.states.iter().enumerate() {
        let tokens = state
            .terminal_entries
            .keys(&parse_table.symbol_lists)
            .iter()
            .copied()
            .chain(state.reserved_words.iter())
            .filter_map(|token| match token.view() {
                SymbolView::Terminal(_) => {
                    if keywords.contains(token) {
                        syntax_grammar.word_token
                    } else {
                        Some(token)
                    }
                }
                SymbolView::End => Some(token),
                SymbolView::External(_)
                | SymbolView::EndOfNonTerminalExtra
                | SymbolView::NonTerminal(_) => None,
            })
            .collect();

        if let Some(&group_id) = group_ids_by_token_set.get(&tokens) {
            parse_state_ids_by_token_set[group_id].1.push(i as u32);
            continue;
        }

        let group_id = if let Some(group_id) =
            parse_state_ids_by_token_set.iter_mut().position(|entry| {
                merge_token_set(&mut entry.0, &tokens, &empty_tokens, &incompatible_bits)
            }) {
            parse_state_ids_by_token_set[group_id].1.push(i as u32);
            group_id
        } else {
            let group_id = parse_state_ids_by_token_set.len();
            parse_state_ids_by_token_set.push((tokens.clone(), vec![i as u32]));
            group_id
        };
        group_ids_by_token_set.insert(tokens, group_id);
    }

    let mut builder = LexTableBuilder::new(lexical_grammar, &mut char_sets);
    for (tokens, parse_state_ids) in parse_state_ids_by_token_set {
        let lex_state_id = builder.add_state_for_tokens(&tokens, str_pool);
        for id in parse_state_ids {
            parse_table.states[id as usize].lex_state_id = lex_state_id;
        }
    }

    let mut tokens_lexed_with_separators = builder.tokens_lexed_with_separators();
    if let Some(word_token) = syntax_grammar.word_token
        && tokens_lexed_with_separators.contains(word_token)
    {
        // A keyword is lexed as the word token.
        tokens_lexed_with_separators.insert_all_terminals(keywords);
    }

    let mut main_lex_table = std::mem::take(&mut builder.table);
    minimize_lex_table(&mut main_lex_table, parse_table);
    sort_states(&mut main_lex_table, parse_table, builder.char_sets);

    let mut large_character_sets = Vec::<(Option<Symbol>, CharacterSetId)>::new();
    let mut prev_start = 0;
    for (variable_ix, variable) in lexical_grammar.variables.iter().enumerate() {
        let start = variable.start_state.index();
        let total_ranges: usize = lexical_grammar.nfa.states[prev_start..=start]
            .iter()
            .map(|state| match state {
                NfaState::Advance { chars, .. } => {
                    lexical_grammar.nfa.char_sets.get(*chars).range_count()
                }
                _ => 0,
            })
            .sum();
        prev_start = start + 1;
        if total_ranges <= LARGE_CHARACTER_RANGE_COUNT {
            continue;
        }
        let symbol = Symbol::terminal(variable_ix);
        builder.reset();
        builder.add_state_for_tokens(&TokenSet::from_iter([symbol]), str_pool);
        let LexTableBuilder {
            table, char_sets, ..
        } = &mut builder;
        for state in &table.states {
            let mut characters = CharacterSet::empty();
            for &(chars, ref action) in &state.advance_actions {
                if action.in_main_token {
                    characters = characters.add(char_sets.get(chars));
                    continue;
                }

                if char_sets.get(chars).range_count() > LARGE_CHARACTER_RANGE_COUNT
                    && !large_character_sets.iter().any(|&(_, set)| set == chars)
                {
                    large_character_sets.push((None, chars));
                }
            }

            if characters.range_count() > LARGE_CHARACTER_RANGE_COUNT {
                let characters = char_sets.intern(&characters);
                if !large_character_sets
                    .iter()
                    .any(|&(_, set)| set == characters)
                {
                    large_character_sets.push((Some(symbol), characters));
                }
            }
        }
    }

    let large_character_sets = large_character_sets
        .into_iter()
        .map(|(symbol, set)| (symbol, builder.char_sets.get(set).to_owned()))
        .collect();

    // Building the tables left sets in the pool that no table uses, so the tables get a pool of
    // their own sets only.
    let mut table_char_sets = CharacterSetPool::default();
    let mut new_ids = FxHashMap::default();
    for table in [&mut main_lex_table, &mut keyword_lex_table] {
        for state in &mut table.states {
            for (chars, _) in &mut state.advance_actions {
                *chars = *new_ids
                    .entry(*chars)
                    .or_insert_with(|| table_char_sets.intern(char_sets.get(*chars)));
            }
        }
    }

    LexTables {
        main_lex_table,
        keyword_lex_table,
        large_character_sets,
        tokens_lexed_with_separators,
        char_sets: table_char_sets,
    }
}

struct LexTableBuilder<'a> {
    lexical_grammar: &'a LexicalGrammar,
    char_sets: &'a mut CharacterSetPool,
    cursor: NfaCursor<'a>,
    table: LexTable,
    next_state_id: usize,
    nfa_states_pool: Vec<NfaStateId>,
    nfa_state_ranges: Vec<(u32, u32)>,
    state_ids_by_nfa_state_set: HashTable<LexStateId>,
    eof_state_id: Option<LexStateId>,
}

impl<'a> LexTableBuilder<'a> {
    fn new(lexical_grammar: &'a LexicalGrammar, char_sets: &'a mut CharacterSetPool) -> Self {
        Self {
            lexical_grammar,
            char_sets,
            cursor: NfaCursor::new(&lexical_grammar.nfa, &[]),
            table: LexTable::default(),
            next_state_id: 0,
            nfa_states_pool: Vec::new(),
            nfa_state_ranges: Vec::new(),
            state_ids_by_nfa_state_set: HashTable::new(),
            eof_state_id: None,
        }
    }

    #[inline]
    fn state_nfa_states<'p>(
        pool: &'p [NfaStateId],
        ranges: &[(u32, u32)],
        state_id: LexStateId,
    ) -> &'p [NfaStateId] {
        let (start, end) = ranges[state_id as usize];
        &pool[start as usize..end as usize]
    }

    /// The tokens that a state accepts after the lexer advanced over characters that the token's
    /// threads took only as separators, with no skip since. Another token's content made the lexer
    /// advance there, so the accepted token starts with those separators.
    fn tokens_lexed_with_separators(&self) -> TokenSet {
        let grammar = self.lexical_grammar;
        let words = grammar.variables.len().div_ceil(64);
        let state_count = self.table.states.len();

        // For each state, a bit per token that some path reaches it with: the lexer advanced over
        // characters that only that token's separator threads took. Allocated when a bit is set.
        let mut tokens_with_separators = vec![Vec::<u64>::new(); state_count];
        let mut queue = Vec::new();
        let mut separator_only_chars = Vec::new();
        for (state_id, state) in self.table.states.iter().enumerate() {
            if !state
                .advance_actions
                .iter()
                .any(|(_, action)| action.in_main_token)
            {
                continue;
            }
            separator_only_chars.clear();
            let states = Self::state_nfa_states(
                &self.nfa_states_pool,
                &self.nfa_state_ranges,
                state_id as LexStateId,
            );
            for_each_token(grammar, states, |token, token_states| {
                if !token_states.iter().any(|id| {
                    matches!(
                        grammar.nfa.states[id.index()],
                        NfaState::Advance { is_sep: true, .. }
                    )
                }) {
                    return;
                }
                let mut separators = CharacterSet::empty();
                let mut content = CharacterSet::empty();
                for &id in token_states {
                    if let NfaState::Advance { chars, is_sep, .. } = &grammar.nfa.states[id.index()]
                    {
                        let chars = grammar.nfa.char_sets.get(*chars);
                        if *is_sep {
                            separators = separators.add(chars);
                        } else {
                            content = content.add(chars);
                        }
                    }
                }
                let only_separators = separators.difference(&content);
                if !only_separators.is_empty() {
                    separator_only_chars.push((token, only_separators));
                }
            });
            for (chars, action) in &state.advance_actions {
                if !action.in_main_token {
                    continue;
                }
                let next = action.state as usize;
                let mut changed = false;
                for (token, only_separators) in &separator_only_chars {
                    if only_separators.does_intersect(self.char_sets.get(*chars)) {
                        changed |= insert_token(&mut tokens_with_separators[next], words, *token);
                    }
                }
                if changed {
                    queue.push(next);
                }
            }
        }

        // Carry each token's bit along further main-token transitions. A skip transition drops the
        // separators, so it doesn't propagate them.
        let mut from_buf = Vec::new();
        while let Some(state_id) = queue.pop() {
            from_buf.clear();
            from_buf.extend_from_slice(&tokens_with_separators[state_id]);
            for (_, action) in &self.table.states[state_id].advance_actions {
                if !action.in_main_token {
                    continue;
                }
                let next = action.state as usize;
                let to = &mut tokens_with_separators[next];
                if to.is_empty() {
                    to.resize(words, 0);
                }
                let mut changed = false;
                for (to_word, &from_word) in to.iter_mut().zip(&from_buf) {
                    if from_word & !*to_word != 0 {
                        *to_word |= from_word;
                        changed = true;
                    }
                }
                if changed {
                    queue.push(next);
                }
            }
        }

        let mut result = TokenSet::new();
        for (state, tokens) in self.table.states.iter().zip(&tokens_with_separators) {
            if let Some(symbol) = state.accept_action
                && let SymbolView::Terminal(index) = symbol.view()
                && contains_token(tokens, usize::from(index))
            {
                result.insert(symbol);
            }
        }
        result
    }

    fn reset(&mut self) {
        self.table = LexTable::default();
        self.next_state_id = 0;
        self.nfa_states_pool.clear();
        self.nfa_state_ranges.clear();
        self.state_ids_by_nfa_state_set.clear();
        self.eof_state_id = None;
    }

    fn add_state_for_tokens(&mut self, tokens: &TokenSet, str_pool: &StrPool) -> LexStateId {
        let nfa_states: Vec<_> = tokens
            .iter()
            .filter_map(|token| match token.view() {
                SymbolView::Terminal(index) => {
                    Some(self.lexical_grammar.variables[usize::from(index)].start_state)
                }
                SymbolView::End => Some(self.lexical_grammar.eof_start_state),
                SymbolView::External(_)
                | SymbolView::EndOfNonTerminalExtra
                | SymbolView::NonTerminal(_) => {
                    unreachable!()
                }
            })
            .collect();
        let (state_id, is_new) = self.add_state(&nfa_states);

        if is_new {
            debug!(
                "entry point state: {state_id}, tokens: {:?}",
                tokens
                    .iter()
                    .map(|t| match t.view() {
                        SymbolView::Terminal(index) => str_pool
                            .resolve(self.lexical_grammar.variables[usize::from(index)].name),
                        SymbolView::End => "<EOF>",
                        SymbolView::External(_)
                        | SymbolView::EndOfNonTerminalExtra
                        | SymbolView::NonTerminal(_) => unreachable!(),
                    })
                    .collect::<Vec<_>>()
            );
        }

        while self.next_state_id < self.table.states.len() {
            let next_id = self.next_state_id as LexStateId;
            self.next_state_id += 1;
            if Some(next_id) == self.eof_state_id {
                continue;
            }
            self.populate_state(next_id);
        }
        state_id
    }

    fn add_state(&mut self, nfa_states: &[NfaStateId]) -> (LexStateId, bool) {
        self.cursor.reset(nfa_states);
        let nfa_states = &self.cursor.state_ids;
        let pool = &self.nfa_states_pool;
        let ranges = &self.nfa_state_ranges;
        match self.state_ids_by_nfa_state_set.entry(
            FxBuildHasher.hash_one(nfa_states),
            |&id| NfaStateId::slices_eq(Self::state_nfa_states(pool, ranges, id), nfa_states),
            |&id| FxBuildHasher.hash_one(Self::state_nfa_states(pool, ranges, id)),
        ) {
            hash_table::Entry::Occupied(entry) => (*entry.get(), false),
            hash_table::Entry::Vacant(entry) => {
                let state_id = self.table.states.len() as u32;
                let start = self.nfa_states_pool.len() as u32;
                self.nfa_states_pool.extend_from_slice(nfa_states);
                let end = self.nfa_states_pool.len() as u32;
                self.nfa_state_ranges.push((start, end));
                self.table.states.push(LexState::default());
                entry.insert(state_id);
                (state_id, true)
            }
        }
    }

    fn populate_state(&mut self, state_id: LexStateId) {
        let states =
            Self::state_nfa_states(&self.nfa_states_pool, &self.nfa_state_ranges, state_id);
        self.cursor.force_reset(states);
        let eof_valid = self
            .cursor
            .state_ids
            .last()
            .is_some_and(|&id| self.lexical_grammar.is_eof_nfa_state(id));

        let mut completion = None;
        for (id, prec) in self.cursor.completions() {
            if let Some((prev_id, prev_precedence)) = completion
                && TokenConflictMap::prefer_token(
                    self.lexical_grammar,
                    (prev_precedence, prev_id),
                    (prec, id),
                )
            {
                continue;
            }
            completion = Some((id, prec));
        }

        let (transitions, has_sep) = self.cursor.transitions_and_any_sep(self.char_sets);

        // If EOF is a valid lookahead token, add a transition to the EOF state, taken when `eof`
        // is true.
        if eof_valid {
            let eof_state_id = *self.eof_state_id.get_or_insert_with(|| {
                let eof_state_id = self.table.states.len() as LexStateId;
                self.table.states.push(LexState {
                    accept_action: Some(Symbol::End),
                    ..LexState::default()
                });
                self.nfa_state_ranges.push((0, 0));
                eof_state_id
            });
            self.table.states[state_id as usize].eof_state = Some(eof_state_id);
        }

        for transition in transitions {
            if let Some((completed_id, completed_precedence)) = completion
                && !TokenConflictMap::prefer_transition(
                    self.lexical_grammar,
                    &transition,
                    completed_id,
                    completed_precedence,
                    has_sep,
                )
            {
                continue;
            }

            // The end of input has no characters, so a non-separator character rules it out.
            // EOF's NFA states have the highest IDs, so they sit at the end of the sorted list.
            let mut next_nfa_states = transition.states;
            if !transition.is_separator {
                while next_nfa_states
                    .last()
                    .is_some_and(|&id| self.lexical_grammar.is_eof_nfa_state(id))
                {
                    next_nfa_states.pop();
                }
            }
            let (next_state_id, _) = self.add_state(&next_nfa_states);
            self.table.states[state_id as usize].advance_actions.push((
                transition.characters,
                AdvanceAction {
                    state: next_state_id,
                    in_main_token: !transition.is_separator,
                },
            ));
        }

        if let Some((complete_id, _)) = completion {
            self.table.states[state_id as usize].accept_action =
                Some(Symbol::terminal(complete_id));
        }
    }
}

/// Calls `f` with each token that has a thread in `states`, and that token's states. A token's NFA
/// states have consecutive ids, so sorted states come grouped by token.
fn for_each_token(
    grammar: &LexicalGrammar,
    states: &[NfaStateId],
    mut f: impl FnMut(usize, &[NfaStateId]),
) {
    let mut start = 0;
    while start < states.len() && !grammar.is_eof_nfa_state(states[start]) {
        let token = grammar.variable_index_for_nfa_state(states[start]);
        let last_id = grammar.variables[token].start_state;
        let end = start + states[start..].partition_point(|&id| id <= last_id);
        f(token, &states[start..end]);
        start = end;
    }
}

/// Sets `token`'s bit in `bits`, which holds a bit per token in `words` words once any is set.
/// Returns whether the bit was unset.
fn insert_token(bits: &mut Vec<u64>, words: usize, token: usize) -> bool {
    bits.resize(words, 0);
    let bit = 1 << (token % 64);
    let was_unset = bits[token / 64] & bit == 0;
    bits[token / 64] |= bit;
    was_unset
}

fn contains_token(bits: &[u64], token: usize) -> bool {
    bits.get(token / 64)
        .is_some_and(|word| word & (1 << (token % 64)) != 0)
}

struct IncompatibleBits {
    rows: Vec<u64>,
    row_words: usize,
}

fn build_incompatible_bits(
    n: usize,
    token_conflict_map: &TokenConflictMap,
    coincident_token_index: &CoincidentTokenIndex,
) -> IncompatibleBits {
    let row_words = n.div_ceil(64);
    let mut rows = vec![0u64; n * row_words];
    for i in 0..n {
        let row_base = i * row_words;
        let ti = TerminalIndex::new(i as u32);
        for j in 0..n {
            let incompatible = token_conflict_map.does_conflict(i, j)
                || token_conflict_map.does_match_prefix(i, j)
                || ((token_conflict_map.does_overlap(i, j)
                    || token_conflict_map.does_overlap(j, i))
                    && !coincident_token_index.contains(ti, TerminalIndex::new(j as u32)));
            if incompatible {
                rows[row_base + j / 64] |= 1u64 << (j % 64);
            }
        }
    }
    IncompatibleBits { rows, row_words }
}

impl IncompatibleBits {
    #[inline]
    fn has_conflict_with(&self, i: usize, other_bits: &[u64]) -> bool {
        let row = &self.rows[i * self.row_words..(i + 1) * self.row_words];
        row.iter().zip(other_bits).any(|(&r, &s)| r & s != 0)
    }

    fn diff_conflicts(&self, lhs: &[u64], rhs: &[u64]) -> bool {
        for (w, &lw) in lhs.iter().enumerate() {
            let mut diff = lw & !rhs.get(w).copied().unwrap_or(0);
            while diff != 0 {
                let bit = diff.trailing_zeros() as usize;
                diff &= diff - 1;
                if self.has_conflict_with(w * 64 + bit, rhs) {
                    return true;
                }
            }
        }
        false
    }
}

/// The tokens that can match the empty string, and what decides whether they let two token sets
/// share a lex state.
struct EmptyTokens {
    /// The tokens that can match the empty string.
    tokens: TokenSet,
    /// The tokens, and `End`, that the lexer can skip separators before.
    after_separators: TokenSet,
}

impl EmptyTokens {
    fn new(grammar: &LexicalGrammar) -> Self {
        let mut tokens = TokenSet::new();
        let mut after_separators = TokenSet::new();
        let mut reached = Vec::new();
        for (i, variable) in grammar.variables.iter().enumerate() {
            if grammar.token_matches_empty(i, &mut reached) {
                tokens.insert(Symbol::terminal(i));
            }
            if grammar.can_skip_separators(variable.start_state, &mut reached) {
                after_separators.insert(Symbol::terminal(i));
            }
        }
        if grammar.can_skip_separators(grammar.eof_start_state, &mut reached) {
            after_separators.insert(Symbol::End);
        }
        Self {
            tokens,
            after_separators,
        }
    }

    /// Whether `a` and `b` sharing a lex state would change what the lexer returns for one of them,
    /// because of a token that can match the empty string:
    /// - One has such a token that the other lacks. The lexer accepts it before reading a
    ///   character, which can keep it from skipping separators or lexing the other set's tokens.
    /// - Both have such tokens, and only one has `End`, which the lexer returns instead of them at
    ///   the end of input.
    /// - Both have such tokens, and only one has separators. With separators, the lexer prefers
    ///   such a token over the other tokens of the same precedence.
    fn prevent_merge(&self, a: &TokenSet, b: &TokenSet) -> bool {
        let a_words = a.terminal_bits_words();
        let b_words = b.terminal_bits_words();
        let word = |words: &[u64], i: usize| words.get(i).copied().unwrap_or(0);
        let mut differ = false;
        let mut has_empty = false;
        for (i, &empty) in self.tokens.terminal_bits_words().iter().enumerate() {
            let a_empty = word(a_words, i) & empty;
            differ |= a_empty != word(b_words, i) & empty;
            has_empty |= a_empty != 0;
        }
        if differ {
            return true;
        }
        if !has_empty {
            return false;
        }
        a.contains(Symbol::End) != b.contains(Symbol::End)
            || self.has_separators(a) != self.has_separators(b)
    }

    /// Whether the lexer can skip separators before a token in `set`.
    fn has_separators(&self, set: &TokenSet) -> bool {
        (set.contains(Symbol::End) && self.after_separators.contains(Symbol::End))
            || set
                .terminal_bits_words()
                .iter()
                .zip(self.after_separators.terminal_bits_words())
                .any(|(set_word, after_word)| set_word & after_word != 0)
    }
}

fn merge_token_set(
    tokens: &mut TokenSet,
    other: &TokenSet,
    empty_tokens: &EmptyTokens,
    incompatible_bits: &IncompatibleBits,
) -> bool {
    if empty_tokens.prevent_merge(tokens, other) {
        return false;
    }

    let lhs = tokens.terminal_bits_words();
    let rhs = other.terminal_bits_words();
    if incompatible_bits.diff_conflicts(lhs, rhs) || incompatible_bits.diff_conflicts(rhs, lhs) {
        return false;
    }

    tokens.insert_all(other);
    true
}

/// The part of a [`LexState`] that determines its initial equivalence class in DFA minimization
/// (everything except the target states of its transitions, which partition refinement splits on).
/// State 0 is kept in its own class because it is the reserved error-recovery lex state.
struct LexStateSignature<'a> {
    is_error_state: bool,
    state: &'a LexState,
}

impl PartialEq for LexStateSignature<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.is_error_state == other.is_error_state
            && self.state.accept_action == other.state.accept_action
            && self.state.eof_state.is_some() == other.state.eof_state.is_some()
            && self.state.advance_actions.len() == other.state.advance_actions.len()
            && self
                .state
                .advance_actions
                .iter()
                .zip(&other.state.advance_actions)
                .all(|((ac, aa), (bc, ba))| ac == bc && aa.in_main_token == ba.in_main_token)
    }
}

impl Eq for LexStateSignature<'_> {}

impl Hash for LexStateSignature<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.is_error_state.hash(state);
        self.state.accept_action.hash(state);
        self.state.eof_state.is_some().hash(state);
        self.state.advance_actions.len().hash(state);
        for (chars, action) in &self.state.advance_actions {
            chars.hash(state);
            action.in_main_token.hash(state);
        }
    }
}

fn minimize_lex_table(table: &mut LexTable, parse_table: &mut ParseTable) {
    // Initially group the states by their accept action and their
    // valid lookahead characters.
    let mut state_ids_by_signature: FxHashMap<LexStateSignature<'_>, Vec<u32>> =
        FxHashMap::default();
    for (i, state) in table.states.iter().enumerate() {
        state_ids_by_signature
            .entry(LexStateSignature {
                is_error_state: i == 0,
                state,
            })
            .or_default()
            .push(i as u32);
    }
    let mut state_ids_by_group_id: Vec<Vec<u32>> = state_ids_by_signature.into_values().collect();
    state_ids_by_group_id.sort();
    let error_group_index = state_ids_by_group_id
        .iter()
        .position(|g| g.contains(&0))
        .unwrap();
    state_ids_by_group_id.swap(error_group_index, 0);

    let mut group_ids_by_state_id = vec![0u32; table.states.len()];
    for (group_id, state_ids) in state_ids_by_group_id.iter().enumerate() {
        for state_id in state_ids {
            group_ids_by_state_id[*state_id as usize] = group_id as u32;
        }
    }

    // Refine groups until states in every group transition to the same target groups.
    loop {
        let mut did_split = false;
        let mut group_id = 1;
        while group_id < state_ids_by_group_id.len() {
            let group = &mut state_ids_by_group_id[group_id];
            if group.len() <= 1 {
                group_id += 1;
                continue;
            }
            let first = group[0] as usize;
            let mut moved = Vec::new();
            group.retain(|&state_id| {
                if state_id as usize != first
                    && lex_states_differ(
                        &table.states[first],
                        &table.states[state_id as usize],
                        &group_ids_by_state_id,
                    )
                {
                    moved.push(state_id);
                    false
                } else {
                    true
                }
            });
            if !moved.is_empty() {
                did_split = true;
                let new_group_id = state_ids_by_group_id.len() as u32;
                for &state_id in &moved {
                    group_ids_by_state_id[state_id as usize] = new_group_id;
                }
                state_ids_by_group_id.push(moved);
            }
            group_id += 1;
        }
        if !did_split {
            break;
        }
    }

    let mut new_states = Vec::with_capacity(state_ids_by_group_id.len());
    for state_ids in &state_ids_by_group_id {
        let mut new_state = LexState::default();
        std::mem::swap(&mut new_state, &mut table.states[state_ids[0] as usize]);

        for (_, advance_action) in &mut new_state.advance_actions {
            advance_action.state = group_ids_by_state_id[advance_action.state as usize];
        }
        if let Some(eof_state) = &mut new_state.eof_state {
            *eof_state = group_ids_by_state_id[*eof_state as usize];
        }
        new_states.push(new_state);
    }

    for state in &mut parse_table.states {
        state.lex_state_id = group_ids_by_state_id[state.lex_state_id as usize];
    }

    table.states = new_states;
}

fn lex_states_differ(
    left: &LexState,
    right: &LexState,
    group_ids_by_state_id: &[LexStateId],
) -> bool {
    left.advance_actions
        .iter()
        .zip(right.advance_actions.iter())
        .any(|(left, right)| {
            group_ids_by_state_id[left.1.state as usize]
                != group_ids_by_state_id[right.1.state as usize]
        })
}

/// Orders lex states by their accept action, then their EOF action, then their advance actions,
/// comparing character sets by their contents.
fn cmp_lex_states(left: &LexState, right: &LexState, char_sets: &CharacterSetPool) -> Ordering {
    left.accept_action
        .cmp(&right.accept_action)
        .then_with(|| left.eof_state.cmp(&right.eof_state))
        .then_with(|| {
            for ((left_chars, left_action), (right_chars, right_action)) in
                left.advance_actions.iter().zip(&right.advance_actions)
            {
                let cmp = char_sets
                    .cmp(*left_chars, *right_chars)
                    .then_with(|| left_action.cmp(right_action));
                if cmp != Ordering::Equal {
                    return cmp;
                }
            }
            left.advance_actions.len().cmp(&right.advance_actions.len())
        })
}

fn sort_states(table: &mut LexTable, parse_table: &mut ParseTable, char_sets: &CharacterSetPool) {
    // Get a mapping of old state index -> new_state_index
    let mut old_ids_by_new_id = (0..table.states.len()).collect::<Vec<_>>();
    old_ids_by_new_id[1..]
        .sort_by(|&a, &b| cmp_lex_states(&table.states[a], &table.states[b], char_sets));

    // Get the inverse mapping
    let mut new_ids_by_old_id = vec![0u32; old_ids_by_new_id.len()];
    for (id, old_id) in old_ids_by_new_id.iter().enumerate() {
        new_ids_by_old_id[*old_id] = id as u32;
    }

    // Reorder the parse states and update their references to reflect
    // the new ordering.
    table.states = old_ids_by_new_id
        .iter()
        .map(|old_id| {
            let mut state = LexState::default();
            std::mem::swap(&mut state, &mut table.states[*old_id]);
            for (_, advance_action) in &mut state.advance_actions {
                advance_action.state = new_ids_by_old_id[advance_action.state as usize];
            }
            if let Some(eof_state) = &mut state.eof_state {
                *eof_state = new_ids_by_old_id[*eof_state as usize];
            }
            state
        })
        .collect();

    // Update the parse table's lex state references
    for state in &mut parse_table.states {
        state.lex_state_id = new_ids_by_old_id[state.lex_state_id as usize];
    }
}
