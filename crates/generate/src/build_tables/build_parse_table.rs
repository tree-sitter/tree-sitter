use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, VecDeque},
    hash::{Hash as _, Hasher as _},
    num::NonZeroU32,
    ops::Range,
};

use hashbrown::{HashTable, hash_table};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet, FxHasher};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{
    SymbolIndexer,
    item::{LookaheadSetId, ParseItem, ParseItemSet, ParseItemSetEntry},
    item_set_builder::{ExclusiveSuccessor, Expansion, ParseItemSetBuilder},
};
use crate::{
    Diagnostic,
    bitvec::{BitVec, SetBitsIter},
    build_tables::item::{LookaheadSetPool, START_PRODUCTION_ID, prec_display},
    grammars::{LexicalGrammar, PrecedenceEntry, ReservedWordSetId, SyntaxGrammar, VariableType},
    node_types::VariableInfo,
    nonmax::NonMaxU32,
    rules::{Associativity, NonTerminalIndex, Precedence, Symbol, SymbolView, TokenSet},
    strpool::{StrId, StrPool},
    tables::{
        ActionList, ActionListId, ActionListInterner, ActionListPool, CoreId, FieldLocation,
        GotoAction, NonterminalEntries, ParseAction, ParseState, ParseStateId, ParseTable,
        ProductionInfo, ProductionInfoId, SymbolListId, SymbolListPool, TerminalEntries,
    },
};

// For conflict reporting, each parse state is associated with an example
// sequence of symbols that could lead to that parse state.
type SymbolSequence = Vec<Symbol>;

/// Index into [`AuxiliarySymbolContexts::contexts`].
#[derive(Clone, Copy, PartialEq, Eq)]
struct AuxiliaryContextId(NonZeroU32);

impl AuxiliaryContextId {
    /// Inverse of [`Self::index`].
    const fn from_index(index: usize) -> Self {
        Self(NonZeroU32::new(index as u32 + 1).unwrap())
    }

    /// Dense 0-based index (ids are 1-based).
    const fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// Index into [`AuxiliarySymbolContexts::parent_sets`].
type AuxiliaryParentSetId = SymbolListId;

/// For conflict reporting, each parse state is associated with the auxiliary (repeat)
/// symbols in progress along the path to that state, and their parents: the non-auxiliary
/// rules that were using them. Auxiliary symbols can't be named in the grammar's
/// `conflicts`, so a conflict inside a repeat rule is reported in terms of its parents.
///
/// A state's context only holds the auxiliary symbols at a dot in that state, and links
/// to its predecessor: the context of the state that first led to it. Successor states
/// share a context, and a lookup follows the predecessors back to the most recent state
/// that used the symbol.
struct AuxiliarySymbolContexts {
    /// Indexed by [`AuxiliaryContextId::index`].
    contexts: Vec<AuxiliaryContext>,
    /// Every context's (auxiliary symbol, parent set) pairs.
    entries: Vec<(NonTerminalIndex, AuxiliaryParentSetId)>,
    /// The parent lists referenced by the context entries.
    parent_sets: SymbolListPool,
    /// Scratch buffer reused across `push` calls.
    parents_scratch: Vec<Symbol>,
}

/// One state's slice of [`AuxiliarySymbolContexts::entries`], and its predecessor.
struct AuxiliaryContext {
    predecessor: Option<AuxiliaryContextId>,
    start: u32,
    len: u32,
}

impl Default for AuxiliarySymbolContexts {
    fn default() -> Self {
        Self {
            contexts: Vec::new(),
            entries: Vec::new(),
            parent_sets: SymbolListPool::new(),
            parents_scratch: Vec::new(),
        }
    }
}

impl AuxiliarySymbolContexts {
    /// Adds the context of a state whose predecessor is `predecessor`. `uses` pairs each
    /// auxiliary symbol at a dot in the state with the rule of an item using it. Auxiliary
    /// rules aren't parents, but a symbol used only by auxiliary rules still gets an (empty)
    /// entry, which hides any earlier one.
    fn push(
        &mut self,
        grammar: &SyntaxGrammar,
        predecessor: Option<AuxiliaryContextId>,
        uses: &mut Vec<(NonTerminalIndex, NonTerminalIndex)>,
    ) -> Option<AuxiliaryContextId> {
        if uses.is_empty() {
            return predecessor;
        }
        uses.sort_unstable();
        uses.dedup();
        let start = self.entries.len() as u32;
        for group in uses.chunk_by(|a, b| a.0 == b.0) {
            self.parents_scratch.clear();
            self.parents_scratch.extend(
                group
                    .iter()
                    .filter(|(_, parent)| !grammar.variables[usize::from(*parent)].is_auxiliary())
                    .map(|&(_, parent)| Symbol::from(parent)),
            );
            let parent_set = self.parent_sets.intern(&self.parents_scratch);
            let symbol = group[0].0;
            self.entries.push((symbol, parent_set));
        }
        uses.clear();
        let id = AuxiliaryContextId::from_index(self.contexts.len());
        self.contexts.push(AuxiliaryContext {
            predecessor,
            start,
            len: self.entries.len() as u32 - start,
        });
        Some(id)
    }

    /// Returns the parents of `symbol` in the most recent state that had it at a dot, along
    /// the path to the state whose context is `context`.
    fn parents(
        &self,
        mut context: Option<AuxiliaryContextId>,
        symbol: NonTerminalIndex,
    ) -> Option<&[Symbol]> {
        while let Some(id) = context {
            let AuxiliaryContext {
                predecessor,
                start,
                len,
            } = self.contexts[id.index()];
            let entries = &self.entries[start as usize..(start + len) as usize];
            if let Some(&(_, parent_set)) = entries.iter().find(|(s, _)| *s == symbol) {
                return Some(self.parent_sets.get(parent_set));
            }
            context = predecessor;
        }
        None
    }
}

pub struct ParseStateInfo<'a> {
    /// By state id, each state's preceding symbols, if they were kept.
    pub preceding_symbols_by_id: Vec<SymbolSequence>,
    /// By state id, each state's kernel, if they were kept.
    kernels: Vec<ParseItemSet<'a>>,
    pub lookaheads: LookaheadSetPool,
}

impl<'a> ParseStateInfo<'a> {
    #[must_use]
    pub fn item_set(&self, id: ParseStateId) -> &ParseItemSet<'a> {
        &self.kernels[id as usize]
    }
}

/// The cores of the parse states built so far: the items of their kernels, without lookaheads.
#[derive(Default)]
struct ItemSetCores<'a> {
    /// By core id, the start of the core's items in `items`.
    starts: Vec<u32>,
    /// All cores' items, packed contiguously in item order.
    items: Vec<ParseItem<'a>>,
    /// The core ids, by the hash of their items.
    ids: HashTable<CoreId>,
}

impl<'a> ItemSetCores<'a> {
    fn hash<'b>(items: impl Iterator<Item = &'b ParseItem<'a>>) -> u64
    where
        'a: 'b,
    {
        let mut hasher = FxHasher::default();
        for item in items {
            item.hash(&mut hasher);
        }
        hasher.finish()
    }

    fn get<'s>(starts: &[u32], items: &'s [ParseItem<'a>], id: CoreId) -> &'s [ParseItem<'a>] {
        let start = starts[id as usize] as usize;
        let end = starts
            .get(id as usize + 1)
            .map_or(items.len(), |&next| next as usize);
        &items[start..end]
    }

    /// The id of the core of `kernel`, added if it's new.
    fn id(&mut self, kernel: &ParseItemSet<'a>) -> CoreId {
        let kernel_items = || kernel.entries.iter().map(|entry| &entry.item);
        let (starts, items) = (&self.starts, &self.items);
        match self.ids.entry(
            Self::hash(kernel_items()),
            |&id| kernel_items().eq(Self::get(starts, items, id).iter()),
            |&id| Self::hash(Self::get(starts, items, id).iter()),
        ) {
            hash_table::Entry::Occupied(entry) => *entry.get(),
            hash_table::Entry::Vacant(entry) => {
                let id = self.starts.len() as u32;
                entry.insert(id);
                self.starts.push(self.items.len() as u32);
                self.items.extend(kernel_items().copied());
                id
            }
        }
    }

    /// The id of the core of `kernel`, if it has one.
    fn find(&self, kernel: &ParseItemSet<'a>) -> Option<CoreId> {
        let kernel_items = || kernel.entries.iter().map(|entry| &entry.item);
        self.ids
            .find(Self::hash(kernel_items()), |&id| {
                kernel_items().eq(Self::get(&self.starts, &self.items, id).iter())
            })
            .copied()
    }
}

/// The core ids of the successors of the states processed so far, by the items of their kernels.
///
/// A closure's items depend only on its kernel's items, not on their lookaheads, and so do the
/// items of a state's successors. But they depend on the productions the items were made from,
/// while item equality ignores the symbols before an item's step until it has consumed a hidden
/// child with fields. So two states with one core can have successors with different cores, and
/// the successors are found by their kernel's items with their productions.
#[derive(Default)]
struct SuccessorCores<'a> {
    /// By id, the start of the kernel's items in `kernel_items`.
    kernel_starts: Vec<u32>,
    /// All kernels' items, packed contiguously in item order.
    kernel_items: Vec<ParseItem<'a>>,
    /// The ids, by the hash of their kernel items' productions and steps.
    ids: HashTable<u32>,
    /// By id, the start of the successors' core ids in `core_ids`.
    core_starts: Vec<u32>,
    /// All kernels' successor core ids, packed contiguously in symbol order.
    core_ids: Vec<CoreId>,
}

impl<'a> SuccessorCores<'a> {
    fn hash<'b>(items: impl Iterator<Item = &'b ParseItem<'a>>) -> u64
    where
        'a: 'b,
    {
        let mut hasher = FxHasher::default();
        for item in items {
            hasher.write_u32(item.variable_index);
            hasher.write_u32(item.prod_id);
            hasher.write_u32(item.step_index);
            hasher.write_u8(item.has_preceding_inherited_fields.into());
        }
        hasher.finish()
    }

