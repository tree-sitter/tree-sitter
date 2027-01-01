use regex_syntax::hir::{Class, Hir, HirKind};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    Diagnostic, NullCharacterLocation, NullCharacterSource,
    grammars::{LexicalGrammar, LexicalVariable, VariableType},
    nfa::{CharacterSet, CharacterSetId, Nfa, NfaState, NfaStateId},
    prepare_grammar::{
        LexicalToken,
        pattern::{self, RegexError},
    },
    rules::{Precedence, Rule, RuleId, RulePool, Symbol},
};

struct NfaBuilder {
    nfa: Nfa,
    is_sep: bool,
    /// Set while expanding a pattern when it has an explicit null character: a literal, or a class
    /// with nothing else.
    // TODO: Remove during the 0.29 release cycle, when the null character stops matching the end
    // of input: remove these, everything that sets them, and the warning in `expand_tokens`.
    pattern_matches_null: bool,
    /// The first string or pattern expanded since this was last cleared that has an explicit null
    /// character.
    null_rule: Option<RuleId>,
    precedence_stack: Vec<i32>,
    char_set_scratch: CharacterSet,
}

pub type ExpandTokensResult<T> = Result<T, ExpandTokensError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExpandTokensError {
    #[error(
        "The rule `{0}` matches the empty string.
Tree-sitter does not support syntactic rules that match the empty string
unless they are used only as the grammar's start rule.
"
    )]
    EmptyString(Box<str>),
    #[error(transparent)]
    Processing(ExpandTokensProcessingError),
    #[error("Error processing `extras`: {0}")]
    ExpandRule(ExpandRuleError),
}

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExpandTokensProcessingError {
    pub rule: Box<str>,
    pub error: ExpandRuleError,
}

impl std::fmt::Display for ExpandTokensProcessingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Error processing rule {}: {}", self.rule, self.error)
    }
}

fn get_implicit_precedence(pool: &RulePool, root: RuleId) -> i32 {
    let mut id = root;
    let mut boost = 0;
    loop {
        match pool.node(id) {
            Rule::String(_) => return 2 + boost,
            Rule::Metadata { params, rule } => {
                if pool.params(params).is_main_token {
                    boost += 1;
                }
                id = rule;
            }
            _ => return boost,
        }
    }
}

fn get_completion_precedence(pool: &RulePool, id: RuleId) -> i32 {
    if let Rule::Metadata { params, .. } = pool.node(id)
        && let Precedence::Integer(p) = pool.params(params).precedence
    {
        return p;
    }
    0
}

pub fn expand_tokens(
    pool: &mut RulePool,
    lexical_variables: &[LexicalToken],
    separator_roots: &[RuleId],
    diagnostics: &mut Vec<Diagnostic>,
) -> ExpandTokensResult<LexicalGrammar> {
    let mut builder = NfaBuilder {
        nfa: Nfa::new(),
        is_sep: true,
        pattern_matches_null: false,
        null_rule: None,
        precedence_stack: vec![0],
        char_set_scratch: CharacterSet::empty(),
    };
    let mut separators_null_rule = None;
    let mut has_null_character = false;
    let separator_root = build_separator(pool, separator_roots);

    let mut variables = Vec::with_capacity(lexical_variables.len());
    for (i, variable) in lexical_variables.iter().enumerate() {
        if pool.subtree_matches_empty_str(variable.root) {
            Err(ExpandTokensError::EmptyString(
                pool.resolve(variable.name).to_string().into(),
            ))?;
        }
        let is_immediate_token = match pool.node(variable.root) {
            Rule::Metadata { params, .. } => pool.params(params).is_main_token,
            _ => false,
        };

        builder.is_sep = false;
        builder.nfa.states.push(NfaState::Accept {
            variable_index: i,
            precedence: get_completion_precedence(pool, variable.root),
        });
        let last_state_id = builder.nfa.last_state_id();
        builder
            .expand_rule(pool, variable.root, last_state_id)
            .map_err(|e| {
                ExpandTokensError::Processing(ExpandTokensProcessingError {
                    rule: pool.resolve(variable.name).to_string().into(),
                    error: e,
                })
            })?;
        // TODO: Remove during the 0.29 release cycle, when the null character stops matching the
        // end of input, along with the `diagnostics` parameter.
        let null_rule = builder.null_rule.take();
        if let Some(rule) = null_rule {
            has_null_character = true;
            let location = if variable.kind == VariableType::Anonymous {
                None
            } else {
                Some(NullCharacterLocation::Rule(
                    pool.resolve(variable.name).into(),
                ))
            };
            diagnostics.push(null_character(pool, rule, location));
        }

        if !is_immediate_token {
            builder.is_sep = true;
            let last_state_id = builder.nfa.last_state_id();
            builder
                .expand_rule(pool, separator_root, last_state_id)
                .map_err(ExpandTokensError::ExpandRule)?;
            // The separators are expanded again for every token, so this keeps the first.
            let null_rule = builder.null_rule.take();
            separators_null_rule = separators_null_rule.or(null_rule);
        }

        variables.push(LexicalVariable {
            name: variable.name,
            kind: variable.kind,
            implicit_precedence: get_implicit_precedence(pool, variable.root),
            start_state: builder.nfa.last_state_id(),
        });
    }

    // The end of input gets its own start state too, so that the lexer can always skip
    // separators before it.
    builder.nfa.states.push(NfaState::EndOfInput);
    let end_of_input = builder.nfa.last_state_id();
    builder.is_sep = true;
    builder
        .expand_rule(pool, separator_root, end_of_input)
        .map_err(ExpandTokensError::ExpandRule)?;
    let null_rule = builder.null_rule.take();
    separators_null_rule = separators_null_rule.or(null_rule);
    let eof_start_state = builder.nfa.last_state_id();

    // TODO: Remove during the 0.29 release cycle, when the null character stops matching the end
    // of input.
    if let Some(rule) = separators_null_rule {
        has_null_character = true;
        diagnostics.push(null_character(
            pool,
            rule,
            Some(NullCharacterLocation::Extras),
        ));
    }

    Ok(LexicalGrammar {
        nfa: builder.nfa,
        variables,
        eof_start_state,
        has_null_character,
    })
}

