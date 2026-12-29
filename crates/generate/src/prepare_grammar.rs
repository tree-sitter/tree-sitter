mod expand_repeats;
mod expand_tokens;
mod extract_default_aliases;
mod extract_tokens;
mod flatten_grammar;
mod intern_symbols;
mod pattern;
mod process_inlines;

use std::{cmp::Ordering, collections::hash_map, mem};

pub use expand_repeats::ExpandRepeatsError;
#[cfg(test)]
pub use expand_tokens::expand_tokens;
pub use expand_tokens::{
    ExpandRegexError, ExpandRuleError, ExpandTokensError, ExpandTokensProcessingError,
    NonAsciiByteClassError,
};
pub use extract_tokens::{ExtractTokensError, NonTerminalWordTokenError};
pub use flatten_grammar::FlattenGrammarError;
pub use intern_symbols::InternSymbolsError;
pub use pattern::{PatternSpan, RegexError, RegexErrorKind};
pub use process_inlines::ProcessInlinesError;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use self::{
    expand_repeats::expand_repeats, extract_default_aliases::extract_default_aliases,
    extract_tokens::extract_tokens, flatten_grammar::flatten_grammar,
    intern_symbols::intern_symbols, process_inlines::process_inlines,
};
use super::{
    Diagnostic, RedundantMergeableExternalReason,
    grammars::{InlinedProductionMap, LexicalGrammar, SyntaxGrammar},
    rules::{AliasMap, Precedence, Rule, RuleId},
    strpool::StrId,
};
use crate::{
    bitvec::BitVec,
    grammars::{InputGrammar, PrecedenceEntry, VariableType},
    nfa::NfaStateId,
    rules::{Symbol, SymbolView, TokenSet},
    strpool::StrPool,
};

