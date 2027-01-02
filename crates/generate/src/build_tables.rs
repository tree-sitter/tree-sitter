mod build_lex_table;
mod build_parse_table;
mod coincident_tokens;
mod item;
mod item_set_builder;
mod minimize_parse_table;
mod token_conflicts;

use std::{collections::BTreeSet, hash::BuildHasher as _};

pub use build_lex_table::LARGE_CHARACTER_RANGE_COUNT;
use build_parse_table::BuildTableResult;
pub use build_parse_table::{AmbiguousExtraError, ConflictError, ParseTableBuilderError};
use hashbrown::HashTable;
use log::{debug, info};
use rustc_hash::FxBuildHasher;

use self::{
    build_lex_table::build_lex_table,
    build_parse_table::{ParseStateInfo, build_parse_table},
    coincident_tokens::CoincidentTokenIndex,
    item::ItemKeyMap,
    item_set_builder::ParseItemSetBuilder,
    minimize_parse_table::minimize_parse_table,
    token_conflicts::TokenConflictMap,
};
use crate::{
    Diagnostic, OptLevel,
    bitvec::{BitMatrix, BitVec},
    grammars::{InlinedProductionMap, LexicalGrammar, SyntaxGrammar},
    nfa::{CharacterSet, CharacterSetPool, NfaCursor},
    node_types::VariableInfo,
    nonmax::NonMaxU32,
    rules::{AliasMap, Symbol, SymbolView, TerminalIndex, TokenSet},
    strpool::StrPool,
    tables::{ActionListId, LexTable, ParseAction, ParseTable},
};

pub struct Tables {
    pub parse_table: ParseTable,
    pub main_lex_table: LexTable,
    pub keyword_lex_table: LexTable,
    pub large_character_sets: Vec<(Option<Symbol>, CharacterSet)>,
    pub char_sets: CharacterSetPool,
}

/// Gives each of a grammar's symbols a position. Positions follow `Symbol` order:
/// - external tokens
/// - [`Symbol::End`]
/// - [`Symbol::EndOfNonTerminalExtra`]
/// - terminals
/// - non-terminals
#[derive(Clone, Copy, Default)]
#[expect(clippy::struct_field_names)]
pub struct SymbolIndexer {
    external_count: u32,
    terminal_count: u32,
    non_terminal_count: u32,
}

impl SymbolIndexer {
    pub const fn new(syntax_grammar: &SyntaxGrammar, lexical_grammar: &LexicalGrammar) -> Self {
        Self {
            external_count: syntax_grammar.external_tokens.len() as u32,
            terminal_count: lexical_grammar.variables.len() as u32,
            non_terminal_count: syntax_grammar.variables.len() as u32,
        }
    }

    /// This symbol's position.
    #[inline]
    pub fn index(self, symbol: Symbol) -> usize {
        let position = match symbol.view() {
            SymbolView::External(index) => u32::from(index),
            SymbolView::End => self.external_count,
            SymbolView::EndOfNonTerminalExtra => self.external_count + 1,
            SymbolView::Terminal(index) => self.external_count + 2 + u32::from(index),
            SymbolView::NonTerminal(index) => self.token_count() + u32::from(index),
        };
        position as usize
    }

    /// The symbol at a position, the inverse of [`Self::index`].
    #[inline]
    const fn symbol(self, index: usize) -> Symbol {
        let position = index as u32;
        if position < self.external_count {
            Symbol::external(index)
        } else if position == self.external_count {
            Symbol::End
        } else if position == self.external_count + 1 {
            Symbol::EndOfNonTerminalExtra
        } else if position < self.token_count() {
            Symbol::terminal((position - self.external_count - 2) as usize)
        } else {
            Symbol::non_terminal((position - self.token_count()) as usize)
        }
    }

    /// How many positions [`Self::index`] gives to tokens _only_: one per external token, one
    /// each for `End` and `EndOfNonTerminalExtra`, and one per terminal.
    const fn token_count(self) -> u32 {
        self.external_count + 2 + self.terminal_count
    }

