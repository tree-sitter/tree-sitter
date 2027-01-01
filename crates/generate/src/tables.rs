use std::{collections::BTreeMap, hash::BuildHasher as _};

use super::{
    nfa::CharacterSetId,
    nonmax::NonMaxU32,
    rules::{Alias, Symbol, TokenSet},
    strpool::StrId,
};

/// The index of a production's aliases and field map in [`ParseTable::production_infos`].
pub type ProductionInfoId = u32;
/// The index of a parse state in [`ParseTable::states`].
pub type ParseStateId = u32;
/// The index of a lex state in [`LexTable::states`].
pub type LexStateId = u32;
/// The id of a parse state's core: the items of its kernel, without their lookaheads.
pub type CoreId = u32;

use hashbrown::{HashTable, hash_table};
use rustc_hash::FxBuildHasher;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ParseAction {
    Accept,
    Shift {
        state: ParseStateId,
        is_repetition: bool,
    },
    ShiftExtra,
    Recover,
    Reduce {
        symbol: Symbol,
        child_count: u16,
        dynamic_precedence: i32,
        production_id: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GotoAction {
    Goto(ParseStateId),
    ShiftExtra,
}

impl GotoAction {
    #[must_use]
    pub const fn target_state(self, state_id: ParseStateId) -> ParseStateId {
        match self {
            Self::Goto(state) => state,
            Self::ShiftExtra => state_id,
        }
    }
}

/// Action list for one parse table entry. Holds entries with <= 1 action inline.
#[derive(Clone, Debug, Default)]
pub enum ActionList {
    #[default]
    Empty,
    One(ParseAction),
    Many(Vec<ParseAction>),
}

impl ActionList {
    #[inline]
    pub fn push(&mut self, action: ParseAction) {
        match self {
            Self::Empty => *self = Self::One(action),
            Self::One(first) => *self = Self::Many(vec![*first, action]),
            Self::Many(actions) => actions.push(action),
        }
    }

    #[inline]
    pub fn pop(&mut self) -> Option<ParseAction> {
        match self {
            Self::Empty => None,
            Self::One(action) => {
                let action = *action;
                *self = Self::Empty;
                Some(action)
            }
            Self::Many(actions) => actions.pop(),
        }
    }

    pub fn keep_last(&mut self) {
        if let Self::Many(actions) = self
            && let Some(&last) = actions.last()
        {
            *self = Self::One(last);
        }
    }

    pub fn from_slice(actions: &[ParseAction]) -> Self {
        match actions {
            [] => Self::Empty,
            [action] => Self::One(*action),
            actions => Self::Many(actions.to_vec()),
        }
    }
}

impl std::ops::Deref for ActionList {
    type Target = [ParseAction];

    #[inline]
    fn deref(&self) -> &[ParseAction] {
        match self {
            Self::Empty => &[],
            Self::One(action) => std::slice::from_ref(action),
            Self::Many(actions) => actions,
        }
    }
}

impl std::ops::DerefMut for ActionList {
    #[inline]
    fn deref_mut(&mut self) -> &mut [ParseAction] {
        match self {
            Self::Empty => &mut [],
            Self::One(action) => std::slice::from_mut(action),
            Self::Many(actions) => actions,
        }
    }
}

/// Index into [`ActionListPool::ranges`], with the high bit indicating whether the
/// given [`ActionList`] is reusable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct ActionListId(u32);

crate::impl_u32_slice_hash!(ActionListId);

impl ActionListId {
    /// [`ActionListPool`] holds one entry per unique action list. In practice, there
    /// are only a few thousand of these, and `render` caps the table count at `u16::MAX`.
    /// These ids never come close to 2^31, so the top bit is free to indicate `reusable`.
    const REUSABLE_BIT: u32 = 1 << 31;

    pub const fn new(index: u32, reusable: bool) -> Self {
        debug_assert!(index < Self::REUSABLE_BIT);
        Self(index | if reusable { Self::REUSABLE_BIT } else { 0 })
    }

    pub const fn index(self) -> usize {
        (self.0 & !Self::REUSABLE_BIT) as usize
    }

    pub const fn reusable(self) -> bool {
        self.0 & Self::REUSABLE_BIT != 0
    }

    pub const fn set_reusable(&mut self, reusable: bool) {
        self.0 = (self.0 & !Self::REUSABLE_BIT) | if reusable { Self::REUSABLE_BIT } else { 0 };
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ListRange {
    offset: u32,
    len: u32,
}

/// Shift-shape classification of an entry in [`ActionListPool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionListShifts {
    /// Contains no `Shift` actions (deduplicated, so compatible iff pool indices match).
    None,
    /// Singleton `[ParseAction::Shift { state, is_repetition: false }]`.
    Single(ParseStateId),
    /// Repetition shift or multi-action list containing at least one `Shift`.
    Other,
}

impl ActionListShifts {
    fn classify(list: &[ParseAction]) -> Self {
        match list {
            [
                ParseAction::Shift {
                    state,
                    is_repetition: false,
                },
            ] => Self::Single(*state),
            actions
                if actions
                    .iter()
                    .any(|action| matches!(action, ParseAction::Shift { .. })) =>
            {
                Self::Other
            }
            _ => Self::None,
        }
    }
}

/// De-duped storage for the parse table's terminal action lists.
///
/// Every `(state, terminal)` entry has an action list, but across a grammar typically
/// 98-99% of these lists are duplicates. Each entry holds an [`ActionListId`] pointing
/// into [`Self::ranges`], which points to a representative slice into [`Self::actions`].
///
/// The parse table builder interns each state's lists into this pool as it completes the
/// state (every inline becomes an id). `minimize` then rewrites shift targets at the pool
/// level. [`Self::canonicalize`] rebuilds the pool before `render` with each list stored
/// exactly once. Pool index 0 is always the empty list.
#[derive(Clone, Debug, Default)]
pub struct ActionListPool {
    actions: Vec<ParseAction>,
    ranges: Vec<ListRange>,
    /// Shift-shape classification parallel to [`Self::ranges`], kept in lockstep by
    /// [`Self::push`], [`Self::remap_marked_state_ids`], and [`Self::canonicalize`].
    shifts: Vec<ActionListShifts>,
    remap_scratch: Vec<bool>,
}

/// Fast deduplicator for [`ActionListPool::intern`].
///
/// Most terminal entries are singletons: `ShiftExtra`, non-repetition `Shift`,
/// or a `Reduce` repeated across many consecutive lookaheads in a state.
/// `ShiftExtra` and non-repetition `Shift` singletons are tracked in dedicated
/// direct slots (never entering the hash table), other singletons check a
/// 1-entry last-seen cache, and remaining lists are deduplicated by 4-byte
/// pool index in a `HashTable`.
#[derive(Default)]
pub struct ActionListInterner {
    table: HashTable<u32>,
    shift_ids: Vec<Option<NonMaxU32>>,
    shift_extra_id: Option<NonMaxU32>,
    last_one: Option<(ParseAction, u32)>,
}

impl ActionListPool {
    pub fn push(&mut self, list: &[ParseAction]) -> u32 {
        let index = self.ranges.len() as u32;
        let offset = self.actions.len() as u32;
        self.actions.extend_from_slice(list);
        self.ranges.push(ListRange {
            offset,
            len: list.len() as u32,
        });
        self.shifts.push(ActionListShifts::classify(list));
        index
    }

    pub fn get(&self, id: ActionListId) -> &[ParseAction] {
        let range = self.ranges[id.index()];
        &self.actions[range.offset as usize..(range.offset + range.len) as usize]
    }

    #[inline]
    pub fn shifts(&self, id: ActionListId) -> ActionListShifts {
        self.shifts[id.index()]
    }

    pub const fn len(&self) -> usize {
        self.ranges.len()
    }

    #[inline]
    pub fn intern(&mut self, dedup: &mut ActionListInterner, list: &[ParseAction]) -> u32 {
        if let &[action] = list {
            match action {
                ParseAction::ShiftExtra => {
                    if let Some(id) = dedup.shift_extra_id {
                        return id.get();
                    }
                    let id = self.push(list);
                    dedup.shift_extra_id = NonMaxU32::new(id);
                    return id;
                }
                ParseAction::Shift {
                    state,
                    is_repetition: false,
                } => {
                    let s = state as usize;
                    if let Some(Some(id)) = dedup.shift_ids.get(s) {
                        return id.get();
                    }
                    let id = self.push(list);
                    if s >= dedup.shift_ids.len() {
                        dedup.shift_ids.resize(s + 1, None);
                    }
                    dedup.shift_ids[s] = NonMaxU32::new(id);
                    return id;
                }
                _ => {
                    if let Some((last_action, last_id)) = dedup.last_one
                        && last_action == action
                    {
                        return last_id;
                    }
                    let id = self.intern_table(dedup, list);
                    dedup.last_one = Some((action, id));
                    return id;
                }
            }
        }
        self.intern_table(dedup, list)
    }

    fn intern_table(&mut self, dedup: &mut ActionListInterner, list: &[ParseAction]) -> u32 {
        let hash = FxBuildHasher.hash_one(list);
        let actions = &self.actions;
        let ranges = &self.ranges;
        let slice_of = |idx: u32| {
            let range = ranges[idx as usize];
            &actions[range.offset as usize..(range.offset + range.len) as usize]
        };
        match dedup.table.entry(
            hash,
            |&idx| slice_of(idx) == list,
            |&idx| FxBuildHasher.hash_one(slice_of(idx)),
        ) {
            hash_table::Entry::Occupied(entry) => *entry.get(),
            hash_table::Entry::Vacant(entry) => {
                let index = self.push(list);
                entry.insert(index);
                index
            }
        }
    }

    fn remap_marked_state_ids(&mut self, mut f: impl FnMut(ParseStateId) -> ParseStateId) {
        for (index, (&range, shifts)) in self.ranges.iter().zip(&mut self.shifts).enumerate() {
            if !self.remap_scratch[index] {
                continue;
            }
            match shifts {
                ActionListShifts::None => {}
                ActionListShifts::Single(state) => {
                    let new_state = f(*state);
                    *state = new_state;
                    self.actions[range.offset as usize] = ParseAction::Shift {
                        state: new_state,
                        is_repetition: false,
                    };
                }
                ActionListShifts::Other => {
                    for action in &mut self.actions
                        [range.offset as usize..(range.offset + range.len) as usize]
                    {
                        if let ParseAction::Shift { state, .. } = action {
                            *state = f(*state);
                        }
                    }
                }
            }
        }
    }

    pub fn canonicalize(&mut self, states: &mut [ParseState]) {
        let old_actions = std::mem::take(&mut self.actions);
        let old_ranges = std::mem::take(&mut self.ranges);
        self.shifts.clear();
        let mut ids = ActionListInterner::default();
        // render's "no action" default
        self.intern(&mut ids, &[]);
        let mut old_to_new: Vec<Option<NonMaxU32>> = vec![None; old_ranges.len()];
        for state in states {
            for id in state.terminal_entries.ids_mut() {
                let old_index = id.index();
                let new_index = if let Some(mapped) = old_to_new[old_index] {
                    mapped.get()
                } else {
                    let range = old_ranges[old_index];
                    let list =
                        &old_actions[range.offset as usize..(range.offset + range.len) as usize];
                    let mapped = self.intern(&mut ids, list);
                    old_to_new[old_index] = NonMaxU32::new(mapped);
                    mapped
                };
                *id = ActionListId::new(new_index, id.reusable());
            }
        }
    }
}

/// Index into [`SymbolListPool::ranges`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct SymbolListId(u32);

crate::impl_u32_slice_hash!(SymbolListId);

impl SymbolListId {
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Interned lists of grammar symbols. Each distinct list is stored once. The default
/// pool reserves index 0 for the empty list
#[derive(Clone, Debug)]
pub struct SymbolListPool {
    symbols: Vec<Symbol>,
    ranges: Vec<ListRange>,
    /// The id of every list, by the hash of its symbols.
    ids: HashTable<SymbolListId>,
}

impl Default for SymbolListPool {
    fn default() -> Self {
        let mut pool = Self::new();
        pool.intern(&[]);
        pool
    }
}

impl SymbolListPool {
    /// Starts with no interned lists.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            symbols: Vec::new(),
            ranges: Vec::new(),
            ids: HashTable::new(),
        }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.ranges.len()
    }

    #[must_use]
    pub fn get(&self, id: SymbolListId) -> &[Symbol] {
        Self::list(&self.symbols, &self.ranges, id)
    }

    fn list<'a>(symbols: &'a [Symbol], ranges: &[ListRange], id: SymbolListId) -> &'a [Symbol] {
        let range = ranges[id.index()];
        &symbols[range.offset as usize..(range.offset + range.len) as usize]
    }

    /// The id of `symbols`, added if they are new.
    pub fn intern(&mut self, symbols: &[Symbol]) -> SymbolListId {
        let Self {
            symbols: pool_symbols,
            ranges,
            ids,
        } = self;
        match ids.entry(
            FxBuildHasher.hash_one(symbols),
            |&id| Self::list(pool_symbols, ranges, id) == symbols,
            |&id| FxBuildHasher.hash_one(Self::list(pool_symbols, ranges, id)),
        ) {
            hash_table::Entry::Occupied(entry) => *entry.get(),
            hash_table::Entry::Vacant(entry) => {
                let id = SymbolListId(ranges.len() as u32);
                ranges.push(ListRange {
                    offset: pool_symbols.len() as u32,
                    len: symbols.len() as u32,
                });
                pool_symbols.extend_from_slice(symbols);
                entry.insert(id);
                id
            }
        }
    }
}

