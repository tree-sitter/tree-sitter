use std::cmp::Ordering;

use bitflags::bitflags;
use rustc_hash::FxHashSet;

use crate::{
    build_tables::item::TokenSetDisplay,
    grammars::{LexicalGrammar, SyntaxGrammar},
    nfa::{CharacterSet, CharacterSetPool, NfaCursor, NfaStateId, NfaTransition},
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
    #[expect(dead_code, reason = "Debugging aid")]
    following_tokens: Vec<TokenSet>,
    #[allow(dead_code, reason = "Debugging/test aid")]
    starting_chars_by_index: Vec<CharacterSet>,
    #[expect(dead_code, reason = "Debugging aid")]
    following_chars_by_index: Vec<CharacterSet>,
    /// Per-row bitsets for fast batch conflict checks.
    /// Row `i` spans `[i * row_words .. (i+1) * row_words]`.
    /// Bit `j` is set iff [`does_conflict(i, j)`](Self::does_conflict) || [`does_match_prefix(i,
    /// j)`](Self::does_match_prefix).
    pub(crate) conflict_or_prefix_bits: Vec<u64>,
    /// Bit `j` is set iff [`does_overlap(i, j)`](Self::does_overlap) || [`does_overlap(j,
    /// i)`](Self::does_overlap).
    pub(crate) overlap_either_bits: Vec<u64>,
    pub(crate) row_words: usize,
}

impl TokenConflictMap {
    /// Create a token conflict map based on a lexical grammar, which describes the structure
    /// of each token, and a `following_token` map, which indicates which tokens may appear
    /// immediately after each other token.
    ///
    /// This analyzes the possible kinds of overlap between each pair of tokens and stores
    /// them in a matrix.
    #[must_use]
    pub fn new(grammar: &LexicalGrammar, following_tokens: Vec<TokenSet>) -> Self {
        let mut cursor = NfaCursor::new(&grammar.nfa, Vec::new());
        // The NFA's pool can't be changed here, and the sets this analysis creates aren't needed
        // once the map is built. So they go into a copy of the pool, in which the NFA's ids stay
        // valid, and which is dropped at the end.
        let char_sets = grammar.nfa.char_sets.clone();
        let (starting_chars, completes_at_start) =
            get_starting_chars(&mut cursor, grammar, &char_sets);
        let following_chars = get_following_chars(&starting_chars, &following_tokens);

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
            starting_chars: &starting_chars,
            completes_at_start: &completes_at_start,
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

        // Precompute per-row bitsets for vectorized check_token_conflicts.
        let row_words = n.div_ceil(64);
        let conflict_mask = TokenConflictStatus::DOES_MATCH_VALID_CONT
            | TokenConflictStatus::DOES_MATCH_SEPARATORS
            | TokenConflictStatus::MATCHES_SAME_STRING
            | TokenConflictStatus::MATCHES_PREFIX;
        let overlap_mask = TokenConflictStatus::DOES_MATCH_SEPARATORS
            | TokenConflictStatus::MATCHES_PREFIX
            | TokenConflictStatus::MATCHES_SAME_STRING
            | TokenConflictStatus::DOES_MATCH_CONTINUATION;

        let mut conflict_or_prefix_bits = vec![0u64; n * row_words];
        let mut overlap_either_bits = vec![0u64; n * row_words];
        for i in 0..n {
            let row_base = i * row_words;
            for j in 0..n {
                let entry_ij = status_matrix[matrix_index(n, i, j)];
                if entry_ij.intersects(conflict_mask) {
                    conflict_or_prefix_bits[row_base + j / 64] |= 1u64 << (j % 64);
                }
                let entry_ji = status_matrix[matrix_index(n, j, i)];
                if entry_ij.intersects(overlap_mask) || entry_ji.intersects(overlap_mask) {
                    overlap_either_bits[row_base + j / 64] |= 1u64 << (j % 64);
                }
            }
        }

        Self {
            n,
            status_matrix,
            following_tokens,
            starting_chars_by_index: starting_chars,
            following_chars_by_index: following_chars,
            conflict_or_prefix_bits,
            overlap_either_bits,
            row_words,
        }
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
        debug_assert!(i < self.n && j < self.n, "token indices out of bounds");
        // Safety: i < n and j < n imply n*i+j < n*n == status_matrix.len().
        let entry = unsafe { *self.status_matrix.get_unchecked(matrix_index(self.n, i, j)) };
        entry.intersects(
            TokenConflictStatus::DOES_MATCH_VALID_CONT
                | TokenConflictStatus::DOES_MATCH_SEPARATORS
                | TokenConflictStatus::MATCHES_SAME_STRING,
        )
    }

    /// Does token `i` match any strings that are *prefixes* of strings matched by `j`?
    #[inline]
    #[must_use]
    #[allow(dead_code)]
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
}

