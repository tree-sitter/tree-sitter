use std::{
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
};

use hashbrown::{HashTable, hash_table};
use rustc_hash::{FxHashMap, FxHasher};

use crate::{
    bitvec::SetBitsIter,
    build_tables::{SymbolIndexer, TokenSetId, TokenSets},
    grammars::{LexicalGrammar, ProdRef, ProductionStep, ReservedWordSetId, SyntaxGrammar},
    rules::{Associativity, Precedence, Symbol, SymbolView, TokenSet},
    strpool::{StrId, StrPool},
};

const START_STEPS: [ProductionStep; 1] = [ProductionStep {
    symbol: Symbol::non_terminal(0),
    prec_val: 0,
    alias: None,
    field: None,
    reserved: ProductionStep::NO_RESERVED_WORDS,
    flags: 0,
}];

pub const START_PRODUCTION_ID: u32 = u32::MAX;

const fn start_production() -> ProdRef<'static> {
    ProdRef {
        steps: &START_STEPS,
        dynamic_precedence: 0,
        requires_eof_lookahead: false,
    }
}

/// Precomputed identity keys for one `(production, dot)` pair.
///
/// `cmp` is the rank of the content tuple `Ord` compared (dynamic precedence,
/// `requires_eof_lookahead`, length, precedence/associativity at the dot, then
/// completed steps' aliases and fields and remaining steps in full). Equal ranks
/// hold _exactly_ when the tuple is equal, so it doubles as the equality class
/// for items without preceding inherited fields. `eq_with_syms` subdivides `cmp`
/// by the completed steps' symbols, which participate in equality only when
/// `has_preceding_inherited_fields` is set.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct DotKeys {
    pub cmp: u32,
    pub eq_with_syms: u32,
}

/// Identity keys for every `(production, dot)` in a grammar (all grammar productions,
/// every inlined production, and the augmented start production).
pub struct ItemKeyMap {
    /// Flat array of [`DotKeys`] for all grammar productions (excluding start).
    keys: Box<[DotKeys]>,
    /// Start offsets into [`Self::keys`] for each production, plus a final sentinel `keys.len()`.
    offsets: Box<[u32]>,
    start: Box<[DotKeys]>,
}