/// Names a string or pattern with an explicit null character, as written in the grammar.
fn null_character(
    pool: &RulePool,
    rule: RuleId,
    location: Option<NullCharacterLocation>,
) -> Diagnostic {
    let source = match pool.node(rule) {
        Rule::String(s) => {
            NullCharacterSource::String(pool.resolve(s).escape_debug().to_string().into())
        }
        Rule::Pattern(source, _) => {
            NullCharacterSource::Pattern(pool.resolve(source).replace('\0', "\\0").into())
        }
        _ => unreachable!(),
    };
    Diagnostic::NullCharacter {
        kind: source,
        location,
        source: None,
    }
}

fn build_separator(pool: &mut RulePool, separator_roots: &[RuleId]) -> RuleId {
    let blank = pool.push_node(Rule::Blank);
    if separator_roots.is_empty() {
        return blank;
    }
    let mut roots = Vec::with_capacity(separator_roots.len() + 1);
    roots.extend_from_slice(separator_roots);
    roots.push(blank);
    let choice = pool.choice(&roots);
    pool.push_node(Rule::Repeat(choice))
}

pub type ExpandRuleResult<T> = Result<T, ExpandRuleError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExpandRuleError {
    #[error("unexpected symbol {0:?}")]
    UnexpectedSymbol(Symbol),
    #[error("unexpected reserved-word context {0}")]
    UnexpectedReserved(Box<str>),
    #[error(
        "`eof()` cannot be used inside a token. \
        A lexical rule cannot check for end of input, \
        so use `eof()` only at the end of a syntactic rule."
    )]
    UnexpectedEof,
    #[error(transparent)]
    Parse(#[from] Box<RegexError>),
    #[error(transparent)]
    ExpandRegex(ExpandRegexError),
}

pub type ExpandRegexResult<T> = Result<T, ExpandRegexError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExpandRegexError {
    #[error("{0}")]
    Utf8(Box<str>),
    #[error("Regex error: Assertions are not supported")]
    Assertion,
    #[error(transparent)]
    NonAsciiByteClass(NonAsciiByteClassError),
}

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub struct NonAsciiByteClassError {
    start: u8,
    end: u8,
}

impl std::fmt::Display for NonAsciiByteClassError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { start, end } = *self;
        write!(f, "The non-ASCII byte class ")?;
        if start == end {
            write!(f, "\\x{start:02x}")?;
        } else {
            write!(f, "\\x{start:02x}-\\x{end:02x}")?;
        }
        write!(f, " via (?-u:...) is not supported. Remove the `-u` flag.")
    }
}

impl NfaBuilder {
    fn expand_rule(
        &mut self,
        pool: &RulePool,
        id: RuleId,
        mut next_state_id: NfaStateId,
    ) -> ExpandRuleResult<bool> {
        match pool.node(id) {
            Rule::Pattern(s, f) => {
                // With unicode enabled, `\w`, `\s` and `\d` expand to character sets that are much
                // larger than intended, so we replace them with the actual
                // character sets they should represent. If the full unicode range
                // of `\w`, `\s` or `\d` are needed then `\p{L}`, `\p{Z}` and `\p{N}` should be
                // used.
                let s = pool
                    .resolve(s)
                    .replace(r"\w", r"[0-9A-Za-z_]")
                    .replace(r"\s", r"[\t-\r ]")
                    .replace(r"\d", r"[0-9]")
                    .replace(r"\W", r"[^0-9A-Za-z_]")
                    .replace(r"\S", r"[^\t-\r ]")
                    .replace(r"\D", r"[^0-9]");
                // Parse WITHOUT case folding and fold ourselves (see
                // `case_fold_ascii_safe`). Letting `regex_syntax` fold would pull the
                // long s `ſ` and Kelvin sign `K` into ASCII `s`/`k`.
                let hir = pattern::parse(&s, pool.resolve(f).contains('i'))?;
                let result = self
                    .expand_regex(&hir, next_state_id)
                    .map_err(ExpandRuleError::ExpandRegex);
                if self.pattern_matches_null {
                    self.pattern_matches_null = false;
                    if self.null_rule.is_none() {
                        self.null_rule = Some(id);
                    }
                }
                result
            }
            Rule::String(s) => {
                let s = pool.resolve(s);
                if s.contains('\0') && self.null_rule.is_none() {
                    self.null_rule = Some(id);
                }
                for c in s.chars().rev() {
                    self.push_advance_char(c, next_state_id);
                    next_state_id = self.nfa.last_state_id();
                }
                Ok(!s.is_empty())
            }
            Rule::Choice(range) => {
                let elements = pool.child_slice(range);
                let mut alternative_state_ids = Vec::with_capacity(elements.len());
                let mut did_expand = false;
                for &element in elements {
                    if self.expand_rule(pool, element, next_state_id)? {
                        did_expand = true;
                        alternative_state_ids.push(self.nfa.last_state_id());
                    } else {
                        alternative_state_ids.push(next_state_id);
                    }
                }
                self.finish_alternatives(alternative_state_ids);
                Ok(did_expand)
            }
            Rule::Seq(range) => {
                let mut result = false;
                for &element in pool.child_slice(range).iter().rev() {
                    if self.expand_rule(pool, element, next_state_id)? {
                        result = true;
                    }
                    next_state_id = self.nfa.last_state_id();
                }
                Ok(result)
            }
            Rule::Repeat(rule) => self.expand_one_or_more_with(next_state_id, |builder, next| {
                builder.expand_rule(pool, rule, next)
            }),
            Rule::Metadata { params, rule } => {
                let has_precedence =
                    if let Precedence::Integer(precedence) = pool.params(params).precedence {
                        self.precedence_stack.push(precedence);
                        true
                    } else {
                        false
                    };
                let result = self.expand_rule(pool, rule, next_state_id);
                if has_precedence {
                    self.precedence_stack.pop();
                }
                result
            }
            Rule::Blank => Ok(false),
            Rule::Eof => Err(ExpandRuleError::UnexpectedEof)?,
            Rule::Sym(symbol) => Err(ExpandRuleError::UnexpectedSymbol(symbol))?,
            Rule::Reserved { ctx, .. } => Err(ExpandRuleError::UnexpectedReserved(
                pool.resolve(ctx).to_string().into(),
            ))?,
            // `NamedSymbol` is interned to `Sym` by intern_symbols
            Rule::NamedSymbol(_) => unreachable!(),
        }
    }

