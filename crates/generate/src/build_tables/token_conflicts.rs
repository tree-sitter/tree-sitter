use std::cmp::Ordering;

use bitflags::bitflags;
use rustc_hash::FxHashSet;

use crate::{
    build_tables::item::TokenSetDisplay,
    grammars::{LexicalGrammar, SyntaxGrammar},
    nfa::{CharacterSet, CharacterSetPool, NfaCursor, NfaState, NfaStateId, NfaTransition},
    rules::{SymbolView, TokenSet},
    strpool::StrPool,
};

bitflags! {
    /// Per-(i,j) token conflict status, packed into a single byte.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct TokenConflictStatus: u8 {
        const MATCHES_PREFIX              = 1 << 0;
        const DOES_MATCH_CONTINUATION     = 1 << 1;
        const DOES_MATCH_VALID_CONT       = 1 << 2;
        const DOES_MATCH_SEPARATORS       = 1 << 3;
        const MATCHES_SAME_STRING         = 1 << 4;
        const MATCHES_DIFFERENT_STRING    = 1 << 5;
    }
}

pub struct TokenConflictMap {
    n: usize,
    status_matrix: Vec<TokenConflictStatus>,
}

impl TokenConflictMap {
    /// Create a token conflict map based on a lexical grammar, which describes the structure
    /// of each token, and a `following_token` map, which indicates which tokens may appear
    /// immediately after each other token.
    ///
    /// This analyzes the possible kinds of overlap between each pair of tokens and stores
    /// them in a matrix.
    #[must_use]
    pub fn new(grammar: &LexicalGrammar, following_tokens: &[TokenSet]) -> Self {
        let mut cursor = NfaCursor::new(&grammar.nfa, &[]);
        // The NFA's pool can't be changed here, and the sets this analysis creates aren't needed
        // once the map is built. So they go into a copy of the pool, in which the NFA's ids stay
        // valid, and which is dropped at the end.
        let mut char_sets = grammar.nfa.char_sets.clone();
        let boundary_sep_chars = compute_boundary_sep_chars(&mut cursor, grammar, &mut char_sets);
        let start_info = get_start_info(&mut cursor, grammar, &char_sets, &boundary_sep_chars);
        let following_chars = get_following_chars(&start_info, following_tokens);

        // Pre-compute O(1) lookup: NFA state ID->owning variable index.
        // Replaces repeated O(log n) binary searches in compute_conflict_status.
        let nfa_state_to_var = grammar
            .nfa
            .state_ids()
            .map(|id| grammar.variable_index_for_nfa_state(id))
            .collect::<Vec<usize>>();

        let n = grammar.variables.len();
        let mut status_matrix = vec![TokenConflictStatus::empty(); n * n];
        let mut analyzer = ConflictAnalyzer {
            cursor,
            grammar,
            char_sets,
            start_info: &start_info,
            following_chars: &following_chars,
            nfa_state_to_var,
            visited_state_sets: FxHashSet::default(),
            state_set_queue: Vec::with_capacity(4),
        };
        for i in 0..n {
            for j in 0..i {
                let status = analyzer.compute_status(i, j);
                status_matrix[matrix_index(n, i, j)] = status.0;
                status_matrix[matrix_index(n, j, i)] = status.1;
            }
        }
        drop(analyzer);

        Self { n, status_matrix }
    }

    /// Does token `i` match any strings that token `j` also matches, such that token `i`
    /// is preferred over token `j`?
    #[must_use]
    pub fn has_same_conflict_status(&self, a: usize, b: usize, other: usize) -> bool {
        let left = &self.status_matrix[matrix_index(self.n, a, other)];
        let right = &self.status_matrix[matrix_index(self.n, b, other)];
        left == right
    }

    /// Does token `i` match any strings that token `j` does *not* match?
    #[must_use]
    pub fn does_match_different_string(&self, i: usize, j: usize) -> bool {
        self.status_matrix[matrix_index(self.n, i, j)]
            .contains(TokenConflictStatus::MATCHES_DIFFERENT_STRING)
    }