impl ItemKeyMap {
    pub fn new(grammar: &SyntaxGrammar, str_pool: &StrPool) -> Self {
        let prod = |slot: usize| -> ProdRef {
            if slot == 0 {
                start_production()
            } else {
                grammar.production(slot as u32 - 1)
            }
        };
        let slot_count = grammar.productions.len() + 1;
        let str_ranks = StepStrRanks::new(grammar, str_pool);

        let total_dots = grammar.steps.len() + grammar.productions.len() + START_STEPS.len() + 1;
        let mut entries: Vec<DotSortEntry> = Vec::with_capacity(total_dots);
        let mut offsets: Vec<u32> = Vec::with_capacity(grammar.productions.len() + 1);
        let mut flat_len = 0u32;

        for pi in 0..slot_count {
            let p = prod(pi);
            let steps = p.steps;
            let steps_len = steps.len();
            if pi > 0 {
                offsets.push(flat_len);
                flat_len += steps_len as u32 + 1;
            }
            let mut has_prefix_meta = false;
            for dot in 0..=steps_len {
                let (prec, assoc) = if dot > 0 {
                    let prev = steps[dot - 1];
                    has_prefix_meta |= prev.alias.is_some() || prev.field.is_some();
                    (str_ranks.prec(prev), prev.associativity())
                } else {
                    (RankedPrec::None, None)
                };
                let next_sym = if !has_prefix_meta && dot < steps_len {
                    Some(steps[dot].symbol())
                } else {
                    None
                };
                entries.push(DotSortEntry {
                    prefix: DotPrefix {
                        dynamic_precedence: p.dynamic_precedence,
                        requires_eof_lookahead: p.requires_eof_lookahead,
                        steps_len: steps_len as u32,
                        prec,
                        assoc,
                        dot: dot as u32,
                        has_prefix_meta,
                        next_sym,
                    },
                    pi: pi as u32,
                });
            }
        }
        offsets.push(flat_len);

        let cmp_tail = |a: &DotSortEntry, b: &DotSortEntry| {
            str_ranks.cmp_tail(
                prod(a.pi as usize).steps,
                prod(b.pi as usize).steps,
                a.prefix.dot as usize,
                a.prefix.has_prefix_meta,
            )
        };

        entries.sort_unstable_by(|a, b| a.prefix.cmp(&b.prefix).then_with(|| cmp_tail(a, b)));

        let mut keys = vec![DotKeys::default(); flat_len as usize].into_boxed_slice();
        let mut start = vec![DotKeys::default(); START_STEPS.len() + 1].into_boxed_slice();

        // Assign dense `cmp` ids and refine each contiguous `cmp` class by preceding symbols
        // (`eq_with_syms`) in one grouped pass.
        let mut cmp_id = 0u32;
        let mut next_sym_id = 0u32;
        let mut group_table: HashTable<(u32, u32)> = HashTable::new();

        let hash_prefix = |pi: u32, dot: usize| -> u64 {
            let mut h = FxHasher::default();
            for step in &prod(pi as usize).steps[..dot] {
                step.symbol().hash(&mut h);
            }
            h.finish()
        };
        let eq_prefix = |pi_a: u32, pi_b: u32, dot: usize| -> bool {
            prod(pi_a as usize).steps[..dot]
                .iter()
                .zip(&prod(pi_b as usize).steps[..dot])
                .all(|(a, b)| a.symbol() == b.symbol())
        };
        let mut write_key = |e: DotSortEntry, cmp: u32, eq_with_syms: u32| {
            let dk = DotKeys { cmp, eq_with_syms };
            let dot = e.prefix.dot as usize;
            if e.pi == 0 {
                start[dot] = dk;
            } else {
                keys[offsets[e.pi as usize - 1] as usize + dot] = dk;
            }
        };

        let mut run_start = 0;
        while run_start < entries.len() {
            let first = entries[run_start];
            let mut run_end = run_start + 1;
            while run_end < entries.len() {
                let cur = entries[run_end];
                if cur.prefix != first.prefix || cmp_tail(&first, &cur) != Ordering::Equal {
                    break;
                }
                run_end += 1;
            }

            let dot = first.prefix.dot as usize;
            if run_end - run_start == 1 || dot == 0 {
                let sym_id = next_sym_id;
                next_sym_id += 1;
                for &e in &entries[run_start..run_end] {
                    write_key(e, cmp_id, sym_id);
                }
            } else {
                group_table.clear();
                for &e in &entries[run_start..run_end] {
                    let h = hash_prefix(e.pi, dot);
                    let sym_id = match group_table.entry(
                        h,
                        |&(rep_pi, _)| eq_prefix(rep_pi, e.pi, dot),
                        |&(rep_pi, _)| hash_prefix(rep_pi, dot),
                    ) {
                        hash_table::Entry::Occupied(occ) => occ.get().1,
                        hash_table::Entry::Vacant(vac) => {
                            let id = next_sym_id;
                            next_sym_id += 1;
                            vac.insert((e.pi, id));
                            id
                        }
                    };
                    write_key(e, cmp_id, sym_id);
                }
            }

            cmp_id += 1;
            run_start = run_end;
        }

        Self {
            keys,
            offsets: offsets.into_boxed_slice(),
            start,
        }
    }

    /// The keys slice (indexed by `dot`) for a production of this grammar.
    pub fn keys_for(&self, id: u32) -> &[DotKeys] {
        if id == START_PRODUCTION_ID {
            &self.start
        } else {
            let i = id as usize;
            &self.keys[self.offsets[i] as usize..self.offsets[i + 1] as usize]
        }
    }

