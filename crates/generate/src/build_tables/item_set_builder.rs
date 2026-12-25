use std::hash::{BuildHasher as _, Hash};

use hashbrown::{HashTable, hash_table};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use super::{
    SymbolIndexer,
    item::{
        ItemKeyMap, ParseItem, ParseItemDisplay, ParseItemSet, ParseItemSetEntry, TokenSetDisplay,
    },
};
use crate::{
    build_tables::item::{LookaheadSetId, LookaheadSetPool},
    grammars::{
        InlinedProductionMap, LexicalGrammar, ProductionStep, ReservedWordSetId, SyntaxGrammar,
    },
    node_types::VariableInfo,
    nonmax::NonMaxU32,
    rules::{NonTerminalIndex, Symbol, SymbolView, TokenSet},
    strpool::StrPool,
};

#[derive(Clone, Copy, Debug)]
struct TransitiveClosureAddition {
    info: AdditionInfo,
    /// The item's rank, which locates its entry in a closure.
    rank: FirstStepRank,
}

const _: () = assert!(size_of::<TransitiveClosureAddition>() == 16);

/// The items of a non-terminal's `transitive_closure_additions` that have the same next symbol:
/// a contiguous range of the list, which is sorted by next symbol (with finished items at the
/// tail).
#[derive(Clone, Copy, Debug)]
struct SymbolGroup {
    position: u32,
    start: u32,
    end: u32,
}

/// [`FollowSetInfo`] with an interned lookahead set and word-token membership precomputed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AdditionInfo {
    lookaheads: LookaheadSetId,
    reserved_lookaheads: ReservedWordSetId,
    propagates_lookaheads: bool,
    contains_word: bool,
    /// Whether this item is also among the non-terminal's `end_of_input_additions`.
    end_of_input: bool,
}

/// Which of the lookaheads of the symbol being expanded can also follow an addition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Propagation {
    #[default]
    None,
    /// Only the end of input, when everything between the addition and the end of the
    /// expanded symbol can match nothing there.
    End,
    All,
}

/// Mutable per-closure fields of a first-step entry. Its [`ParseItem`] is constant for its
/// [`FirstStepRank`] and lives in a separate read-only slice.
#[derive(Clone, Copy, Default)]
struct FirstStepSlot {
    lookaheads: LookaheadSetId,
    following_reserved_word_set: ReservedWordSetId,
}

/// the mutable accumulator for a non-terminal's follow set. `lookaheads` is a
/// working `TokenSet` that can be unioned incrementally during traversal, to be
/// interned into [`AdditionInfo`] once complete.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FollowSetInfo {
    lookaheads: TokenSet,
    reserved_lookaheads: ReservedWordSetId,
    propagation: Propagation,
}

pub struct ParseItemSetBuilder<'a> {
    syntax_grammar: &'a SyntaxGrammar,
    first_sets: FxHashMap<Symbol, TokenSet>,
    /// Each FIRST set interned, for closure propagation by id
    first_set_ids: FxHashMap<Symbol, LookaheadSetId>,
    reserved_first_sets: FxHashMap<Symbol, ReservedWordSetId>,
    last_sets: FxHashMap<Symbol, TokenSet>,
    /// By non-terminal index, where it can match nothing.
    eof_nullable: Vec<EofNullable>,
    /// By non-terminal index, whether it is hidden and has fields that a parent inherits.
    inherits_fields: Vec<bool>,
    inlines: &'a InlinedProductionMap,
    pub key_map: &'a ItemKeyMap,
    pub lookaheads: LookaheadSetPool,
    transitive_closure_additions: Vec<Vec<TransitiveClosureAddition>>,
    /// For each non-terminal, its unfinished `transitive_closure_additions` grouped by next
    /// symbol.
    symbol_groups: Vec<Vec<SymbolGroup>>,
    /// For each non-terminal, the index in `transitive_closure_additions` where finished items
    /// begin.
    finished_addition_starts: Vec<u32>,
    /// By non-terminal index, the additions that only the end of input can follow, besides their
    /// own lookaheads, paired with their next-symbol position (`None` if finished). They are kept
    /// apart so that the closures of grammars without `eof()` don't check for them.
    end_of_input_additions: Vec<Vec<(FirstStepRank, Option<NonMaxU32>)>>,
    /// Scratch for [`Self::transitive_closure`].
    closure_scratch: ClosureEntries<'a>,
    /// Scratch for [`Self::transitive_closure`].
    expansions: Vec<Expansion>,
    /// The position of each non-terminal in `expansions`, if it has one.
    expansion_positions: Vec<Option<NonMaxU32>>,
    /// Gives each symbol a dense position for `symbol_sources`.
    indexer: SymbolIndexer,
    /// For each non-terminal, the largest reserved word set at the word token among the items
    /// of its `transitive_closure_additions` that have the word token next.
    word_token_reserved_words: Vec<Option<ReservedWordSetId>>,
    /// For each non-terminal, the auxiliary non-terminals that are next in the items of its
    /// `transitive_closure_additions`, with the symbols' positions and the items' parent rules.
    auxiliary_uses: Vec<Vec<(u32, NonTerminalIndex, NonTerminalIndex)>>,
    /// Tracks where the last closure's items with each next symbol came from.
    symbol_sources: SymbolSources,
}

/// Where the current closure's items with a given next symbol came from:
/// none (`0`), exclusively expansion `i` (`i + 1`), or shared by a kernel item
/// or multiple expansions ([`u32::MAX`]).
#[derive(Clone, Copy, PartialEq, Eq)]
struct SymbolSource(u32);

impl SymbolSource {
    const NONE: Self = Self(0);
    const SHARED: Self = Self(u32::MAX);

    #[inline]
    const fn exclusive(expansion_index: usize) -> Self {
        Self(expansion_index as u32 + 1)
    }

    #[inline]
    const fn as_exclusive(self) -> Option<usize> {
        if self.0 == Self::NONE.0 || self.0 == Self::SHARED.0 {
            None
        } else {
            Some(self.0 as usize - 1)
        }
    }
}

/// Per-symbol source tracker for a closure, keeping a touched list for O(touched) reset.
#[derive(Default)]
struct SymbolSources {
    sources: Vec<SymbolSource>,
    touched: Vec<u32>,
}