    fn expand_regex(
        &mut self,
        hir: &Hir,
        mut next_state_id: NfaStateId,
    ) -> ExpandRegexResult<bool> {
        match hir.kind() {
            HirKind::Empty => Ok(false),
            HirKind::Literal(literal) => {
                for character in std::str::from_utf8(&literal.0)
                    .map_err(|e| ExpandRegexError::Utf8(e.to_string().into()))?
                    .chars()
                    .rev()
                {
                    if character == '\0' {
                        self.pattern_matches_null = true;
                    }
                    self.push_advance_char(character, next_state_id);
                    next_state_id = self.nfa.last_state_id();
                }

                Ok(true)
            }
            HirKind::Class(class) => match class {
                Class::Unicode(class) => {
                    // `ClassUnicode::ranges` returns canonicalized inclusive `char` ranges:
                    // non-empty, strictly sorted, disjoint, and non-adjacent (already merged),
                    // so converting each `start..=end` to half-open `u32` ranges preserves
                    // `CharacterSet`'s canonical invariants.
                    self.char_set_scratch.set_canonical_ranges(
                        class
                            .ranges()
                            .iter()
                            .map(|c| (c.start() as u32)..(c.end() as u32 + 1)),
                    );
                    let chars = std::mem::take(&mut self.char_set_scratch);
                    self.note_null_only_class(&chars);
                    self.push_advance(&chars, next_state_id);
                    self.char_set_scratch = chars;
                    Ok(true)
                }
                // Byte classes only come from non-Unicode `(?-u:...)` groups, which
                // JS regex syntax can't express. A byte below `0x80` is its own
                // code point, so it converts exactly. Above that, a byte is one
                // part of a UTF-8 sequence and has no character to convert to.
                Class::Bytes(bytes_class) => {
                    for c in bytes_class.ranges() {
                        if !c.end().is_ascii() {
                            Err(ExpandRegexError::NonAsciiByteClass(
                                NonAsciiByteClassError {
                                    start: c.start(),
                                    end: c.end(),
                                },
                            ))?;
                        }
                    }
                    // `ClassBytes::ranges` is canonicalized (non-empty, strictly sorted,
                    // disjoint, non-adjacent), and the loop above verified every range is
                    // ASCII (<= 0x7f), so widening to half-open `u32` codepoint ranges
                    // satisfies `set_canonical_ranges`'s preconditions.
                    self.char_set_scratch.set_canonical_ranges(
                        bytes_class
                            .ranges()
                            .iter()
                            .map(|c| u32::from(c.start())..(u32::from(c.end()) + 1)),
                    );
                    let chars = std::mem::take(&mut self.char_set_scratch);
                    self.note_null_only_class(&chars);
                    self.push_advance(&chars, next_state_id);
                    self.char_set_scratch = chars;
                    Ok(true)
                }
            },
            HirKind::Look(_) => Err(ExpandRegexError::Assertion)?,
            HirKind::Repetition(repetition) => match (repetition.min, repetition.max) {
                (0, Some(1)) => self.expand_zero_or_one(&repetition.sub, next_state_id),
                (1, None) => self.expand_one_or_more(&repetition.sub, next_state_id),
                (0, None) => self.expand_zero_or_more(&repetition.sub, next_state_id),
                (min, Some(max)) if min == max => {
                    self.expand_count(&repetition.sub, min, next_state_id)
                }
                (min, None) => {
                    if self.expand_zero_or_more(&repetition.sub, next_state_id)? {
                        self.expand_count(&repetition.sub, min, next_state_id)
                    } else {
                        Ok(false)
                    }
                }
                (min, Some(max)) => {
                    let mut result = self.expand_count(&repetition.sub, min, next_state_id)?;
                    for _ in min..max {
                        if result {
                            next_state_id = self.nfa.last_state_id();
                        }
                        if self.expand_zero_or_one(&repetition.sub, next_state_id)? {
                            result = true;
                        }
                    }
                    Ok(result)
                }
            },
            HirKind::Capture(capture) => self.expand_regex(&capture.sub, next_state_id),
            HirKind::Concat(concat) => {
                let mut result = false;
                for hir in concat.iter().rev() {
                    if self.expand_regex(hir, next_state_id)? {
                        result = true;
                        next_state_id = self.nfa.last_state_id();
                    }
                }
                Ok(result)
            }
            HirKind::Alternation(alternations) => {
                let mut alternative_state_ids = Vec::with_capacity(alternations.len());
                for hir in alternations {
                    if self.expand_regex(hir, next_state_id)? {
                        alternative_state_ids.push(self.nfa.last_state_id());
                    } else {
                        alternative_state_ids.push(next_state_id);
                    }
                }
                self.finish_alternatives(alternative_state_ids);
                Ok(true)
            }
        }
    }