    /// Does token `i` match any strings that token `j` also matches, where
    /// token `i` is preferred over token `j`?
    #[inline]
    #[must_use]
    pub fn does_match_same_string(&self, i: usize, j: usize) -> bool {
        self.status_matrix[matrix_index(self.n, i, j)]
            .contains(TokenConflictStatus::MATCHES_SAME_STRING)
    }

    #[inline]
    #[must_use]
    pub fn does_conflict(&self, i: usize, j: usize) -> bool {
        self.status_matrix[matrix_index(self.n, i, j)].intersects(
            TokenConflictStatus::DOES_MATCH_VALID_CONT
                | TokenConflictStatus::DOES_MATCH_SEPARATORS
                | TokenConflictStatus::MATCHES_SAME_STRING,
        )
    }

    /// Does token `i` match any strings that are *prefixes* of strings matched by `j`?
    #[inline]
    #[must_use]
    pub fn does_match_prefix(&self, i: usize, j: usize) -> bool {
        self.status_matrix[matrix_index(self.n, i, j)].contains(TokenConflictStatus::MATCHES_PREFIX)
    }

    #[must_use]
    pub fn does_match_shorter_or_longer(&self, i: usize, j: usize) -> bool {
        let entry = self.status_matrix[matrix_index(self.n, i, j)];
        let reverse_entry = self.status_matrix[matrix_index(self.n, j, i)];
        entry.intersects(
            TokenConflictStatus::DOES_MATCH_VALID_CONT | TokenConflictStatus::DOES_MATCH_SEPARATORS,
        ) && !reverse_entry.contains(TokenConflictStatus::DOES_MATCH_SEPARATORS)
    }

    #[inline]
    #[must_use]
    pub fn does_overlap(&self, i: usize, j: usize) -> bool {
        self.status_matrix[matrix_index(self.n, i, j)].intersects(
            TokenConflictStatus::DOES_MATCH_SEPARATORS
                | TokenConflictStatus::MATCHES_PREFIX
                | TokenConflictStatus::MATCHES_SAME_STRING
                | TokenConflictStatus::DOES_MATCH_CONTINUATION,
        )
    }

    #[must_use]
    pub fn prefer_token(grammar: &LexicalGrammar, left: (i32, usize), right: (i32, usize)) -> bool {
        match left.0.cmp(&right.0) {
            Ordering::Less => false,
            Ordering::Greater => true,
            Ordering::Equal => match grammar.variables[left.1]
                .implicit_precedence
                .cmp(&grammar.variables[right.1].implicit_precedence)
            {
                Ordering::Less => false,
                Ordering::Greater => true,
                Ordering::Equal => left.1 < right.1,
            },
        }
    }

    #[must_use]
    pub fn prefer_transition(
        grammar: &LexicalGrammar,
        t: &NfaTransition,
        completed_id: usize,
        completed_precedence: i32,
        has_separator_transitions: bool,
    ) -> bool {
        if t.precedence < completed_precedence {
            return false;
        }
        if t.precedence == completed_precedence {
            if t.is_separator {
                return false;
            }
            if has_separator_transitions
                && !grammar
                    .variable_indices_for_nfa_states(&t.states)
                    .any(|i| i == completed_id)
            {
                return false;
            }
        }
        true
    }

    #[inline]
    fn prefer_non_continuing_transition(
        t: &NfaTransition,
        completed_precedence: i32,
        has_separator_transitions: bool,
    ) -> bool {
        match t.precedence.cmp(&completed_precedence) {
            Ordering::Less => false,
            Ordering::Equal => !(t.is_separator || has_separator_transitions),
            Ordering::Greater => true,
        }
    }
}

#[expect(dead_code, reason = "Debugging aid")]
struct TokenConflictMapDisplay<'a>(
    pub &'a TokenConflictMap,
    pub &'a LexicalGrammar,
    pub &'a [TokenSet],
    pub &'a StrPool,
);