/// A parse state's terminal entries: the action list for each lookahead, sorted by symbol. Their
/// symbols are a list in the table's [`SymbolListPool`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TerminalEntries {
    symbols: SymbolListId,
    ids: Vec<ActionListId>,
}

impl TerminalEntries {
    #[must_use]
    pub const fn new(symbols: SymbolListId, ids: Vec<ActionListId>) -> Self {
        Self { symbols, ids }
    }

    /// The id of these entries' symbols in the table's [`SymbolListPool`].
    #[must_use]
    pub const fn symbols(&self) -> SymbolListId {
        self.symbols
    }

    #[must_use]
    pub fn ids(&self) -> &[ActionListId] {
        &self.ids
    }

    pub fn ids_mut(&mut self) -> &mut [ActionListId] {
        &mut self.ids
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.ids.len()
    }

    #[must_use]
    pub fn keys<'a>(&self, pool: &'a SymbolListPool) -> &'a [Symbol] {
        pool.get(self.symbols)
    }

    #[must_use]
    pub fn contains_key(&self, pool: &SymbolListPool, symbol: Symbol) -> bool {
        self.keys(pool).binary_search(&symbol).is_ok()
    }

    /// Sets the value for `symbol`.
    pub fn insert(&mut self, pool: &mut SymbolListPool, symbol: Symbol, id: ActionListId) {
        match self.keys(pool).binary_search(&symbol) {
            Ok(index) => self.ids[index] = id,
            Err(_) => self.insert_sorted(pool, &[(symbol, id)], &mut Vec::new()),
        }
    }

    /// Inserts `new_entries`, whose symbols must be strictly increasing and absent from this row.
    pub fn insert_sorted(
        &mut self,
        pool: &mut SymbolListPool,
        new_entries: &[(Symbol, ActionListId)],
        merged_symbols: &mut Vec<Symbol>,
    ) {
        debug_assert!(new_entries.is_sorted_by(|a, b| a.0 < b.0));
        if new_entries.is_empty() {
            return;
        }
        let symbols = pool.get(self.symbols);
        debug_assert!(
            new_entries
                .iter()
                .all(|(symbol, _)| symbols.binary_search(symbol).is_err()),
        );
        let len = symbols.len() + new_entries.len();
        merged_symbols.clear();
        merged_symbols.reserve(len);
        let mut merged_ids = Vec::with_capacity(len);
        let mut new_entries = new_entries.iter().peekable();
        for (&symbol, &id) in symbols.iter().zip(&self.ids) {
            while let Some(&(new_symbol, new_id)) = new_entries.next_if(|&&(s, _)| s < symbol) {
                merged_symbols.push(new_symbol);
                merged_ids.push(new_id);
            }
            merged_symbols.push(symbol);
            merged_ids.push(id);
        }
        for &(new_symbol, new_id) in new_entries {
            merged_symbols.push(new_symbol);
            merged_ids.push(new_id);
        }
        self.symbols = pool.intern(merged_symbols);
        self.ids = merged_ids;
    }
}