    /// How many positions [`Self::index`] gives out in _total_: the tokens, then one per
    /// non-terminal.
    pub const fn symbol_count(self) -> u32 {
        self.token_count() + self.non_terminal_count
    }

    const fn token_word_count(self) -> u32 {
        self.token_count().div_ceil(64)
    }
}

/// The id of a set in [`TokenSets`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct TokenSetId(u32);

crate::impl_u32_slice_hash!(TokenSetId);

impl TokenSetId {
    pub(crate) const ZERO: Self = Self(0);
}

/// Sets of tokens, as bitsets by [`SymbolIndexer::index`]. Each distinct set is stored once, under
/// an id.
pub struct TokenSets {
    /// How many `u64`s each set has.
    words: u32,
    /// The distinct sets, `words` each, by id.
    sets: Vec<u64>,
    /// The ids of the sets in `sets`.
    set_ids: HashTable<TokenSetId>,
}

impl TokenSets {
    pub(crate) const fn new(words: u32) -> Self {
        Self {
            words,
            sets: Vec::new(),
            set_ids: HashTable::new(),
        }
    }

    #[inline]
    fn slice(sets: &[u64], words: u32, id: TokenSetId) -> &[u64] {
        let start = id.0 as usize * words as usize;
        &sets[start..start + words as usize]
    }

    #[inline]
    pub(crate) fn get(&self, id: TokenSetId) -> &[u64] {
        Self::slice(&self.sets, self.words, id)
    }

    #[inline]
    pub(crate) fn contains(&self, id: TokenSetId, position: usize) -> bool {
        Self::has_bit(self.get(id), position)
    }

    pub(crate) fn intern(&mut self, set: &[u64]) -> TokenSetId {
        let hash = FxBuildHasher.hash_one(set);
        if let Some(&id) = self.set_ids.find(hash, |&id| self.get(id) == set) {
            return id;
        }
        debug_assert_eq!(set.len(), self.words as usize);
        let id = TokenSetId(u32::try_from(self.sets.len() / self.words as usize).unwrap());
        self.sets.extend_from_slice(set);
        self.set_ids.insert_unique(hash, id, |&id| {
            FxBuildHasher.hash_one(Self::slice(&self.sets, self.words, id))
        });
        id
    }

    pub(crate) fn reintern(&mut self, id: TokenSetId, set: &[u64]) -> TokenSetId {
        if self.get(id) == set {
            id
        } else {
            self.intern(set)
        }
    }

    #[inline]
    pub(crate) const fn set_bit(bits: &mut [u64], index: usize) {
        bits[index / 64] |= 1 << (index % 64);
    }

    #[inline]
    pub(crate) const fn has_bit(bits: &[u64], index: usize) -> bool {
        bits[index / 64] & (1 << (index % 64)) != 0
    }