    pub fn start_keys(&self) -> &[DotKeys] {
        &self.start
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RankedPrec {
    None,
    Integer(i32),
    Name(u32),
}

/// Order-preserving prefix of the content tuple that [`ParseItem`]'s `Ord` observes,
/// precomputed per `(production, dot)`. Field declaration order defines the derived `Ord`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DotPrefix {
    dynamic_precedence: i32,
    requires_eof_lookahead: bool,
    steps_len: u32,
    prec: RankedPrec,
    assoc: Option<Associativity>,
    dot: u32,
    /// True if any step in `steps[..dot]` has an alias or field. Because `None < Some(_)`,
    /// items without prefix metadata sort strictly before items that have it, and on ties
    /// can skip comparing `steps[..dot]` altogether.
    has_prefix_meta: bool,
    /// `Some(steps[dot].symbol())` when `!has_prefix_meta && dot < steps_len`, else `None`.
    next_sym: Option<Symbol>,
}

#[derive(Clone, Copy)]
struct DotSortEntry {
    prefix: DotPrefix,
    /// Production slot (`0` = start production, `id + 1` = `grammar.production(id)`).
    pi: u32,
}

/// Direct-indexed 1-based lexicographical rank table for every [`StrId`] referenced
/// as an alias, field, or named precedence in `grammar.steps`.
struct StepStrRanks(Vec<u32>);

impl StepStrRanks {
    fn new(grammar: &SyntaxGrammar, str_pool: &StrPool) -> Self {
        let mut ranks = vec![0u32; str_pool.len() + 1];
        let mut used = Vec::new();
        let mut mark = |sid: StrId| {
            let slot = &mut ranks[sid.raw() as usize];
            if *slot == 0 {
                *slot = 1;
                used.push(sid);
            }
        };
        for step in &grammar.steps {
            if let Some(alias) = step.alias() {
                mark(alias.value);
            }
            if let Some(field) = step.field() {
                mark(field);
            }
            if let Precedence::Name(sid) = step.precedence() {
                mark(sid);
            }
        }
        if used.is_empty() {
            return Self(Vec::new());
        }
        used.sort_unstable_by(|&a, &b| str_pool.resolve(a).cmp(str_pool.resolve(b)));
        for (i, sid) in used.into_iter().enumerate() {
            ranks[sid.raw() as usize] = i as u32 + 1;
        }
        Self(ranks)
    }

    #[inline]
    fn rank(&self, sid: StrId) -> u32 {
        self.0[sid.raw() as usize]
    }

    #[inline]
    fn prec(&self, step: ProductionStep) -> RankedPrec {
        match step.precedence() {
            Precedence::None => RankedPrec::None,
            Precedence::Integer(n) => RankedPrec::Integer(n),
            Precedence::Name(sid) => RankedPrec::Name(self.rank(sid)),
        }
    }

    #[inline]
    fn cmp_alias(&self, a: ProductionStep, b: ProductionStep) -> Ordering {
        let key = |s: ProductionStep| s.alias().map(|al| (self.rank(al.value), al.is_named));
        key(a).cmp(&key(b))
    }

    #[inline]
    fn cmp_field(&self, a: ProductionStep, b: ProductionStep) -> Ordering {
        let key = |s: ProductionStep| s.field().map(|sid| self.rank(sid));
        key(a).cmp(&key(b))
    }

    #[inline]
    fn cmp_step_after_symbol(&self, a: ProductionStep, b: ProductionStep) -> Ordering {
        self.prec(a)
            .cmp(&self.prec(b))
            .then_with(|| a.associativity().cmp(&b.associativity()))
            .then_with(|| self.cmp_alias(a, b))
            .then_with(|| self.cmp_field(a, b))
            .then_with(|| a.reserved.cmp(&b.reserved))
    }

    #[inline]
    fn cmp_step(&self, a: ProductionStep, b: ProductionStep) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        a.symbol()
            .cmp(&b.symbol())
            .then_with(|| self.cmp_step_after_symbol(a, b))
    }