    /// Whether two items were made from the same production, and are at the same step.
    const fn same_production_step(a: &ParseItem, b: &ParseItem) -> bool {
        a.variable_index == b.variable_index
            && a.prod_id == b.prod_id
            && a.step_index == b.step_index
            && a.has_preceding_inherited_fields == b.has_preceding_inherited_fields
    }

    fn kernel_slice<'s>(
        starts: &[u32],
        items: &'s [ParseItem<'a>],
        id: u32,
    ) -> &'s [ParseItem<'a>] {
        let start = starts[id as usize] as usize;
        let end = starts
            .get(id as usize + 1)
            .map_or(items.len(), |&next| next as usize);
        &items[start..end]
    }

    /// The id of the successors of the states with the items of `kernel`, and whether this is
    /// the first time `kernel`'s production steps have been seen.
    fn id(&mut self, kernel: &ParseItemSet<'a>) -> (usize, bool) {
        let kernel_items = || kernel.entries.iter().map(|entry| &entry.item);
        let (starts, items) = (&self.kernel_starts, &self.kernel_items);
        match self.ids.entry(
            Self::hash(kernel_items()),
            |&id| {
                let id_items = Self::kernel_slice(starts, items, id);
                id_items.len() == kernel.entries.len()
                    && kernel_items()
                        .zip(id_items.iter())
                        .all(|(a, b)| Self::same_production_step(a, b))
            },
            |&id| Self::hash(Self::kernel_slice(starts, items, id).iter()),
        ) {
            hash_table::Entry::Occupied(entry) => (*entry.get() as usize, false),
            hash_table::Entry::Vacant(entry) => {
                let id = self.kernel_starts.len();
                entry.insert(id as u32);
                self.kernel_starts.push(self.kernel_items.len() as u32);
                self.kernel_items.extend(kernel_items().copied());
                self.core_starts.push(self.core_ids.len() as u32);
                (id, true)
            }
        }
    }

    #[inline]
    fn push_core_id(&mut self, core_id: CoreId) {
        self.core_ids.push(core_id);
    }

    #[inline]
    fn core_id(&self, id: usize, index: usize) -> CoreId {
        let start = self.core_starts[id] as usize;
        self.core_ids[start + index]
    }
}

/// Cache of successor states whose kernels are determined by a single expansion and symbol group.
/// Uses a flat `Vec<Option<NonMaxU32>>` arena indexed by per-expansion offsets so each cached
/// expansion avoids a separate heap allocation and empty slots take 4 bytes with no raw sentinel.
#[derive(Default)]
struct ExclusiveStateCache {
    offsets: FxHashMap<Expansion, u32>,
    slots: Vec<Option<NonMaxU32>>,
}

impl ExclusiveStateCache {
    /// Returns the base slot offset for `key`, allocating `group_count` empty slots on first use.
    #[inline]
    fn offset(&mut self, key: Expansion, group_count: usize) -> u32 {
        *self.offsets.entry(key).or_insert_with(|| {
            let start = self.slots.len() as u32;
            self.slots.resize(self.slots.len() + group_count, None);
            start
        })
    }

    #[inline]
    fn get(&self, offset: u32, group: usize) -> Option<ParseStateId> {
        self.slots[offset as usize + group].map(NonMaxU32::get)
    }

    #[inline]
    fn set(&mut self, offset: u32, group: usize, state_id: ParseStateId) {
        self.slots[offset as usize + group] = NonMaxU32::new(state_id);
    }
}

/// What a kernel entry adds to its item: the lookaheads.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct KernelLookaheads {
    lookaheads: LookaheadSetId,
    following_reserved_word_set: ReservedWordSetId,
}

impl KernelLookaheads {
    const fn new(entry: &ParseItemSetEntry) -> Self {
        Self {
            lookaheads: entry.lookaheads,
            following_reserved_word_set: entry.following_reserved_word_set,
        }
    }
}

/// The ids of the parse states built so far, by kernel.
///
/// A kernel's items are its core, which other states can share, so a state is found by its core
/// and the lookaheads of the core's items.
#[derive(Default)]
struct StateIdsByKernel {
    /// By state id, the state's core id, and the start of its items' lookaheads in `lookaheads`.
    /// The lookaheads of a state's items end where the next state's start.
    states: Vec<(CoreId, u32)>,
    lookaheads: Vec<KernelLookaheads>,
    /// The state ids, by the hash of their core id and lookaheads.
    ids: HashTable<ParseStateId>,
}

impl StateIdsByKernel {
    fn hash(core_id: CoreId, lookaheads: impl Iterator<Item = KernelLookaheads>) -> u64 {
        let mut hasher = FxHasher::default();
        hasher.write_u32(core_id);
        for entry in lookaheads {
            entry.hash(&mut hasher);
        }
        hasher.finish()
    }

    /// The core id and the items' lookaheads of state `id`.
    fn get<'s>(
        states: &[(CoreId, u32)],
        lookaheads: &'s [KernelLookaheads],
        id: ParseStateId,
    ) -> (CoreId, &'s [KernelLookaheads]) {
        let (core_id, start) = states[id as usize];
        let end = states
            .get(id as usize + 1)
            .map_or(lookaheads.len(), |&(_, next_start)| next_start as usize);
        (core_id, &lookaheads[start as usize..end])
    }

    /// The id of the state whose kernel is `kernel`, with core `core_id`, and whether it's new.
    /// A new state gets the next id.
    fn find_or_insert(&mut self, core_id: CoreId, kernel: &ParseItemSet) -> (ParseStateId, bool) {
        let kernel_lookaheads = || kernel.entries.iter().map(KernelLookaheads::new);
        let (states, lookaheads) = (&self.states, &self.lookaheads);
        match self.ids.entry(
            Self::hash(core_id, kernel_lookaheads()),
            |&id| {
                let (id_core_id, id_lookaheads) = Self::get(states, lookaheads, id);
                id_core_id == core_id && id_lookaheads.iter().copied().eq(kernel_lookaheads())
            },
            |&id| {
                let (id_core_id, id_lookaheads) = Self::get(states, lookaheads, id);
                Self::hash(id_core_id, id_lookaheads.iter().copied())
            },
        ) {
            hash_table::Entry::Occupied(entry) => (*entry.get(), false),
            hash_table::Entry::Vacant(entry) => {
                let id = self.states.len() as ParseStateId;
                entry.insert(id);
                self.states.push((core_id, self.lookaheads.len() as u32));
                self.lookaheads.extend(kernel_lookaheads());
                (id, true)
            }
        }
    }
}

/// Sorted set of distinct non-terminal symbols reducing on a lookahead.
/// Holds the common 0- or 1-symbol case inline.
#[derive(Clone, Debug, Default)]
enum ReductionSymbols {
    #[default]
    Empty,
    One(Symbol),
    Many(Vec<Symbol>),
}

impl ReductionSymbols {
    #[inline]
    fn set_single(&mut self, symbol: Option<Symbol>) {
        *self = match symbol {
            Some(symbol) => Self::One(symbol),
            None => Self::Empty,
        };
    }

    #[inline]
    fn insert(&mut self, symbol: Symbol) {
        match self {
            Self::Empty => *self = Self::One(symbol),
            Self::One(first) if *first == symbol => {}
            Self::One(first) => {
                let first = *first;
                *self = if first < symbol {
                    Self::Many(vec![first, symbol])
                } else {
                    Self::Many(vec![symbol, first])
                };
            }
            Self::Many(symbols) => {
                if let Err(i) = symbols.binary_search(&symbol) {
                    symbols.insert(i, symbol);
                }
            }
        }
    }