    pub(crate) fn is_subset(set: &[u64], superset: &[u64]) -> bool {
        set.iter()
            .zip(superset)
            .all(|(word, super_word)| word & !super_word == 0)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "all parameters are required for table building"
)]
pub fn build_tables(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    simple_aliases: &AliasMap,
    variable_info: &[VariableInfo],
    inlines: &InlinedProductionMap,
    str_pool: &StrPool,
    report_symbol_name: Option<&str>,
    optimizations: OptLevel,
    diagnostics: &mut Vec<Diagnostic>,
) -> BuildTableResult<Tables> {
    let item_key_map = ItemKeyMap::new(syntax_grammar, str_pool);
    let (item_set_builder, first_sets, last_sets) = ParseItemSetBuilder::new(
        syntax_grammar,
        lexical_grammar,
        inlines,
        &item_key_map,
        variable_info,
    );
    let following_tokens = get_following_tokens(
        syntax_grammar,
        lexical_grammar,
        &item_set_builder,
        &first_sets,
        &last_sets,
    );
    drop((first_sets, last_sets));
    let (mut parse_table, parse_state_info) = build_parse_table(
        syntax_grammar,
        lexical_grammar,
        item_set_builder,
        variable_info,
        str_pool,
        report_symbol_name.is_some(),
        diagnostics,
    )?;
    let token_conflict_map = TokenConflictMap::new(lexical_grammar, &following_tokens);
    let coincident_token_index =
        CoincidentTokenIndex::new(&parse_table, lexical_grammar, syntax_grammar.word_token);
    let keywords = identify_keywords(
        lexical_grammar,
        syntax_grammar.word_token,
        &token_conflict_map,
        &coincident_token_index,
        str_pool,
    );
    populate_error_state(
        &mut parse_table,
        syntax_grammar,
        lexical_grammar,
        &coincident_token_index,
        &token_conflict_map,
        &keywords,
        str_pool,
    );
    populate_used_symbols(&mut parse_table, syntax_grammar, lexical_grammar);
    let check_all_externals_valid = optimizations
        .contains(OptLevel::MergeStates | OptLevel::MergeExternals)
        && syntax_grammar.external_tokens.len() >= 2
        && syntax_grammar.external_tokens.iter().any(|e| e.mergeable)
        && !any_non_error_state_has_all_externals(&parse_table, syntax_grammar);
    minimize_parse_table(
        &mut parse_table,
        syntax_grammar,
        lexical_grammar,
        simple_aliases,
        &token_conflict_map,
        &keywords,
        str_pool,
        optimizations,
    );
    let lex_tables = build_lex_table(
        &mut parse_table,
        syntax_grammar,
        lexical_grammar,
        &keywords,
        &coincident_token_index,
        &token_conflict_map,
        str_pool,
    );
    populate_external_lex_states(&mut parse_table, syntax_grammar);
    if check_all_externals_valid {
        let external_count = syntax_grammar.external_tokens.len();
        if let Some(all_id) = parse_table
            .external_lex_states
            .iter()
            .position(|tokens| tokens.externals().count() == external_count)
            && parse_table
                .states
                .iter()
                .skip(1)
                .any(|s| s.external_lex_state_id == all_id as u32)
        {
            diagnostics.push(Diagnostic::AllExternalsValidAfterMerge);
        }
    }
    mark_fragile_tokens(
        &mut parse_table,
        &token_conflict_map,
        &lex_tables.tokens_lexed_with_separators,
        lexical_grammar.variables.len(),
    );
    parse_table
        .action_lists
        .canonicalize(&mut parse_table.states);

    if let Some(report_symbol_name) = report_symbol_name {
        report_state_info(
            syntax_grammar,
            lexical_grammar,
            &parse_table,
            &parse_state_info,
            str_pool,
            report_symbol_name,
        );
    }

    if parse_table.states.len() > u16::MAX as usize {
        Err(ParseTableBuilderError::StateCount(parse_table.states.len()))?;
    }

    Ok(Tables {
        parse_table,
        main_lex_table: lex_tables.main_lex_table,
        keyword_lex_table: lex_tables.keyword_lex_table,
        large_character_sets: lex_tables.large_character_sets,
        char_sets: lex_tables.char_sets,
    })
}

fn get_following_tokens(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    builder: &ParseItemSetBuilder,
    first_sets: &[TokenSet],
    last_sets: &[TokenSet],
) -> Vec<TokenSet> {
    let n_terminals = lexical_grammar.variables.len();
    let mut result = vec![TokenSet::with_capacity(n_terminals, 0); n_terminals];
    let all_tokens = (0..result.len())
        .map(Symbol::terminal)
        .collect::<TokenSet>();
    let indexer = SymbolIndexer::new(syntax_grammar, lexical_grammar);
    for production in &syntax_grammar.productions {
        let steps = &syntax_grammar.steps[production.step_range()];
        for i in 1..steps.len() {
            let left_tokens = &last_sets[indexer.index(steps[i - 1].symbol())];
            let right_tokens = &first_sets[indexer.index(steps[i].symbol())];
            let right_reserved_tokens = builder.reserved_first_set(steps[i].symbol());
            for left_index in left_tokens.terminals() {
                let index = usize::from(left_index);
                result[index].insert_all_terminals(right_tokens);
                if let Some(reserved_tokens) = right_reserved_tokens {
                    result[index].insert_all_terminals(reserved_tokens);
                }
            }
        }
    }
    for extra in &syntax_grammar.extra_symbols {
        if let SymbolView::Terminal(index) = extra.view() {
            for entry in &mut result {
                entry.insert(*extra);
            }
            result[usize::from(index)] = all_tokens.clone();
        }
    }
    result
}