pub type PrepareGrammarResult<T> = Result<T, PrepareGrammarError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
#[error(transparent)]
pub enum PrepareGrammarError {
    ValidatePrecedences(#[from] ValidatePrecedenceError),
    ValidateSingleSymbolCycles(#[from] SingleSymbolCycleError),
    ExpandRepeats(#[from] ExpandRepeatsError),
    InternSymbols(#[from] InternSymbolsError),
    ExtractTokens(#[from] ExtractTokensError),
    FlattenGrammar(#[from] FlattenGrammarError),
    ExpandTokens(#[from] ExpandTokensError),
    ProcessInlines(#[from] ProcessInlinesError),
    ValidateExtras(#[from] ValidateExtrasError),
}

pub type ValidatePrecedenceResult<T> = Result<T, ValidatePrecedenceError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
#[error(transparent)]
pub enum ValidatePrecedenceError {
    Undeclared(#[from] UndeclaredPrecedenceError),
    Ordering(#[from] ConflictingPrecedenceOrderingError),
}

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub struct SingleSymbolCycleError(pub Box<[Box<str>]>);

impl std::fmt::Display for SingleSymbolCycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Grammar contains a cycle of single-symbol alternatives: "
        )?;
        for (i, symbol) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, " -> ")?;
            }
            write!(f, "{symbol}")?;
        }
        Ok(())
    }
}

pub type ValidateExtrasResult<T> = Result<T, ValidateExtrasError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
#[error(transparent)]
pub enum ValidateExtrasError {
    EmptyString(#[from] EmptyStringExtraError),
    EofEnding(#[from] EofEndingExtraError),
}

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
#[error(
    "The extra rule `{0}` matches the empty string.

Tree-sitter does not support extras that match the empty string.
"
)]
pub struct EmptyStringExtraError(pub Box<str>);

/// A non-terminal extra that can end with `eof()`.
#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub struct EofEndingExtraError {
    /// The extra rule.
    pub extra: Box<str>,
    /// The rule that ends with `eof()`: the extra itself, or a rule that can end it.
    pub rule: Box<str>,
}

impl std::fmt::Display for EofEndingExtraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.rule == self.extra {
            write!(f, "The extra rule `{}` can end with `eof()`.", self.extra)
        } else {
            write!(
                f,
                "The extra rule `{}` can end with the rule `{}`, which can end with `eof()`.",
                self.extra, self.rule
            )
        }
    }
}

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
#[error("Undeclared precedence '{}' in rule '{}'", self.precedence, self.rule)]
pub struct UndeclaredPrecedenceError {
    pub precedence: Box<str>,
    pub rule: Box<str>,
}

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
#[error("Conflicting orderings for precedences {} and {}", self.precedence_1, self.precedence_2)]
pub struct ConflictingPrecedenceOrderingError {
    pub precedence_1: Box<str>,
    pub precedence_2: Box<str>,
}

pub struct PreparedGrammar {
    pub syntax_grammar: SyntaxGrammar,
    pub lexical_grammar: LexicalGrammar,
    pub inlines: InlinedProductionMap,
    pub default_aliases: AliasMap,
    pub str_pool: StrPool,
}

/// A token extracted from the input grammar but not yet expanded into the lexical NFA.
///
/// Token extraction creates this while `root` still points to the original rule in
/// the pool. [`PendingTokenExtraction::expand_and_commit`] passes them to `expand_tokens`
/// before committing the deferred syntax rewrites.
#[derive(Clone, Debug)]
pub struct LexicalToken {
    /// Generated for anon tokens, rule name for absorbed variables
    pub name: StrId,
    pub kind: VariableType,
    /// Pool root defining this token
    pub root: RuleId,
}

/// Transform an input grammar into separate components that are ready
/// for parse table construction.
pub fn prepare_grammar(
    mut g: InputGrammar,
    diagnostics: &mut Vec<Diagnostic>,
) -> PrepareGrammarResult<PreparedGrammar> {
    validate_precedences(&g)?;

    let interned_meta = intern_symbols(&mut g, diagnostics)?;
    let pending_tokens = extract_tokens(&mut g, &interned_meta, diagnostics)?;
    let (mut ext_meta, lexical_grammar) = pending_tokens.expand_and_commit(diagnostics)?;
    expand_repeats(&mut g, &mut ext_meta, &lexical_grammar)?;

    let (mut syntax_grammar, str_pool) = flatten_grammar(g, ext_meta)?;
    validate_single_symbol_cycles(&syntax_grammar, &str_pool)?;
    validate_extras(&syntax_grammar, &lexical_grammar, &str_pool)?;

    let default_aliases = extract_default_aliases(&mut syntax_grammar, &lexical_grammar.variables);
    let inlines = process_inlines(&mut syntax_grammar, &lexical_grammar.variables, &str_pool)?;
    validate_mergeable_externals(&syntax_grammar, &str_pool, diagnostics);

    Ok(PreparedGrammar {
        syntax_grammar,
        lexical_grammar,
        inlines,
        default_aliases,
        str_pool,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Unvisited,
    OnPath,
    Done,
}

/// Check for recursion cycles in the grammar that can cause infinite loops while parsing. A
/// cycle occurs when a non-terminal can derive itself through a chain of one or more
/// single-symbol productions (e.g., A -> A, or A -> B, B -> A).
fn validate_single_symbol_cycles(
    grammar: &SyntaxGrammar,
    str_pool: &StrPool,
) -> Result<(), SingleSymbolCycleError> {
    let var_count = grammar.variables.len();
    let mut transitions: Vec<Vec<usize>> = Vec::with_capacity(var_count);
    for &(start, end) in &grammar.var_prods {
        let mut nexts: Vec<usize> = grammar.productions[start as usize..end as usize]
            .iter()
            // Only a production containing exactly one nonterminal adds an edge.
            .filter_map(|p| match grammar.steps[p.step_range()] {
                [step] => step.non_terminal_index().map(usize::from),
                _ => None,
            })
            .collect();
        nexts.sort_unstable_by_key(|&idx| grammar.variables[idx].name);
        nexts.dedup();
        transitions.push(nexts);
    }

    let mut state = vec![VisitState::Unvisited; var_count];
    let mut path = Vec::new();
    for start in 0..var_count {
        if state[start] == VisitState::Unvisited
            && let Some(cycle_start) = get_cycle(start, &transitions, &mut state, &mut path)
        {
            let cycle_symbols = path[cycle_start..]
                .iter()
                .map(|&idx| str_pool.resolve(grammar.variables[idx].name).into())
                .collect();
            return Err(SingleSymbolCycleError(cycle_symbols));
        }
    }

    Ok(())
}

/// Perform a depth-first search to detect cycles in single state transitions.
fn get_cycle(
    current: usize,
    transitions: &[Vec<usize>],
    state: &mut [VisitState],
    path: &mut Vec<usize>,
) -> Option<usize> {
    match state[current] {
        VisitState::OnPath => {
            let first_idx = path.iter().position(|&v| v == current).unwrap();
            path.push(current);
            return Some(first_idx);
        }
        VisitState::Done => return None,
        VisitState::Unvisited => {}
    }

    state[current] = VisitState::OnPath;
    path.push(current);

    for &next in &transitions[current] {
        if let Some(cycle_start) = get_cycle(next, transitions, state, path) {
            return Some(cycle_start);
        }
    }

    path.pop();
    state[current] = VisitState::Done;
    None
}

/// Reject extras that the parser cannot handle. Parsing an extra does not change the parse state,
/// so an extra cannot:
/// - match the empty string through internal tokens and rules, or the parser could keep parsing one
///   at the same position.
/// - end with `eof()`, if it is a non-terminal. Nothing after an extra checks where it ended, so
///   the parser ends one without looking at the next token.
fn validate_extras(
    grammar: &SyntaxGrammar,
    lexical_grammar: &LexicalGrammar,
    str_pool: &StrPool,
) -> ValidateExtrasResult<()> {
    let mut empty = EmptyMatches::new(lexical_grammar, grammar);
    for symbol in &grammar.extra_symbols {
        let (matches_empty, name) = match symbol.view() {
            SymbolView::Terminal(index) => {
                let index = usize::from(index);
                (empty.token(index), lexical_grammar.variables[index].name)
            }
            SymbolView::NonTerminal(index) => {
                let index = usize::from(index);
                (empty.rule(index), grammar.variables[index].name)
            }
            // External scanners decide whether a token consumes input, so generation
            // cannot check them.
            SymbolView::External(_) => continue,
            // INVARIANT: Token extraction only resolves extras to terminals, non-terminals,
            // and external tokens.
            SymbolView::End | SymbolView::EndOfNonTerminalExtra => unreachable!(),
        };
        if matches_empty {
            Err(EmptyStringExtraError(str_pool.resolve(name).into()))?;
        }
    }

    // The rules that can end a non-terminal extra, by index. A rule without `eof()` is fine
    // wherever it ends an extra, so the walks from different extras share these.
    let mut reached = BitVec::with_capacity(grammar.var_prods.len());
    let mut stack = Vec::new();
    for extra in grammar
        .extra_symbols
        .iter()
        .filter_map(|symbol| symbol.non_terminal_index())
    {
        let extra = usize::from(extra);
        if !reached.insert(extra) {
            continue;
        }
        stack.push(extra);
        while let Some(index) = stack.pop() {
            let (start, end) = grammar.var_prods[index];
            for id in start..end {
                let production = grammar.production(id);
                if production.requires_eof_lookahead {
                    Err(EofEndingExtraError {
                        extra: str_pool.resolve(grammar.variables[extra].name).into(),
                        rule: str_pool.resolve(grammar.variables[index].name).into(),
                    })?;
                }
                // A rule in the last step ends the extra wherever this production does. A rule in
                // an earlier step ends it only where the steps after it match nothing, which takes
                // an `eof()` that this walk reaches through the last step.
                let last_rule = production
                    .steps
                    .last()
                    .and_then(|step| step.non_terminal_index());
                if let Some(next) = last_rule.map(usize::from)
                    && reached.insert(next)
                {
                    stack.push(next);
                }
            }
        }
    }
    Ok(())
}

/// Validate entries in `mergeable_externals`, emitting diagnostics for entries where:
/// - token already in `extras`, which are valid in every mergeable state anyway
/// - tokens unused in the grammar, which are only valid in the error state
fn validate_mergeable_externals(
    grammar: &SyntaxGrammar,
    str_pool: &StrPool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if !grammar.external_tokens.iter().any(|e| e.mergeable) {
        return;
    }

    let mut used = TokenSet::new();
    if let Some(word) = grammar.word_token {
        used.insert(word);
    }
    for step in &grammar.steps {
        let sym = step.symbol();
        if sym.non_terminal_index().is_none() {
            used.insert(sym);
        }
    }
    for set in &grammar.reserved_word_sets {
        used.insert_all(set);
    }

    for (i, external) in grammar.external_tokens.iter().enumerate() {
        if !external.mergeable {
            continue;
        }
        let symbol = external
            .corresponding_internal_token
            .unwrap_or_else(|| Symbol::external(i));
        let reason = if grammar.extra_symbols.contains(&symbol) {
            RedundantMergeableExternalReason::Extra
        } else if !used.contains(symbol) {
            RedundantMergeableExternalReason::Unused
        } else {
            continue;
        };
        diagnostics.push(Diagnostic::RedundantMergeableExternal {
            name: str_pool.resolve(external.name).into(),
            reason,
            source: None,
        });
    }
}

/// Which tokens and rules can match the empty string, checked as the extras reach them
struct EmptyMatches<'a> {
    lexical_grammar: &'a LexicalGrammar,
    grammar: &'a SyntaxGrammar,
    /// The NFA states reached so far while checking a token
    reached: Vec<NfaStateId>,
    /// Rules that have been checked, or are being checked
    checked_rules: BitVec,
    /// The checked rules that can match the empty string
    empty_rules: BitVec,
    /// Rules found not to match while another rule was still being checked
    provisional: Vec<u32>,
    /// How many rules are being checked
    depth: u32,
}

impl<'a> EmptyMatches<'a> {
    fn new(lexical_grammar: &'a LexicalGrammar, grammar: &'a SyntaxGrammar) -> Self {
        Self {
            lexical_grammar,
            grammar,
            reached: Vec::new(),
            checked_rules: BitVec::new(),
            empty_rules: BitVec::new(),
            provisional: Vec::new(),
            depth: 0,
        }
    }

    fn symbol(&mut self, symbol: Symbol) -> bool {
        match symbol.view() {
            SymbolView::Terminal(index) => self.token(usize::from(index)),
            SymbolView::NonTerminal(index) => self.rule(usize::from(index)),
            // External token nullability is unknown. Only reject empty matches
            // established by the internal grammar.
            SymbolView::External(_) => false,
            // INVARIANT: Flattening never leaves an `End` step in a production, and
            // `EndOfNonTerminalExtra` only appears in parse table lookaheads.
            SymbolView::End | SymbolView::EndOfNonTerminalExtra => unreachable!(),
        }
    }

    /// Whether the token can match the empty string.
    fn token(&mut self, index: usize) -> bool {
        self.lexical_grammar
            .token_matches_empty(index, &mut self.reached)
    }

    /// Whether every step of one of the rule's productions can match the empty string.
    ///
    /// A rule that's still being checked counts as not matching, which cuts cycles. If it
    /// turns out to match, answers found while it was open are dropped and rechecked.
    fn rule(&mut self, index: usize) -> bool {
        if self.checked_rules.is_empty() {
            let rules = self.grammar.var_prods.len();
            self.checked_rules.resize(rules, false);
            self.empty_rules.resize(rules, false);
        }
        if !self.checked_rules[index] {
            self.checked_rules.set(index, true);
            let since = self.provisional.len();
            self.depth += 1;
            let (start, end) = self.grammar.var_prods[index];
            let empty = self.grammar.productions[start as usize..end as usize]
                .iter()
                .any(|p| {
                    self.grammar.steps[p.step_range()]
                        .iter()
                        .all(|step| self.symbol(step.symbol()))
                });
            self.depth -= 1;
            if empty {
                self.empty_rules.set(index, true);
                // These may have only failed because this rule was still open
                for rule in self.provisional.drain(since..) {
                    self.checked_rules.set(rule as usize, false);
                }
            } else if self.depth > 0 {
                self.provisional.push(index as u32);
            }
        }
        self.empty_rules[index]
    }
}

/// Check that all of the named precedences used in the grammar are declared
/// within the `precedences` lists, and also that there are no conflicting
/// precedence orderings declared in those lists.
fn validate_precedences(grammar: &InputGrammar) -> ValidatePrecedenceResult<()> {
    let display = |e: &PrecedenceEntry| match *e {
        PrecedenceEntry::Name(sid) => format!("'{}'", grammar.pool.resolve(sid)),
        PrecedenceEntry::Symbol(sid) => format!("$.{}", grammar.pool.resolve(sid)),
    };
    let cmp = |a: PrecedenceEntry, b: PrecedenceEntry| match (a, b) {
        (PrecedenceEntry::Name(a), PrecedenceEntry::Name(b))
        | (PrecedenceEntry::Symbol(a), PrecedenceEntry::Symbol(b)) => {
            grammar.pool.resolve(a).cmp(grammar.pool.resolve(b))
        }
        (PrecedenceEntry::Name(_), PrecedenceEntry::Symbol(_)) => Ordering::Less,
        (PrecedenceEntry::Symbol(_), PrecedenceEntry::Name(_)) => Ordering::Greater,
    };

    // For any two precedence names `a` and `b`, if `a` comes before `b`
    // in some list, then it cannot come *after* `b` in any list.
    let mut pairs = FxHashMap::default();
    for list in &grammar.precedence_orderings {
        for (i, mut entry1) in list.iter().copied().enumerate() {
            for mut entry2 in list.iter().copied().skip(i + 1) {
                if entry1 == entry2 {
                    continue;
                }
                let mut ordering = Ordering::Greater;
                if cmp(entry1, entry2).is_gt() {
                    ordering = Ordering::Less;
                    mem::swap(&mut entry1, &mut entry2);
                }
                match pairs.entry((entry1, entry2)) {
                    hash_map::Entry::Vacant(e) => {
                        e.insert(ordering);
                    }
                    hash_map::Entry::Occupied(e) => {
                        if e.get() != &ordering {
                            Err(ConflictingPrecedenceOrderingError {
                                precedence_1: display(&entry1).into(),
                                precedence_2: display(&entry2).into(),
                            })?;
                        }
                    }
                }
            }
        }
    }

    let precedence_names = grammar
        .precedence_orderings
        .iter()
        .flatten()
        .filter_map(|p| match *p {
            PrecedenceEntry::Name(sid) => Some(sid),
            PrecedenceEntry::Symbol(_) => None,
        })
        .collect::<FxHashSet<_>>();

    let mut stack = Vec::new();
    for variable in &grammar.variables {
        stack.clear();
        stack.push(variable.root);
        while let Some(id) = stack.pop() {
            match grammar.pool.node(id) {
                Rule::Repeat(inner) => stack.push(inner),
                Rule::Seq(range) | Rule::Choice(range) => {
                    stack.extend_from_slice(grammar.pool.child_slice(range));
                }
                Rule::Metadata { params, rule } => {
                    if let Precedence::Name(sid) = grammar.pool.params(params).precedence
                        && !precedence_names.contains(&sid)
                    {
                        Err(UndeclaredPrecedenceError {
                            precedence: grammar.pool.resolve(sid).to_string().into(),
                            rule: grammar.pool.resolve(variable.name).to_string().into(),
                        })?;
                    }
                    stack.push(rule);
                }
                _ => {}
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        grammars::{ProductionStep, Variable, VariableType},
        rules::{RuleId, RulePool, Symbol},
    };

    #[test]
    fn test_validate_precedences_with_undeclared_precedences() {
        let mut pool = RulePool::default();

        // v1: seq(prec_left('b', "w"), prec('c', "x"))
        let v1 = {
            let w = leaf(&mut pool, "w");
            let left = prec_left(&mut pool, "b", w);
            let x = leaf(&mut pool, "x");
            let right = prec(&mut pool, "c", x);
            pool.seq(&[left, right])
        };
        // v2: repeat(choice(prec_left('omg', "y"), prec('c', "z")))
        let v2 = {
            let y = leaf(&mut pool, "y");
            let left = prec_left(&mut pool, "omg", y);
            let z = leaf(&mut pool, "z");
            let right = prec(&mut pool, "c", z);
            let choice = pool.choice(&[left, right]);
            pool.repeat(choice)
        };
        let v1_name = pool.intern("v1");
        let v2_name = pool.intern("v2");
        let precedence_orderings = vec![
            vec![name_entry(&mut pool, "a"), name_entry(&mut pool, "b")],
            vec![
                name_entry(&mut pool, "b"),
                name_entry(&mut pool, "c"),
                name_entry(&mut pool, "d"),
            ],
        ];

        let grammar = InputGrammar {
            variables: vec![
                Variable {
                    name: v1_name,
                    root: v1,
                },
                Variable {
                    name: v2_name,
                    root: v2,
                },
            ],
            precedence_orderings,
            pool,
            ..Default::default()
        };

        assert_eq!(
            validate_precedences(&grammar).unwrap_err(),
            ValidatePrecedenceError::Undeclared(UndeclaredPrecedenceError {
                precedence: "omg".to_string().into(),
                rule: "v2".to_string().into()
            })
        );
    }

    #[test]
    fn test_validate_precedences_with_conflicting_order() {
        let mut pool = RulePool::default();
        let precedence_orderings = vec![
            vec![name_entry(&mut pool, "a"), name_entry(&mut pool, "b")],
            vec![
                name_entry(&mut pool, "b"),
                name_entry(&mut pool, "c"),
                name_entry(&mut pool, "a"),
            ],
        ];
        let grammar = InputGrammar {
            pool,
            precedence_orderings,
            ..Default::default()
        };

        assert_eq!(
            validate_precedences(&grammar).unwrap_err(),
            ValidatePrecedenceError::Ordering(ConflictingPrecedenceOrderingError {
                precedence_1: "'a'".to_string().into(),
                precedence_2: "'b'".to_string().into()
            })
        );
    }

    #[test]
    fn test_validate_single_symbol_cycles() {
        // a -> b -> a
        let case1 = build_grammar(|p| {
            let b_ref = named(p, "b");
            let x = leaf(p, "x");
            let a = p.choice(&[b_ref, x]);
            let a_ref = named(p, "a");
            let b = p.prec(Precedence::Integer(1), a_ref);
            vec![
                Variable {
                    name: p.intern("a"),
                    root: a,
                },
                Variable {
                    name: p.intern("b"),
                    root: b,
                },
            ]
        });
        // ia -> a
        let case2 = build_grammar(|p| {
            let a = named(p, "a");
            vec![Variable {
                name: p.intern("a"),
                root: a,
            }]
        });
        // b -> c -> d -> b, entered from a non-cycle start rule.
        let case3 = build_grammar(|p| {
            let x = leaf(p, "x");
            let c_ref = named(p, "c");
            let d_ref = named(p, "d");
            let b_ref = named(p, "b");
            vec![
                Variable {
                    name: p.intern("a"),
                    root: x,
                },
                Variable {
                    name: p.intern("b"),
                    root: c_ref,
                },
                Variable {
                    name: p.intern("c"),
                    root: d_ref,
                },
                Variable {
                    name: p.intern("d"),
                    root: b_ref,
                },
            ]
        });
        // b -> c -> b, through `seq(optional('|'), $.b, repeat(seq('|', $.b)))`
        let case4 = build_grammar(|p| {
            let a = {
                let b = named(p, "b");
                let assign = leaf(p, ":=");
                p.seq(&[b, assign])
            };
            let b = {
                let x = leaf(p, "x");
                let c = named(p, "c");
                p.choice(&[x, c])
            };
            let c = {
                let pipe = leaf(p, "|");
                let blank = p.blank();
                let leading_pipe = p.choice(&[pipe, blank]);
                let b = named(p, "b");
                let rest = {
                    let pipe = leaf(p, "|");
                    let b = named(p, "b");
                    let item = p.seq(&[pipe, b]);
                    let items = p.repeat(item);
                    let blank = p.blank();
                    p.choice(&[items, blank])
                };
                p.seq(&[leading_pipe, b, rest])
            };
            vec![
                Variable {
                    name: p.intern("a"),
                    root: a,
                },
                Variable {
                    name: p.intern("b"),
                    root: b,
                },
                Variable {
                    name: p.intern("c"),
                    root: c,
                },
            ]
        });

        let err1 = SingleSymbolCycleError(["a".into(), "b".into(), "a".into()].into());
        let err2 = SingleSymbolCycleError(["a".into(), "a".into()].into());
        let err3 = SingleSymbolCycleError(["b".into(), "c".into(), "d".into(), "b".into()].into());
        let err4 = SingleSymbolCycleError(["b".into(), "c".into(), "b".into()].into());

        for (g, expected) in [(case1, err1), (case2, err2), (case3, err3), (case4, err4)] {
            assert_eq!(
                prepare_grammar(g, &mut Vec::new()).err().unwrap(),
                PrepareGrammarError::from(expected)
            );
        }
    }

    #[test]
    fn test_validate_extras() {
        // `source: 'a'` followed by `rules`, with `comment` as the only extra
        fn grammar(
            rules: impl FnOnce(&mut RulePool) -> Vec<(&'static str, RuleId)>,
        ) -> InputGrammar {
            let mut grammar = build_grammar(|p| {
                let source = leaf(p, "a");
                let rules = rules(p);
                std::iter::once(("source", source))
                    .chain(rules)
                    .map(|(name, root)| Variable {
                        name: p.intern(name),
                        root,
                    })
                    .collect()
            });
            let extra = named(&mut grammar.pool, "comment");
            grammar.extra_roots.push(extra);
            grammar
        }

        for (grammar, matches_empty) in [
            // A token
            (grammar(|p| vec![("comment", pattern(p, ".*"))]), true),
            // A non-terminal whose only step is a token
            (
                grammar(|p| {
                    let content = pattern(p, ".*");
                    vec![("comment", p.seq(&[content]))]
                }),
                true,
            ),
            // A non-terminal with an empty production
            (
                grammar(|p| {
                    let hash = leaf(p, "#");
                    let content = pattern(p, ".*");
                    let comment = p.seq(&[hash, content]);
                    let blank = p.blank();
                    vec![("comment", p.choice(&[comment, blank]))]
                }),
                true,
            ),
            // A non-terminal that matches it through another one
            (
                grammar(|p| {
                    let comment = {
                        let hashes = pattern(p, "#*");
                        let body = named(p, "_body");
                        p.seq(&[hashes, body])
                    };
                    let content = pattern(p, ".*");
                    vec![("comment", comment), ("_body", p.seq(&[content]))]
                }),
                true,
            ),
            // A non-terminal that matches it through rules that reach each other
            (
                grammar(|p| {
                    let comment = {
                        let hashes = pattern(p, "#*");
                        let a = named(p, "a");
                        let b = named(p, "b");
                        let bangs = pattern(p, "!*");
                        p.seq(&[hashes, a, b, bangs])
                    };
                    let a = {
                        let b = named(p, "b");
                        let xs = pattern(p, "x*");
                        let b_xs = p.seq(&[b, xs]);
                        let zs = pattern(p, "z*");
                        p.choice(&[b_xs, zs])
                    };
                    let b = {
                        let a = named(p, "a");
                        let ws = pattern(p, "w*");
                        p.seq(&[a, ws])
                    };
                    vec![("comment", comment), ("a", a), ("b", b)]
                }),
                true,
            ),
            // A nullable first token is safe when a later step consumes input
            (
                grammar(|p| {
                    let hashes = pattern(p, "#*");
                    let hash = leaf(p, "#");
                    vec![("comment", p.seq(&[hashes, hash]))]
                }),
                false,
            ),
            // These have to consume the `#`
            (
                grammar(|p| {
                    let hash = leaf(p, "#");
                    let content = pattern(p, ".*");
                    let comment = p.seq(&[hash, content]);
                    vec![("comment", p.token(comment))]
                }),
                false,
            ),
            (
                grammar(|p| {
                    let hash = leaf(p, "#");
                    let content = pattern(p, ".*");
                    vec![("comment", p.seq(&[hash, content]))]
                }),
                false,
            ),
        ] {
            assert_eq!(
                prepare_grammar(grammar, &mut Vec::new()).err(),
                matches_empty.then(|| PrepareGrammarError::ValidateExtras(
                    ValidateExtrasError::EmptyString(EmptyStringExtraError("comment".into()))
                ))
            );
        }
    }

    #[test]
    fn test_validate_extras_with_shared_nullable_rules() {
        let mut grammar = build_grammar(|p| {
            let source = leaf(p, "a");
            let first = {
                let hashes = pattern(p, "#*");
                let a = named(p, "a");
                let bang = leaf(p, "!");
                p.seq(&[hashes, a, bang])
            };
            let second = {
                let ats = pattern(p, "@*");
                let b = named(p, "b");
                p.seq(&[ats, b])
            };
            let a = {
                let b = named(p, "b");
                let xs = pattern(p, "x*");
                let b_xs = p.seq(&[b, xs]);
                let zs = pattern(p, "z*");
                p.choice(&[b_xs, zs])
            };
            let b = {
                let a = named(p, "a");
                let ws = pattern(p, "w*");
                p.seq(&[a, ws])
            };
            [
                ("source", source),
                ("first", first),
                ("second", second),
                ("a", a),
                ("b", b),
            ]
            .into_iter()
            .map(|(name, root)| Variable {
                name: p.intern(name),
                root,
            })
            .collect()
        });
        for name in ["first", "second"] {
            let extra = named(&mut grammar.pool, name);
            grammar.extra_roots.push(extra);
        }

        // Checking the first extra reaches the nullable cycle, but its `!` makes it safe.
        // The same memo must still identify the second extra as nullable.
        assert_eq!(
            prepare_grammar(grammar, &mut Vec::new()).err(),
            Some(PrepareGrammarError::ValidateExtras(
                ValidateExtrasError::EmptyString(EmptyStringExtraError("second".into()))
            ))
        );
    }

    #[test]
    fn test_nullable_syntactic_tokens_and_anonymous_extras() {
        let mut grammar = build_grammar(|p| {
            let quote = leaf(p, "\"");
            let content = pattern(p, "[^\"]*");
            let source = p.seq(&[quote, content, quote]);
            vec![Variable {
                name: p.intern("source"),
                root: source,
            }]
        });
        let whitespace = pattern(&mut grammar.pool, "\\s*");
        grammar.extra_roots.push(whitespace);

        // Both tokens can match empty, but neither is shifted as an extra symbol.
        assert!(prepare_grammar(grammar, &mut Vec::new()).is_ok());
    }

    #[test]
    fn test_repeats_that_match_the_empty_string() {
        // `rules`, with `ext` as an external token
        fn grammar(
            rules: impl FnOnce(&mut RulePool) -> Vec<(&'static str, RuleId)>,
        ) -> InputGrammar {
            let mut grammar = build_grammar(|p| {
                rules(p)
                    .into_iter()
                    .map(|(name, root)| Variable {
                        name: p.intern(name),
                        root,
                    })
                    .collect()
            });
            let ext = named(&mut grammar.pool, "ext");
            grammar.external_roots.push(ext);
            grammar
        }

        for (grammar, rejected_rule) in [
            // A token that can match the empty string
            (
                grammar(|p| {
                    let token = pattern(p, "a?");
                    let repeat = p.repeat(token);
                    let end = leaf(p, "end");
                    vec![("source", p.seq(&[repeat, end]))]
                }),
                Some("source"),
            ),
            // Blanks alone
            (
                grammar(|p| {
                    let b = leaf(p, "b");
                    let blank = p.blank();
                    let optional_b = p.choice(&[b, blank]);
                    let repeat = p.repeat(optional_b);
                    let end = leaf(p, "end");
                    vec![("source", p.seq(&[repeat, end]))]
                }),
                Some("source"),
            ),
            // A rule whose other steps can match nothing
            (
                grammar(|p| {
                    let source = {
                        let h = named(p, "h");
                        let repeat = p.repeat(h);
                        let end = leaf(p, "end");
                        p.seq(&[repeat, end])
                    };
                    let h = {
                        let b = leaf(p, "b");
                        let blank = p.blank();
                        let optional_b = p.choice(&[b, blank]);
                        let token = pattern(p, "a*");
                        p.seq(&[optional_b, token])
                    };
                    vec![("source", source), ("h", h)]
                }),
                Some("source"),
            ),
            // A hidden rule that is a repetition, which becomes its own repetition rule
            (
                grammar(|p| {
                    let source = {
                        let h = named(p, "_h");
                        let end = leaf(p, "end");
                        p.seq(&[h, end])
                    };
                    let token = pattern(p, "a?");
                    vec![("source", source), ("_h", p.repeat(token))]
                }),
                Some("_h"),
            ),
            // A later step consumes input
            (
                grammar(|p| {
                    let token = pattern(p, "a*");
                    let b = leaf(p, "b");
                    let content = p.seq(&[token, b]);
                    vec![("source", p.repeat(content))]
                }),
                None,
            ),
            // Whether the external token consumes input is up to its scanner
            (
                grammar(|p| {
                    let ext = named(p, "ext");
                    let token = pattern(p, "a*");
                    let content = p.seq(&[ext, token]);
                    vec![("source", p.repeat(content))]
                }),
                None,
            ),
        ] {
            assert_eq!(
                prepare_grammar(grammar, &mut Vec::new()).err(),
                rejected_rule.map(|rule| PrepareGrammarError::ExpandRepeats(
                    ExpandRepeatsError::EmptyString(rule.into())
                ))
            );
        }
    }

    #[test]
    fn test_token_body_shared_with_syntax() {
        let grammar = build_grammar(|p| {
            let a = leaf(p, "a");
            let b = leaf(p, "b");
            let shared = p.seq(&[a, b]);
            let token = p.token(shared);
            let program = {
                let t = named(p, "t");
                let x = named(p, "x");
                p.seq(&[t, x])
            };

            vec![
                Variable {
                    name: p.intern("program"),
                    root: program,
                },
                Variable {
                    name: p.intern("t"),
                    root: token,
                },
                Variable {
                    name: p.intern("x"),
                    root: shared,
                },
            ]
        });

        let prepared = prepare_grammar(grammar, &mut Vec::new()).unwrap();

        let syntax_variables = prepared
            .syntax_grammar
            .variables
            .iter()
            .map(|variable| (prepared.str_pool.resolve(variable.name), variable.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            syntax_variables,
            [("program", VariableType::Named), ("x", VariableType::Named),]
        );

        let lexical_variables = prepared
            .lexical_grammar
            .variables
            .iter()
            .map(|variable| {
                (
                    prepared.str_pool.resolve(variable.name),
                    variable.kind,
                    variable.implicit_precedence,
                    variable.start_state.index(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lexical_variables,
            [
                ("t", VariableType::Named, 0, 2),
                ("a", VariableType::Anonymous, 2, 4),
                ("b", VariableType::Anonymous, 2, 6),
            ]
        );
    }

    #[test]
    fn test_token_body_shared_with_syntax_reversed() {
        let grammar = build_grammar(|p| {
            let a = leaf(p, "a");
            let b = leaf(p, "b");
            let shared = p.seq(&[a, b]);
            let token = p.token(shared);
            let program = {
                let x = named(p, "x");
                let t = named(p, "t");
                p.seq(&[x, t])
            };

            vec![
                Variable {
                    name: p.intern("program"),
                    root: program,
                },
                Variable {
                    name: p.intern("x"),
                    root: shared,
                },
                Variable {
                    name: p.intern("t"),
                    root: token,
                },
            ]
        });

        let prepared = prepare_grammar(grammar, &mut Vec::new()).unwrap();

        let syntax_variables = prepared
            .syntax_grammar
            .variables
            .iter()
            .map(|variable| (prepared.str_pool.resolve(variable.name), variable.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            syntax_variables,
            [("program", VariableType::Named), ("x", VariableType::Named),]
        );

        let lexical_variables = prepared
            .lexical_grammar
            .variables
            .iter()
            .map(|variable| {
                (
                    prepared.str_pool.resolve(variable.name),
                    variable.kind,
                    variable.implicit_precedence,
                    variable.start_state.index(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lexical_variables,
            [
                ("a", VariableType::Anonymous, 2, 1),
                ("b", VariableType::Anonymous, 2, 3),
                ("t", VariableType::Named, 0, 6),
            ]
        );
    }

    #[test]
    fn test_separator_body_shared_with_syntax() {
        let mut pool = RulePool::default();
        let a = leaf(&mut pool, "a");
        let b = leaf(&mut pool, "b");
        let shared = pool.seq(&[a, b]);
        let program = pool.intern("program");

        let grammar = InputGrammar {
            variables: vec![Variable {
                name: program,
                root: shared,
            }],
            extra_roots: vec![shared],
            pool,
            ..Default::default()
        };

        let prepared = prepare_grammar(grammar, &mut Vec::new()).unwrap();

        let syntax_variables = prepared
            .syntax_grammar
            .variables
            .iter()
            .map(|variable| (prepared.str_pool.resolve(variable.name), variable.kind))
            .collect::<Vec<_>>();
        assert_eq!(syntax_variables, [("program", VariableType::Named)]);

        let lexical_variables = prepared
            .lexical_grammar
            .variables
            .iter()
            .map(|variable| {
                (
                    prepared.str_pool.resolve(variable.name),
                    variable.kind,
                    variable.implicit_precedence,
                    variable.start_state.index(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lexical_variables,
            [
                ("a", VariableType::Anonymous, 2, 5),
                ("b", VariableType::Anonymous, 2, 11),
            ]
        );

        assert_eq!(prepared.syntax_grammar.extra_symbols, [] as [Symbol; 0]);
    }

    #[test]
    fn test_shared_extra_symbol_is_renumbered_once() {
        let mut pool = RulePool::default();

        let target_ref = named(&mut pool, "target");
        let program = {
            let kw = named(&mut pool, "kw");
            let keep = named(&mut pool, "keep");
            pool.seq(&[kw, keep, target_ref])
        };
        let kw = leaf(&mut pool, "keyword");
        let keep = {
            let k = leaf(&mut pool, "k");
            let e = leaf(&mut pool, "e");
            pool.seq(&[k, e])
        };
        let target = {
            let t = leaf(&mut pool, "t");
            let g = leaf(&mut pool, "g");
            pool.seq(&[t, g])
        };

        let grammar = InputGrammar {
            variables: vec![
                Variable {
                    name: pool.intern("program"),
                    root: program,
                },
                Variable {
                    name: pool.intern("kw"),
                    root: kw,
                },
                Variable {
                    name: pool.intern("keep"),
                    root: keep,
                },
                Variable {
                    name: pool.intern("target"),
                    root: target,
                },
            ],
            extra_roots: vec![target_ref],
            pool,
            ..Default::default()
        };

        let prepared = prepare_grammar(grammar, &mut Vec::new()).unwrap();

        let syntax_variables = prepared
            .syntax_grammar
            .variables
            .iter()
            .map(|variable| (prepared.str_pool.resolve(variable.name), variable.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            syntax_variables,
            [
                ("program", VariableType::Named),
                ("keep", VariableType::Named),
                ("target", VariableType::Named),
            ]
        );

        let lexical_variables = prepared
            .lexical_grammar
            .variables
            .iter()
            .map(|variable| {
                (
                    prepared.str_pool.resolve(variable.name),
                    variable.kind,
                    variable.implicit_precedence,
                    variable.start_state.index(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lexical_variables,
            [
                ("kw", VariableType::Named, 2, 7),
                ("k", VariableType::Anonymous, 2, 9),
                ("e", VariableType::Anonymous, 2, 11),
                ("t", VariableType::Anonymous, 2, 13),
                ("g", VariableType::Anonymous, 2, 15),
            ]
        );

        assert_eq!(
            prepared.syntax_grammar.extra_symbols,
            [Symbol::non_terminal(2)]
        );
    }

    #[test]
    fn test_shared_syntax_subtree_is_renumbered_once() {
        let grammar = build_grammar(|p| {
            let pair = {
                let thing = named(p, "thing");
                let dash = leaf(p, "-");
                p.seq(&[thing, dash])
            };
            let item_b = {
                let semicolon = leaf(p, ";");
                p.seq(&[pair, semicolon])
            };
            let program = {
                let kw = named(p, "kw");
                let item_a = named(p, "item_a");
                let item_b = named(p, "item_b");
                p.seq(&[kw, item_a, item_b])
            };
            let kw = leaf(p, "keyword");
            let thing = {
                let t = leaf(p, "t");
                let u = leaf(p, "u");
                p.seq(&[t, u])
            };

            vec![
                Variable {
                    name: p.intern("program"),
                    root: program,
                },
                Variable {
                    name: p.intern("kw"),
                    root: kw,
                },
                Variable {
                    name: p.intern("item_a"),
                    root: pair,
                },
                Variable {
                    name: p.intern("item_b"),
                    root: item_b,
                },
                Variable {
                    name: p.intern("thing"),
                    root: thing,
                },
            ]
        });

        let prepared = prepare_grammar(grammar, &mut Vec::new()).unwrap();

        let expected_steps = [
            ProductionStep::pack(
                Symbol::non_terminal(3),
                Precedence::None,
                None,
                None,
                None,
                0,
            ),
            ProductionStep::pack(Symbol::terminal(1), Precedence::None, None, None, None, 0),
        ];

        let production_ids = prepared.syntax_grammar.variable_prod_ids(1);
        assert_eq!(production_ids.len(), 1);

        let production = prepared.syntax_grammar.production(production_ids.start);
        assert_eq!(production.steps, expected_steps);
        assert_eq!(production.dynamic_precedence, 0);
    }

    fn named(pool: &mut RulePool, name: &str) -> RuleId {
        let id = pool.intern(name);
        pool.named_symbol(id)
    }
    fn leaf(pool: &mut RulePool, s: &str) -> RuleId {
        let id = pool.intern(s);
        pool.string(id)
    }
    fn pattern(pool: &mut RulePool, value: &str) -> RuleId {
        let value = pool.intern(value);
        let flags = pool.intern("");
        pool.pattern(value, flags)
    }
    fn prec(pool: &mut RulePool, name: &str, content: RuleId) -> RuleId {
        let p = Precedence::Name(pool.intern(name));
        pool.prec(p, content)
    }
    fn prec_left(pool: &mut RulePool, name: &str, content: RuleId) -> RuleId {
        let p = Precedence::Name(pool.intern(name));
        pool.prec_left(p, content)
    }
    fn name_entry(pool: &mut RulePool, name: &str) -> PrecedenceEntry {
        PrecedenceEntry::Name(pool.intern(name))
    }

    fn build_grammar(build: impl FnOnce(&mut RulePool) -> Vec<Variable>) -> InputGrammar {
        let mut pool = RulePool::default();
        let variables = build(&mut pool);
        InputGrammar {
            pool,
            variables,
            ..Default::default()
        }
    }
}