impl std::fmt::Debug for TokenConflictMapDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(f, "TokenConflictMap {{")?;

        let syntax_grammar = SyntaxGrammar::default();
        let mut cursor = NfaCursor::new(&self.1.nfa, &[]);
        let empty = CharacterSet::empty();
        let start_info = get_start_info(&mut cursor, self.1, &self.1.nfa.char_sets, &empty);
        let following_chars = get_following_chars(&start_info, self.2);

        writeln!(f, "  following_tokens: {{")?;
        for (i, following_tokens) in self.2.iter().enumerate() {
            writeln!(
                f,
                "    follow({:?}): {},",
                self.3.resolve(self.1.variables[i].name),
                TokenSetDisplay(following_tokens, &syntax_grammar, self.1, self.3)
            )?;
        }
        writeln!(f, "  }},")?;

        writeln!(f, "  starting_characters: {{")?;
        for (i, info) in start_info.iter().enumerate() {
            writeln!(
                f,
                "    {:?}: {chars:?},",
                self.3.resolve(self.1.variables[i].name),
                chars = info.all,
            )?;
        }
        writeln!(f, "  }},")?;

        writeln!(f, "  following_characters: {{")?;
        for (i, chars) in following_chars.iter().enumerate() {
            writeln!(
                f,
                "    {:?}: {chars:?},",
                self.3.resolve(self.1.variables[i].name),
            )?;
        }
        writeln!(f, "  }},")?;

        writeln!(f, "  status_matrix: {{")?;
        for i in 0..self.0.n {
            writeln!(f, "    {:?}: {{", self.3.resolve(self.1.variables[i].name))?;
            for j in 0..self.0.n {
                writeln!(
                    f,
                    "      {:?}: {:?},",
                    self.3.resolve(self.1.variables[j].name),
                    self.0.status_matrix[matrix_index(self.0.n, i, j)]
                )?;
            }
            writeln!(f, "    }},")?;
        }
        write!(f, "  }},")?;
        write!(f, "}}")?;
        Ok(())
    }
}

#[inline]
const fn matrix_index(variable_count: usize, i: usize, j: usize) -> usize {
    variable_count * i + j
}

struct StartInfo {
    all: CharacterSet,
    body: CharacterSet,
    body_ascii: u128,
    body_has_non_ascii: bool,
    has_separator: bool,
    body_overlaps_separator: bool,
    completes_at_start: bool,
}

impl StartInfo {
    #[inline]
    fn body_intersects(&self, other: &Self) -> bool {
        if (self.body_ascii & other.body_ascii) != 0 {
            return true;
        }
        if !self.body_has_non_ascii || !other.body_has_non_ascii {
            return false;
        }
        self.body.does_intersect(&other.body)
    }
}

fn ascii_summary(chars: &CharacterSet) -> (u128, bool) {
    let mut mask = 0u128;
    let mut has_non_ascii = false;
    for range in chars.ranges() {
        let start = *range.start() as u32;
        let end = *range.end() as u32;
        if end >= 128 {
            has_non_ascii = true;
        }
        if start < 128 {
            let hi = end.min(127);
            let width = hi - start + 1;
            let bits = if width == 128 {
                u128::MAX
            } else {
                ((1u128 << width) - 1) << start
            };
            mask |= bits;
        }
    }
    (mask, has_non_ascii)
}

/// Computes the set of separator characters that can be active simultaneously with a
/// non-immediate token's body start.
///
/// `grammar.eof_start_state` consists solely of the shared separator prefix leading to
/// `NfaState::EndOfInput`. Walking it finds every reachable separator NFA state set where
/// a separator can finish (`EndOfInput` is present, meaning a non-immediate token's body is
/// also active) and unions all separator transition characters available in those states.
fn compute_boundary_sep_chars(
    cursor: &mut NfaCursor,
    grammar: &LexicalGrammar,
    char_sets: &mut CharacterSetPool,
) -> CharacterSet {
    let mut boundary = CharacterSet::empty();
    let mut visited = FxHashSet::default();
    let mut queue = vec![vec![grammar.eof_start_state]];
    visited.insert(hash_state_set(&queue[0]));

    while let Some(state_set) = queue.pop() {
        cursor.reset(&state_set);
        let at_body_boundary = cursor
            .state_ids
            .iter()
            .any(|id| matches!(grammar.nfa.states[id.index()], NfaState::EndOfInput));
        if at_body_boundary {
            for (chars, is_sep) in cursor.transition_chars() {
                if is_sep {
                    boundary = boundary.add(char_sets.get(chars));
                }
            }
        }
        for transition in cursor.transitions(char_sets) {
            if visited.insert(hash_state_set(&transition.states)) {
                queue.push(transition.states);
            }
        }
    }
    boundary
}