fn populate_error_state(
    parse_table: &mut ParseTable,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    coincident_token_index: &CoincidentTokenIndex,
    token_conflict_map: &TokenConflictMap,
    keywords: &TokenSet,
    str_pool: &StrPool,
) {
    let n = lexical_grammar.variables.len();

    // First identify the *conflict-free tokens*: tokens that do not overlap with
    // any other token in any way, besides matching exactly the same string.
    let conflict_free_tokens = (0..n)
        .filter_map(|i| {
            let a = TerminalIndex::new(i as u32);
            let conflicts_with_other_tokens = (0..n).any(|j| {
                j != i
                    && !coincident_token_index.contains(a, TerminalIndex::new(j as u32))
                    && token_conflict_map.does_match_shorter_or_longer(i, j)
            });
            if conflicts_with_other_tokens {
                None
            } else {
                debug!(
                    "error recovery - token {} has no conflicts",
                    str_pool.resolve(lexical_grammar.variables[i].name)
                );
                Some(Symbol::terminal(i))
            }
        })
        .collect::<TokenSet>();

    let recover_entry = ActionListId::new(
        parse_table.action_lists.push(&[ParseAction::Recover]),
        false,
    );
    let state = &mut parse_table.states[0];
    let symbol_lists = &mut parse_table.symbol_lists;

    // The tokens to recover on, in symbol order: external tokens, then terminals.
    let mut recover_entries = syntax_grammar
        .external_tokens
        .iter()
        .enumerate()
        .filter(|(_, external_token)| external_token.corresponding_internal_token.is_none())
        .map(|(i, _)| (Symbol::external(i), recover_entry))
        .collect::<Vec<_>>();

    // Exclude from the error-recovery state any token that conflicts with one of
    // the *conflict-free tokens* identified above.
    for i in 0..n {
        let symbol = Symbol::terminal(i);
        if !conflict_free_tokens.contains(symbol)
            && !keywords.contains(symbol)
            && syntax_grammar.word_token != Some(symbol)
            && let Some(index) = conflict_free_tokens.terminals().find(|&other| {
                !coincident_token_index.contains(TerminalIndex::new(i as u32), other)
                    && token_conflict_map.does_conflict(i, usize::from(other))
            })
        {
            debug!(
                "error recovery - exclude token {} because of conflict with {}",
                str_pool.resolve(lexical_grammar.variables[i].name),
                str_pool.resolve(lexical_grammar.variables[usize::from(index)].name)
            );
            continue;
        }
        debug!(
            "error recovery - include token {}",
            str_pool.resolve(lexical_grammar.variables[i].name)
        );
        recover_entries.push((symbol, recover_entry));
    }

    // An entry that the state already has stays.
    recover_entries
        .retain(|&(symbol, _)| !state.terminal_entries.contains_key(symbol_lists, symbol));
    state
        .terminal_entries
        .insert_sorted(symbol_lists, &recover_entries, &mut Vec::new());
    state
        .terminal_entries
        .insert(symbol_lists, Symbol::End, recover_entry);
}