    fn cmp_tail(
        &self,
        sa: &[ProductionStep],
        sb: &[ProductionStep],
        dot: usize,
        has_prefix_meta: bool,
    ) -> Ordering {
        if has_prefix_meta {
            for (&xa, &xb) in sa[..dot].iter().zip(&sb[..dot]) {
                if xa != xb {
                    let o = self.cmp_alias(xa, xb).then_with(|| self.cmp_field(xa, xb));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
            }
        }
        let Some((&first_a, rest_a)) = sa[dot..].split_first() else {
            return Ordering::Equal;
        };
        let (&first_b, rest_b) = sb[dot..].split_first().unwrap();
        let first_ord = if first_a == first_b {
            Ordering::Equal
        } else if has_prefix_meta {
            self.cmp_step(first_a, first_b)
        } else {
            self.cmp_step_after_symbol(first_a, first_b)
        };
        if first_ord != Ordering::Equal {
            return first_ord;
        }
        for (&xa, &xb) in rest_a.iter().zip(rest_b) {
            let o = self.cmp_step(xa, xb);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }
}

/// A [`ParseItem`] represents an in-progress match of a single production in a grammar.
#[derive(Clone, Copy, Debug)]
pub struct ParseItem<'a> {
    /// The index of the parent rule within the grammar.
    pub variable_index: u32,
    /// The number of symbols that have already been matched.
    pub step_index: u32,
    /// The id of the production being matched.
    pub prod_id: u32,
    /// The `production`'s identity keys, indexed by `step_index`.
    pub keys: &'a [DotKeys],
    /// A boolean indicating whether any of the already-matched children were
    /// hidden nodes and had fields. Ordinarily, a parse item's behavior is not
    /// affected by the symbols of its preceding children; it only needs to
    /// keep track of their fields and aliases.
    ///
    /// Take for example these two items:
    ///   X -> a b • c
    ///   X -> a g • c
    ///
    /// They can be considered equivalent, for the purposes of parse table
    /// generation, because they entail the same actions. But if this flag is
    /// true, then the item's set of inherited fields may depend on the specific
    /// symbols of its preceding children.
    pub has_preceding_inherited_fields: bool,
}

/// Interned lookahead set. Index into [`LookaheadSetPool`]. Ids are canonical,
/// so id equality is equivalent to underlying [`TokenSet`] equality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct LookaheadSetId(TokenSetId);

crate::impl_u32_slice_hash!(LookaheadSetId);

impl Default for LookaheadSetId {
    fn default() -> Self {
        LookaheadSetPool::EMPTY
    }
}

/// Interner for lookahead sets, backed by flat [`TokenSets`] word slices.
pub struct LookaheadSetPool {
    indexer: SymbolIndexer,
    sets: TokenSets,
    scratch: Vec<u64>,
    union_memo: FxHashMap<(LookaheadSetId, LookaheadSetId), LookaheadSetId>,
    insert_memo: FxHashMap<(LookaheadSetId, Symbol), LookaheadSetId>,
    last_union_key: (LookaheadSetId, LookaheadSetId),
    last_union_val: LookaheadSetId,
}

impl LookaheadSetPool {
    pub const EMPTY: LookaheadSetId = LookaheadSetId(TokenSetId::ZERO);

    #[must_use]
    pub(crate) fn new(indexer: SymbolIndexer) -> Self {
        let words = indexer.token_word_count();
        let scratch = vec![0u64; words as usize];
        let mut pool = Self {
            indexer,
            sets: TokenSets::new(words),
            scratch,
            union_memo: FxHashMap::default(),
            insert_memo: FxHashMap::default(),
            last_union_key: (Self::EMPTY, Self::EMPTY),
            last_union_val: Self::EMPTY,
        };
        let empty = LookaheadSetId(pool.sets.intern(&pool.scratch));
        debug_assert_eq!(empty, Self::EMPTY);
        pool
    }