fn get_start_info(
    cursor: &mut NfaCursor,
    grammar: &LexicalGrammar,
    char_sets: &CharacterSetPool,
    boundary_sep_chars: &CharacterSet,
) -> Vec<StartInfo> {
    let mut result = Vec::with_capacity(grammar.variables.len());
    for variable in &grammar.variables {
        cursor.reset(&[variable.start_state]);
        let completes_at_start = cursor.completions().next().is_some();
        let mut sep = CharacterSet::empty();
        let mut body = CharacterSet::empty();
        for (chars, is_sep) in cursor.transition_chars() {
            if is_sep {
                sep = sep.add(char_sets.get(chars));
            } else {
                body = body.add(char_sets.get(chars));
            }
        }
        let has_separator = !sep.is_empty();
        let body_overlaps_separator = has_separator && body.does_intersect(boundary_sep_chars);
        let all = if has_separator {
            body.clone().add(&sep)
        } else {
            body.clone()
        };
        let (body_ascii, body_has_non_ascii) = ascii_summary(&body);
        result.push(StartInfo {
            all,
            body,
            body_ascii,
            body_has_non_ascii,
            has_separator,
            body_overlaps_separator,
            completes_at_start,
        });
    }
    result
}

#[cfg(test)]
fn get_starting_chars(
    cursor: &mut NfaCursor,
    grammar: &LexicalGrammar,
    char_sets: &CharacterSetPool,
) -> (Vec<CharacterSet>, Vec<bool>) {
    let empty = CharacterSet::empty();
    let info = get_start_info(cursor, grammar, char_sets, &empty);
    (
        info.iter().map(|s| s.all.clone()).collect(),
        info.iter().map(|s| s.completes_at_start).collect(),
    )
}

fn get_following_chars(
    start_info: &[StartInfo],
    following_tokens: &[TokenSet],
) -> Vec<CharacterSet> {
    following_tokens
        .iter()
        .map(|following_tokens| {
            let mut chars = CharacterSet::empty();
            for token in following_tokens.iter() {
                if let SymbolView::Terminal(index) = token.view() {
                    chars = chars.add(&start_info[usize::from(index)].all);
                }
            }
            chars
        })
        .collect()
}

/// Hash a sorted slice of NFA state IDs to a single `u64` for use as a
/// visited-set key.
///
/// NOTE: This trades exact equality for speed. Two distinct state sets that
/// hash to the same `u64` will be treated as "already visited," potentially
/// causing the BFS to skip a state set. In practice the collision probability
/// is negligible (1 in 2^64 per comparison), but this is technically a
/// probabilistic optimization rather than an exact one.
#[inline]
fn hash_state_set(states: &[NfaStateId]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    states.hash(&mut h);
    h.finish()
}

struct ConflictAnalyzer<'a> {
    cursor: NfaCursor<'a>,
    grammar: &'a LexicalGrammar,
    char_sets: CharacterSetPool,
    start_info: &'a [StartInfo],
    following_chars: &'a [CharacterSet],
    nfa_state_to_var: Vec<usize>,
    visited_state_sets: FxHashSet<u64>,
    state_set_queue: Vec<Vec<NfaStateId>>,
}

