use rustc_hash::FxHashMap;

use super::{
    nfa::{Nfa, NfaStateId},
    rules::{Symbol, TokenSet},
};
use crate::{
    nfa::NfaState,
    node_types::ChildType,
    rules::{
        Alias, AliasMap, Associativity, ExternalTokenIndex, NonTerminalIndex, Precedence, RuleId,
        RulePool, SymbolType, SymbolView, TerminalIndex,
    },
    strpool::StrId,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VariableType {
    Hidden,
    Auxiliary,
    Anonymous,
    Named,
}

#[derive(Clone, Copy)]
pub struct Variable {
    pub name: StrId,
    pub root: RuleId,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum PrecedenceEntry {
    Name(StrId),
    Symbol(StrId),
}

/// The parsed grammar.
#[derive(Default)]
pub struct InputGrammar {
    pub pool: RulePool,
    pub name: StrId,
    pub variables: Vec<Variable>,
    pub external_roots: Vec<RuleId>,
    pub extra_roots: Vec<RuleId>,
    pub reserved_sets: Vec<ReservedWordContext>,
    pub supertype_names: Vec<StrId>,
    pub conflict_names: Vec<Vec<StrId>>,
    pub inline_names: Vec<StrId>,
    pub word_name: Option<StrId>,
    pub precedence_orderings: Vec<Vec<PrecedenceEntry>>,
}

#[derive(Clone)]
pub struct ReservedWordContext {
    pub name: StrId,
    pub roots: Vec<RuleId>,
}

// Extracted lexical grammar

#[derive(Debug, PartialEq, Eq)]
pub struct LexicalVariable {
    pub name: StrId,
    pub kind: VariableType,
    pub implicit_precedence: i32,
    pub start_state: NfaStateId,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct LexicalGrammar {
    pub nfa: Nfa,
    pub variables: Vec<LexicalVariable>,
    pub eof_start_state: NfaStateId,
    /// Whether a token or separator has an explicit null character, which until 0.29 can also
    /// match the end of input (see [`Diagnostic::NullCharacter`](crate::Diagnostic)).
    // TODO: Remove during the 0.29 release cycle, along with its use in `TakeableTokens::new`.
    pub has_null_character: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct ProductionStep {
    pub sym_index: u32,
    pub prec_val: i32,
    pub alias: u32,
    pub field: u32,
    pub reserved: u16,
    pub flags: u8,
}

const _: () = assert!(std::mem::size_of::<ProductionStep>() == 20);

#[rustfmt::skip]
impl ProductionStep {
    // `FStep::flags` bit layout
    //     - 0-2 kind (`SymbolType`)
    //     - 3-4 precedence tag (None 00, Integer 01, Name 10)
    //     - 5-6 associativity  (None 00, Left 01, Right 10)
    //     - 7   alias `is_named`
    pub(crate) const KIND_MASK: u8    = 0b0000_0111;
    pub(crate) const PREC_INTEGER: u8 = 0b0000_1000;
    pub(crate) const PREC_NAME: u8    = 0b0001_0000;
    pub(crate) const PREC_MASK: u8    = 0b0001_1000;
    pub(crate) const ASSOC_LEFT: u8   = 0b0010_0000;
    pub(crate) const ASSOC_RIGHT: u8  = 0b0100_0000;
    pub(crate) const ASSOC_MASK: u8   = 0b0110_0000;
    pub(crate) const ALIAS_NAMED: u8  = 0b1000_0000;

    /// `FStep::reserved` sentinel, meaning no reserved word set at all. Only the augmented
    /// start production carries it, and it must never index the reserved-sets table.
    pub const NO_RESERVED_WORDS: u16 = u16::MAX;
}

impl ProductionStep {
    /// Pack a production step's components into its flat `FStep` representation.
    #[must_use]
    pub fn pack(
        symbol: Symbol,
        prec: Precedence,
        assoc: Option<Associativity>,
        alias: Option<Alias>,
        field: Option<StrId>,
        reserved: u16,
    ) -> Self {
        let (kind, sym_index) = match symbol.view() {
            SymbolView::External(index) => (SymbolType::External, index.into()),
            SymbolView::End => (SymbolType::End, 0),
            SymbolView::EndOfNonTerminalExtra => (SymbolType::EndOfNonTerminalExtra, 0),
            SymbolView::Terminal(index) => (SymbolType::Terminal, index.into()),
            SymbolView::NonTerminal(index) => (SymbolType::NonTerminal, index.into()),
        };
        let mut step = Self {
            sym_index,
            reserved,
            flags: kind as u8,
            ..Default::default()
        };
        step.set_precedence(prec);
        step.set_associativity(assoc);
        step.set_alias(alias);
        step.set_field(field);
        step
    }

    #[must_use]
    pub const fn symbol(self) -> Symbol {
        match self.flags & Self::KIND_MASK {
            0 => ExternalTokenIndex::new(self.sym_index).symbol(),
            1 => Symbol::End,
            2 => Symbol::EndOfNonTerminalExtra,
            3 => TerminalIndex::new(self.sym_index).symbol(),
            _ => NonTerminalIndex::new(self.sym_index).symbol(),
        }
    }

    #[must_use]
    pub const fn non_terminal_index(self) -> Option<NonTerminalIndex> {
        if self.flags & Self::KIND_MASK == SymbolType::NonTerminal as u8 {
            Some(NonTerminalIndex::new(self.sym_index))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn precedence(self) -> Precedence {
        match self.flags & Self::PREC_MASK {
            Self::PREC_INTEGER => Precedence::Integer(self.prec_val),
            Self::PREC_NAME => Precedence::Name(StrId::from_raw(self.prec_val as u32)),
            _ => Precedence::None,
        }
    }

    pub const fn set_precedence(&mut self, prec: Precedence) {
        let (bits, val) = match prec {
            Precedence::None => (0, 0),
            Precedence::Integer(n) => (Self::PREC_INTEGER, n),
            Precedence::Name(sid) => (Self::PREC_NAME, sid.raw() as i32),
        };
        self.prec_val = val;
        self.flags = (self.flags & !Self::PREC_MASK) | bits;
    }

    #[must_use]
    pub const fn associativity(self) -> Option<Associativity> {
        match self.flags & Self::ASSOC_MASK {
            Self::ASSOC_LEFT => Some(Associativity::Left),
            Self::ASSOC_RIGHT => Some(Associativity::Right),
            _ => None,
        }
    }

    pub const fn set_associativity(&mut self, assoc: Option<Associativity>) {
        let bits = match assoc {
            None => 0,
            Some(Associativity::Left) => Self::ASSOC_LEFT,
            Some(Associativity::Right) => Self::ASSOC_RIGHT,
        };
        self.flags = (self.flags & !Self::ASSOC_MASK) | bits;
    }

    #[must_use]
    pub fn alias(self) -> Option<Alias> {
        (self.alias != 0).then(|| Alias {
            value: StrId::from_raw(self.alias),
            is_named: self.flags & Self::ALIAS_NAMED != 0,
        })
    }

    pub fn set_alias(&mut self, alias: Option<Alias>) {
        self.alias = alias.map_or(0, |a| a.value.raw());
        self.set_alias_named(alias.is_some_and(|a| a.is_named));
    }

    pub const fn set_alias_named(&mut self, named: bool) {
        self.flags = (self.flags & !Self::ALIAS_NAMED) | if named { Self::ALIAS_NAMED } else { 0 };
    }

    #[must_use]
    pub fn field(self) -> Option<StrId> {
        (self.field != 0).then(|| StrId::from_raw(self.field))
    }

    pub fn set_field(&mut self, field: Option<StrId>) {
        self.field = field.map_or(0, StrId::raw);
    }

    pub fn child_type(&self, default_aliases: &AliasMap) -> ChildType {
        if let Some(alias) = self.alias() {
            ChildType::Aliased(alias)
        } else if let Some(alias) = default_aliases.get(&self.symbol()) {
            ChildType::Aliased(*alias)
        } else {
            ChildType::Normal(self.symbol())
        }
    }
}

// Extracted syntax grammar

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ReservedWordSetId(pub u32);

impl std::fmt::Display for ReservedWordSetId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A flattened production consisting of a step range, its dynamic precedence, and
/// whether its reduce action is gated on end-of-input lookahead.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Production {
    pub steps_start: u32,
    pub steps_len: u32,
    pub dynamic_precedence: i32,
    /// True when the production was written ending in `eof()`. The reduce
    /// action for this production is only emitted under the end-of-input
    /// lookahead, never as a shift.
    pub requires_eof_lookahead: bool,
}

impl Production {
    #[must_use]
    pub const fn step_range(self) -> std::ops::Range<usize> {
        self.steps_start as usize..(self.steps_start + self.steps_len) as usize
    }

    /// This production's contents, with its steps taken from `steps`.
    #[inline]
    #[must_use]
    pub fn contents(self, steps: &[ProductionStep]) -> ProdRef<'_> {
        ProdRef {
            steps: &steps[self.step_range()],
            dynamic_precedence: self.dynamic_precedence,
            requires_eof_lookahead: self.requires_eof_lookahead,
        }
    }
}

/// Flattened output: one backing store of steps, productions as `[start, len)`
/// ranges into it, and per-variable production ranges.
#[derive(Clone, Default)]
pub struct ProductionStore {
    pub steps: Vec<ProductionStep>,
    pub productions: Vec<Production>,
    pub var_prods: Vec<(u32, u32)>,
}

impl ProductionStore {
    /// The production at this position in [`Self::productions`].
    #[must_use]
    pub fn production(&self, id: u32) -> ProdRef<'_> {
        self.productions[id as usize].contents(&self.steps)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InlinedProductionRange {
    pub start: u32,
    pub end: u32,
}

/// Records replacement production IDs when inline rule references are expanded.
#[derive(Debug, Default)]
pub struct InlinedProductionMap {
    pub map: FxHashMap<(u32, u32), Vec<u32>>,
    /// Ranges into [`Self::fully_inlined_ids`] for original productions expanded
    /// by inlining.
    pub fully_inlined: FxHashMap<u32, InlinedProductionRange>,
    /// Final production IDs backing the ranges in [`Self::fully_inlined`].
    pub fully_inlined_ids: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxVariable {
    pub name: StrId,
    pub kind: VariableType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalToken {
    pub name: StrId,
    pub kind: VariableType,
    pub corresponding_internal_token: Option<Symbol>,
}

#[derive(Debug, Default)]
pub struct SyntaxGrammar {
    pub variables: Vec<SyntaxVariable>,
    pub extra_symbols: Vec<Symbol>,
    pub expected_conflicts: Vec<Vec<Symbol>>,
    pub external_tokens: Vec<ExternalToken>,
    pub supertype_symbols: Vec<Symbol>,
    pub variables_to_inline: Vec<Symbol>,
    pub word_token: Option<Symbol>,
    pub precedence_orderings: Vec<Vec<PrecedenceEntry>>,
    pub reserved_word_sets: Vec<TokenSet>,

    pub steps: Vec<ProductionStep>,
    pub productions: Vec<Production>,
    pub var_prods: Vec<(u32, u32)>,
}

impl SyntaxGrammar {
    #[must_use]
    pub fn production(&self, id: u32) -> ProdRef<'_> {
        self.productions[id as usize].contents(&self.steps)
    }

    /// The pooled production ids belonging to a variable
    #[must_use]
    pub fn variable_prod_ids(&self, variable_index: usize) -> std::ops::Range<u32> {
        let (start, end) = self.var_prods[variable_index];
        start..end
    }
}

/// A production's contents, with its steps borrowed from wherever they're stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProdRef<'a> {
    pub steps: &'a [ProductionStep],
    pub dynamic_precedence: i32,
    pub requires_eof_lookahead: bool,
}

impl ProdRef<'_> {
    #[must_use]
    pub fn first_symbol(&self) -> Option<Symbol> {
        self.steps.first().map(|s| s.symbol())
    }
}

impl VariableType {
    #[must_use]
    pub fn is_visible(self) -> bool {
        self == Self::Named || self == Self::Anonymous
    }
}

impl LexicalGrammar {
    pub fn variable_indices_for_nfa_states<'a>(
        &'a self,
        state_ids: &'a [NfaStateId],
    ) -> impl Iterator<Item = usize> + 'a {
        let mut prev = None;
        state_ids.iter().filter_map(move |state_id| {
            let variable_id = self.variable_index_for_nfa_state(*state_id);
            if prev == Some(variable_id) {
                None
            } else {
                prev = Some(variable_id);
                prev
            }
        })
    }

    #[must_use]
    pub fn variable_index_for_nfa_state(&self, state_id: NfaStateId) -> usize {
        // The NFA is built in reverse (accept state first, entry state last), so
        // each variable's `start_state` is the last (highest) NFA state allocated
        // for it. These values are monotonically increasing, so we can binary
        // search for the first variable whose start_state >= state_id.
        self.variables.partition_point(|v| v.start_state < state_id)
    }

    /// Whether an NFA state belongs to the end of input rather than a token. The end of input's
    /// NFA states come after every token's, up to its start state.
    #[must_use]
    pub fn is_eof_nfa_state(&self, state_id: NfaStateId) -> bool {
        let first_eof_state = self
            .variables
            .last()
            .map_or(0, |v| v.start_state.index() + 1);
        (first_eof_state..=self.eof_start_state.index()).contains(&state_id.index())
    }

    /// Whether a token can match the empty string, which is equivalent to its NFA reaching an
    /// accept state without consuming a character. `reached` is scratch space.
    pub fn token_matches_empty(&self, index: usize, reached: &mut Vec<NfaStateId>) -> bool {
        self.reaches_without_consuming(self.variables[index].start_state, reached, |state| {
            matches!(state, NfaState::Accept { .. })
        })
    }

    /// Whether the lexer can skip a separator from `start`, which is equivalent to the NFA reaching
    /// a separator's advance state without consuming a character. `reached` is scratch space.
    pub fn can_skip_separators(&self, start: NfaStateId, reached: &mut Vec<NfaStateId>) -> bool {
        self.reaches_without_consuming(start, reached, |state| {
            matches!(state, NfaState::Advance { is_sep: true, .. })
        })
    }

    /// Whether the NFA reaches a state that satisfies `found` from `start` without consuming a
    /// character. `reached` is scratch space.
    fn reaches_without_consuming(
        &self,
        start: NfaStateId,
        reached: &mut Vec<NfaStateId>,
        found: impl Fn(&NfaState) -> bool,
    ) -> bool {
        reached.clear();
        reached.push(start);
        let mut i = 0;
        while let Some(&id) = reached.get(i) {
            let state = &self.nfa.states[id.index()];
            if found(state) {
                return true;
            }
            match state {
                NfaState::Split(left, right) => {
                    for next in [left, right] {
                        if !reached.contains(next) {
                            reached.push(*next);
                        }
                    }
                }
                NfaState::Advance { .. } | NfaState::Accept { .. } | NfaState::EndOfInput => {}
            }
            i += 1;
        }
        false
    }
}

impl SyntaxVariable {
    #[must_use]
    pub fn is_auxiliary(&self) -> bool {
        self.kind == VariableType::Auxiliary
    }

    #[must_use]
    pub fn is_hidden(&self) -> bool {
        self.kind == VariableType::Hidden || self.kind == VariableType::Auxiliary
    }
}

impl InlinedProductionMap {
    pub fn discard_fully_inlined(&mut self) {
        self.fully_inlined = FxHashMap::default();
        self.fully_inlined_ids = Vec::new();
    }

    #[must_use]
    pub fn fully_inlined_prod_ids(&self, prod_id: u32) -> Option<&[u32]> {
        let range = self.fully_inlined.get(&prod_id)?;
        Some(&self.fully_inlined_ids[range.start as usize..range.end as usize])
    }

    #[must_use]
    pub fn inlined_prod_ids(&self, prod_id: u32, step_index: u32) -> Option<&[u32]> {
        self.map.get(&(prod_id, step_index)).map(Vec::as_slice)
    }
}