fn populate_used_symbols(
    parse_table: &mut ParseTable,
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
) {
    let mut terminal_usages = vec![false; lexical_grammar.variables.len()];
    let mut non_terminal_usages = vec![false; syntax_grammar.variables.len()];
    let mut external_usages = vec![false; syntax_grammar.external_tokens.len()];
    for state in &parse_table.states {
        for symbol in state.terminal_entries.keys(&parse_table.symbol_lists) {
            match symbol.view() {
                SymbolView::Terminal(index) => terminal_usages[usize::from(index)] = true,
                SymbolView::External(index) => external_usages[usize::from(index)] = true,
                SymbolView::End | SymbolView::EndOfNonTerminalExtra => {}
                SymbolView::NonTerminal(_) => unreachable!(),
            }
        }
        for symbol in state.nonterminal_entries.keys() {
            let SymbolView::NonTerminal(index) = symbol.view() else {
                unreachable!();
            };
            non_terminal_usages[usize::from(index)] = true;
        }
    }
    parse_table.symbols.push(Symbol::End);
    for (i, value) in terminal_usages.into_iter().enumerate() {
        if value {
            // Assign the grammar's word token a low numerical index. This ensures that
            // it can be stored in a subtree with no heap allocations, even for grammars with
            // very large numbers of tokens. This is an optimization, but it's also important to
            // ensure that a subtree's symbol can be successfully reassigned to the word token
            // without having to move the subtree to the heap.
            // See https://github.com/tree-sitter/tree-sitter/issues/258
            if syntax_grammar.word_token == Some(Symbol::terminal(i)) {
                parse_table.symbols.insert(1, Symbol::terminal(i));
            } else {
                parse_table.symbols.push(Symbol::terminal(i));
            }
        }
    }
    for (i, value) in external_usages.into_iter().enumerate() {
        if value {
            parse_table.symbols.push(Symbol::external(i));
        }
    }
    for (i, value) in non_terminal_usages.into_iter().enumerate() {
        if value {
            parse_table.symbols.push(Symbol::non_terminal(i));
        }
    }
}

fn populate_external_lex_states(parse_table: &mut ParseTable, syntax_grammar: &SyntaxGrammar) {
    // Ensure that external lex state 0 represents the absence of any
    // valid external tokens.
    parse_table.external_lex_states.push(TokenSet::new());
    if syntax_grammar.external_tokens.is_empty() {
        return;
    }

    let mut external_by_internal: Vec<Option<Symbol>> = Vec::new();
    for (i, external_token) in syntax_grammar.external_tokens.iter().enumerate() {
        if let Some(SymbolView::Terminal(index)) = external_token
            .corresponding_internal_token
            .map(Symbol::view)
        {
            let idx = usize::from(index);
            if idx >= external_by_internal.len() {
                external_by_internal.resize(idx + 1, None);
            }
            external_by_internal[idx] = Some(Symbol::external(i));
        }
    }

    let mut state_id_by_list: Vec<Option<NonMaxU32>> = vec![None; parse_table.symbol_lists.len()];
    for state in &mut parse_table.states {
        let list_index = state.terminal_entries.symbols().index();
        if let Some(cached) = state_id_by_list[list_index] {
            state.external_lex_state_id = cached.get();
            continue;
        }
        let mut external_tokens = TokenSet::new();
        for token in state.terminal_entries.keys(&parse_table.symbol_lists) {
            match token.view() {
                SymbolView::External(_) => external_tokens.insert(*token),
                SymbolView::Terminal(token_index) => {
                    if let Some(&Some(ext)) = external_by_internal.get(usize::from(token_index)) {
                        external_tokens.insert(ext);
                    }
                }
                SymbolView::End | SymbolView::EndOfNonTerminalExtra => {}
                SymbolView::NonTerminal(_) => unreachable!(),
            }
        }

        let id = parse_table
            .external_lex_states
            .iter()
            .position(|tokens| *tokens == external_tokens)
            .unwrap_or_else(|| {
                parse_table.external_lex_states.push(external_tokens);
                parse_table.external_lex_states.len() - 1
            }) as u32;
        state_id_by_list[list_index] = NonMaxU32::new(id);
        state.external_lex_state_id = id;
    }
}