impl SymbolSources {
    fn new(symbol_count: usize) -> Self {
        Self {
            sources: vec![SymbolSource::NONE; symbol_count],
            touched: Vec::new(),
        }
    }

    fn clear(&mut self) {
        for pos in self.touched.drain(..) {
            self.sources[pos as usize] = SymbolSource::NONE;
        }
    }

    #[inline]
    fn mark_shared(&mut self, pos: u32) {
        let slot = &mut self.sources[pos as usize];
        if *slot == SymbolSource::NONE {
            self.touched.push(pos);
        }
        *slot = SymbolSource::SHARED;
    }

    #[inline]
    fn record_expansion(&mut self, pos: u32, expansion_index: usize) {
        let slot = &mut self.sources[pos as usize];
        if *slot == SymbolSource::NONE {
            self.touched.push(pos);
            *slot = SymbolSource::exclusive(expansion_index);
        } else {
            *slot = SymbolSource::SHARED;
        }
    }

    #[inline]
    fn is_exclusive(&self, pos: u32, expansion_index: usize) -> bool {
        self.sources[pos as usize] == SymbolSource::exclusive(expansion_index)
    }

    #[inline]
    fn exclusive_expansion(&self, pos: u32) -> Option<usize> {
        self.sources[pos as usize].as_exclusive()
    }
}

/// A non-terminal that a closure's kernel items have next, with what can follow it there.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Expansion {
    pub non_terminal: NonTerminalIndex,
    pub following_tokens: LookaheadSetId,
    pub following_reserved_tokens: ReservedWordSetId,
}

/// A successor whose items all come from one expansion of the current closure.
pub(super) struct ExclusiveSuccessor {
    pub symbol: Symbol,
    pub expansion_index: u32,
    pub group_index: u32,
}

/// Where a non-terminal can match nothing. Only the start rule can have an empty production
/// without `eof()`, and it is never part of another production, so the others can match
/// nothing only at the end of input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum EofNullable {
    #[default]
    No,
    /// Only as the last step of a production. This is an inlined rule that needs one of its
    /// `eof()` productions to match nothing, and `process_inlines` drops those wherever another
    /// step follows.
    AtEnd,
    Anywhere,
}

/// By non-terminal index, where each non-terminal can match nothing.
fn eof_nullable_non_terminals(syntax_grammar: &SyntaxGrammar) -> Vec<EofNullable> {
    let mut result = vec![EofNullable::No; syntax_grammar.variables.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..result.len() {
            let inlined = syntax_grammar
                .variables_to_inline
                .contains(&Symbol::non_terminal(i));
            for prod_id in syntax_grammar.variable_prod_ids(i) {
                let production = syntax_grammar.production(prod_id);
                let nullable = if !steps_are_eof_nullable(&result, production.steps) {
                    EofNullable::No
                } else if !inlined
                    || (!production.requires_eof_lookahead
                        && production
                            .steps
                            .iter()
                            .all(|step| step_eof_nullable(&result, *step) == EofNullable::Anywhere))
                {
                    EofNullable::Anywhere
                } else {
                    EofNullable::AtEnd
                };
                if nullable > result[i] {
                    result[i] = nullable;
                    changed = true;
                }
            }
        }
    }
    result
}

fn step_eof_nullable(eof_nullable: &[EofNullable], step: ProductionStep) -> EofNullable {
    step.non_terminal_index()
        .map_or(EofNullable::No, |index| eof_nullable[usize::from(index)])
}

/// Whether `steps`, which end a production, can all match nothing at the end of input.
fn steps_are_eof_nullable(eof_nullable: &[EofNullable], steps: &[ProductionStep]) -> bool {
    let Some((last, before_last)) = steps.split_last() else {
        return true;
    };
    step_eof_nullable(eof_nullable, *last) != EofNullable::No
        && before_last
            .iter()
            .all(|step| step_eof_nullable(eof_nullable, *step) == EofNullable::Anywhere)
}

/// Pushes `value` unless `vector` already has it. `indices` holds the positions
/// of `vector`'s elements, by hash.
fn push_unique<T: Eq + Hash>(vector: &mut Vec<T>, indices: &mut HashTable<u32>, value: T) {
    let hash = FxBuildHasher.hash_one(&value);
    if let hash_table::Entry::Vacant(entry) = indices.entry(
        hash,
        |&index| vector[index as usize] == value,
        |&index| FxBuildHasher.hash_one(&vector[index as usize]),
    ) {
        entry.insert(vector.len() as u32);
        vector.push(value);
    }
}

/// An item's position among all the items that a closure can hold at their first step
/// (`step_index` 0), in item order. See [`FirstStepRanks`].
#[derive(Clone, Copy, Debug)]
struct FirstStepRank(u32);

impl FirstStepRank {
    const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Everything that `ParseItem`'s `Eq` and `Ord` compare between items at their first step,
/// which have nothing before their dot. The fields are declared in the order that `Ord`
/// compares them, so the derived `Ord` orders keys the way it orders their items.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct FirstStepKey {
    variable_index: u32,
    /// `keys[0].cmp`.
    cmp: u32,
}

impl FirstStepKey {
    fn new(item: &ParseItem) -> Self {
        // INVARIANT: only items at their first step are ranked
        assert!(item.step_index == 0 && !item.has_preceding_inherited_fields);
        Self {
            variable_index: item.variable_index,
            cmp: item.keys[0].cmp,
        }
    }
}

/// The [`FirstStepRank`] of every item that a closure can hold at its first step, by key.
#[derive(Default)]
struct FirstStepRanks(FxHashMap<FirstStepKey, FirstStepRank>);