    #[inline]
    #[must_use]
    pub fn words(&self, id: LookaheadSetId) -> &[u64] {
        self.sets.get(id.0)
    }

    #[inline]
    #[must_use]
    pub fn contains(&self, id: LookaheadSetId, symbol: Symbol) -> bool {
        self.sets.contains(id.0, self.indexer.index(symbol))
    }

    #[inline]
    pub fn iter(&self, id: LookaheadSetId) -> impl Iterator<Item = Symbol> + '_ {
        let indexer = self.indexer;
        SetBitsIter::new(self.words(id)).map(move |pos| indexer.symbol(pos))
    }

    pub fn intern_token_set(&mut self, set: &TokenSet) -> LookaheadSetId {
        self.scratch.fill(0);
        for symbol in set.iter() {
            TokenSets::set_bit(&mut self.scratch, self.indexer.index(symbol));
        }
        LookaheadSetId(self.sets.intern(&self.scratch))
    }

    pub fn singleton(&mut self, symbol: Symbol) -> LookaheadSetId {
        self.insert(Self::EMPTY, symbol)
    }

    pub fn insert(&mut self, id: LookaheadSetId, symbol: Symbol) -> LookaheadSetId {
        let pos = self.indexer.index(symbol);
        if self.sets.contains(id.0, pos) {
            return id;
        }
        if let Some(&result) = self.insert_memo.get(&(id, symbol)) {
            return result;
        }
        self.scratch.copy_from_slice(self.sets.get(id.0));
        TokenSets::set_bit(&mut self.scratch, pos);
        let result = LookaheadSetId(self.sets.intern(&self.scratch));
        self.insert_memo.insert((id, symbol), result);
        result
    }

    #[inline]
    pub fn union(&mut self, left: LookaheadSetId, right: LookaheadSetId) -> LookaheadSetId {
        if left == Self::EMPTY {
            return right;
        }
        if left == right || right == Self::EMPTY {
            return left;
        }
        if (left, right) == self.last_union_key {
            return self.last_union_val;
        }
        self.union_lookup(left, right)
    }

    #[inline(never)]
    fn union_lookup(&mut self, left: LookaheadSetId, right: LookaheadSetId) -> LookaheadSetId {
        let key = (left.min(right), left.max(right));
        let result = if let Some(&result) = self.union_memo.get(&key) {
            result
        } else {
            self.union_miss(key)
        };
        self.last_union_key = (left, right);
        self.last_union_val = result;
        result
    }

    #[cold]
    #[inline(never)]
    fn union_miss(&mut self, key: (LookaheadSetId, LookaheadSetId)) -> LookaheadSetId {
        let left = self.sets.get(key.0.0);
        let right = self.sets.get(key.1.0);
        let mut eq_left = true;
        let mut eq_right = true;
        for ((dst, &l), &r) in self.scratch.iter_mut().zip(left).zip(right) {
            let u = l | r;
            *dst = u;
            eq_left &= u == l;
            eq_right &= u == r;
        }
        let result = if eq_left {
            key.0
        } else if eq_right {
            key.1
        } else {
            LookaheadSetId(self.sets.intern(&self.scratch))
        };
        self.union_memo.insert(key, result);
        result
    }
}

/// Represents a set of in-progress matches of productions in a grammar.
///
/// For each in-progress match, a set of "lookaheads" (tokens that are allowed to
/// *follow* the in-progress rule) are included. This object corresponds directly
/// to a state in the final parse table.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ParseItemSet<'a> {
    pub entries: Vec<ParseItemSetEntry<'a>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseItemSetEntry<'a> {
    pub item: ParseItem<'a>,
    pub lookaheads: LookaheadSetId,
    pub following_reserved_word_set: ReservedWordSetId,
}

pub struct ParseItemDisplay<'a>(
    pub &'a ParseItem<'a>,
    pub &'a SyntaxGrammar,
    pub &'a LexicalGrammar,
    pub &'a StrPool,
);