/// A parse state's non-terminal entries: what to do after reducing to each non-terminal,
/// sorted by symbol.
#[derive(Clone, Debug, Default)]
pub struct NonterminalEntries(Vec<(Symbol, GotoAction)>);

impl NonterminalEntries {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Symbol, &GotoAction)> {
        self.0.iter().map(|(symbol, value)| (symbol, value))
    }

    pub fn keys(&self) -> impl Iterator<Item = &Symbol> {
        self.0.iter().map(|(symbol, _)| symbol)
    }

    /// The position of `symbol`'s entry, or where it would go.
    fn position(&self, symbol: Symbol) -> Result<usize, usize> {
        self.0.binary_search_by_key(&symbol, |&(symbol, _)| symbol)
    }

    #[must_use]
    pub fn get(&self, symbol: Symbol) -> Option<&GotoAction> {
        let index = self.position(symbol).ok()?;
        Some(&self.0[index].1)
    }

    /// Sets the value for `symbol`.
    pub fn insert(&mut self, symbol: Symbol, value: GotoAction) {
        match self.position(symbol) {
            Ok(index) => self.0[index].1 = value,
            Err(index) => self.0.insert(index, (symbol, value)),
        }
    }

    /// Sets the action of the entry at `index`.
    pub fn set_at(&mut self, index: usize, value: GotoAction) {
        self.0[index].1 = value;
    }

    /// Adds an entry for `symbol`, which must sort after every symbol these have.
    pub fn push(&mut self, symbol: Symbol, value: GotoAction) {
        debug_assert!(self.0.last().is_none_or(|&(last, _)| last < symbol));
        self.0.push((symbol, value));
    }

    pub fn shrink_to_fit(&mut self) {
        self.0.shrink_to_fit();
    }

    #[must_use]
    pub fn as_slice(&self) -> &[(Symbol, GotoAction)] {
        &self.0
    }

    /// Merges `other` into these entries, both sorted by symbol, keeping this one's entry for a
    /// symbol both have. `new_entries` is a buffer for `other`'s entries that this one lacks.
    pub fn merge_sorted(
        &mut self,
        other: &[(Symbol, GotoAction)],
        new_entries: &mut Vec<(Symbol, GotoAction)>,
    ) {
        // Most merges are between lists with the same symbols.
        if self.0.len() == other.len()
            && self
                .0
                .iter()
                .zip(other)
                .all(|((symbol1, _), (symbol2, _))| symbol1 == symbol2)
        {
            return;
        }

        // The rest rarely add more than a few entries, so find those first.
        new_entries.clear();
        let mut i = 0;
        for &entry in other {
            while self.0.get(i).is_some_and(|&(symbol, _)| symbol < entry.0) {
                i += 1;
            }
            if self.0.get(i).is_none_or(|&(symbol, _)| symbol != entry.0) {
                new_entries.push(entry);
            }
        }
        self.insert_sorted(new_entries);
    }

    /// Inserts `new_entries`, sorted by symbol, into `self`, also sorted by symbol, which
    /// have none of their symbols.
    pub fn insert_sorted(&mut self, new_entries: &[(Symbol, GotoAction)]) {
        debug_assert!(new_entries.is_sorted_by_key(|&(symbol, _)| symbol));
        let Some(&filler) = new_entries.first() else {
            return;
        };
        // Insert them from the back, moving the entries between them a block at a time.
        let mut end = self.0.len();
        self.0.reserve_exact(new_entries.len());
        self.0.resize(end + new_entries.len(), filler);
        for (j, &entry) in new_entries.iter().enumerate().rev() {
            let at = self.0[..end].partition_point(|&(symbol, _)| symbol < entry.0);
            self.0.copy_within(at..end, at + j + 1);
            self.0[at + j] = entry;
            end = at;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ParseState {
    pub id: ParseStateId,
    pub terminal_entries: TerminalEntries,
    pub nonterminal_entries: NonterminalEntries,
    pub reserved_words: TokenSet,
    pub lex_state_id: LexStateId,
    pub external_lex_state_id: LexStateId,
    pub core_id: CoreId,
    pub has_eof_gated_reduce: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FieldLocation {
    pub index: u32,
    pub inherited: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProductionInfo {
    pub alias_sequence: Vec<Option<Alias>>,
    pub field_map: BTreeMap<StrId, Vec<FieldLocation>>,
}

#[derive(Debug, Default)]
pub struct ParseTable {
    pub states: Vec<ParseState>,
    pub action_lists: ActionListPool,
    pub symbol_lists: SymbolListPool,
    pub symbols: Vec<Symbol>,
    pub production_infos: Vec<ProductionInfo>,
    pub max_aliased_production_length: usize,
    pub external_lex_states: Vec<TokenSet>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AdvanceAction {
    pub state: LexStateId,
    pub in_main_token: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LexState {
    pub accept_action: Option<Symbol>,
    pub eof_state: Option<LexStateId>,
    pub advance_actions: Vec<(CharacterSetId, AdvanceAction)>,
}

#[derive(Debug, PartialEq, Eq, Default)]
pub struct LexTable {
    pub states: Vec<LexState>,
}

impl ParseState {
    #[must_use]
    pub fn is_end_of_non_terminal_extra(&self, symbol_lists: &SymbolListPool) -> bool {
        self.terminal_entries
            .contains_key(symbol_lists, Symbol::EndOfNonTerminalExtra)
    }

    pub fn referenced_states<'a>(
        &'a self,
        pool: &'a ActionListPool,
    ) -> impl Iterator<Item = ParseStateId> + 'a {
        self.terminal_entries
            .ids()
            .iter()
            .flat_map(|id| {
                pool.get(*id).iter().filter_map(|action| match action {
                    ParseAction::Shift { state, .. } => Some(*state),
                    _ => None,
                })
            })
            .chain(self.nonterminal_entries.iter().filter_map(|(_, action)| {
                if let GotoAction::Goto(state) = action {
                    Some(*state)
                } else {
                    None
                }
            }))
    }
}

impl ParseTable {
    /// Remaps every referenced [`ParseStateId`] in both nonterminal goto entries and live
    /// terminal action lists in-place.
    pub fn remap_state_ids(&mut self, mut f: impl FnMut(ParseStateId) -> ParseStateId) {
        self.action_lists
            .remap_scratch
            .resize(self.action_lists.len(), false);
        self.action_lists.remap_scratch.fill(false);
        for state in &mut self.states {
            for (_, action) in &mut state.nonterminal_entries.0 {
                if let GotoAction::Goto(target) = action {
                    *target = f(*target);
                }
            }
            for id in state.terminal_entries.ids() {
                self.action_lists.remap_scratch[id.index()] = true;
            }
        }
        self.action_lists.remap_marked_state_ids(f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `remap_state_ids` must remap only the pool slots some state references.
    // Dead slots (e.g. left by remove_unit_reductions' COW) can hold Shift targets
    // outside the remap's domain, so touching them would panic or corrupt. Here, slot 0
    // is live, slot 1 is dead, and the closure is defined only for state 0. A regressed
    // skip would call `f` on slot 1 and index out of bounds here.
    #[test]
    fn terminal_remap_skips_unreferenced_pool_entries() {
        let mut table = ParseTable::default();
        table
            .action_lists
            .push(&ActionList::One(ParseAction::Shift {
                state: 0,
                is_repetition: false,
            }));
        table
            .action_lists
            .push(&ActionList::One(ParseAction::Shift {
                state: 1,
                is_repetition: false,
            }));
        let mut state = ParseState::default();
        state.terminal_entries.insert(
            &mut table.symbol_lists,
            Symbol::End,
            ActionListId::new(0, true),
        );
        table.states.push(state);

        // Slot 1 is unreferenced, so `f` must never see state 1 (else this indexes out of bounds).
        let replacement = [7];
        table.remap_state_ids(|state| replacement[state as usize]);

        assert!(matches!(
            table.action_lists.get(ActionListId::new(0, false))[0],
            ParseAction::Shift { state: 7, .. }
        ));
        assert!(matches!(
            table.action_lists.get(ActionListId::new(1, false))[0],
            ParseAction::Shift { state: 1, .. }
        ));
    }
}