    fn finish_alternatives(&mut self, mut alternative_state_ids: Vec<NfaStateId>) {
        alternative_state_ids.sort_unstable();
        alternative_state_ids.dedup();
        let last_state_id = self.nfa.last_state_id();
        alternative_state_ids.retain(|&id| id != last_state_id);
        for alternative_state_id in alternative_state_ids {
            self.push_split(alternative_state_id);
        }
    }

    fn expand_one_or_more_with<E>(
        &mut self,
        next_state_id: NfaStateId,
        expand: impl FnOnce(&mut Self, NfaStateId) -> Result<bool, E>,
    ) -> Result<bool, E> {
        self.nfa.states.push(NfaState::Accept {
            variable_index: 0,
            precedence: 0,
        }); // Placeholder for split
        let split_state_id = self.nfa.last_state_id();
        if expand(self, split_state_id)? {
            self.nfa.states[split_state_id.index()] =
                NfaState::Split(self.nfa.last_state_id(), next_state_id);
            Ok(true)
        } else {
            self.nfa.states.pop();
            Ok(false)
        }
    }

    fn expand_one_or_more(
        &mut self,
        hir: &Hir,
        next_state_id: NfaStateId,
    ) -> ExpandRegexResult<bool> {
        self.expand_one_or_more_with(next_state_id, |builder, next| {
            builder.expand_regex(hir, next)
        })
    }