    #[inline]
    const fn as_slice(&self) -> &[Symbol] {
        match self {
            Self::Empty => &[],
            Self::One(symbol) => std::slice::from_ref(symbol),
            Self::Many(symbols) => symbols.as_slice(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ReductionInfo {
    precedence: Precedence,
    symbols: ReductionSymbols,
    /// Shared associativity across all reductions on this lookahead: `Some(Left)` or `Some(Right)`
    /// only when every reduction has that same associativity, and `None` if any reduction has none
    /// or if reductions disagree.
    associativity: Option<Associativity>,
}

impl ReductionInfo {
    #[inline]
    fn set_first(
        &mut self,
        precedence: Precedence,
        symbol: Option<Symbol>,
        associativity: Option<Associativity>,
    ) {
        self.precedence = precedence;
        self.symbols.set_single(symbol);
        self.associativity = associativity;
    }

    #[inline]
    fn merge(
        &mut self,
        precedence: Precedence,
        symbol: Option<Symbol>,
        associativity: Option<Associativity>,
    ) {
        self.precedence = precedence;
        if let Some(symbol) = symbol {
            self.symbols.insert(symbol);
        }
        if self.associativity != associativity {
            self.associativity = None;
        }
    }

    #[inline]
    const fn symbols(&self) -> &[Symbol] {
        self.symbols.as_slice()
    }
}

#[derive(Default, Clone)]
struct TerminalSlot {
    actions: ActionList,
    reduction: ReductionInfo,
}

/// The terminal entries and reduction metadata of the state that `add_actions` is working on.
struct TerminalEntryScratch {
    /// Gives each token its slot in [`Self::slots`].
    indexer: SymbolIndexer,
    /// Each token's entry and reduction info, by [`SymbolIndexer::index`].
    slots: Vec<TerminalSlot>,
    /// Bitset of positions in [`Self::slots`] that have an entry, matching
    /// [`LookaheadSetPool::words`].
    occupied: BitVec,
    /// The number of occupied entries.
    len: usize,
}

impl TerminalEntryScratch {
    fn new(indexer: SymbolIndexer) -> Self {
        let token_count = indexer.token_count() as usize;
        Self {
            indexer,
            slots: vec![TerminalSlot::default(); token_count],
            occupied: BitVec::with_capacity(token_count),
            len: 0,
        }
    }

    #[inline]
    fn insert_if_vacant(&mut self, symbol: Symbol, action: ParseAction) {
        let pos = self.indexer.index(symbol);
        if self.occupied.insert(pos) {
            self.len += 1;
            self.slots[pos].actions = ActionList::One(action);
        }
    }

    /// Adds a `Shift` action for `symbol`, returning `(pos, had_entry)`.
    #[inline]
    fn add_shift(&mut self, symbol: Symbol, state: ParseStateId) -> (usize, bool) {
        let pos = self.indexer.index(symbol);
        let action = ParseAction::Shift {
            state,
            is_repetition: false,
        };
        if self.occupied.insert(pos) {
            self.len += 1;
            self.slots[pos].actions = ActionList::One(action);
            (pos, false)
        } else {
            self.slots[pos].actions.push(action);
            (pos, true)
        }
    }

    #[inline]
    fn slot_mut(&mut self, symbol: Symbol) -> &mut TerminalSlot {
        &mut self.slots[self.indexer.index(symbol)]
    }

    #[inline]
    fn contains_key(&self, symbol: Symbol) -> bool {
        self.occupied[self.indexer.index(symbol)]
    }

    const fn len(&self) -> usize {
        self.len
    }

    /// Takes the entries out in symbol order, leaving this empty for the next state.
    fn drain(&mut self, mut f: impl FnMut(Symbol, &ActionList)) {
        for position in SetBitsIter::new(self.occupied.as_slice()) {
            let actions = &mut self.slots[position].actions;
            f(self.indexer.symbol(position), actions);
            *actions = ActionList::Empty;
        }
        self.occupied.unset_all();
        self.len = 0;
    }
}

/// The item sets of a state's successors, one for each symbol that follows a dot in the state.
struct SuccessorSets<'a> {
    /// Gives each symbol its slot in `sets`.
    indexer: SymbolIndexer,
    /// Each symbol's successor item set, by [`SymbolIndexer::index`].
    sets: Vec<Option<ParseItemSet<'a>>>,
    /// The symbols that have a set in `sets`, in the order their sets were added.
    symbols: Vec<Symbol>,
    /// Empty item sets to build successors in, so that most successors don't allocate.
    pool: Vec<ParseItemSet<'a>>,
}

impl<'a> SuccessorSets<'a> {
    /// The capacity of the largest item set `pool` keeps.
    const MAX_POOLED_CAPACITY: usize = 256;

    fn new(indexer: SymbolIndexer) -> Self {
        Self {
            indexer,
            sets: vec![None; indexer.symbol_count() as usize],
            symbols: Vec::new(),
            pool: Vec::new(),
        }
    }

    /// The item set of the successor after `symbol`, added if it's new.
    fn item_set(&mut self, symbol: Symbol) -> &mut ParseItemSet<'a> {
        let slot = &mut self.sets[self.indexer.index(symbol)];
        if slot.is_none() {
            self.symbols.push(symbol);
        }
        slot.get_or_insert_with(|| self.pool.pop().unwrap_or_default())
    }

    /// Takes the sets out in symbol order, leaving this empty for the next state.
    fn take_all(&mut self) -> Vec<(Symbol, ParseItemSet<'a>)> {
        self.symbols.sort_unstable();
        self.symbols
            .drain(..)
            .map(|symbol| {
                // INVARIANT: every symbol in `symbols` has a set
                let set = self.sets[self.indexer.index(symbol)].take().unwrap();
                (symbol, set)
            })
            .collect()
    }

    /// Takes back the sets from [`Self::take_all`], to build later successors in.
    fn recycle(&mut self, sets: Vec<(Symbol, ParseItemSet<'a>)>) {
        for (_, mut set) in sets {
            if set.entries.capacity() <= Self::MAX_POOLED_CAPACITY {
                set.entries.clear();
                self.pool.push(set);
            }
        }
    }
}

struct ParseStateQueueEntry<'a> {
    state_id: ParseStateId,
    preceding_auxiliary_context: Option<AuxiliaryContextId>,
    /// The state's kernel, which its closure is computed from.
    kernel: ParseItemSet<'a>,
}

#[derive(Clone, Copy)]
struct PrecedenceOccurrence {
    list: u32,
    rank: u32,
}

/// Precomputed index over `SyntaxGrammar::precedence_orderings` mapping each
/// named precedence (`PrecedenceEntry::Name`) and each non-terminal matching a
/// `PrecedenceEntry::Symbol` to its sorted `(list, rank)` occurrences.
struct PrecedenceIndex {
    entries: Vec<PrecedenceOccurrence>,
    by_name: FxHashMap<StrId, Range<u32>>,
    by_symbol: Vec<Range<u32>>,
}

impl PrecedenceIndex {
    fn new(grammar: &SyntaxGrammar) -> Self {
        if grammar.precedence_orderings.is_empty() {
            return Self {
                entries: Vec::new(),
                by_name: FxHashMap::default(),
                by_symbol: Vec::new(),
            };
        }

        let mut name_lists: FxHashMap<StrId, Vec<PrecedenceOccurrence>> = FxHashMap::default();
        let mut sym_name_lists: FxHashMap<StrId, Vec<PrecedenceOccurrence>> = FxHashMap::default();
        for (list_idx, list) in grammar.precedence_orderings.iter().enumerate() {
            let list_idx = list_idx as u32;
            for (rank, entry) in list.iter().enumerate() {
                let occ = PrecedenceOccurrence {
                    list: list_idx,
                    rank: rank as u32,
                };
                match *entry {
                    PrecedenceEntry::Name(n) => name_lists.entry(n).or_default().push(occ),
                    PrecedenceEntry::Symbol(n) => sym_name_lists.entry(n).or_default().push(occ),
                }
            }
        }

        let mut entries = Vec::new();
        let mut by_name = FxHashMap::with_capacity_and_hasher(name_lists.len(), FxBuildHasher);
        for (name, list) in name_lists {
            let start = entries.len() as u32;
            entries.extend_from_slice(&list);
            by_name.insert(name, start..entries.len() as u32);
        }

        let mut sym_name_ranges =
            FxHashMap::with_capacity_and_hasher(sym_name_lists.len(), FxBuildHasher);
        for (name, list) in sym_name_lists {
            let start = entries.len() as u32;
            entries.extend_from_slice(&list);
            sym_name_ranges.insert(name, start..entries.len() as u32);
        }

        let by_symbol = grammar
            .variables
            .iter()
            .map(|v| sym_name_ranges.get(&v.name).cloned().unwrap_or(0..0))
            .collect();

        Self {
            entries,
            by_name,
            by_symbol,
        }
    }

    #[inline]
    fn name_entries(&self, name: StrId) -> &[PrecedenceOccurrence] {
        match self.by_name.get(&name) {
            Some(range) => &self.entries[range.start as usize..range.end as usize],
            None => &[],
        }
    }

    #[inline]
    fn symbol_entries(&self, index: NonTerminalIndex) -> &[PrecedenceOccurrence] {
        let range = &self.by_symbol[usize::from(index)];
        &self.entries[range.start as usize..range.end as usize]
    }

    #[inline]
    fn slice_has_list(entries: &[PrecedenceOccurrence], list_idx: u32) -> bool {
        entries.iter().any(|occ| occ.list == list_idx)
    }

    fn compare_in_list(
        grammar: &SyntaxGrammar,
        list: &[PrecedenceEntry],
        left: Precedence,
        left_symbol: Option<Symbol>,
        right: Precedence,
        right_symbols: &[Symbol],
    ) -> Option<Ordering> {
        let precedence_entry_matches =
            |entry: &PrecedenceEntry, precedence: Precedence, symbols: &[Symbol]| -> bool {
                match entry {
                    PrecedenceEntry::Name(n) => {
                        if let Precedence::Name(p) = precedence {
                            *n == p
                        } else {
                            false
                        }
                    }
                    PrecedenceEntry::Symbol(n) => symbols.iter().any(|s| match s.view() {
                        SymbolView::NonTerminal(index) => {
                            &grammar.variables[usize::from(index)].name == n
                        }
                        _ => false,
                    }),
                }
            };

        let mut saw_left = false;
        let mut saw_right = false;
        for entry in list {
            let matches_left = precedence_entry_matches(entry, left, left_symbol.as_slice());
            let matches_right = precedence_entry_matches(entry, right, right_symbols);
            if matches_left {
                saw_left = true;
                if saw_right {
                    return Some(Ordering::Less);
                }
            } else if matches_right {
                saw_right = true;
                if saw_left {
                    return Some(Ordering::Greater);
                }
            }
        }
        None
    }

    #[inline]
    fn compare(
        &self,
        grammar: &SyntaxGrammar,
        left: Precedence,
        left_symbol: Option<Symbol>,
        right: Precedence,
        right_symbols: &[Symbol],
    ) -> Ordering {
        match (left, right) {
            // Integer precedences can be compared to other integer precedences,
            // and to the default precedence, which is zero.
            (Precedence::Integer(l), Precedence::Integer(r)) if l != 0 || r != 0 => {
                return l.cmp(&r);
            }
            (Precedence::Integer(l), Precedence::None) if l != 0 => return l.cmp(&0),
            (Precedence::None, Precedence::Integer(r)) if r != 0 => return 0.cmp(&r),
            _ => {}
        }

        if self.entries.is_empty() {
            return Ordering::Equal;
        }

        self.compare_named(grammar, left, left_symbol, right, right_symbols)
    }

    #[inline(never)]
    fn compare_named(
        &self,
        grammar: &SyntaxGrammar,
        left: Precedence,
        left_symbol: Option<Symbol>,
        right: Precedence,
        right_symbols: &[Symbol],
    ) -> Ordering {
        let left_name = match left {
            Precedence::Name(n) => self.name_entries(n),
            _ => &[],
        };
        let left_sym = left_symbol
            .and_then(Symbol::non_terminal_index)
            .map_or(&[][..], |idx| self.symbol_entries(idx));
        if left_name.is_empty() && left_sym.is_empty() {
            return Ordering::Equal;
        }

        let right_name = match right {
            Precedence::Name(n) => self.name_entries(n),
            _ => &[],
        };

        // Fast path: each side comes from a single entry slice (no multi-symbol or mixed match).
        if right_symbols.len() <= 1 {
            let right_sym = right_symbols
                .first()
                .and_then(|s| s.non_terminal_index())
                .map_or(&[][..], |idx| self.symbol_entries(idx));
            if right_name.is_empty() && right_sym.is_empty() {
                return Ordering::Equal;
            }
            if (left_name.is_empty() || left_sym.is_empty())
                && (right_name.is_empty() || right_sym.is_empty())
            {
                let la = if left_name.is_empty() {
                    left_sym
                } else {
                    left_name
                };
                let ra = if right_name.is_empty() {
                    right_sym
                } else {
                    right_name
                };
                let (mut i, mut j) = (0, 0);
                while i < la.len() && j < ra.len() {
                    let l = la[i];
                    let r = ra[j];
                    match l.list.cmp(&r.list) {
                        Ordering::Less => i += 1,
                        Ordering::Greater => j += 1,
                        Ordering::Equal => {
                            let l_multi = la.get(i + 1).is_some_and(|next| next.list == l.list);
                            let r_multi = ra.get(j + 1).is_some_and(|next| next.list == r.list);
                            if !l_multi && !r_multi {
                                if l.rank != r.rank {
                                    return r.rank.cmp(&l.rank);
                                }
                                i += 1;
                                j += 1;
                            } else {
                                if let Some(ord) = Self::compare_in_list(
                                    grammar,
                                    &grammar.precedence_orderings[l.list as usize],
                                    left,
                                    left_symbol,
                                    right,
                                    right_symbols,
                                ) {
                                    return ord;
                                }
                                while i < la.len() && la[i].list == l.list {
                                    i += 1;
                                }
                                while j < ra.len() && ra[j].list == r.list {
                                    j += 1;
                                }
                            }
                        }
                    }
                }
                return Ordering::Equal;
            }
        }

        // General path: walk distinct list indices present on the left in ascending order,
        // evaluating only lists also touched on the right.
        let right_has_list = |list_idx: u32| -> bool {
            Self::slice_has_list(right_name, list_idx)
                || right_symbols.iter().any(|s| {
                    s.non_terminal_index()
                        .is_some_and(|idx| Self::slice_has_list(self.symbol_entries(idx), list_idx))
                })
        };

        let (mut i, mut j) = (0, 0);
        let mut last_checked = None;
        while i < left_name.len() || j < left_sym.len() {
            let list_idx = match (left_name.get(i), left_sym.get(j)) {
                (Some(a), Some(b)) if a.list <= b.list => {
                    i += 1;
                    a.list
                }
                (_, Some(b)) => {
                    j += 1;
                    b.list
                }
                (Some(a), None) => {
                    i += 1;
                    a.list
                }
                (None, None) => break,
            };
            if last_checked == Some(list_idx) {
                continue;
            }
            last_checked = Some(list_idx);
            if right_has_list(list_idx)
                && let Some(ord) = Self::compare_in_list(
                    grammar,
                    &grammar.precedence_orderings[list_idx as usize],
                    left,
                    left_symbol,
                    right,
                    right_symbols,
                )
            {
                return ord;
            }
        }
        Ordering::Equal
    }
}

struct ParseTableBuilder<'a> {
    item_set_builder: ParseItemSetBuilder<'a>,
    syntax_grammar: &'a SyntaxGrammar,
    lexical_grammar: &'a LexicalGrammar,
    variable_info: &'a [VariableInfo],
    cores: ItemSetCores<'a>,
    successor_cores: SuccessorCores<'a>,
    state_ids_by_kernel: StateIdsByKernel,
    /// By state id, the state and transition symbol that first created it (or `None` for initial
    /// states). Reconstructed on demand for conflict errors and state reporting.
    state_predecessors: Vec<Option<(ParseStateId, Symbol)>>,
    /// By state id, the kernel of each state processed so far, if kept for reporting.
    processed_kernels: Option<Vec<ParseItemSet<'a>>>,
    production_info_ids_by_prod_id: Vec<Option<ProductionInfoId>>,
    parse_state_queue: VecDeque<ParseStateQueueEntry<'a>>,
    auxiliary_contexts: AuxiliarySymbolContexts,
    non_terminal_extra_states: Vec<(Symbol, ParseStateId)>,
    actual_conflicts: FxHashSet<Vec<Symbol>>,
    parse_table: ParseTable,
    /// The pool index of each action list interned into `parse_table` so far.
    action_list_interner: ActionListInterner,
    str_pool: &'a StrPool,
    /// Scratch for [`Self::add_actions`]: The terminal entries and reduction metadata of the state
    /// it's working on. They are interned into the table once the state is complete.
    terminal_entries: TerminalEntryScratch,
    /// Scratch for [`Self::add_actions`]: A bitset of lookahead positions with conflicts in the
    /// current state, matching `self.terminal_entries.occupied`.
    conflict_bits: BitVec,
    /// Scratch for `add_actions`: auxiliary non-terminal uses in the current state.
    auxiliary_uses: Vec<(NonTerminalIndex, NonTerminalIndex)>,
    /// Scratch for `add_actions`: the current state's terminal symbols.
    symbol_scratch: Vec<Symbol>,
    /// Scratch for `add_actions`: The successor item sets of the state currently being built.
    successor_sets: SuccessorSets<'a>,
    /// Cache of successor states determined by a single expansion and symbol group.
    successor_states: ExclusiveStateCache,
    /// Scratch for `add_actions`: per-expansion cache base offsets for the current state, so each
    /// expansion is looked up in `successor_states` at most once per state.
    expansion_cache_offsets: Vec<Option<NonMaxU32>>,
    /// Scratch for `add_actions`: the closure's successors that come from one expansion.
    exclusive_successors: Vec<ExclusiveSuccessor>,
    /// Precomputed index over `syntax_grammar.precedence_orderings`.
    precedence_index: PrecedenceIndex,
}

pub type BuildTableResult<T> = Result<T, ParseTableBuilderError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum ParseTableBuilderError {
    #[error("Unresolved conflict for symbol sequence:\n\n{0}")]
    Conflict(Box<ConflictError>),
    #[error("Extra rules must have unambiguous endings. Conflicting rules: {0}")]
    AmbiguousExtra(#[from] AmbiguousExtraError),
    #[error(
        "The non-terminal rule `{0}` is used in a non-terminal `extra` rule, which is not allowed."
    )]
    ImproperNonTerminalExtra(Box<str>),
    #[error("State count `{0}` exceeds the max value {max}.", max=u16::MAX)]
    StateCount(usize),
}