#[expect(dead_code, reason = "Debugging aid")]
struct TokenConflictMapDisplay<'a>(
    pub &'a TokenConflictMap,
    pub &'a LexicalGrammar,
    pub &'a StrPool,
);

impl std::fmt::Debug for TokenConflictMapDisplay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        writeln!(f, "TokenConflictMap {{")?;

        let syntax_grammar = SyntaxGrammar::default();

        writeln!(f, "  following_tokens: {{")?;
        for (i, following_tokens) in self.0.following_tokens.iter().enumerate() {
            writeln!(
                f,
                "    follow({:?}): {},",
                self.2.resolve(self.1.variables[i].name),
                TokenSetDisplay(following_tokens, &syntax_grammar, self.1, self.2)
            )?;
        }
        writeln!(f, "  }},")?;

        writeln!(f, "  starting_characters: {{")?;
        for i in 0..self.0.n {
            writeln!(
                f,
                "    {:?}: {:?},",
                self.2.resolve(self.1.variables[i].name),
                self.0.starting_chars_by_index[i]
            )?;
        }
        writeln!(f, "  }},")?;

        writeln!(f, "  following_characters: {{")?;
        for i in 0..self.0.n {
            writeln!(
                f,
                "    {:?}: {:?},",
                self.2.resolve(self.1.variables[i].name),
                self.0.following_chars_by_index[i]
            )?;
        }
        writeln!(f, "  }},")?;

        writeln!(f, "  status_matrix: {{")?;
        for i in 0..self.0.n {
            writeln!(f, "    {:?}: {{", self.2.resolve(self.1.variables[i].name))?;
            for j in 0..self.0.n {
                writeln!(
                    f,
                    "      {:?}: {:?},",
                    self.2.resolve(self.1.variables[j].name),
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

fn get_starting_chars(
    cursor: &mut NfaCursor,
    grammar: &LexicalGrammar,
    char_sets: &CharacterSetPool,
) -> (Vec<CharacterSet>, Vec<bool>) {
    let mut result = Vec::with_capacity(grammar.variables.len());
    let mut completes_at_start = Vec::with_capacity(grammar.variables.len());
    for variable in &grammar.variables {
        cursor.reset(vec![variable.start_state]);
        completes_at_start.push(cursor.completions().next().is_some());
        let mut all_chars = CharacterSet::empty();
        for (chars, _) in cursor.transition_chars() {
            all_chars = all_chars.add(char_sets.get(chars));
        }
        result.push(all_chars);
    }
    (result, completes_at_start)
}

fn get_following_chars(
    starting_chars: &[CharacterSet],
    following_tokens: &[TokenSet],
) -> Vec<CharacterSet> {
    following_tokens
        .iter()
        .map(|following_tokens| {
            let mut chars = CharacterSet::empty();
            for token in following_tokens.iter() {
                if let SymbolView::Terminal(index) = token.view() {
                    chars = chars.add(&starting_chars[usize::from(index)]);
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
    starting_chars: &'a [CharacterSet],
    completes_at_start: &'a [bool],
    following_chars: &'a [CharacterSet],
    nfa_state_to_var: Vec<usize>,
    visited_state_sets: FxHashSet<u64>,
    state_set_queue: Vec<Vec<NfaStateId>>,
}

impl ConflictAnalyzer<'_> {
    fn compute_status(&mut self, i: usize, j: usize) -> (TokenConflictStatus, TokenConflictStatus) {
        if !self.completes_at_start[i]
            && !self.completes_at_start[j]
            && !self.starting_chars[i].does_intersect(&self.starting_chars[j])
        {
            let s0 = if self.starting_chars[i].is_empty() {
                TokenConflictStatus::empty()
            } else {
                TokenConflictStatus::MATCHES_DIFFERENT_STRING
            };
            let s1 = if self.starting_chars[j].is_empty() {
                TokenConflictStatus::empty()
            } else {
                TokenConflictStatus::MATCHES_DIFFERENT_STRING
            };
            return (s0, s1);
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
            self.cursor.reset(state_set);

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
                let mut can_advance = true;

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
                        if TokenConflictMap::prefer_transition(
                            self.grammar,
                            &transition,
                            completed_id,
                            completed_precedence,
                            within_separator.unwrap_or(false),
                        ) {
                            can_advance = true;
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

                if can_advance
                    && self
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

        let token_map = TokenConflictMap::new(&grammar, Vec::new());

        assert_eq!(
            token_map.starting_chars_by_index[0],
            CharacterSet::empty().add_range('a', 'f').add_char('0')
        );
        assert_eq!(
            token_map.starting_chars_by_index[1],
            CharacterSet::empty().add_range('d', 'e')
        );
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
            vec![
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

        let token_map = TokenConflictMap::new(&grammar, vec![TokenSet::new(); 4]);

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

        let token_map = TokenConflictMap::new(&grammar, vec![TokenSet::new(); 4]);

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