    fn expand_zero_or_one(
        &mut self,
        hir: &Hir,
        next_state_id: NfaStateId,
    ) -> ExpandRegexResult<bool> {
        if self.expand_regex(hir, next_state_id)? {
            self.push_split(next_state_id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expand_zero_or_more(
        &mut self,
        hir: &Hir,
        next_state_id: NfaStateId,
    ) -> ExpandRegexResult<bool> {
        if self.expand_one_or_more(hir, next_state_id)? {
            self.push_split(next_state_id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expand_count(
        &mut self,
        hir: &Hir,
        count: u32,
        mut next_state_id: NfaStateId,
    ) -> ExpandRegexResult<bool> {
        let mut result = false;
        for _ in 0..count {
            if self.expand_regex(hir, next_state_id)? {
                result = true;
                next_state_id = self.nfa.last_state_id();
            }
        }
        Ok(result)
    }

    /// A class with nothing but the null character is an explicit null character, like a literal.
    fn note_null_only_class(&mut self, chars: &CharacterSet) {
        if chars.range_count() == 1 && chars.ranges().next() == Some('\0'..='\0') {
            self.pattern_matches_null = true;
        }
    }

    fn push_advance(&mut self, chars: &CharacterSet, state_id: NfaStateId) {
        let chars = self.nfa.char_sets.intern(chars);
        self.push_advance_id(chars, state_id);
    }

    fn push_advance_char(&mut self, c: char, state_id: NfaStateId) {
        let chars = self.nfa.char_sets.intern_char(c);
        self.push_advance_id(chars, state_id);
    }

    fn push_advance_id(&mut self, chars: CharacterSetId, state_id: NfaStateId) {
        let precedence = *self.precedence_stack.last().unwrap();
        self.nfa.states.push(NfaState::Advance {
            chars,
            state_id,
            precedence,
            is_sep: self.is_sep,
        });
    }

    fn push_split(&mut self, state_id: NfaStateId) {
        let last_state_id = self.nfa.last_state_id();
        self.nfa
            .states
            .push(NfaState::Split(state_id, last_state_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        grammars::VariableType,
        nfa::{NfaCursor, NfaTransition},
    };

    fn simulate_nfa<'a>(grammar: &'a LexicalGrammar, s: &'a str) -> Option<(usize, &'a str)> {
        let start_states: Vec<_> = grammar.variables.iter().map(|v| v.start_state).collect();
        let mut cursor = NfaCursor::new(&grammar.nfa, &start_states);
        let mut char_sets = grammar.nfa.char_sets.clone();

        let mut result = None;
        let mut result_precedence = i32::MIN;
        let mut start_char = 0;
        let mut end_char = 0;
        for c in s.chars() {
            for (id, precedence) in cursor.completions() {
                if result.is_none() || result_precedence <= precedence {
                    result = Some((id, &s[start_char..end_char]));
                    result_precedence = precedence;
                }
            }
            if let Some(NfaTransition {
                states,
                is_separator,
                ..
            }) = cursor.transitions(&mut char_sets).into_iter().find(|t| {
                char_sets.get(t.characters).contains(c) && t.precedence >= result_precedence
            }) {
                cursor.reset(&states);
                end_char += c.len_utf8();
                if is_separator {
                    start_char = end_char;
                }
            } else {
                break;
            }
        }

        for (id, precedence) in cursor.completions() {
            if result.is_none() || result_precedence <= precedence {
                result = Some((id, &s[start_char..end_char]));
                result_precedence = precedence;
            }
        }

        result
    }

    fn check(
        //                                   (token roots, separator roots)
        build: impl FnOnce(&mut RulePool) -> (Vec<RuleId>, Vec<RuleId>),
        examples: &[(&str, Option<(usize, &str)>)],
    ) {
        let mut pool = RulePool::default();
        let (roots, separators) = build(&mut pool);
        let vars = roots
            .into_iter()
            .enumerate()
            .map(|(i, root)| LexicalToken {
                name: pool.intern(&format!("tok{i}")),
                kind: VariableType::Anonymous,
                root,
            })
            .collect::<Vec<_>>();
        let grammar = expand_tokens(&mut pool, &vars, &separators, &mut Vec::new()).unwrap();
        for &(input, expected) in examples {
            assert_eq!(simulate_nfa(&grammar, input), expected, "input {input}");
        }
    }

    #[test]
    fn test_rule_expansion() {
        // regex with sequences and alternatives
        check(
            |p| {
                let (v, f) = (p.intern("(a|b|c)d(e|f|g)h?"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("ade1", Some((0, "ade"))),
                ("bdf1", Some((0, "bdf"))),
                ("bdfh1", Some((0, "bdfh"))),
                ("ad1", None),
            ],
        );
        // regex with repeats
        check(
            |p| {
                let (v, f) = (p.intern("a*"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("aaa1", Some((0, "aaa"))), ("b", Some((0, "")))],
        );
        // regex with repeats in sequences
        check(
            |p| {
                let (v, f) = (p.intern("a((bc)+|(de)*)f"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("af1", Some((0, "af"))),
                ("adedef1", Some((0, "adedef"))),
                ("abcbcbcf1", Some((0, "abcbcbcf"))),
                ("a", None),
            ],
        );
        // regex with character ranges
        check(
            |p| {
                let (v, f) = (p.intern("[a-fA-F0-9]+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("A1ff0.", Some((0, "A1ff0")))],
        );
        // regex with perl character classes
        check(
            |p| {
                let (v, f) = (p.intern("\\w\\d\\s"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("_0  ", Some((0, "_0 ")))],
        );
        // string
        check(
            |p| {
                let s = p.intern("abc");
                (vec![p.string(s)], vec![])
            },
            &[("abcd", Some((0, "abc"))), ("ab", None)],
        );
        // complex rule containing strings and regexes
        check(
            |p| {
                let (reg, empty) = (p.intern("[a-f]+"), p.intern(""));
                let (lb, pat, rb) = (p.intern("{"), p.pattern(reg, empty), p.intern("}"));
                let (left, right) = (p.string(lb), p.string(rb));
                let seq = p.seq(&[left, pat, right]);
                (vec![p.repeat(seq)], vec![])
            },
            &[
                ("{a}{", Some((0, "{a}"))),
                ("{a}{d", Some((0, "{a}"))),
                ("ab", None),
            ],
        );
        // longest match rule
        check(
            |p| {
                let empty = p.intern("");
                let (x, y, z) = (p.intern("a|bc"), p.intern("aa"), p.intern("bcd"));
                (
                    vec![
                        p.pattern(x, empty),
                        p.pattern(y, empty),
                        p.pattern(z, empty),
                    ],
                    vec![],
                )
            },
            &[
                ("a.", Some((0, "a"))),
                ("bc.", Some((0, "bc"))),
                ("aa.", Some((1, "aa"))),
                ("bcd?", Some((2, "bcd"))),
                ("b.", None),
                ("c.", None),
            ],
        );
        // regex with an alternative including the empty string
        check(
            |p| {
                let (v, f) = (p.intern("a(b|)+c"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("ac.", Some((0, "ac"))),
                ("abc.", Some((0, "abc"))),
                ("abbc.", Some((0, "abbc"))),
            ],
        );
        // separators
        check(
            |p| {
                let (v, f) = (p.intern("[a-f]+"), p.intern(""));
                let token = p.pattern(v, f);
                let escaped_newline = {
                    let value = p.intern("\\\n");
                    p.string(value)
                };
                let whitespace = {
                    let value = p.intern("\\s");
                    p.pattern(value, f)
                };
                (vec![token], vec![escaped_newline, whitespace])
            },
            &[
                ("  a", Some((0, "a"))),
                ("  \nb", Some((0, "b"))),
                ("  \\a", None),
                ("  \\\na", Some((0, "a"))),
            ],
        );
        // shorter tokens with higher precedence
        check(
            |p| {
                let f = p.intern("");
                let (v1, v2, v3) = (p.intern("abc"), p.intern("ab[cd]e"), p.intern("[a-e]+"));
                let (pat1, pat2, pat3) = (p.pattern(v1, f), p.pattern(v2, f), p.pattern(v3, f));
                (
                    vec![
                        p.prec(Precedence::Integer(2), pat1),
                        p.prec(Precedence::Integer(1), pat2),
                        pat3,
                    ],
                    vec![],
                )
            },
            &[
                ("abceef", Some((0, "abc"))),
                ("abdeef", Some((1, "abde"))),
                ("aeeeef", Some((2, "aeeee"))),
            ],
        );
        // immediate tokens with higher precedence
        check(
            |p| {
                let f = p.intern("");
                let (v1, v2) = (p.intern("[^a]+"), p.intern("[^ab]+"));
                let (pat1, pat2) = (p.pattern(v1, f), p.pattern(v2, f));
                let r1 = p.prec(Precedence::Integer(1), pat1);
                let r2 = {
                    let imm = p.prec(Precedence::Integer(2), pat2);
                    p.immediate_token(imm)
                };
                let sep = {
                    let s = p.intern("\\s");
                    p.pattern(s, f)
                };
                (vec![r1, r2], vec![sep])
            },
            &[("cccb", Some((1, "ccc")))],
        );
        check(
            |p| {
                let (a, b, c, d) = (p.intern("a"), p.intern("b"), p.intern("c"), p.intern("d"));
                let r1 = p.string(a);
                let r2 = {
                    let (inner_1, inner_2) = (p.string(b), p.string(c));
                    p.choice(&[inner_1, inner_2])
                };
                let r3 = p.string(d);
                (vec![p.seq(&[r1, r2, r3])], vec![])
            },
            &[
                ("abd", Some((0, "abd"))),
                ("acd", Some((0, "acd"))),
                ("abc", None),
                ("ad", None),
                ("d", None),
                ("a", None),
            ],
        );
        // nested choices within sequences
        check(
            |p| {
                let r1 = {
                    let (v, f) = (p.intern("[0-9]+"), p.intern(""));
                    p.pattern(v, f)
                };
                let r2 = {
                    let blank = p.blank();
                    let inner_ch = {
                        let ch1 = {
                            let (e1, e2) = (p.intern("e"), p.intern("E"));
                            let (e1, e2) = (p.string(e1), p.string(e2));
                            p.choice(&[e1, e2])
                        };
                        let ch2 = {
                            let blank = p.blank();
                            let (plus, minus) = (p.intern("+"), p.intern("-"));
                            let (plus, minus) = (p.string(plus), p.string(minus));
                            let inner_ch = p.choice(&[plus, minus]);
                            p.choice(&[blank, inner_ch])
                        };
                        let pat = {
                            let (v, f) = (p.intern("[0-9]+"), p.intern(""));
                            p.pattern(v, f)
                        };
                        let sq = p.seq(&[ch1, ch2, pat]);
                        p.choice(&[sq])
                    };
                    p.choice(&[blank, inner_ch])
                };
                let seq = p.seq(&[r1, r2]);
                (vec![seq], vec![])
            },
            &[
                ("12", Some((0, "12"))),
                ("12e", Some((0, "12"))),
                ("12g", Some((0, "12"))),
                ("12e3", Some((0, "12e3"))),
                ("12e+", Some((0, "12"))),
                ("12E+34 +", Some((0, "12E+34"))),
                ("12e34", Some((0, "12e34"))),
            ],
        );
        // nested groups
        check(
            |p| {
                let (v, f) = (p.intern(r"([^x\\]|\\(.|\n))+"), p.intern(""));
                let pat = p.pattern(v, f);
                let sq = p.seq(&[pat]);
                (vec![sq], vec![])
            },
            &[("abcx", Some((0, "abc"))), ("abc\\0x", Some((0, "abc\\0")))],
        );
        // allowing unrecognized escape sequences
        check(
            |p| {
                let f = p.intern("");
                // Escaped forward slash (used in JS because '/' is the regex delimiter)
                let v1 = p.intern(r"\/");
                // Escaped quotes
                let v2 = p.intern(r#"\"\'"#);
                // Quote preceded by a literal backslash
                let v3 = p.intern(r"[\\']+");
                (
                    vec![p.pattern(v1, f), p.pattern(v2, f), p.pattern(v3, f)],
                    vec![],
                )
            },
            &[
                ("/", Some((0, "/"))),
                ("\"\'", Some((1, "\"\'"))),
                (r"'\'a", Some((2, r"'\'"))),
            ],
        );
        // unicode property escapes
        check(
            |p| {
                let f = p.intern("");
                let v1 = p.intern(r"\p{L}+\P{L}+");
                let v2 = p.intern(r"\p{White_Space}+\P{White_Space}+[\p{White_Space}]*");
                (vec![p.pattern(v1, f), p.pattern(v2, f)], vec![])
            },
            &[
                ("  123   abc", Some((1, "  123   "))),
                ("ბΨƁ___ƀƔ", Some((0, "ბΨƁ___"))),
            ],
        );
        // unicode property escapes in bracketed sets
        check(
            |p| {
                let (v, f) = (p.intern(r"[\p{L}\p{Nd}]+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("abΨ12٣٣, ok", Some((0, "abΨ12٣٣")))],
        );
        // unicode character escapes
        check(
            |p| {
                let f = p.intern("");
                let v1 = p.intern(r"\u{00dc}");
                let v2 = p.intern(r"\U{000000dd}");
                let v3 = p.intern(r"\u00de");
                let v4 = p.intern(r"\U000000df");
                (
                    vec![
                        p.pattern(v1, f),
                        p.pattern(v2, f),
                        p.pattern(v3, f),
                        p.pattern(v4, f),
                    ],
                    vec![],
                )
            },
            &[
                ("\u{00dc}", Some((0, "\u{00dc}"))),
                ("\u{00dd}", Some((1, "\u{00dd}"))),
                ("\u{00de}", Some((2, "\u{00de}"))),
                ("\u{00df}", Some((3, "\u{00df}"))),
            ],
        );
        check(
            |p| {
                let f = p.intern("");
                let v1 = p.intern(r"u\{[0-9a-fA-F]+\}");
                // Already-escaped curly braces
                let v2 = p.intern(r"\{[ab]{3}\}");
                // Unicode codepoints
                let v3 = p.intern(r"\u{1000A}");
                // Unicode codepoints (lowercase)
                let v4 = p.intern(r"\u{1000b}");
                (
                    vec![
                        p.pattern(v1, f),
                        p.pattern(v2, f),
                        p.pattern(v3, f),
                        p.pattern(v4, f),
                    ],
                    vec![],
                )
            },
            &[
                ("u{1234} ok", Some((0, "u{1234}"))),
                ("{aba}}", Some((1, "{aba}"))),
                ("\u{1000A}", Some((2, "\u{1000A}"))),
                ("\u{1000b}", Some((3, "\u{1000b}"))),
            ],
        );
        // Case-insensitive patterns must not fold in the two non-ASCII code
        // points that Unicode simple case folding maps onto ASCII letters:
        // `ſ` (U+017F) onto `s`, and the Kelvin sign `K` (U+212A) onto `k`.
        check(
            |p| {
                let (v, f) = (p.intern("[sk]+"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("sSkK.", Some((0, "sSkK"))),
                ("\u{017f}", None),              // long s, not matched by `s`
                ("\u{212a}", None),              // Kelvin sign, not matched by `k`
                ("sk\u{212a}", Some((0, "sk"))), // folded code point ends the token
            ],
        );
        // A broad class carrying `/i` (a negated class, `\p{L}`, ...) keeps
        // `ſ`/`K`: folding never *introduces* them here (the class already
        // contains them), so there is nothing to drop.
        check(
            |p| {
                let (v, f) = (p.intern("[^\"]"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("\u{017f}", Some((0, "\u{017f}"))), // long s kept under /i
                ("\u{212a}", Some((0, "\u{212a}"))), // Kelvin sign kept under /i
                ("s", Some((0, "s"))),
            ],
        );
        // An intentionally-written `ſ`/`K` is preserved: the stripping above
        // only fires when the ASCII pair it folds with is also present.
        check(
            |p| {
                let (v, f) = (p.intern("[\u{017f}\u{212a}]+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("\u{017f}\u{212a}.", Some((0, "\u{017f}\u{212a}")))],
        );
        // Without the `i` flag nothing is folded, so a broad class such as
        // `[^"]` must keep `ſ`/`K` instead of stripping them as fold artifacts.
        check(
            |p| {
                let (v, f) = (p.intern("[^\"]"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("a", Some((0, "a"))),
                ("\u{017f}", Some((0, "\u{017f}"))), // long s
                ("\u{212a}", Some((0, "\u{212a}"))), // Kelvin sign
                ("\"", None),                        // the one excluded character
            ],
        );
        // `ſ`/`K` fold with nothing, so an explicit one pulls in no ASCII letter.
        check(
            |p| {
                let (v, f) = (p.intern("[\u{017f}\u{212a}]+"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("\u{017f}\u{212a}.", Some((0, "\u{017f}\u{212a}"))),
                ("s", None),
                ("k", None),
            ],
        );
        // `\p{L}` already contains `ſ`/`K`, so folding adds nothing to strip.
        check(
            |p| {
                let (v, f) = (p.intern(r"\p{L}+"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("\u{017f}", Some((0, "\u{017f}"))),
                ("\u{212a}", Some((0, "\u{212a}"))),
                ("aA", Some((0, "aA"))),
                ("1", None),
            ],
        );
        // Folding happens at the leaves, before negation: `[^a-z]` under `/i`
        // must exclude `A-Z`, not re-admit it.
        check(
            |p| {
                let (v, f) = (p.intern("[^a-z]"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("!", Some((0, "!"))),
                ("a", None),
                ("A", None),
                ("\u{017f}", Some((0, "\u{017f}"))),
                ("\u{212a}", Some((0, "\u{212a}"))),
            ],
        );
        // The same ordering through a nested class and through class-set algebra.
        check(
            |p| {
                let (v, f) = (p.intern("[^[a-c]]"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("d", Some((0, "d"))), ("a", None), ("A", None), ("C", None)],
        );
        check(
            |p| {
                let (v, f) = (p.intern("[[a-z]--[b-d]]"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("a", Some((0, "a"))),
                ("A", Some((0, "A"))),
                ("b", None),
                ("B", None),
            ],
        );
        check(
            |p| {
                let (v, f) = (p.intern("[[a-z]&&[b-d]]"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("b", Some((0, "b"))),
                ("B", Some((0, "B"))),
                ("e", None),
                ("E", None),
            ],
        );
        // Scoped flags apply only where they are in effect.
        check(
            |p| {
                let (v, f) = (p.intern("(?i)a(?-i)b"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("ab", Some((0, "ab"))),
                ("Ab", Some((0, "Ab"))),
                ("aB", None),
            ],
        );
        // Case-insensitivity does not leak from one token to the next.
        check(
            |p| {
                let (v1, f1) = (p.intern("ab"), p.intern("i"));
                let (v2, f2) = (p.intern("cd"), p.intern(""));
                let s = p.intern("ef");
                (
                    vec![p.pattern(v1, f1), p.pattern(v2, f2), p.string(s)],
                    vec![],
                )
            },
            &[
                ("AB", Some((0, "AB"))),
                ("cd", Some((1, "cd"))),
                ("CD", None),
                ("ef", Some((2, "ef"))),
                ("EF", None),
            ],
        );
        check(
            |p| {
                let (v, f) = (p.intern(r"\$\{[a-z0-9_\.]*[^a-z0-9_\.\}]"), p.intern("i"));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("${a}", None),
                ("${A}", None),
                ("${a!", Some((0, "${a!"))),
                ("${!", Some((0, "${!"))),
            ],
        );
        // `(?-u:...)` matches bytes. A byte below `0x80` is its own code point,
        // so an ASCII byte class converts exactly.
        check(
            |p| {
                let (v, f) = (p.intern(r"(?-u:[a-z])+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("abc.", Some((0, "abc"))), ("ABC", None)],
        );
        // Byte folding is ASCII only, so it cannot pull in `K`.
        check(
            |p| {
                let (v, f) = (p.intern(r"(?-u:(?i)k)+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[("kK.", Some((0, "kK"))), ("\u{212a}", None)],
        );
        // Emojis
        check(
            |p| {
                let (v, f) = (p.intern(r"\p{Emoji}+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("🐎", Some((0, "🐎"))),
                ("🐴🐴", Some((0, "🐴🐴"))),
                ("#0", Some((0, "#0"))), // These chars are technically emojis!
                ("⻢", None),
                ("♞", None),
                ("horse", None),
            ],
        );
        // Intersection
        check(
            |p| {
                let (v, f) = (p.intern(r"[[0-7]&&[4-9]]+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("456", Some((0, "456"))),
                ("64", Some((0, "64"))),
                ("452", Some((0, "45"))),
                ("91", None),
                ("8", None),
                ("3", None),
            ],
        );
        // Difference
        check(
            |p| {
                let (v, f) = (p.intern(r"[[0-9]--[4-7]]+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("123", Some((0, "123"))),
                ("83", Some((0, "83"))),
                ("9", Some((0, "9"))),
                ("124", Some((0, "12"))),
                ("67", None),
                ("4", None),
            ],
        );
        // Symmetric difference
        check(
            |p| {
                let (v, f) = (p.intern(r"[[0-7]~~[4-9]]+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("123", Some((0, "123"))),
                ("83", Some((0, "83"))),
                ("9", Some((0, "9"))),
                ("124", Some((0, "12"))),
                ("67", None),
                ("4", None),
            ],
        );
        // Nested set operations
        check(
            //               0 1 2 3 4 5 6 7 8 9
            // [0-5]:        y y y y y y
            // [2-4]:            y y y
            // [0-5]--[2-4]: y y       y
            // [3-9]:              y y y y y y y
            // [6-7]:                    y y
            // [3-9]--[5-7]:       y y y     y y
            // final regex:  y y   y y       y y
            |p| {
                let (v, f) = (p.intern(r"[[[0-5]--[2-4]]~~[[3-9]--[6-7]]]+"), p.intern(""));
                (vec![p.pattern(v, f)], vec![])
            },
            &[
                ("01", Some((0, "01"))),
                ("432", Some((0, "43"))),
                ("8", Some((0, "8"))),
                ("9", Some((0, "9"))),
                ("2", None),
                ("567", None),
            ],
        );
    }

    #[test]
    fn test_non_ascii_byte_class_is_rejected() {
        let mut pool = RulePool::default();
        let (v, f) = (pool.intern(r"(?-u:[\xc3\xa9])"), pool.intern(""));
        let root = pool.pattern(v, f);
        let vars = vec![LexicalToken {
            name: pool.intern("tok"),
            kind: VariableType::Anonymous,
            root,
        }];
        assert_eq!(
            expand_tokens(&mut pool, &vars, &[], &mut Vec::new()).unwrap_err(),
            ExpandTokensError::Processing(ExpandTokensProcessingError {
                rule: "tok".into(),
                error: ExpandRuleError::ExpandRegex(ExpandRegexError::NonAsciiByteClass(
                    NonAsciiByteClassError {
                        start: 0xa9,
                        end: 0xa9
                    }
                ))
            })
        );
    }

    #[test]
    fn test_repeat_of_empty_choice_does_not_leave_an_accept_state() {
        check(
            |p| {
                let (a, b) = (p.intern("a"), p.intern("b"));
                let token_a = p.string(a);
                let (left, right) = (p.blank(), p.blank());
                let empty_choice = p.choice(&[left, right]);
                let repeated_empty = p.repeat(empty_choice);
                let token_b_suffix = p.string(b);
                let token_b = p.seq(&[repeated_empty, token_b_suffix]);
                (vec![token_a, token_b], vec![])
            },
            &[("b", Some((1, "b")))],
        );
    }
}