impl ConflictAnalyzer<'_> {
    fn compute_status(&mut self, i: usize, j: usize) -> (TokenConflictStatus, TokenConflictStatus) {
        let a = &self.start_info[i];
        let b = &self.start_info[j];
        if !a.completes_at_start && !b.completes_at_start {
            let same_sep = a.has_separator == b.has_separator;
            let disjoint = if same_sep {
                // Both tokens either share the exact same separator prefix or have none.
                // When neither body can start on a separator character active at a body
                // boundary, leading separators advance both tokens in lockstep through
                // identical separator states, so they can only interact if their bodies
                // share a starting character.
                !a.body_overlaps_separator && !b.body_overlaps_separator && !a.body_intersects(b)
            } else {
                !a.all.does_intersect(&b.all)
            };
            if disjoint {
                let empty_a = if same_sep {
                    a.body.is_empty()
                } else {
                    a.all.is_empty()
                };
                let empty_b = if same_sep {
                    b.body.is_empty()
                } else {
                    b.all.is_empty()
                };
                let s0 = if empty_a {
                    TokenConflictStatus::empty()
                } else {
                    TokenConflictStatus::MATCHES_DIFFERENT_STRING
                };
                let s1 = if empty_b {
                    TokenConflictStatus::empty()
                } else {
                    TokenConflictStatus::MATCHES_DIFFERENT_STRING
                };
                return (s0, s1);
            }
        }

        self.visited_state_sets.clear();
        self.state_set_queue.clear();
        self.state_set_queue.push(vec![
            self.grammar.variables[i].start_state,
            self.grammar.variables[j].start_state,
        ]);
        let mut result = (TokenConflictStatus::empty(), TokenConflictStatus::empty());

        while let Some(state_set) = self.state_set_queue.pop() {
            // If only one of the two tokens could possibly match from this state, then
            // there is no reason to analyze any of its successors. Just record the fact
            // that the token matches a string that the other token does not match.
            let first_live_variable_index = self.nfa_state_to_var[state_set[0].index()];
            if state_set
                .iter()
                .all(|&s| self.nfa_state_to_var[s.index()] == first_live_variable_index)
            {
                if first_live_variable_index == i {
                    result
                        .0
                        .insert(TokenConflictStatus::MATCHES_DIFFERENT_STRING);
                } else {
                    result
                        .1
                        .insert(TokenConflictStatus::MATCHES_DIFFERENT_STRING);
                }
                continue;
            }

            // Don't pursue states where there's no potential for conflict.
            self.cursor.reset(&state_set);

            // Compute lazily: most BFS states have no completions, so
            // `within_separator` is never needed in those iterations.
            let mut within_separator: Option<bool> = None;

            // Examine each possible completed token in this state.
            let mut completion = None;
            for (id, precedence) in self.cursor.completions() {
                let sep = *within_separator
                    .get_or_insert_with(|| self.cursor.transition_chars().any(|(_, sep)| sep));
                if sep {
                    if id == i {
                        result.0.insert(TokenConflictStatus::DOES_MATCH_SEPARATORS);
                    } else {
                        result.1.insert(TokenConflictStatus::DOES_MATCH_SEPARATORS);
                    }
                }

                // If the other token has already completed, then this is
                // a same-string conflict.
                if let Some((prev_id, prev_precedence)) = completion {
                    if id == prev_id {
                        continue;
                    }

                    // Determine which of the two tokens is preferred.
                    let preferred_id;
                    if TokenConflictMap::prefer_token(
                        self.grammar,
                        (prev_precedence, prev_id),
                        (precedence, id),
                    ) {
                        preferred_id = prev_id;
                    } else {
                        preferred_id = id;
                        completion = Some((id, precedence));
                    }

                    if preferred_id == i {
                        result.0.insert(TokenConflictStatus::MATCHES_SAME_STRING);
                    } else {
                        result.1.insert(TokenConflictStatus::MATCHES_SAME_STRING);
                    }
                } else {
                    completion = Some((id, precedence));
                }
            }

            // Examine each possible transition from this state to detect substring conflicts.
            for transition in self.cursor.transitions(&mut self.char_sets) {
                // If there is already a completed token in this state, then determine
                // if the next state can also match the completed token. If so, then
                // this is *not* a conflict.
                if let Some((completed_id, completed_precedence)) = completion {
                    let mut advanced_id = None;
                    let mut successor_contains_completed_id = false;
                    let mut prev_var = None;
                    for &state_id in &transition.states {
                        let var_id = self.nfa_state_to_var[state_id.index()];
                        if prev_var == Some(var_id) {
                            continue;
                        }
                        prev_var = Some(var_id);
                        if var_id == completed_id {
                            successor_contains_completed_id = true;
                            break;
                        }
                        advanced_id = Some(var_id);
                    }

                    // Determine which action is preferred: matching the already complete
                    // token, or continuing on to try and match the other longer token.
                    if let (Some(advanced_id), false) =
                        (advanced_id, successor_contains_completed_id)
                    {
                        if TokenConflictMap::prefer_non_continuing_transition(
                            &transition,
                            completed_precedence,
                            within_separator.unwrap_or(false),
                        ) {
                            if advanced_id == i {
                                result
                                    .0
                                    .insert(TokenConflictStatus::DOES_MATCH_CONTINUATION);
                                if self
                                    .char_sets
                                    .get(transition.characters)
                                    .does_intersect(&self.following_chars[j])
                                {
                                    result.0.insert(TokenConflictStatus::DOES_MATCH_VALID_CONT);
                                }
                            } else {
                                result
                                    .1
                                    .insert(TokenConflictStatus::DOES_MATCH_CONTINUATION);
                                if self
                                    .char_sets
                                    .get(transition.characters)
                                    .does_intersect(&self.following_chars[i])
                                {
                                    result.1.insert(TokenConflictStatus::DOES_MATCH_VALID_CONT);
                                }
                            }
                        } else if completed_id == i {
                            result.0.insert(TokenConflictStatus::MATCHES_PREFIX);
                        } else {
                            result.1.insert(TokenConflictStatus::MATCHES_PREFIX);
                        }
                    }
                }

                if self
                    .visited_state_sets
                    .insert(hash_state_set(&transition.states))
                {
                    self.state_set_queue.push(transition.states);
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        grammars::VariableType,
        prepare_grammar::{LexicalToken, expand_tokens},
        rules::{Precedence, RulePool, Symbol},
    };

    #[test]
    fn test_starting_characters() {
        let mut pool = RulePool::default();
        let empty = pool.intern("");
        let t0 = {
            let v = pool.intern("[a-f]1|0x\\d");
            pool.pattern(v, empty)
        };
        let t1 = {
            let v = pool.intern("d*ef");
            pool.pattern(v, empty)
        };
        let vars = vec![
            LexicalToken {
                name: pool.intern("token_0"),
                kind: VariableType::Named,
                root: t0,
            },
            LexicalToken {
                name: pool.intern("token_1"),
                kind: VariableType::Named,
                root: t1,
            },
        ];
        let grammar = expand_tokens(&mut pool, &vars, &[], &mut Vec::new()).unwrap();

        let mut cursor = NfaCursor::new(&grammar.nfa, &[]);
        let (starting_chars, _) = get_starting_chars(&mut cursor, &grammar, &grammar.nfa.char_sets);
        assert_eq!(
            starting_chars[0],
            CharacterSet::empty().add_range('a', 'f').add_char('0')
        );
        assert_eq!(starting_chars[1], CharacterSet::empty().add_range('d', 'e'));
    }

    #[test]
    fn test_token_conflicts() {
        let mut pool = RulePool::default();
        let empty = pool.intern("");
        let in_tok = {
            let s = pool.intern("in");
            pool.string(s)
        };
        let ident = {
            let v = pool.intern("\\w+");
            pool.pattern(v, empty)
        };
        let instanceof = {
            let s = pool.intern("instanceof");
            pool.string(s)
        };
        let vars = vec![
            LexicalToken {
                name: pool.intern("in"),
                kind: VariableType::Named,
                root: in_tok,
            },
            LexicalToken {
                name: pool.intern("identifier"),
                kind: VariableType::Named,
                root: ident,
            },
            LexicalToken {
                name: pool.intern("instanceof"),
                kind: VariableType::Named,
                root: instanceof,
            },
        ];
        let grammar = expand_tokens(&mut pool, &vars, &[], &mut Vec::new()).unwrap();

        let var = |name| index_of_var(&pool, &grammar, name);

        let token_map = TokenConflictMap::new(
            &grammar,
            &[
                std::iter::once(&Symbol::terminal(var("identifier")))
                    .copied()
                    .collect(),
                std::iter::once(&Symbol::terminal(var("in")))
                    .copied()
                    .collect(),
                std::iter::once(&Symbol::terminal(var("identifier")))
                    .copied()
                    .collect(),
            ],
        );

        // Given the string "in", the `in` token is preferrred over the `identifier` token
        assert!(token_map.does_match_same_string(var("in"), var("identifier")));
        assert!(!token_map.does_match_same_string(var("identifier"), var("in")));

        // Depending on what character follows, the string "in" may be treated as part of an
        // `identifier` token
        assert!(token_map.does_conflict(var("identifier"), var("in")));

        // Depending on what character follows, the string "instanceof" may be treated as part
        // of an `identifier` token
        assert!(token_map.does_conflict(var("identifier"), var("instanceof")));
        assert!(token_map.does_conflict(var("instanceof"), var("in")));
    }

    #[test]
    fn test_token_conflicts_with_separators() {
        let mut pool = RulePool::default();
        let empty = pool.intern("");
        let sep = {
            let v = pool.intern("\\s");
            pool.pattern(v, empty)
        };
        let x = {
            let s = pool.intern("x");
            pool.string(s)
        };
        let newline = {
            let s = pool.intern("\n");
            pool.string(s)
        };
        let vars = vec![
            LexicalToken {
                name: pool.intern("x"),
                kind: VariableType::Named,
                root: x,
            },
            LexicalToken {
                name: pool.intern("newline"),
                kind: VariableType::Named,
                root: newline,
            },
        ];
        let grammar = expand_tokens(&mut pool, &vars, &[sep], &mut Vec::new()).unwrap();

        let var = |name| index_of_var(&pool, &grammar, name);

        let token_map = TokenConflictMap::new(&grammar, &vec![TokenSet::new(); 4]);

        assert!(token_map.does_conflict(var("newline"), var("x")));
        assert!(!token_map.does_conflict(var("x"), var("newline")));
    }

    #[test]
    fn test_token_conflicts_with_open_ended_tokens() {
        let mut pool = RulePool::default();
        let empty = pool.intern("");
        let sep = {
            let v = pool.intern("\\s");
            pool.pattern(v, empty)
        };
        let x = {
            let s = pool.intern("x");
            pool.string(s)
        };
        let anything = {
            let v = pool.intern(".*");
            let pat = pool.pattern(v, empty);
            pool.prec(Precedence::Integer(-1), pat)
        };
        let vars = vec![
            LexicalToken {
                name: pool.intern("x"),
                kind: VariableType::Named,
                root: x,
            },
            LexicalToken {
                name: pool.intern("anything"),
                kind: VariableType::Named,
                root: anything,
            },
        ];
        let grammar = expand_tokens(&mut pool, &vars, &[sep], &mut Vec::new()).unwrap();

        let var = |name| index_of_var(&pool, &grammar, name);

        let token_map = TokenConflictMap::new(&grammar, &vec![TokenSet::new(); 4]);

        assert!(token_map.does_match_shorter_or_longer(var("anything"), var("x")));
        assert!(!token_map.does_match_shorter_or_longer(var("x"), var("anything")));
    }

    fn index_of_var(pool: &RulePool, grammar: &LexicalGrammar, name: &str) -> usize {
        grammar
            .variables
            .iter()
            .position(|v| pool.resolve(v.name) == name)
            .unwrap()
    }
}