pub struct TokenSetDisplay<'a>(
    pub &'a TokenSet,
    pub &'a SyntaxGrammar,
    pub &'a LexicalGrammar,
    pub &'a StrPool,
);

pub struct ParseItemSetDisplay<'a>(
    pub &'a ParseItemSet<'a>,
    pub &'a SyntaxGrammar,
    pub &'a LexicalGrammar,
    pub &'a StrPool,
    pub &'a LookaheadSetPool,
);

impl<'a> ParseItem<'a> {
    #[must_use]
    pub fn start(key_map: &'a ItemKeyMap) -> Self {
        ParseItem {
            variable_index: u32::MAX,
            prod_id: START_PRODUCTION_ID,
            keys: key_map.start_keys(),
            step_index: 0,
            has_preceding_inherited_fields: false,
        }
    }

    /// The production being matched.
    #[must_use]
    pub fn production<'g>(&self, grammar: &'g SyntaxGrammar) -> ProdRef<'g> {
        if self.prod_id == START_PRODUCTION_ID {
            start_production()
        } else {
            grammar.production(self.prod_id)
        }
    }

    #[must_use]
    pub fn step(&self, grammar: &SyntaxGrammar) -> Option<ProductionStep> {
        self.production(grammar)
            .steps
            .get(self.step_index as usize)
            .copied()
    }

    #[must_use]
    pub fn symbol(&self, grammar: &SyntaxGrammar) -> Option<Symbol> {
        self.step(grammar).map(ProductionStep::symbol)
    }

    #[must_use]
    pub fn associativity(&self, grammar: &SyntaxGrammar) -> Option<Associativity> {
        self.prev_step(grammar)
            .and_then(ProductionStep::associativity)
    }

    #[must_use]
    pub fn precedence(&self, grammar: &SyntaxGrammar) -> Precedence {
        self.prev_step(grammar)
            .map_or(Precedence::None, ProductionStep::precedence)
    }

    #[must_use]
    pub fn prev_step(&self, grammar: &SyntaxGrammar) -> Option<ProductionStep> {
        if self.step_index > 0 {
            Some(self.production(grammar).steps[self.step_index as usize - 1])
        } else {
            None
        }
    }

    #[must_use]
    pub const fn is_done(&self) -> bool {
        self.step_index as usize + 1 == self.keys.len()
    }

    #[must_use]
    pub const fn is_augmented(&self) -> bool {
        self.variable_index == u32::MAX
    }

    /// Create an item like this one, but advanced by one step.
    #[must_use]
    pub const fn successor(&self) -> Self {
        ParseItem {
            variable_index: self.variable_index,
            prod_id: self.prod_id,
            keys: self.keys,
            step_index: self.step_index + 1,
            has_preceding_inherited_fields: self.has_preceding_inherited_fields,
        }
    }

    /// Create an item identical to this one, but with a different production.
    /// This is used when dynamically "inlining" certain symbols in a production.
    #[must_use]
    pub const fn substitute_production(&self, prod_id: u32, keys: &'a [DotKeys]) -> Self {
        let mut result = *self;
        result.prod_id = prod_id;
        result.keys = keys;
        result
    }

    /// This item's identity keys at the current dot.
    #[must_use]
    const fn dot_keys(&self) -> DotKeys {
        self.keys[self.step_index as usize]
    }
}