/// Checks whether any non-error parse state already has every external token valid.
///
/// Used as a baseline before [`minimize_parse_table`] so
/// [`Diagnostic::AllExternalsValidAfterMerge`] only fires when merging `mergeable_externals`
/// *creates* a non-error state with all external tokens valid simultaneously (which can confuse
/// scanners that detect error recovery by checking whether all `valid_symbols` are `true`).
///
/// Only called when `mergeable_externals` is non-empty and `external_tokens.len() >= 2`.
/// - Fast path: if no external has a `corresponding_internal_token`, `terminal_entries` keys are
///   sorted with `Symbol::External(0..external_count)` first, so a single O(1) check on
///   `keys[external_count - 1]` suffices per state.
/// - General path: skips states with fewer than `external_count` terminal entries and deduplicates
///   by `SymbolListId` before counting distinct external tokens.
fn any_non_error_state_has_all_externals(
    parse_table: &ParseTable,
    syntax_grammar: &SyntaxGrammar,
) -> bool {
    let external_count = syntax_grammar.external_tokens.len();
    let mut external_by_internal: Vec<Option<usize>> = Vec::new();
    for (i, external_token) in syntax_grammar.external_tokens.iter().enumerate() {
        if let Some(SymbolView::Terminal(index)) = external_token
            .corresponding_internal_token
            .map(Symbol::view)
        {
            let idx = usize::from(index);
            if idx >= external_by_internal.len() {
                external_by_internal.resize(idx + 1, None);
            }
            external_by_internal[idx] = Some(i);
        }
    }

    if external_by_internal.is_empty() {
        let last_external = Symbol::external(external_count - 1);
        return parse_table.states.iter().skip(1).any(|state| {
            let keys = state.terminal_entries.keys(&parse_table.symbol_lists);
            keys.len() >= external_count && keys[external_count - 1] == last_external
        });
    }

    let mut checked_lists = BitVec::with_capacity(parse_table.symbol_lists.len());
    let mut seen_externals = BitVec::with_capacity(external_count);
    for state in parse_table.states.iter().skip(1) {
        if state.terminal_entries.len() < external_count {
            continue;
        }
        let list_index = state.terminal_entries.symbols().index();
        if !checked_lists.insert(list_index) {
            continue;
        }
        seen_externals.unset_all();
        let mut count = 0;
        for token in state.terminal_entries.keys(&parse_table.symbol_lists) {
            let ext_idx = match token.view() {
                SymbolView::External(index) => Some(usize::from(index)),
                SymbolView::Terminal(index) => external_by_internal
                    .get(usize::from(index))
                    .copied()
                    .flatten(),
                SymbolView::End | SymbolView::EndOfNonTerminalExtra => None,
                SymbolView::NonTerminal(_) => unreachable!(),
            };
            if let Some(i) = ext_idx
                && seen_externals.insert(i)
            {
                count += 1;
            }
        }
        if count == external_count {
            return true;
        }
    }
    false
}