impl From<ConflictError> for ParseTableBuilderError {
    fn from(error: ConflictError) -> Self {
        Self::Conflict(Box::new(error))
    }
}

#[derive(Default, Debug, Serialize, Error, Deserialize, PartialEq, Eq)]
pub struct ConflictError {
    pub symbol_sequence: Box<[Box<str>]>,
    pub conflicting_lookahead: Box<str>,
    pub possible_interpretations: Vec<Interpretation>,
    pub possible_resolutions: Vec<Resolution>,
}

#[derive(Default, Debug, Serialize, Error, Deserialize, PartialEq, Eq)]
pub struct Interpretation {
    pub preceding_symbols: Box<[Box<str>]>,
    pub variable_name: Box<str>,
    pub production_step_symbols: Box<[Box<str>]>,
    pub step_index: u32,
    pub done: bool,
    pub conflicting_lookahead: Box<str>,
    pub precedence: Option<Box<str>>,
    pub associativity: Option<Box<str>>,
    pub requires_eof_lookahead: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Resolution {
    Precedence { symbols: Box<[Box<str>]> },
    Associativity { symbols: Box<[Box<str>]> },
    AddConflict { symbols: Box<[Box<str>]> },
}

#[derive(Debug, Serialize, Deserialize, Error, PartialEq, Eq)]
pub struct AmbiguousExtraError {
    pub parent_symbols: Box<[Box<str>]>,
}

impl std::fmt::Display for ConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        for symbol in &self.symbol_sequence {
            write!(f, "  {symbol}")?;
        }
        writeln!(f, "  •  {}  …\n", self.conflicting_lookahead)?;

        writeln!(f, "Possible interpretations:\n")?;
        let mut interpretations = self
            .possible_interpretations
            .iter()
            .map(|i| {
                let line = i.to_string();
                let mut annotations = Vec::new();
                if let (Some(precedence), Some(associativity)) = (&i.precedence, &i.associativity) {
                    annotations.push(format!(
                        "(precedence: {precedence}, associativity: {associativity})",
                    ));
                } else if let Some(precedence) = &i.precedence {
                    annotations.push(format!("(precedence: {precedence})"));
                }
                if i.requires_eof_lookahead {
                    annotations.push("(reduces only at end of input)".to_string());
                }
                let prec_line = if annotations.is_empty() {
                    None
                } else {
                    Some(annotations.join("  "))
                };

                (line, prec_line)
            })
            .collect::<Vec<_>>();
        let max_interpretation_length = interpretations
            .iter()
            .map(|i| i.0.chars().count())
            .max()
            .unwrap();
        interpretations.sort_unstable();
        for (i, (line, prec_suffix)) in interpretations.into_iter().enumerate() {
            write!(f, "  {}:", i + 1).unwrap();
            write!(f, "{line}")?;
            if let Some(prec_suffix) = prec_suffix {
                write!(
                    f,
                    "{:1$}",
                    "",
                    max_interpretation_length.saturating_sub(line.chars().count()) + 2
                )?;
                write!(f, "{prec_suffix}")?;
            }
            writeln!(f)?;
        }