impl<'a> ParseItemSet<'a> {
    #[inline]
    pub fn insert(&mut self, item: ParseItem<'a>) -> &mut ParseItemSetEntry<'a> {
        // `entries` is sorted with no duplicates, so an item that sorts after the last entry
        // belongs at the end, which is where the binary search would put it.
        //
        // Checking the end first pays off because items mostly arrive in order: `add_actions`
        // builds each successor set by advancing a sorted closure's items past the same symbol.
        // Items are ordered by step index, then rule, then their content at the dot. Advancing
        // adds one to every step index and keeps every rule, so only items of the same rule at
        // the same step can change places.
        let index = if self.entries.last().is_none_or(|last| last.item < item) {
            self.entries.len()
        } else {
            match self.entries.binary_search_by(|e| e.item.cmp(&item)) {
                Ok(i) => return &mut self.entries[i],
                Err(i) => i,
            }
        };
        self.entries.insert(
            index,
            ParseItemSetEntry {
                item,
                lookaheads: LookaheadSetPool::EMPTY,
                following_reserved_word_set: ReservedWordSetId::default(),
            },
        );
        &mut self.entries[index]
    }
}

pub fn prec_display(prec: Precedence, str_pool: &StrPool) -> String {
    match prec {
        Precedence::None => "none".to_string(),
        Precedence::Integer(i) => i.to_string(),
        Precedence::Name(sid) => format!("'{}'", str_pool.resolve(sid)),
    }
}

impl fmt::Display for ParseItemDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        if self.0.is_augmented() {
            write!(f, "START →")?;
        } else {
            write!(
                f,
                "{} →",
                self.3
                    .resolve(self.1.variables[self.0.variable_index as usize].name)
            )?;
        }

        let production = self.0.production(self.1);
        for (i, step) in production.steps.iter().enumerate() {
            let symbol = step.symbol();
            if i == self.0.step_index as usize {
                write!(f, " •")?;
                if step.precedence() != Precedence::None
                    || step.associativity().is_some()
                    || step.reserved != 0
                {
                    write!(f, " (")?;
                    if step.precedence() != Precedence::None {
                        write!(f, " {}", prec_display(step.precedence(), self.3))?;
                    }
                    if let Some(associativity) = step.associativity() {
                        write!(f, " {associativity:?}")?;
                    }
                    if step.reserved != 0 {
                        write!(f, "reserved: {}", step.reserved)?;
                    }
                    write!(f, " )")?;
                }
            }

            write!(f, " ")?;
            match symbol.view() {
                SymbolView::Terminal(index) => {
                    let index = u32::from(index);
                    if let Some(variable) = self.2.variables.get(index as usize) {
                        write!(f, "{}", self.3.resolve(variable.name))?;
                    } else {
                        write!(f, "terminal-{index}")?;
                    }
                }
                SymbolView::External(index) => write!(
                    f,
                    "{}",
                    self.3
                        .resolve(self.1.external_tokens[usize::from(index)].name)
                )?,
                SymbolView::NonTerminal(index) => {
                    write!(
                        f,
                        "{}",
                        self.3.resolve(self.1.variables[usize::from(index)].name)
                    )?;
                }
                SymbolView::End => write!(f, "<EOF>")?,
                SymbolView::EndOfNonTerminalExtra => {
                    write!(f, "<END_OF_NONTERMINAL_EXTRA>")?;
                }
            }

            if let Some(alias) = &step.alias() {
                write!(f, "@{}", self.3.resolve(alias.value))?;
            }
        }

        if self.0.is_done() {
            write!(f, " •")?;
            if let Some(&step) = production.steps.last() {
                if let Some(associativity) = step.associativity() {
                    if step.precedence() == Precedence::None {
                        write!(f, " ({associativity:?})")?;
                    } else {
                        write!(
                            f,
                            " ({} {associativity:?})",
                            prec_display(step.precedence(), self.3)
                        )?;
                    }
                } else if step.precedence() != Precedence::None {
                    write!(f, " ({})", prec_display(step.precedence(), self.3))?;
                }
            }
        }

        Ok(())
    }
}

const fn escape_invisible(c: char) -> Option<&'static str> {
    Some(match c {
        '\n' => "\\n",
        '\r' => "\\r",
        '\t' => "\\t",
        '\0' => "\\0",
        '\\' => "\\\\",
        '\x0b' => "\\v",
        '\x0c' => "\\f",
        _ => return None,
    })
}