fn identify_keywords(
    lexical_grammar: &LexicalGrammar,
    word_token: Option<Symbol>,
    token_conflict_map: &TokenConflictMap,
    coincident_token_index: &CoincidentTokenIndex,
    str_pool: &StrPool,
) -> TokenSet {
    let word_token_index = match word_token.map(Symbol::view) {
        Some(SymbolView::Terminal(index)) => usize::from(index),
        // An external token has no lexical rule to compare with keywords.
        None | Some(SymbolView::External(_)) => return TokenSet::new(),
        // INVARIANT: Token extraction rejects a non-terminal word token.
        Some(SymbolView::End | SymbolView::EndOfNonTerminalExtra | SymbolView::NonTerminal(_)) => {
            unreachable!()
        }
    };
    let mut cursor = NfaCursor::new(&lexical_grammar.nfa, &[]);
    let mut reached = Vec::new();
    let word_token_skips_separators = lexical_grammar.can_skip_separators(
        lexical_grammar.variables[word_token_index].start_state,
        &mut reached,
    );

    // First find all of the candidate keyword tokens: tokens that start with
    // letters or underscore and can match the same string as a word token.
    let keyword_candidates = lexical_grammar
        .variables
        .iter()
        .enumerate()
        .filter_map(|(i, variable)| {
            cursor.reset(&[variable.start_state]);
            if all_chars_are_alphabetical(&cursor, &lexical_grammar.nfa.char_sets)
                && token_conflict_map.does_match_same_string(i, word_token_index)
                && !token_conflict_map.does_match_different_string(i, word_token_index)
            {
                debug!(
                    "Keywords - add candidate {}",
                    str_pool.resolve(lexical_grammar.variables[i].name)
                );
                Some(Symbol::terminal(i))
            } else {
                None
            }
        })
        .collect::<TokenSet>();

    // Exclude keyword candidates that another keyword candidate shadows. Also
    // exclude the ones that skip different separators than the word token. A
    // keyword is lexed as the word token, so an immediate keyword would be
    // accepted after separators. Excluded tokens stay candidates, which the
    // conflict check below skips.
    let keywords = keyword_candidates
        .terminals()
        .filter(|&token| {
            let variable = &lexical_grammar.variables[usize::from(token)];
            if lexical_grammar.can_skip_separators(variable.start_state, &mut reached)
                != word_token_skips_separators
            {
                debug!(
                    "Keywords - exclude {} because it skips different separators than the word token",
                    str_pool.resolve(variable.name)
                );
                return false;
            }
            for other in keyword_candidates.terminals() {
                if other != token
                    && token_conflict_map
                        .does_match_same_string(usize::from(other), usize::from(token))
                {
                    debug!(
                        "Keywords - exclude {} because it matches the same string as {}",
                        str_pool.resolve(lexical_grammar.variables[usize::from(token)].name),
                        str_pool.resolve(lexical_grammar.variables[usize::from(other)].name)
                    );
                    return false;
                }
            }
            true
        })
        .map(Symbol::from)
        .collect::<TokenSet>();

    // Exclude keyword candidates for which substituting the keyword capture
    // token would introduce new lexical conflicts with other tokens.
    keywords
        .terminals()
        .filter(|&token| {
            let token_index = usize::from(token);
            for other_index in 0..lexical_grammar.variables.len() {
                if keyword_candidates.contains(Symbol::terminal(other_index)) {
                    continue;
                }

                // If the word token was already valid in every state containing
                // this keyword candidate, then substituting the word token won't
                // introduce any new lexical conflicts.
                if coincident_token_index
                    .all_coincident_states_have_word(token, TerminalIndex::new(other_index as u32))
                {
                    continue;
                }

                if !token_conflict_map.has_same_conflict_status(
                    token_index,
                    word_token_index,
                    other_index,
                ) {
                    debug!(
                        "Keywords - exclude {} because of conflict with {}",
                        str_pool.resolve(lexical_grammar.variables[token_index].name),
                        str_pool.resolve(lexical_grammar.variables[other_index].name)
                    );
                    return false;
                }
            }

            debug!(
                "Keywords - include {}",
                str_pool.resolve(lexical_grammar.variables[token_index].name),
            );
            true
        })
        .map(Symbol::from)
        .collect()
}

fn mark_fragile_tokens(
    parse_table: &mut ParseTable,
    token_conflict_map: &TokenConflictMap,
    tokens_lexed_with_separators: &TokenSet,
    token_count: usize,
) {
    // Bit `i` of token `j`'s row is set if token `i` overlaps token `j`.
    let mut overlapping_tokens = BitMatrix::new(token_count, token_count);
    for i in 0..token_count {
        for j in 0..token_count {
            if token_conflict_map.does_overlap(i, j) {
                overlapping_tokens.insert(j, i);
            }
        }
    }

    let mut valid_terminals = BitVec::with_capacity(token_count);
    let symbol_lists = &parse_table.symbol_lists;
    // Cache fragile positions per distinct `SymbolListId`.
    let mut fragile_by_list: Vec<Option<BitVec>> = vec![None; symbol_lists.len()];
    for state in &mut parse_table.states {
        let list_index = state.terminal_entries.symbols().index();
        let fragile = fragile_by_list[list_index].get_or_insert_with(|| {
            let keys = state.terminal_entries.keys(symbol_lists);
            valid_terminals.unset_all();
            for token in keys {
                if let SymbolView::Terminal(index) = token.view() {
                    valid_terminals.set(usize::from(index), true);
                }
            }
            let mut bits = BitVec::with_capacity(keys.len());
            for (pos, token) in keys.iter().enumerate() {
                let is_fragile = match token.view() {
                    SymbolView::Terminal(index) => {
                        let idx = usize::from(index);
                        // Some lex state keeps separators before such a token as its content,
                        // and others skip them. So the token may not start where lexing it here
                        // would.
                        tokens_lexed_with_separators.contains_terminal(idx)
                            || overlapping_tokens.row_intersects(idx, valid_terminals.as_slice())
                    }
                    SymbolView::External(_)
                    | SymbolView::End
                    | SymbolView::EndOfNonTerminalExtra => false,
                    SymbolView::NonTerminal(_) => unreachable!(),
                };
                if is_fragile {
                    bits.set(pos, true);
                }
            }
            bits
        });
        let ids = state.terminal_entries.ids_mut();
        for pos in fragile.iter_ones() {
            ids[pos].set_reusable(false);
        }
    }
}