        writeln!(f, "\nPossible resolutions:\n")?;
        for (i, resolution) in self.possible_resolutions.iter().enumerate() {
            writeln!(f, "  {}:  {resolution}", i + 1)?;
        }
        Ok(())
    }
}

impl std::fmt::Display for Interpretation {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        for symbol in &self.preceding_symbols {
            write!(f, "  {symbol}")?;
        }
        write!(f, "  ({}", self.variable_name)?;
        for (i, symbol) in self.production_step_symbols.iter().enumerate() {
            if i == self.step_index as usize {
                write!(f, "  •")?;
            }
            write!(f, "  {symbol}")?;
        }
        write!(f, ")")?;
        if self.done {
            write!(f, "  •  {}  …", self.conflicting_lookahead)?;
        }
        Ok(())
    }
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Precedence { symbols } => {
                write!(f, "Specify a higher precedence in ")?;
                for (i, symbol) in symbols.iter().enumerate() {
                    if i > 0 {
                        write!(f, " and ")?;
                    }
                    write!(f, "`{symbol}`")?;
                }
                write!(f, " than in the other rules.")?;
            }
            Self::Associativity { symbols } => {
                write!(f, "Specify a left or right associativity in ")?;
                for (i, symbol) in symbols.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "`{symbol}`")?;
                }
            }
            Self::AddConflict { symbols } => {
                write!(f, "Add a conflict for these rules: ")?;
                for (i, symbol) in symbols.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "`{symbol}`")?;
                }
            }
        }
        Ok(())
    }
}

impl std::fmt::Display for AmbiguousExtraError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        for (i, symbol) in self.parent_symbols.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{symbol}")?;
        }
        Ok(())
    }
}

impl<'a> ParseTableBuilder<'a> {
    fn new(
        syntax_grammar: &'a SyntaxGrammar,
        lexical_grammar: &'a LexicalGrammar,
        item_set_builder: ParseItemSetBuilder<'a>,
        variable_info: &'a [VariableInfo],
        str_pool: &'a StrPool,
        keep_state_info: bool,
    ) -> Self {
        let symbol_indexer = SymbolIndexer::new(syntax_grammar, lexical_grammar);
        Self {
            syntax_grammar,
            lexical_grammar,
            item_set_builder,
            variable_info,
            non_terminal_extra_states: Vec::new(),
            cores: ItemSetCores::default(),
            successor_cores: SuccessorCores::default(),
            state_ids_by_kernel: StateIdsByKernel::default(),
            state_predecessors: Vec::new(),
            processed_kernels: keep_state_info.then(Vec::new),
            production_info_ids_by_prod_id: vec![None; syntax_grammar.productions.len()],
            parse_state_queue: VecDeque::new(),
            auxiliary_contexts: AuxiliarySymbolContexts::default(),
            actual_conflicts: syntax_grammar.expected_conflicts.iter().cloned().collect(),
            parse_table: ParseTable {
                states: Vec::new(),
                action_lists: ActionListPool::default(),
                symbols: Vec::new(),
                symbol_lists: SymbolListPool::default(),
                external_lex_states: Vec::new(),
                production_infos: Vec::new(),
                max_aliased_production_length: 1,
            },
            action_list_interner: ActionListInterner::default(),
            str_pool,
            terminal_entries: TerminalEntryScratch::new(symbol_indexer),
            conflict_bits: BitVec::with_capacity(symbol_indexer.token_count() as usize),
            auxiliary_uses: Vec::new(),
            symbol_scratch: Vec::new(),
            successor_sets: SuccessorSets::new(symbol_indexer),
            successor_states: ExclusiveStateCache::default(),
            expansion_cache_offsets: Vec::new(),
            exclusive_successors: Vec::new(),
            precedence_index: PrecedenceIndex::new(syntax_grammar),
        }
    }