impl FirstStepRanks {
    /// Ranks `items`, which are all at their first step, returning the rank map and one
    /// canonical [`ParseItem`] per rank in rank order.
    fn new<'a>(items: impl Iterator<Item = ParseItem<'a>>) -> (Self, Box<[ParseItem<'a>]>) {
        let mut keyed = items
            .map(|item| (FirstStepKey::new(&item), item))
            .collect::<Vec<_>>();
        keyed.sort_by_key(|&(key, _)| key);
        keyed.dedup_by_key(|&mut (key, _)| key);
        let rank_items = keyed.iter().map(|&(_, item)| item).collect::<Box<_>>();
        let map = keyed
            .into_iter()
            .enumerate()
            .map(|(rank, (key, _))| (key, FirstStepRank(rank as u32)))
            .collect();
        (Self(map), rank_items)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    /// The rank of `item`, which must be one of the items these were built from.
    fn rank(&self, item: &ParseItem) -> FirstStepRank {
        // INVARIANT: every item at its first step has a rank
        *self.0.get(&FirstStepKey::new(item)).unwrap()
    }
}

/// The entries of a closure while [`ParseItemSetBuilder::transitive_closure`] builds it:
/// found by item as they're added, and taken out in item order once it's complete.
///
/// Items are ordered by `step_index` first, so the items at their first step come before
/// all the others. Most of a closure's items are at their first step, and each of those has
/// a [`FirstStepRank`] and a slot for its entry. The rest are kernel items past their first
/// step, which are found by hash and sorted.
#[derive(Default)]
struct ClosureEntries<'a> {
    /// The rank of every item that can be in `first_step`.
    ranks: FirstStepRanks,
    /// The constant [`ParseItem`] for each first-step rank (read-only after init).
    first_step_items: Box<[ParseItem<'a>]>,
    /// The mutable per-closure lookahead/reserved fields for each first-step rank.
    first_step_slots: Vec<FirstStepSlot>,
    /// Bitset of occupied first-step ranks (sole source of truth for occupancy).
    occupied_words: Vec<u64>,
    /// Summary bitset with one bit per non-zero word in `occupied_words`.
    occupied_summary: Vec<u64>,
    /// The number of entries in `first_step`.
    first_step_len: usize,
    /// The entries of the items past their first step, in the order they were added.
    later: Vec<ParseItemSetEntry<'a>>,
    /// The positions of `later`'s entries, by the hash of their items.
    later_indices: HashTable<u32>,
}

impl<'a> ClosureEntries<'a> {
    const WORD_BITS: usize = u64::BITS as usize;

    fn new(ranks: FirstStepRanks, first_step_items: Box<[ParseItem<'a>]>) -> Self {
        let len = ranks.len();
        let word_count = len.div_ceil(Self::WORD_BITS);
        let summary_count = word_count.div_ceil(Self::WORD_BITS);
        Self {
            ranks,
            first_step_items,
            first_step_slots: vec![FirstStepSlot::default(); len],
            occupied_words: vec![0; word_count],
            occupied_summary: vec![0; summary_count],
            first_step_len: 0,
            later: Vec::new(),
            later_indices: HashTable::new(),
        }
    }

    /// The mutable slot of `addition`'s item, initialized if it's new in this closure.
    #[inline]
    fn addition_slot(&mut self, addition: &TransitiveClosureAddition) -> &mut FirstStepSlot {
        self.first_step_slot(addition.rank)
    }

    /// The mutable lookahead and reserved-word-set fields of `item`, from the closure's kernel,
    /// added if it's new.
    fn kernel_entry_fields(
        &mut self,
        item: ParseItem<'a>,
    ) -> (&mut LookaheadSetId, &mut ReservedWordSetId) {
        // A kernel's items are past their first step, except for the start item.
        if item.step_index == 0 {
            let rank = self.ranks.rank(&item);
            let slot = self.first_step_slot(rank);
            (&mut slot.lookaheads, &mut slot.following_reserved_word_set)
        } else {
            let entry = self.later_entry(item);
            (
                &mut entry.lookaheads,
                &mut entry.following_reserved_word_set,
            )
        }
    }

    /// The mutable slot of the first-step item at `rank`, initialized if it's new in this closure.
    #[inline]
    fn first_step_slot(&mut self, rank: FirstStepRank) -> &mut FirstStepSlot {
        let idx = rank.index();
        let word_idx = idx / Self::WORD_BITS;
        let mask = 1u64 << (idx % Self::WORD_BITS);
        let word = &mut self.occupied_words[word_idx];
        let slot = &mut self.first_step_slots[idx];
        if *word & mask == 0 {
            *word |= mask;
            self.occupied_summary[word_idx / Self::WORD_BITS] |=
                1u64 << (word_idx % Self::WORD_BITS);
            self.first_step_len += 1;
            *slot = FirstStepSlot::default();
        }
        slot
    }

    /// The entry of `item`, which is past its first step, added if it's new.
    fn later_entry(&mut self, item: ParseItem<'a>) -> &mut ParseItemSetEntry<'a> {
        let later = &mut self.later;
        let index = match self.later_indices.entry(
            FxBuildHasher.hash_one(item),
            |&index| later[index as usize].item == item,
            |&index| FxBuildHasher.hash_one(later[index as usize].item),
        ) {
            hash_table::Entry::Occupied(entry) => *entry.get(),
            hash_table::Entry::Vacant(entry) => {
                let index = later.len() as u32;
                entry.insert(index);
                later.push(Self::new_entry(item));
                index
            }
        };
        &mut later[index as usize]
    }

    /// An entry for `item`, with no lookaheads yet.
    fn new_entry(item: ParseItem<'a>) -> ParseItemSetEntry<'a> {
        ParseItemSetEntry {
            item,
            lookaheads: LookaheadSetPool::EMPTY,
            following_reserved_word_set: ReservedWordSetId::default(),
        }
    }

    /// Takes the entries out in item order, leaving this empty for the next closure.
    fn take_item_set(&mut self) -> ParseItemSet<'a> {
        let mut entries = Vec::with_capacity(self.first_step_len + self.later.len());
        for (sum_idx, sum_word) in self.occupied_summary.iter_mut().enumerate() {
            let mut sw = std::mem::replace(sum_word, 0);
            while sw != 0 {
                let sbit = sw.trailing_zeros() as usize;
                sw &= sw - 1; // clear lowest set bit
                let word_idx = sum_idx * Self::WORD_BITS + sbit;
                let mut w = std::mem::replace(&mut self.occupied_words[word_idx], 0);
                while w != 0 {
                    let bit = w.trailing_zeros() as usize;
                    w &= w - 1; // clear lowest set bit
                    let rank = word_idx * Self::WORD_BITS + bit;
                    let slot = self.first_step_slots[rank];
                    entries.push(ParseItemSetEntry {
                        item: self.first_step_items[rank],
                        lookaheads: slot.lookaheads,
                        following_reserved_word_set: slot.following_reserved_word_set,
                    });
                }
            }
        }
        self.first_step_len = 0;
        // Past their first step, these all come after the entries above.
        self.later.sort_unstable_by(|a, b| a.item.cmp(&b.item));
        entries.append(&mut self.later);
        self.later_indices.clear();
        ParseItemSet { entries }
    }
}

impl<'a> ParseItemSetBuilder<'a> {
    #[must_use]
    pub fn new(
        syntax_grammar: &'a SyntaxGrammar,
        lexical_grammar: &'a LexicalGrammar,
        inlines: &'a InlinedProductionMap,
        key_map: &'a ItemKeyMap,
        variable_info: &[VariableInfo],
    ) -> Self {
        let inherits_fields = syntax_grammar
            .variables
            .iter()
            .zip(variable_info)
            .map(|(variable, info)| variable.is_hidden() && !info.fields.is_empty())
            .collect();
        let indexer = SymbolIndexer::new(syntax_grammar, lexical_grammar);
        let variable_count = syntax_grammar.variables.len();
        let mut result = Self {
            syntax_grammar,
            first_sets: FxHashMap::default(),
            first_set_ids: FxHashMap::default(),
            reserved_first_sets: FxHashMap::default(),
            last_sets: FxHashMap::default(),
            eof_nullable: eof_nullable_non_terminals(syntax_grammar),
            inherits_fields,
            inlines,
            key_map,
            lookaheads: LookaheadSetPool::new(),
            transitive_closure_additions: Vec::new(),
            symbol_groups: Vec::with_capacity(variable_count),
            finished_addition_starts: Vec::with_capacity(variable_count),
            end_of_input_additions: Vec::new(),
            closure_scratch: ClosureEntries::default(),
            expansions: Vec::new(),
            expansion_positions: vec![None; variable_count],
            indexer,
            word_token_reserved_words: Vec::with_capacity(variable_count),
            auxiliary_uses: Vec::with_capacity(variable_count),
            symbol_sources: SymbolSources::new(indexer.symbol_count() as usize),
        };

        // For each grammar symbol, populate the FIRST and LAST sets: the set of
        // terminals that appear at the beginning and end that symbol's productions,
        // respectively.
        // For a terminal symbol, the FIRST and LAST sets just consist of the
        // terminal itself.
        let n_terminals = lexical_grammar.variables.len();
        let n_externals = syntax_grammar.external_tokens.len();

        for i in 0..n_terminals {
            let symbol = Symbol::terminal(i);
            let mut set = TokenSet::with_capacity(n_terminals, n_externals);
            set.insert(symbol);
            result.first_sets.insert(symbol, set.clone());
            result.last_sets.insert(symbol, set);
            result
                .reserved_first_sets
                .insert(symbol, ReservedWordSetId::default());
        }

        for i in 0..n_externals {
            let symbol = Symbol::external(i);
            let mut set = TokenSet::with_capacity(n_terminals, n_externals);
            set.insert(symbol);
            result.first_sets.insert(symbol, set.clone());
            result.last_sets.insert(symbol, set);
            result
                .reserved_first_sets
                .insert(symbol, ReservedWordSetId::default());
        }

        // The FIRST set of a non-terminal `i` is the union of the FIRST sets
        // of all the symbols that appear at the beginnings of i's productions. Some
        // of these symbols may themselves be non-terminals, so this is a recursive
        // definition.
        //
        // Rather than computing these sets using recursion, we use an explicit stack
        // called `symbols_to_process`.
        let mut symbols_to_process = Vec::new();
        let mut processed_non_terminals = FxHashSet::<NonTerminalIndex>::default();
        for i in 0..syntax_grammar.variables.len() {
            let root_index = NonTerminalIndex::new(i as u32);
            let symbol = Symbol::non_terminal(i);
            let first_set = result.first_sets.entry(symbol).or_default();
            let reserved_first_set = result.reserved_first_sets.entry(symbol).or_default();

            processed_non_terminals.clear();
            symbols_to_process.clear();
            symbols_to_process.push(root_index);
            while let Some(index) = symbols_to_process.pop() {
                for prod_id in syntax_grammar.variable_prod_ids(usize::from(index)) {
                    if let Some(step) = syntax_grammar.production(prod_id).steps.first() {
                        let symbol = step.symbol();
                        match symbol.view() {
                            SymbolView::Terminal(_) | SymbolView::External(_) => {
                                first_set.insert(symbol);
                            }
                            SymbolView::NonTerminal(index) => {
                                if processed_non_terminals.insert(index) {
                                    symbols_to_process.push(index);
                                }
                            }
                            SymbolView::End | SymbolView::EndOfNonTerminalExtra => unreachable!(),
                        }
                        *reserved_first_set =
                            (*reserved_first_set).max(ReservedWordSetId(u32::from(step.reserved)));
                    }
                }
            }

            // The LAST set is defined in a similar way to the FIRST set.
            let last_set = result.last_sets.entry(symbol).or_default();
            processed_non_terminals.clear();
            symbols_to_process.clear();
            symbols_to_process.push(root_index);
            while let Some(index) = symbols_to_process.pop() {
                for prod_id in syntax_grammar.variable_prod_ids(usize::from(index)) {
                    if let Some(step) = syntax_grammar.production(prod_id).steps.last() {
                        let symbol = step.symbol();
                        match symbol.view() {
                            SymbolView::Terminal(_) | SymbolView::External(_) => {
                                last_set.insert(symbol);
                            }
                            SymbolView::NonTerminal(index) => {
                                if processed_non_terminals.insert(index) {
                                    symbols_to_process.push(index);
                                }
                            }
                            SymbolView::End | SymbolView::EndOfNonTerminalExtra => unreachable!(),
                        }
                    }
                }
            }
        }

        // Intern each FIRST set so closure propagation can union by id.
        for (symbol, set) in &result.first_sets {
            result
                .first_set_ids
                .insert(*symbol, result.lookaheads.intern_ref(set));
        }

        // To compute an item set's transitive closure, we find each item in the set
        // whose next symbol is a non-terminal, and we add new items to the set for
        // each of that symbol's productions. These productions might themselves begin
        // with non-terminals, so the process continues recursively. In this process,
        // the total set of entries that get added depends only on two things:
        //
        //   * the non-terminal symbol that occurs next in each item
        //
        //   * the set of terminals that can follow that non-terminal symbol in the item
        //
        // So we can avoid a lot of duplicated recursive work by precomputing, for each
        // non-terminal symbol `i`, a final list of *additions* that must be made to an
        // item set when symbol `i` occurs as the next symbol in one if its core items.
        // The structure of a precomputed *addition* is as follows:
        //
        //   * `item` - the new item that must be added as part of the expansion of the symbol `i`.
        //
        //   * `lookaheads` - the set of possible lookahead tokens that can always come after `item`
        //     in an expansion of symbol `i`.
        //
        //   * `reserved_lookaheads` - the set of reserved lookahead tokens that can always come
        //     after `item` in the expansion of symbol `i`.
        //
        //   * `propagates_lookaheads` - a boolean indicating whether or not `item` can occur at the
        //     *end* of the expansion of symbol `i`, so that i's own current lookahead tokens can
        //     occur after `item`.
        //
        // Rather than computing these additions recursively, we use an explicit stack.
        let empty_lookaheads = TokenSet::new();
        let mut eof_lookaheads = TokenSet::new();
        eof_lookaheads.insert(Symbol::End);
        let eof_lookahead_id = result.lookaheads.intern_ref(&eof_lookaheads);
        let mut stack = Vec::new();
        let mut follow_set_info_by_non_terminal = FxHashMap::<usize, FollowSetInfo>::default();
        let mut additions = vec![Vec::new(); syntax_grammar.variables.len()];
        let mut addition_indices = HashTable::new();
        let mut end_of_input_additions = vec![Vec::new(); syntax_grammar.variables.len()];
        let mut end_of_input_indices = HashTable::new();
        for (i, additions_for_non_terminal) in additions.iter_mut().enumerate() {
            // First, build up a map whose keys are all of the non-terminals that can
            // appear at the beginning of non-terminal `i`, and whose values store
            // information about the tokens that can follow those non-terminals.
            stack.clear();
            stack.push((
                i,
                &empty_lookaheads,
                ReservedWordSetId::default(),
                Propagation::All,
            ));
            follow_set_info_by_non_terminal.clear();
            while let Some((sym_ix, lookaheads, reserved_word_set_id, propagation)) = stack.pop() {
                let mut did_add = false;
                let info = follow_set_info_by_non_terminal.entry(sym_ix).or_default();
                did_add |= info.lookaheads.insert_all(lookaheads);
                if reserved_word_set_id > info.reserved_lookaheads {
                    info.reserved_lookaheads = reserved_word_set_id;
                    did_add = true;
                }
                did_add |= propagation > info.propagation;
                info.propagation = info.propagation.max(propagation);
                if !did_add {
                    continue;
                }

                for prod_id in syntax_grammar.variable_prod_ids(sym_ix) {
                    let production = syntax_grammar.production(prod_id);
                    if let Some(index) = production
                        .first_symbol()
                        .and_then(Symbol::non_terminal_index)
                    {
                        let index = usize::from(index);
                        let rest = &production.steps[1..];
                        if let Some(next_step) = rest.first() {
                            stack.push((
                                index,
                                &result.first_sets[&next_step.symbol()],
                                result.reserved_first_sets[&next_step.symbol()],
                                Propagation::None,
                            ));
                        }
                        if rest.is_empty() && !production.requires_eof_lookahead {
                            stack.push((index, lookaheads, reserved_word_set_id, propagation));
                        } else if steps_are_eof_nullable(&result.eof_nullable, rest) {
                            // The rest of the production can match nothing only at the end of
                            // input, where an `eof()` production has to end anyway. So of the
                            // lookaheads of `sym_ix`, only the end of input can follow `index`.
                            let end = if lookaheads.contains(Symbol::End) {
                                &eof_lookaheads
                            } else {
                                &empty_lookaheads
                            };
                            stack.push((
                                index,
                                end,
                                ReservedWordSetId::default(),
                                propagation.min(Propagation::End),
                            ));
                        }
                    }
                }
            }

            // Store all of those non-terminals' productions, along with their associated
            // lookahead info, as *additions* associated with non-terminal `i`.
            addition_indices.clear();
            end_of_input_indices.clear();
            for (&variable_index, follow_set_info) in &follow_set_info_by_non_terminal {
                let non_terminal = Symbol::non_terminal(variable_index);
                if syntax_grammar.variables_to_inline.contains(&non_terminal) {
                    continue;
                }
                let info = AdditionInfo {
                    lookaheads: result.lookaheads.intern_ref(&follow_set_info.lookaheads),
                    reserved_lookaheads: follow_set_info.reserved_lookaheads,
                    propagates_lookaheads: follow_set_info.propagation == Propagation::All,
                    contains_word: syntax_grammar
                        .word_token
                        .is_some_and(|w| follow_set_info.lookaheads.contains(w)),
                    end_of_input: false,
                };
                // An `eof()` production can only be followed by the end of input.
                let end_info = AdditionInfo {
                    lookaheads: if follow_set_info.lookaheads.contains(Symbol::End) {
                        eof_lookahead_id
                    } else {
                        LookaheadSetPool::EMPTY
                    },
                    reserved_lookaheads: ReservedWordSetId::default(),
                    propagates_lookaheads: false,
                    contains_word: false,
                    end_of_input: false,
                };
                for prod_id in syntax_grammar.variable_prod_ids(variable_index) {
                    let item = ParseItem {
                        variable_index: variable_index as u32,
                        prod_id,
                        keys: key_map.keys_for(prod_id),
                        step_index: 0,
                        has_preceding_inherited_fields: false,
                    };
                    #[expect(clippy::or_fun_call, reason = "`from_ref` is just a cast")]
                    let ids = inlines
                        .inlined_prod_ids(prod_id, 0)
                        .unwrap_or(std::slice::from_ref(&prod_id));
                    for &id in ids {
                        let item = item.substitute_production(id, key_map.keys_for(id));
                        let (item_info, propagation) =
                            if syntax_grammar.production(id).requires_eof_lookahead {
                                (end_info, follow_set_info.propagation.min(Propagation::End))
                            } else {
                                (info, follow_set_info.propagation)
                            };
                        push_unique(
                            additions_for_non_terminal,
                            &mut addition_indices,
                            (item, item_info),
                        );
                        if propagation == Propagation::End {
                            push_unique(
                                &mut end_of_input_additions[i],
                                &mut end_of_input_indices,
                                item,
                            );
                        }
                    }
                }
            }
        }

        // Besides these additions, the only item a closure holds at its first step is the start
        // item, in the start state's kernel.
        let (ranks, first_step_items) = FirstStepRanks::new(
            additions
                .iter()
                .flatten()
                .map(|&(item, _)| item)
                .chain(std::iter::once(ParseItem::start(key_map))),
        );
        let position = |item: &ParseItem| {
            item.symbol(syntax_grammar)
                .and_then(|symbol| NonMaxU32::new(indexer.index(symbol) as u32))
        };
        result.transitive_closure_additions = additions
            .into_iter()
            .zip(&end_of_input_additions)
            .map(|(additions_for_non_terminal, end_of_input_items)| {
                let mut sorted = additions_for_non_terminal
                    .into_iter()
                    .map(|(item, mut info)| {
                        info.end_of_input = end_of_input_items.contains(&item);
                        let rank = ranks.rank(&item);
                        (position(&item), TransitiveClosureAddition { info, rank })
                    })
                    .collect::<Vec<_>>();
                // Group unfinished items by next symbol (in item order within each symbol so
                // exclusive successor kernels arrive in order) and put finished items at the tail.
                sorted.sort_by_key(|&(pos, addition)| (pos.is_none(), pos, addition.rank.0));

                let mut groups = Vec::<SymbolGroup>::new();
                let mut finished_start = sorted.len() as u32;
                let mut word_token_reserved_words = None;
                let mut auxiliary_uses = Vec::new();
                for (i, &(pos, addition)) in sorted.iter().enumerate() {
                    let Some(pos) = pos else {
                        finished_start = i as u32;
                        break;
                    };
                    let pos = pos.get();
                    match groups.last_mut() {
                        Some(group) if group.position == pos => group.end = i as u32 + 1,
                        _ => groups.push(SymbolGroup {
                            position: pos,
                            start: i as u32,
                            end: i as u32 + 1,
                        }),
                    }
                    let item = &first_step_items[addition.rank.index()];
                    // INVARIANT: unfinished items have a step
                    let step = item.step(syntax_grammar).unwrap();
                    if Some(step.symbol()) == syntax_grammar.word_token {
                        word_token_reserved_words = word_token_reserved_words
                            .max(Some(ReservedWordSetId(u32::from(step.reserved))));
                    }
                    if let Some(index) = step.non_terminal_index()
                        && syntax_grammar.variables[usize::from(index)].is_auxiliary()
                    {
                        auxiliary_uses.push((
                            pos,
                            index,
                            NonTerminalIndex::new(item.variable_index),
                        ));
                    }
                }
                result.symbol_groups.push(groups);
                result.finished_addition_starts.push(finished_start);
                result
                    .word_token_reserved_words
                    .push(word_token_reserved_words);
                result.auxiliary_uses.push(auxiliary_uses);
                sorted.into_iter().map(|(_, addition)| addition).collect()
            })
            .collect();
        result.end_of_input_additions = end_of_input_additions
            .into_iter()
            .map(|items| {
                items
                    .into_iter()
                    .map(|item| (ranks.rank(&item), position(&item)))
                    .collect()
            })
            .collect();
        result.closure_scratch = ClosureEntries::new(ranks, first_step_items);

        result
    }

    /// The closure of `item_set`, except for the items whose successors one expansion determines.
    ///
    /// Each non-terminal that a kernel item has next is expanded once, with the tokens and
    /// reserved words that follow it in any of those items. When a symbol is next only in the
    /// items of one expansion, that successor's kernel depends only on the expansion, so those
    /// items are left out: `add_actions` gets their successors from [`Self::left_out_items`],
    /// which also reports the reserved words and auxiliary uses they would have contributed.
    #[must_use]
    pub fn transitive_closure(&mut self, item_set: &ParseItemSet<'a>) -> ParseItemSet<'a> {
        self.symbol_sources.clear();
        self.expansions.clear();

        for entry in &item_set.entries {
            if let Some(ids) = self
                .inlines
                .inlined_prod_ids(entry.item.prod_id, entry.item.step_index)
            {
                for &id in ids {
                    // An `eof()` production can only be followed by the end of input.
                    let (lookaheads, following_reserved_word_set) =
                        if self.syntax_grammar.production(id).requires_eof_lookahead {
                            let end = if self.lookaheads.get(entry.lookaheads).contains(Symbol::End)
                            {
                                self.lookaheads.singleton(Symbol::End)
                            } else {
                                LookaheadSetPool::EMPTY
                            };
                            (end, ReservedWordSetId::default())
                        } else {
                            (entry.lookaheads, entry.following_reserved_word_set)
                        };
                    self.add_item(&ParseItemSetEntry {
                        item: entry
                            .item
                            .substitute_production(id, self.key_map.keys_for(id)),
                        lookaheads,
                        following_reserved_word_set,
                    });
                }
            } else {
                self.add_item(entry);
            }
        }

        // Each non-terminal is expanded once, with the tokens that can follow it in any of the
        // kernel's items: unions and maxes don't depend on the order they're taken in.
        let expansions = std::mem::take(&mut self.expansions);
        for (i, expansion) in expansions.iter().enumerate() {
            for group in &self.symbol_groups[usize::from(expansion.non_terminal)] {
                self.symbol_sources.record_expansion(group.position, i);
            }
        }
        for (
            i,
            &Expansion {
                non_terminal,
                following_tokens,
                following_reserved_tokens,
            },
        ) in expansions.iter().enumerate()
        {
            let nt = usize::from(non_terminal);
            self.expansion_positions[nt] = None;
            let additions = &self.transitive_closure_additions[nt];
            let mut add = |addition: &TransitiveClosureAddition| {
                let e = self.closure_scratch.addition_slot(addition);
                e.lookaheads = self
                    .lookaheads
                    .union(e.lookaheads, addition.info.lookaheads);
                if addition.info.contains_word {
                    e.following_reserved_word_set = e
                        .following_reserved_word_set
                        .max(addition.info.reserved_lookaheads);
                }
                if addition.info.propagates_lookaheads {
                    e.lookaheads = self.lookaheads.union(e.lookaheads, following_tokens);
                    e.following_reserved_word_set =
                        e.following_reserved_word_set.max(following_reserved_tokens);
                }
            };
            // Skip entire exclusive symbol groups, as their successors are built on cache
            // miss in `exclusive_successor_kernel`.
            for group in &self.symbol_groups[nt] {
                if self.symbol_sources.is_exclusive(group.position, i) {
                    continue;
                }
                for addition in &additions[group.start as usize..group.end as usize] {
                    add(addition);
                }
            }
            for addition in &additions[self.finished_addition_starts[nt] as usize..] {
                add(addition);
            }

            // The end of input also follows some additions if it follows the non-terminal.
            let end_of_input_additions = &self.end_of_input_additions[nt];
            if !end_of_input_additions.is_empty()
                && self.lookaheads.get(following_tokens).contains(Symbol::End)
            {
                for &(rank, pos) in end_of_input_additions {
                    if let Some(pos) = pos
                        && self.symbol_sources.is_exclusive(pos.get(), i)
                    {
                        continue;
                    }
                    let e = self.closure_scratch.first_step_slot(rank);
                    e.lookaheads = self.lookaheads.insert(e.lookaheads, Symbol::End);
                }
            }
        }
        self.expansions = expansions;

        self.closure_scratch.take_item_set()
    }

    /// What the last closure left out: its successors that one expansion determines, which are
    /// added to `successors`, the auxiliary non-terminal uses of their items, which are added to
    /// `auxiliary_uses`, and the reserved words of those items that have the word token next.
    pub(super) fn left_out_items(
        &self,
        successors: &mut Vec<ExclusiveSuccessor>,
        auxiliary_uses: &mut Vec<(NonTerminalIndex, NonTerminalIndex)>,
    ) -> Option<ReservedWordSetId> {
        for (i, expansion) in self.expansions.iter().enumerate() {
            let nt = usize::from(expansion.non_terminal);
            for (g, group) in self.symbol_groups[nt].iter().enumerate() {
                if self.symbol_sources.is_exclusive(group.position, i) {
                    successors.push(ExclusiveSuccessor {
                        symbol: self.indexer.symbol(group.position as usize),
                        expansion_index: i as u32,
                        group_index: g as u32,
                    });
                }
            }
            for &(position, non_terminal, parent) in &self.auxiliary_uses[nt] {
                if self.symbol_sources.is_exclusive(position, i) {
                    auxiliary_uses.push((non_terminal, parent));
                }
            }
        }
        let word_token = self.syntax_grammar.word_token?;
        let exp_idx = self
            .symbol_sources
            .exclusive_expansion(self.indexer.index(word_token) as u32)?;
        self.word_token_reserved_words[usize::from(self.expansions[exp_idx].non_terminal)]
    }

    /// The last closure's `expansion`th expansion: the non-terminal, with the tokens and
    /// reserved words that follow it.
    #[must_use]
    pub(super) fn expansion(&self, expansion: usize) -> Expansion {
        self.expansions[expansion]
    }

    /// The number of next symbols among the items of `index`'s expansion.
    #[must_use]
    pub fn symbol_group_count(&self, index: NonTerminalIndex) -> usize {
        self.symbol_groups[usize::from(index)].len()
    }

    /// The kernel of the successor after the symbol of `group`, whose items all come from the
    /// last closure's `expansion`th expansion, built as the closure and `add_actions` would
    /// have built it.
    pub fn exclusive_successor_kernel(
        &mut self,
        expansion: usize,
        group: usize,
    ) -> ParseItemSet<'a> {
        let Expansion {
            non_terminal,
            following_tokens,
            following_reserved_tokens,
        } = self.expansions[expansion];
        let nt = usize::from(non_terminal);
        let SymbolGroup { start, end, .. } = self.symbol_groups[nt][group];
        let follows_eof = !self.end_of_input_additions[nt].is_empty()
            && self.lookaheads.get(following_tokens).contains(Symbol::End);
        let mut kernel = ParseItemSet::default();
        for addition in &self.transitive_closure_additions[nt][start as usize..end as usize] {
            let mut lookaheads = addition.info.lookaheads;
            let mut reserved_words = ReservedWordSetId::default();
            if addition.info.contains_word {
                reserved_words = reserved_words.max(addition.info.reserved_lookaheads);
            }
            if addition.info.propagates_lookaheads {
                lookaheads = self.lookaheads.union(lookaheads, following_tokens);
                reserved_words = reserved_words.max(following_reserved_tokens);
            }
            if addition.info.end_of_input && follows_eof {
                lookaheads = self.lookaheads.insert(lookaheads, Symbol::End);
            }

            let item = &self.closure_scratch.first_step_items[addition.rank.index()];
            let entry = kernel.insert(self.successor(item));
            entry.lookaheads = self.lookaheads.union(entry.lookaheads, lookaheads);
            entry.following_reserved_word_set =
                entry.following_reserved_word_set.max(reserved_words);
        }
        kernel
    }

    /// The item after `item`'s next symbol.
    pub fn successor(&self, item: &ParseItem<'a>) -> ParseItem<'a> {
        let mut successor = item.successor();
        // For most parse items, the symbols associated with the preceding children don't matter:
        // they have no effect on the REDUCE action that would be performed at the end of the
        // item. But the symbols *do* matter for children that are hidden and have fields,
        // because those fields are "inherited" by the parent node.
        //
        // If this item has consumed a hidden child with fields, then the symbols of its
        // preceding children need to be taken into account when comparing it with other items.
        if let Some(index) = item
            .symbol(self.syntax_grammar)
            .and_then(Symbol::non_terminal_index)
            && self.inherits_fields[usize::from(index)]
        {
            successor.has_preceding_inherited_fields = true;
        }
        successor
    }

    #[must_use]
    pub fn first_set(&self, symbol: Symbol) -> &TokenSet {
        &self.first_sets[&symbol]
    }

    #[must_use]
    pub fn reserved_first_set(&self, symbol: Symbol) -> Option<&TokenSet> {
        let id = *self.reserved_first_sets.get(&symbol)?;
        Some(&self.syntax_grammar.reserved_word_sets[id.0 as usize])
    }

    #[must_use]
    pub fn last_set(&self, symbol: Symbol) -> &TokenSet {
        &self.last_sets[&symbol]
    }

    fn add_item(&mut self, entry: &ParseItemSetEntry<'a>) {
        // A kernel item's successor isn't determined by an expansion alone.
        if let Some(symbol) = entry.item.symbol(self.syntax_grammar) {
            self.symbol_sources
                .mark_shared(self.indexer.index(symbol) as u32);
        }
        if let Some(index) = entry
            .item
            .step(self.syntax_grammar)
            .and_then(ProductionStep::non_terminal_index)
        {
            let rest = &entry.item.production(self.syntax_grammar).steps
                [entry.item.step_index as usize + 1..];

            // Determine which tokens can follow this non-terminal.
            let (following_tokens, following_reserved_tokens) =
                if let Some(next_step) = rest.first() {
                    let key = next_step.symbol();
                    let mut following_tokens = self.first_set_ids[&key];
                    // The rest can match nothing at the end of input, so the end of input can
                    // follow this non-terminal if it can follow the item.
                    if steps_are_eof_nullable(&self.eof_nullable, rest)
                        && self.lookaheads.get(entry.lookaheads).contains(Symbol::End)
                    {
                        following_tokens = self.lookaheads.insert(following_tokens, Symbol::End);
                    }
                    (following_tokens, self.reserved_first_sets[&key])
                } else {
                    (entry.lookaheads, entry.following_reserved_word_set)
                };

            // Reserved words only follow along with the word token.
            let following_reserved_tokens = if let Some(word_token) = self.syntax_grammar.word_token
                && self.lookaheads.get(following_tokens).contains(word_token)
            {
                following_reserved_tokens
            } else {
                ReservedWordSetId::default()
            };

            // The non-terminal is expanded once the whole kernel has been seen, by
            // `transitive_closure`, with the tokens from every item that has it next.
            let position = &mut self.expansion_positions[usize::from(index)];
            if let Some(position) = *position {
                let expansion = &mut self.expansions[position.get() as usize];
                expansion.following_tokens = self
                    .lookaheads
                    .union(expansion.following_tokens, following_tokens);
                expansion.following_reserved_tokens = expansion
                    .following_reserved_tokens
                    .max(following_reserved_tokens);
            } else {
                *position = NonMaxU32::new(self.expansions.len() as u32);
                self.expansions.push(Expansion {
                    non_terminal: index,
                    following_tokens,
                    following_reserved_tokens,
                });
            }
        }

        let (lookaheads, reserved) = self.closure_scratch.kernel_entry_fields(entry.item);
        *lookaheads = self.lookaheads.union(*lookaheads, entry.lookaheads);
        *reserved = (*reserved).max(entry.following_reserved_word_set);
    }
}

#[expect(dead_code, reason = "Debugging aid")]
struct ParseItemSetBuilderDisplay<'a>(
    pub &'a ParseItemSetBuilder<'a>,
    pub &'a LexicalGrammar,
    pub &'a StrPool,
);

impl std::fmt::Debug for ParseItemSetBuilderDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(f, "ParseItemSetBuilder {{")?;

        writeln!(f, "  first_sets: {{")?;
        for (symbol, first_set) in &self.0.first_sets {
            let name = match symbol.view() {
                SymbolView::NonTerminal(index) => self
                    .2
                    .resolve(self.0.syntax_grammar.variables[usize::from(index)].name),
                SymbolView::External(index) => self
                    .2
                    .resolve(self.0.syntax_grammar.external_tokens[usize::from(index)].name),
                SymbolView::Terminal(index) => {
                    self.2.resolve(self.1.variables[usize::from(index)].name)
                }
                SymbolView::End => "<EOF>",
                SymbolView::EndOfNonTerminalExtra => "<END_OF_NONTERMINAL_EXTRA>",
            };
            writeln!(
                f,
                "    first({name:?}): {}",
                TokenSetDisplay(first_set, self.0.syntax_grammar, self.1, self.2)
            )?;
        }
        writeln!(f, "  }}")?;

        writeln!(f, "  last_sets: {{")?;
        for (symbol, last_set) in &self.0.last_sets {
            let name = match symbol.view() {
                SymbolView::NonTerminal(index) => self
                    .2
                    .resolve(self.0.syntax_grammar.variables[usize::from(index)].name),
                SymbolView::External(index) => self
                    .2
                    .resolve(self.0.syntax_grammar.external_tokens[usize::from(index)].name),
                SymbolView::Terminal(index) => {
                    self.2.resolve(self.1.variables[usize::from(index)].name)
                }
                SymbolView::End => "<EOF>",
                SymbolView::EndOfNonTerminalExtra => "<END_OF_NONTERMINAL_EXTRA>",
            };
            writeln!(
                f,
                "    last({name:?}): {}",
                TokenSetDisplay(last_set, self.0.syntax_grammar, self.1, self.2)
            )?;
        }
        writeln!(f, "  }}")?;

        writeln!(f, "  additions: {{")?;
        for (i, variable) in self.0.syntax_grammar.variables.iter().enumerate() {
            writeln!(f, "    {}: {{", self.2.resolve(variable.name))?;
            for addition in &self.0.transitive_closure_additions[i] {
                writeln!(
                    f,
                    "      {}",
                    ParseItemDisplay(
                        &self.0.closure_scratch.first_step_items[addition.rank.index()],
                        self.0.syntax_grammar,
                        self.1,
                        self.2,
                    )
                )?;
            }
            writeln!(f, "    }},")?;
        }
        write!(f, "  }},")?;

        write!(f, "}}")?;
        Ok(())
    }
}