fn report_state_info<'a>(
    syntax_grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    parse_table: &ParseTable,
    parse_state_info: &ParseStateInfo<'a>,
    str_pool: &StrPool,
    report_symbol_name: &'a str,
) {
    let mut all_state_indices = BTreeSet::new();
    let mut symbols_with_state_indices = (0..syntax_grammar.variables.len())
        .map(|i| (i, BTreeSet::new()))
        .collect::<Vec<_>>();

    for (i, state) in parse_table.states.iter().enumerate() {
        all_state_indices.insert(i);
        let item_set = parse_state_info.item_set(state.id);
        for entry in &item_set.entries {
            if !entry.item.is_augmented() {
                symbols_with_state_indices[entry.item.variable_index as usize]
                    .1
                    .insert(i);
            }
        }
    }

    symbols_with_state_indices.sort_unstable_by_key(|(_, states)| -(states.len() as i32));

    let max_symbol_name_length = syntax_grammar
        .variables
        .iter()
        .map(|v| str_pool.resolve(v.name).len())
        .max()
        .unwrap();
    for (index, states) in &symbols_with_state_indices {
        info!(
            "{:width$}\t{}",
            str_pool.resolve(syntax_grammar.variables[*index].name),
            states.len(),
            width = max_symbol_name_length
        );
    }
    info!("");

    let state_indices = if report_symbol_name == "*" {
        Some(&all_state_indices)
    } else {
        symbols_with_state_indices
            .iter()
            .find_map(|(index, state_indices)| {
                if str_pool.resolve(syntax_grammar.variables[*index].name) == report_symbol_name {
                    Some(state_indices)
                } else {
                    None
                }
            })
    };

    if let Some(state_indices) = state_indices {
        let mut state_indices = state_indices.iter().copied().collect::<Vec<_>>();
        state_indices.sort_unstable_by_key(|i| (parse_table.states[*i].core_id, *i));

        for state_index in state_indices {
            let id = parse_table.states[state_index].id;
            let preceding_symbols = &parse_state_info.preceding_symbols_by_id[id as usize];
            let item_set = parse_state_info.item_set(id);
            info!("state index: {state_index}");
            info!("state id: {id}");
            info!(
                "symbol sequence: {}",
                preceding_symbols
                    .iter()
                    .map(|symbol| match symbol.view() {
                        SymbolView::Terminal(index) =>
                            str_pool.resolve(lexical_grammar.variables[usize::from(index)].name,),
                        SymbolView::External(index) => str_pool
                            .resolve(syntax_grammar.external_tokens[usize::from(index)].name,),
                        SymbolView::NonTerminal(index) =>
                            str_pool.resolve(syntax_grammar.variables[usize::from(index)].name,),
                        SymbolView::End => "<EOF>",
                        SymbolView::EndOfNonTerminalExtra => "<END_OF_NONTERMINAL_EXTRA>",
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            info!(
                "\nitems:\n{}",
                item::ParseItemSetDisplay(
                    item_set,
                    syntax_grammar,
                    lexical_grammar,
                    str_pool,
                    &parse_state_info.lookaheads
                ),
            );
        }
    }
}

fn all_chars_are_alphabetical(cursor: &NfaCursor, char_sets: &CharacterSetPool) -> bool {
    cursor.transition_chars().all(|(chars, is_sep)| {
        if is_sep {
            true
        } else {
            char_sets
                .get(chars)
                .chars()
                .all(|c| c.is_alphabetic() || c == '_')
        }
    })
}