fn display_variable_name(source: &str) -> String {
    source
        .chars()
        .fold(String::with_capacity(source.len()), |mut acc, c| {
            if let Some(esc) = escape_invisible(c) {
                acc.push_str(esc);
            } else {
                acc.push(c);
            }
            acc
        })
}

impl fmt::Display for TokenSetDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        write!(f, "[")?;
        for (i, symbol) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }

            match symbol.view() {
                SymbolView::Terminal(index) => {
                    let index = u32::from(index);
                    if let Some(variable) = self.2.variables.get(index as usize) {
                        write!(
                            f,
                            "{}",
                            display_variable_name(self.3.resolve(variable.name))
                        )?;
                    } else {
                        write!(f, "terminal-{index}")?;
                    }
                }
                SymbolView::External(index) => write!(
                    f,
                    "{}",
                    self.3
                        .resolve(self.1.external_tokens[usize::from(index)].name)
                )?,
                SymbolView::NonTerminal(index) => write!(
                    f,
                    "{}",
                    self.3.resolve(self.1.variables[usize::from(index)].name)
                )?,
                SymbolView::End => write!(f, "<EOF>")?,
                SymbolView::EndOfNonTerminalExtra => {
                    write!(f, "<END_OF_NONTERMINAL_EXTRA>")?;
                }
            }
        }
        write!(f, "]")?;
        Ok(())
    }
}

impl fmt::Display for ParseItemSetDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        for entry in &self.0.entries {
            write!(
                f,
                "{}\t{}",
                ParseItemDisplay(&entry.item, self.1, self.2, self.3),
                TokenSetDisplay(
                    &self.4.iter(entry.lookaheads).collect(),
                    self.1,
                    self.2,
                    self.3,
                ),
            )?;
            if entry.following_reserved_word_set != ReservedWordSetId::default() {
                write!(
                    f,
                    "\treserved word set: {}",
                    entry.following_reserved_word_set
                )?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

impl Hash for ParseItem<'_> {
    fn hash<H: Hasher>(&self, hasher: &mut H) {
        hasher.write_u32(self.variable_index);
        hasher.write_u32(self.step_index);

        // The already-matched children don't play any role in the parse state for
        // this item, unless any of the following are true:
        //   * the children have fields
        //   * the children have aliases
        //   * the children are hidden and represent rules that have fields.
        // See the docs for `has_preceding_inherited_fields`.
        // Preceding symbols participate only in `eq_with_syms`.
        let keys = self.dot_keys();
        if self.has_preceding_inherited_fields {
            hasher.write_u8(1);
            hasher.write_u32(keys.eq_with_syms);
        } else {
            hasher.write_u8(0);
            hasher.write_u32(keys.cmp);
        }
    }
}

impl PartialEq for ParseItem<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        if self.variable_index != other.variable_index
            || self.step_index != other.step_index
            || self.has_preceding_inherited_fields != other.has_preceding_inherited_fields
        {
            return false;
        }

        if self.has_preceding_inherited_fields {
            self.dot_keys().eq_with_syms == other.dot_keys().eq_with_syms
        } else {
            self.dot_keys().cmp == other.dot_keys().cmp
        }
    }
}

impl Ord for ParseItem<'_> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.step_index
            .cmp(&other.step_index)
            .then_with(|| self.variable_index.cmp(&other.variable_index))
            .then_with(|| self.dot_keys().cmp.cmp(&other.dot_keys().cmp))
            .then_with(|| {
                self.has_preceding_inherited_fields
                    .cmp(&other.has_preceding_inherited_fields)
            })
            .then_with(|| {
                if self.has_preceding_inherited_fields {
                    self.dot_keys()
                        .eq_with_syms
                        .cmp(&other.dot_keys().eq_with_syms)
                } else {
                    Ordering::Equal
                }
            })
    }
}

impl PartialOrd for ParseItem<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for ParseItem<'_> {}