    fn build(
        mut self,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> BuildTableResult<(ParseTable, ParseStateInfo<'a>)> {
        // Ensure that the empty alias sequence has index 0.
        self.parse_table
            .production_infos
            .push(ProductionInfo::default());

        // Add the error state at index 0.
        self.add_initial_parse_state(&ParseItemSet::default());

        // Add the starting state at index 1.
        let end_lookaheads = self.item_set_builder.lookaheads.singleton(Symbol::End);
        self.add_initial_parse_state(&ParseItemSet {
            entries: vec![ParseItemSetEntry {
                item: ParseItem::start(self.item_set_builder.key_map),
                lookaheads: end_lookaheads,
                following_reserved_word_set: ReservedWordSetId::default(),
            }],
        });

        // Compute the possible item sets for non-terminal extras.
        let mut non_terminal_extra_item_sets_by_first_terminal =
            BTreeMap::<Symbol, ParseItemSet<'a>>::new();
        for extra_non_terminal in self
            .syntax_grammar
            .extra_symbols
            .iter()
            .filter_map(|s| s.non_terminal_index())
        {
            let extra_index = extra_non_terminal;
            for prod_id in self
                .syntax_grammar
                .variable_prod_ids(usize::from(extra_index))
            {
                let production = self.syntax_grammar.production(prod_id);
                let entry = non_terminal_extra_item_sets_by_first_terminal
                    .entry(production.first_symbol().unwrap())
                    .or_default()
                    .insert(ParseItem {
                        variable_index: extra_index.into(),
                        prod_id,
                        step_index: 1,
                        keys: self.item_set_builder.key_map.keys_for(prod_id),
                        has_preceding_inherited_fields: false,
                    });
                entry.lookaheads = self
                    .item_set_builder
                    .lookaheads
                    .insert(entry.lookaheads, Symbol::EndOfNonTerminalExtra);
            }
        }

        let non_terminal_sets_len = non_terminal_extra_item_sets_by_first_terminal.len();
        self.non_terminal_extra_states
            .reserve(non_terminal_sets_len);
        self.parse_table.states.reserve(non_terminal_sets_len);
        self.parse_state_queue.reserve(non_terminal_sets_len);
        // Add a state for each starting terminal of a non-terminal extra rule.
        for (terminal_key, item_set) in non_terminal_extra_item_sets_by_first_terminal {
            let terminal = terminal_key;
            if terminal.non_terminal_index().is_some() {
                Err(ParseTableBuilderError::ImproperNonTerminalExtra(
                    self.symbol_name(terminal),
                ))?;
            }

            // Add the parse state, and *then* push the terminal and the state id into the
            // list of nonterminal extra states
            let state_id = self.add_initial_parse_state(&item_set);
            self.non_terminal_extra_states.push((terminal, state_id));
        }

        while let Some(entry) = self.parse_state_queue.pop_front() {
            let item_set = self.item_set_builder.transitive_closure(&entry.kernel);

            self.add_actions(
                entry.preceding_auxiliary_context,
                entry.state_id,
                &entry.kernel,
                &item_set,
            )?;
            // The queue is in state id order.
            if let Some(kernels) = &mut self.processed_kernels {
                kernels.push(entry.kernel);
            }
        }

        if !self.actual_conflicts.is_empty() {
            let mut conflicts = self
                .actual_conflicts
                .iter()
                .map(|conf| conf.iter().map(|&s| self.symbol_name(s)).collect())
                .collect::<Vec<_>>();
            conflicts.sort_unstable();
            diagnostics.push(Diagnostic::UnnecessaryConflicts(conflicts.into()));
        }

        let (kernels, preceding_symbols_by_id) = match self.processed_kernels.take() {
            Some(kernels) => {
                let preceding = (0..kernels.len() as ParseStateId)
                    .map(|id| self.preceding_symbols(id))
                    .collect();
                (kernels, preceding)
            }
            None => (Vec::new(), Vec::new()),
        };
        Ok((
            self.parse_table,
            ParseStateInfo {
                preceding_symbols_by_id,
                kernels,
                lookaheads: self.item_set_builder.lookaheads,
            },
        ))
    }

    fn preceding_symbols(&self, mut state_id: ParseStateId) -> SymbolSequence {
        let mut symbols = Vec::new();
        while let Some((parent_id, symbol)) = self.state_predecessors[state_id as usize] {
            symbols.push(symbol);
            state_id = parent_id;
        }
        symbols.reverse();
        symbols
    }

    /// Adds a state that no other state leads to.
    fn add_initial_parse_state(&mut self, kernel: &ParseItemSet<'a>) -> ParseStateId {
        let core_id = self.cores.id(kernel);
        self.add_parse_state(None, None, core_id, kernel)
    }

    /// Adds the state whose kernel is `kernel`, with core `core_id`, if it's new.
    fn add_parse_state(
        &mut self,
        predecessor: Option<(ParseStateId, Symbol)>,
        preceding_auxiliary_context: Option<AuxiliaryContextId>,
        core_id: CoreId,
        kernel: &ParseItemSet<'a>,
    ) -> ParseStateId {
        // The successors' core ids that `add_actions` remembers are those of their kernels.
        debug_assert_eq!(self.cores.find(kernel), Some(core_id));
        let (state_id, is_new) = self.state_ids_by_kernel.find_or_insert(core_id, kernel);
        // A new state is added to the queue of parse states to populate.
        if is_new {
            self.state_predecessors.push(predecessor);
            self.parse_table.states.push(ParseState {
                id: state_id,
                lex_state_id: 0,
                external_lex_state_id: 0,
                terminal_entries: TerminalEntries::default(),
                nonterminal_entries: NonterminalEntries::default(),
                reserved_words: TokenSet::default(),
                core_id,
                has_eof_gated_reduce: false,
            });
            self.parse_state_queue.push_back(ParseStateQueueEntry {
                state_id,
                preceding_auxiliary_context,
                kernel: kernel.clone(),
            });
        }
        state_id
    }

    /// The state after `symbol`, whose kernel is determined by the closure's `expansion`th
    /// expansion and the symbol's `group`, remembered for them.
    fn exclusive_successor_state(
        &mut self,
        parent_state_id: ParseStateId,
        preceding_auxiliary_context: Option<AuxiliaryContextId>,
        symbol: Symbol,
        expansion: usize,
        group: usize,
    ) -> ParseStateId {
        let offset = if let Some(offset) = self.expansion_cache_offsets[expansion] {
            offset.get()
        } else {
            let key = self.item_set_builder.expansion(expansion);
            let group_count = self.item_set_builder.symbol_group_count(key.non_terminal);
            let offset = self.successor_states.offset(key, group_count);
            self.expansion_cache_offsets[expansion] = NonMaxU32::new(offset);
            offset
        };
        if let Some(state_id) = self.successor_states.get(offset, group) {
            return state_id;
        }
        let kernel = self
            .item_set_builder
            .exclusive_successor_kernel(expansion, group);
        let core_id = self.cores.id(&kernel);
        let state_id = self.add_parse_state(
            Some((parent_state_id, symbol)),
            preceding_auxiliary_context,
            core_id,
            &kernel,
        );
        self.successor_states.set(offset, group, state_id);
        state_id
    }

    fn add_actions(
        &mut self,
        preceding_auxiliary_context: Option<AuxiliaryContextId>,
        state_id: ParseStateId,
        kernel: &ParseItemSet<'a>,
        item_set: &ParseItemSet<'a>,
    ) -> BuildTableResult<()> {
        let mut conflict_count = 0usize;
        self.auxiliary_uses.clear();

        // Each item in the item set contributes to either a Shift action or a Reduce
        // action in this state.
        for ParseItemSetEntry {
            item,
            lookaheads,
            following_reserved_word_set: reserved_lookaheads,
        } in &item_set.entries
        {
            // If the item is unfinished, then this state has a transition for the item's
            // next symbol. Advance the item to its next step and insert the resulting
            // item into the successor item set.
            if let Some(next_symbol) = item.symbol(self.syntax_grammar) {
                let successor = self.item_set_builder.successor(item);
                if let Some(non_terminal_index) = next_symbol.non_terminal_index()
                    && self.syntax_grammar.variables[usize::from(non_terminal_index)].is_auxiliary()
                {
                    // Keep track of where auxiliary non-terminals (repeat symbols) are
                    // used within visible symbols. This information may be needed later
                    // for conflict resolution.
                    let parent = NonTerminalIndex::new(item.variable_index);
                    self.auxiliary_uses.push((non_terminal_index, parent));
                }
                let successor_set = self.successor_sets.item_set(next_symbol);
                let successor_entry = successor_set.insert(successor);
                successor_entry.lookaheads = self
                    .item_set_builder
                    .lookaheads
                    .union(successor_entry.lookaheads, *lookaheads);
                successor_entry.following_reserved_word_set = successor_entry
                    .following_reserved_word_set
                    .max(*reserved_lookaheads);
            }
            // If the item is finished, then add a Reduce action to this state based
            // on this item.
            else {
                // The augmented start item has no symbol of its own, it only accepts
                let symbol = (!item.is_augmented())
                    .then(|| Symbol::non_terminal(item.variable_index as usize));
                let production = item.production(self.syntax_grammar);
                let action = if let Some(symbol) = symbol {
                    // These values are narrowed to u16 to reduce the size of
                    // ParseAction. No real-world grammar approaches these limits.
                    debug_assert!(
                        u16::try_from(item.step_index).is_ok(),
                        "production step count exceeds u16::MAX"
                    );
                    let production_id = self.get_production_id(item);
                    debug_assert!(
                        u16::try_from(production_id).is_ok(),
                        "production info id exceeds u16::MAX"
                    );
                    ParseAction::Reduce {
                        symbol,
                        child_count: item.step_index as u16,
                        dynamic_precedence: production.dynamic_precedence,
                        production_id: production_id as u16,
                    }
                } else {
                    ParseAction::Accept
                };

                let precedence = item.precedence(self.syntax_grammar);
                let associativity = item.associativity(self.syntax_grammar);
                let terminal_entries = &mut self.terminal_entries;
                let conflict_bits = &mut self.conflict_bits;
                let precedence_index = &self.precedence_index;
                let syntax_grammar = self.syntax_grammar;

                let mut apply_reduce_word = |word_idx: usize, lookahead_word: u64| {
                    let occupied_words = terminal_entries.occupied.as_mut_slice();
                    let occupied_word = occupied_words[word_idx];
                    let base_pos = word_idx * 64;
                    let mut new_bits = lookahead_word & !occupied_word;
                    if new_bits != 0 {
                        occupied_words[word_idx] = occupied_word | new_bits;
                        terminal_entries.len += new_bits.count_ones() as usize;
                        while new_bits != 0 {
                            let bit_offset = new_bits.trailing_zeros() as usize;
                            new_bits &= new_bits - 1;
                            let slot = &mut terminal_entries.slots[base_pos + bit_offset];
                            slot.actions = ActionList::One(action);
                            slot.reduction.set_first(precedence, symbol, associativity);
                        }
                    }

                    // While inserting Reduce actions, eagerly resolve conflicts related
                    // to precedence: avoid inserting lower-precedence reductions, and
                    // clear the action list when inserting higher-precedence reductions.
                    let mut existing_bits = lookahead_word & occupied_word;
                    while existing_bits != 0 {
                        let bit_offset = existing_bits.trailing_zeros() as usize;
                        existing_bits &= existing_bits - 1;
                        let pos = base_pos + bit_offset;
                        let slot = &mut terminal_entries.slots[pos];
                        match precedence_index.compare(
                            syntax_grammar,
                            precedence,
                            symbol,
                            slot.reduction.precedence,
                            slot.reduction.symbols(),
                        ) {
                            Ordering::Greater => {
                                slot.actions = ActionList::One(action);
                                slot.reduction.set_first(precedence, symbol, associativity);
                                if conflict_bits.remove(pos) {
                                    conflict_count -= 1;
                                }
                            }
                            // Two items that reduce identically build the same tree, so
                            // there is nothing for the user to resolve. Precedence is
                            // still compared first, because an item that only repeats an
                            // existing action can still outrank it and clear the entry.
                            Ordering::Equal => {
                                if !slot.actions.contains(&action) {
                                    slot.actions.push(action);
                                    if conflict_bits.insert(pos) {
                                        conflict_count += 1;
                                    }
                                }
                                slot.reduction.merge(precedence, symbol, associativity);
                            }
                            Ordering::Less => {}
                        }
                    }
                };

                let words = self.item_set_builder.lookaheads.words(*lookaheads);
                if production.requires_eof_lookahead {
                    self.parse_table.states[state_id as usize].has_eof_gated_reduce = true;
                    let end_pos = terminal_entries.indexer.index(Symbol::End);
                    let word_idx = end_pos / 64;
                    let end_word = words[word_idx] & (1u64 << (end_pos % 64));
                    if end_word != 0 {
                        apply_reduce_word(word_idx, end_word);
                    }
                } else {
                    for (word_idx, &lookahead_word) in words.iter().enumerate() {
                        if lookahead_word != 0 {
                            apply_reduce_word(word_idx, lookahead_word);
                        }
                    }
                }
            }
        }

        // The closure left out the items whose successors one expansion determines.
        let mut exclusive_successors = std::mem::take(&mut self.exclusive_successors);
        let left_out_reserved_words = self
            .item_set_builder
            .left_out_items(&mut exclusive_successors, &mut self.auxiliary_uses);
        let auxiliary_context = self.auxiliary_contexts.push(
            self.syntax_grammar,
            preceding_auxiliary_context,
            &mut self.auxiliary_uses,
        );

        // Having computed the successor item sets for each symbol, add a new
        // parse state for each of these item sets, and add a corresponding Shift
        // action to this state.
        let successors = self.successor_sets.take_all();
        let (successor_cores_id, is_first) = self.successor_cores.id(kernel);
        // States are created in symbol order, so the left-out successors are merged in by symbol.
        self.expansion_cache_offsets.clear();
        if let Some(last) = exclusive_successors.last() {
            self.expansion_cache_offsets
                .resize(last.expansion_index as usize + 1, None);
        }
        exclusive_successors.sort_unstable_by_key(|successor| successor.symbol);
        let mut successors_iter = successors.iter().enumerate().peekable();
        let mut exclusive_iter = exclusive_successors.iter().peekable();
        loop {
            let take_exclusive = match (successors_iter.peek(), exclusive_iter.peek()) {
                (Some(&(_, &(symbol, _))), Some(successor)) => successor.symbol < symbol,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (None, None) => break,
            };
            let (symbol, next_state_id) = if take_exclusive {
                // INVARIANT: peeked above
                let successor = exclusive_iter.next().unwrap();
                let next_state_id = self.exclusive_successor_state(
                    state_id,
                    auxiliary_context,
                    successor.symbol,
                    successor.expansion_index as usize,
                    successor.group_index as usize,
                );
                (successor.symbol, next_state_id)
            } else {
                // INVARIANT: peeked above
                let (i, &(symbol, ref next_item_set)) = successors_iter.next().unwrap();
                let next_core_id = if is_first {
                    let core_id = self.cores.id(next_item_set);
                    self.successor_cores.push_core_id(core_id);
                    core_id
                } else {
                    self.successor_cores.core_id(successor_cores_id, i)
                };

                let next_state_id = self.add_parse_state(
                    Some((state_id, symbol)),
                    auxiliary_context,
                    next_core_id,
                    next_item_set,
                );
                (symbol, next_state_id)
            };

            if symbol.non_terminal_index().is_some() {
                self.parse_table.states[state_id as usize]
                    .nonterminal_entries
                    .push(symbol, GotoAction::Goto(next_state_id));
            } else {
                let (pos, had_entry) = self.terminal_entries.add_shift(symbol, next_state_id);
                if had_entry && self.conflict_bits.insert(pos) {
                    conflict_count += 1;
                }
            }
        }
        exclusive_successors.clear();
        self.exclusive_successors = exclusive_successors;
        self.successor_sets.recycle(successors);

        // For any symbol with multiple actions, perform conflict resolution.
        // This will either
        // * choose one action over the others using precedence or associativity
        // * keep multiple actions if this conflict has been whitelisted in the grammar
        // * fail, terminating the parser generation process
        if conflict_count > 0 {
            // Only finished items and items past their first step can take part in a
            // conflict. Most of a closure is neither, so find those items once per state.
            let candidates = item_set
                .entries
                .iter()
                .filter(|entry| entry.item.step_index > 0 || entry.item.is_done())
                .collect::<Vec<_>>();
            let mut conflicts = std::mem::take(&mut self.conflict_bits);
            for pos in SetBitsIter::new(conflicts.as_slice()) {
                let symbol = self.terminal_entries.indexer.symbol(pos);
                self.handle_conflict(&candidates, state_id, auxiliary_context, symbol)?;
            }
            conflicts.unset_all();
            self.conflict_bits = conflicts;
        }

        // Add actions for the grammar's `extra` symbols.
        let state = &mut self.parse_table.states[state_id as usize];
        // Same check as `ParseState::is_end_of_non_terminal_extra` for entries not in the table yet
        let is_end_of_non_terminal_extra = self
            .terminal_entries
            .contains_key(Symbol::EndOfNonTerminalExtra);

        // If this state represents the end of a non-terminal extra rule, then make sure that
        // it doesn't have other successor states. Non-terminal extra rules must have
        // unambiguous endings.
        if is_end_of_non_terminal_extra {
            if self.terminal_entries.len() > 1 {
                let parent_symbols = item_set
                    .entries
                    .iter()
                    .filter_map(|ParseItemSetEntry { item, .. }| {
                        if !item.is_augmented() && item.step_index > 0 {
                            Some(item.variable_index)
                        } else {
                            None
                        }
                    })
                    .collect::<FxHashSet<_>>();
                let parent_symbol_names = parent_symbols
                    .iter()
                    .map(|&variable_index| {
                        self.str_pool
                            .resolve(self.syntax_grammar.variables[variable_index as usize].name)
                            .into()
                    })
                    .collect();

                Err(AmbiguousExtraError {
                    parent_symbols: parent_symbol_names,
                })?;
            }
        }
        // Add actions for the start tokens of each non-terminal extra rule.
        else {
            for &(terminal, extra_state_id) in &self.non_terminal_extra_states {
                self.terminal_entries.insert_if_vacant(
                    terminal,
                    ParseAction::Shift {
                        state: extra_state_id,
                        is_repetition: false,
                    },
                );
            }

            // Add ShiftExtra actions for the terminal extra tokens. These actions
            // are added to every state except for those at the ends of non-terminal
            // extras.
            for extra_token in &self.syntax_grammar.extra_symbols {
                match extra_token.view() {
                    SymbolView::NonTerminal(_) => {
                        // `ShiftExtra` is a goto back to this state, so that a finished extra
                        // leaves the parse state as it was. A goto already here is for a rule that
                        // expects the extra as a symbol, and the loop above kept that rule's shift
                        // for the extra's first token. So here the extra is parsed as the rule's
                        // symbol, and must finish with the rule's goto, not return to this state.
                        if state.nonterminal_entries.get(*extra_token).is_none() {
                            state
                                .nonterminal_entries
                                .insert(*extra_token, GotoAction::ShiftExtra);
                        }
                    }
                    SymbolView::Terminal(_) | SymbolView::External(_) => self
                        .terminal_entries
                        .insert_if_vacant(*extra_token, ParseAction::ShiftExtra),
                    SymbolView::End | SymbolView::EndOfNonTerminalExtra => unreachable!(),
                }
            }
        }

        if let Some(keyword_capture_token) = self.syntax_grammar.word_token {
            let reserved_word_set_id = item_set
                .entries
                .iter()
                .filter_map(|entry| {
                    if let Some(next_step) = entry.item.step(self.syntax_grammar) {
                        if next_step.symbol() == keyword_capture_token {
                            Some(ReservedWordSetId(u32::from(next_step.reserved)))
                        } else {
                            None
                        }
                    } else if self
                        .item_set_builder
                        .lookaheads
                        .contains(entry.lookaheads, keyword_capture_token)
                    {
                        Some(entry.following_reserved_word_set)
                    } else {
                        None
                    }
                })
                .max()
                .max(left_out_reserved_words);
            if let Some(reserved_word_set_id) = reserved_word_set_id {
                state.reserved_words =
                    self.syntax_grammar.reserved_word_sets[reserved_word_set_id.0 as usize].clone();
            }
        }

        // Each state stores its action IDs and shares its symbol list with other states.
        let mut ids = Vec::with_capacity(self.terminal_entries.len());
        self.symbol_scratch.clear();
        let (action_lists, action_list_ids, symbol_scratch) = (
            &mut self.parse_table.action_lists,
            &mut self.action_list_interner,
            &mut self.symbol_scratch,
        );
        self.terminal_entries.drain(|symbol, actions| {
            let index = action_lists.intern(action_list_ids, actions);
            symbol_scratch.push(symbol);
            ids.push(ActionListId::new(index, true));
        });
        let symbols = self.parse_table.symbol_lists.intern(&self.symbol_scratch);
        state.terminal_entries = TerminalEntries::new(symbols, ids);
        state.nonterminal_entries.shrink_to_fit();

        Ok(())
    }

    fn handle_conflict(
        &mut self,
        candidates: &[&ParseItemSetEntry],
        state_id: ParseStateId,
        auxiliary_context: Option<AuxiliaryContextId>,
        conflicting_lookahead: Symbol,
    ) -> BuildTableResult<()> {
        // Determine which items in the set conflict with each other, and the
        // precedences associated with SHIFT vs REDUCE actions. There won't
        // be multiple REDUCE actions with different precedences; that is
        // sorted out ahead of time in `add_actions`. But there can still be
        // REDUCE-REDUCE conflicts where all actions have the *same*
        // precedence, and there can still be SHIFT/REDUCE conflicts.
        let mut considered_associativity = false;
        let mut shift_precedence = Vec::<(Precedence, Symbol)>::new();
        let mut conflicting_items = BTreeSet::new();
        for ParseItemSetEntry {
            item, lookaheads, ..
        } in candidates
        {
            if let Some(step) = item.step(self.syntax_grammar) {
                if item.step_index > 0
                    && self.item_set_builder.lookaheads.contains(
                        self.item_set_builder.first_set(step.symbol()),
                        conflicting_lookahead,
                    )
                {
                    conflicting_items.insert(item);

                    let p = (
                        item.precedence(self.syntax_grammar),
                        Symbol::non_terminal(item.variable_index as usize),
                    );
                    if let Err(i) = shift_precedence.binary_search(&p) {
                        shift_precedence.insert(i, p);
                    }
                }
            } else if self
                .item_set_builder
                .lookaheads
                .contains(*lookaheads, conflicting_lookahead)
            {
                conflicting_items.insert(item);
            }
        }

        let slot = self.terminal_entries.slot_mut(conflicting_lookahead);
        // INVARIANT: conflicting lookaheads always have at least two actions, and any Shift is
        // pushed after all Reduces.
        if let ParseAction::Shift { is_repetition, .. } = slot.actions.last_mut().unwrap() {
            // If all of the items in the conflict have the same parent symbol,
            // and that parent symbols is auxiliary, then this is just the intentional
            // ambiguity associated with a repeat rule. Resolve that class of ambiguity
            // by leaving it in the parse table, but marking the SHIFT action with
            // an `is_repetition` flag.
            let conflicting_variable_index =
                conflicting_items.iter().next().unwrap().variable_index;
            if self.syntax_grammar.variables[conflicting_variable_index as usize].is_auxiliary()
                && conflicting_items
                    .iter()
                    .all(|item| item.variable_index == conflicting_variable_index)
            {
                *is_repetition = true;
                return Ok(());
            }

            // If the SHIFT action has higher precedence, remove all the REDUCE actions.
            let mut shift_is_less = false;
            let mut shift_is_equal = false;
            let mut shift_is_more = false;
            for p in shift_precedence {
                match self.precedence_index.compare(
                    self.syntax_grammar,
                    p.0,
                    Some(p.1),
                    slot.reduction.precedence,
                    slot.reduction.symbols(),
                ) {
                    Ordering::Greater => shift_is_more = true,
                    Ordering::Less => shift_is_less = true,
                    Ordering::Equal => shift_is_equal = true,
                }
            }

            if shift_is_more && !shift_is_less {
                slot.actions.keep_last();
            }
            // If the REDUCE actions have higher precedence, remove the SHIFT action.
            else if shift_is_less && !shift_is_more {
                // Exception: if one SHIFT interpretation ties the REDUCE actions in
                // precedence while another has lower precedence, and the REDUCE
                // actions are purely right associative, honor that right
                // associativity by shifting rather than reducing. The
                // lower-precedence interpretation coexists with the tying one, so on
                // its own it must not force a REDUCE that would flip the tie to left
                // associative.
                if shift_is_equal && slot.reduction.associativity == Some(Associativity::Right) {
                    slot.actions.keep_last();
                } else {
                    slot.actions.pop();
                    conflicting_items.retain(|item| item.is_done());
                }
            }
            // If the SHIFT and REDUCE actions have the same precedence, consider
            // the REDUCE actions' associativity.
            else if !shift_is_less && !shift_is_more {
                considered_associativity = true;

                // If all Reduce actions are left associative, remove the SHIFT action.
                // If all Reduce actions are right associative, remove the REDUCE actions.
                match slot.reduction.associativity {
                    Some(Associativity::Left) => {
                        slot.actions.pop();
                        conflicting_items.retain(|item| item.is_done());
                    }
                    Some(Associativity::Right) => {
                        slot.actions.keep_last();
                    }
                    None => {}
                }
            }
        }

        // If all of the actions but one have been eliminated, then there's no problem.
        if slot.actions.len() == 1 {
            return Ok(());
        }

        // Determine the set of parent symbols involved in this conflict.
        let mut actual_conflict = Vec::new();
        for item in &conflicting_items {
            let symbol = Symbol::non_terminal(item.variable_index as usize);
            if self.syntax_grammar.variables[item.variable_index as usize].is_auxiliary() {
                actual_conflict.extend(
                    self.auxiliary_contexts
                        .parents(
                            auxiliary_context,
                            NonTerminalIndex::new(item.variable_index),
                        )
                        .unwrap(),
                );
            } else {
                actual_conflict.push(symbol);
            }
        }
        actual_conflict.sort_unstable();
        actual_conflict.dedup();

        // If this set of symbols has been whitelisted, then there's no error.
        if self
            .syntax_grammar
            .expected_conflicts
            .contains(&actual_conflict)
        {
            self.actual_conflicts.remove(&actual_conflict);
            return Ok(());
        }

        let preceding_symbols = self.preceding_symbols(state_id);
        let mut conflict_error = ConflictError {
            symbol_sequence: preceding_symbols
                .iter()
                .map(|&symbol| self.symbol_name(symbol))
                .collect(),
            conflicting_lookahead: self.symbol_name(conflicting_lookahead),
            ..Default::default()
        };

        let interpretations = conflicting_items
            .iter()
            .map(|item| {
                let preceding_symbols = preceding_symbols
                    .iter()
                    .take(preceding_symbols.len() - item.step_index as usize)
                    .map(|&symbol| self.symbol_name(symbol))
                    .collect();

                let variable_name = self
                    .str_pool
                    .resolve(self.syntax_grammar.variables[item.variable_index as usize].name)
                    .into();

                let production_step_symbols = item
                    .production(self.syntax_grammar)
                    .steps
                    .iter()
                    .map(|step| self.symbol_name(step.symbol()))
                    .collect();

                let precedence = match item.precedence(self.syntax_grammar) {
                    Precedence::None => None,
                    _ => Some(
                        prec_display(item.precedence(self.syntax_grammar), self.str_pool).into(),
                    ),
                };

                let associativity = item
                    .associativity(self.syntax_grammar)
                    .map(|assoc| format!("{assoc:?}").into());

                Interpretation {
                    preceding_symbols,
                    variable_name,
                    production_step_symbols,
                    step_index: item.step_index,
                    done: item.is_done(),
                    conflicting_lookahead: self.symbol_name(conflicting_lookahead),
                    precedence,
                    associativity,
                    requires_eof_lookahead: item
                        .production(self.syntax_grammar)
                        .requires_eof_lookahead,
                }
            })
            .collect::<Vec<_>>();
        conflict_error.possible_interpretations = interpretations;

        let mut shift_items = Vec::new();
        let mut reduce_items = Vec::new();
        for item in conflicting_items {
            if item.is_done() {
                reduce_items.push(item);
            } else {
                shift_items.push(item);
            }
        }
        shift_items.sort_unstable();
        reduce_items.sort_unstable();

        let get_rule_names = |items: &[&ParseItem]| -> Box<[Box<str>]> {
            let mut last_rule_id = None;
            let mut result = Vec::with_capacity(items.len());
            for item in items {
                if last_rule_id == Some(item.variable_index) {
                    continue;
                }
                last_rule_id = Some(item.variable_index);
                result.push(self.symbol_name(Symbol::non_terminal(item.variable_index as usize)));
            }

            result.into()
        };

        if actual_conflict.len() > 1 {
            if !shift_items.is_empty() {
                let names = get_rule_names(&shift_items);
                conflict_error
                    .possible_resolutions
                    .push(Resolution::Precedence { symbols: names });
            }

            for item in &reduce_items {
                let name = self.symbol_name(Symbol::non_terminal(item.variable_index as usize));
                conflict_error
                    .possible_resolutions
                    .push(Resolution::Precedence {
                        symbols: [name].into(),
                    });
            }
        }

        if considered_associativity {
            let names = get_rule_names(&reduce_items);
            conflict_error
                .possible_resolutions
                .push(Resolution::Associativity { symbols: names });
        }

        conflict_error
            .possible_resolutions
            .push(Resolution::AddConflict {
                symbols: actual_conflict
                    .iter()
                    .map(|&s| self.symbol_name(s))
                    .collect(),
            });

        self.actual_conflicts.insert(actual_conflict);

        Err(conflict_error)?
    }

    fn get_production_id(&mut self, item: &ParseItem) -> ProductionInfoId {
        debug_assert_ne!(item.prod_id, START_PRODUCTION_ID);
        if let Some(id) = self.production_info_ids_by_prod_id[item.prod_id as usize] {
            return id;
        }
        let mut production_info = ProductionInfo {
            alias_sequence: Vec::new(),
            field_map: BTreeMap::new(),
        };

        for (i, step) in item
            .production(self.syntax_grammar)
            .steps
            .iter()
            .enumerate()
        {
            production_info.alias_sequence.push(step.alias());
            if let Some(field_name) = step.field() {
                production_info
                    .field_map
                    .entry(field_name)
                    .or_default()
                    .push(FieldLocation {
                        index: i as u32,
                        inherited: false,
                    });
            }

            if let Some(index) = step.non_terminal_index()
                && !self.syntax_grammar.variables[usize::from(index)]
                    .kind
                    .is_visible()
            {
                let info = &self.variable_info[usize::from(index)];
                for &field_name in info.fields.keys() {
                    production_info
                        .field_map
                        .entry(field_name)
                        .or_default()
                        .push(FieldLocation {
                            index: i as u32,
                            inherited: true,
                        });
                }
            }
        }

        while production_info.alias_sequence.last() == Some(&None) {
            production_info.alias_sequence.pop();
        }

        if item.production(self.syntax_grammar).steps.len()
            > self.parse_table.max_aliased_production_length
        {
            self.parse_table.max_aliased_production_length =
                item.production(self.syntax_grammar).steps.len();
        }

        let id = if let Some(index) = self
            .parse_table
            .production_infos
            .iter()
            .position(|seq| *seq == production_info)
        {
            index
        } else {
            self.parse_table.production_infos.push(production_info);
            self.parse_table.production_infos.len() - 1
        } as ProductionInfoId;
        self.production_info_ids_by_prod_id[item.prod_id as usize] = Some(id);
        id
    }

    fn symbol_name(&self, symbol: Symbol) -> Box<str> {
        match symbol.view() {
            SymbolView::End | SymbolView::EndOfNonTerminalExtra => "EOF".to_string(),
            SymbolView::External(index) => self
                .str_pool
                .resolve(self.syntax_grammar.external_tokens[usize::from(index)].name)
                .to_string(),
            SymbolView::NonTerminal(index) => self
                .str_pool
                .resolve(self.syntax_grammar.variables[usize::from(index)].name)
                .to_string(),
            SymbolView::Terminal(index) => {
                let variable = &self.lexical_grammar.variables[usize::from(index)];
                if variable.kind == VariableType::Named {
                    self.str_pool.resolve(variable.name).to_string()
                } else {
                    format!("'{}'", self.str_pool.resolve(variable.name))
                }
            }
        }
        .into()
    }
}

pub fn build_parse_table<'a>(
    syntax_grammar: &'a SyntaxGrammar,
    lexical_grammar: &'a LexicalGrammar,
    item_set_builder: ParseItemSetBuilder<'a>,
    variable_info: &'a [VariableInfo],
    str_pool: &'a StrPool,
    keep_state_info: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> BuildTableResult<(ParseTable, ParseStateInfo<'a>)> {
    ParseTableBuilder::new(
        syntax_grammar,
        lexical_grammar,
        item_set_builder,
        variable_info,
        str_pool,
        keep_state_info,
    )
    .build(diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{grammars::SyntaxVariable, strpool::StrPool};

    #[test]
    fn test_auxiliary_context_lookup() {
        //   source_file: $ => seq(repeat('x'), $.block),
        //   block: $ => seq('{', repeat('y'), '}', repeat('x')),
        let variable = |kind| SyntaxVariable {
            name: StrPool::EMPTY_STR_ID,
            kind,
        };
        let grammar = SyntaxGrammar {
            variables: vec![
                variable(VariableType::Named),
                variable(VariableType::Named),
                variable(VariableType::Auxiliary),
                variable(VariableType::Auxiliary),
            ],
            ..SyntaxGrammar::default()
        };
        let [source_file, block, x_repeat, y_repeat] = [0, 1, 2, 3].map(NonTerminalIndex::new);

        // The contexts of three states along one path through the grammar:
        //
        //   source_file: • repeat('x') block
        //   block: '{' • repeat('y') '}' repeat('x')
        //   block: '{' repeat('y') '}' • repeat('x')
        let mut contexts = AuxiliarySymbolContexts::default();
        let first = contexts.push(&grammar, None, &mut vec![(x_repeat, source_file)]);
        let second = contexts.push(&grammar, first, &mut vec![(y_repeat, block)]);
        let third = contexts.push(&grammar, second, &mut vec![(x_repeat, block)]);

        // The nearest context has the symbol.
        assert_eq!(
            contexts.parents(second, y_repeat),
            Some(&[block.into()][..])
        );
        // Only a predecessor has it.
        assert_eq!(
            contexts.parents(second, x_repeat),
            Some(&[source_file.into()][..])
        );
        // A more recent entry hides an earlier one.
        assert_eq!(contexts.parents(third, x_repeat), Some(&[block.into()][..]));
        // Nothing along the path recorded it.
        assert_eq!(contexts.parents(first, y_repeat), None);
    }
}
