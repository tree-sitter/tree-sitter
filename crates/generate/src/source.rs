use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A 1-based source location in a grammar JavaScript file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: PathBuf,
    pub line: u32,
    pub column: u32,
}

impl std::fmt::Display for SourceLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.file.display(), self.line, self.column)
    }
}

/// Source location paired with an optional source-line excerpt and caret column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSnippet {
    pub location: SourceLocation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caret_column: Option<u32>,
}

impl SourceSnippet {
    /// Format this snippet followed by `message`.
    pub fn fmt_with<T: std::fmt::Display>(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        message: &T,
    ) -> std::fmt::Result {
        writeln!(f, "{}", self.location)?;
        if let Some(line) = &self.source_line {
            writeln!(f, "  {line}")?;
            if let Some(col) = self.caret_column {
                write!(f, "  ")?;
                // Preserve tabs so the caret aligns with the source line's tab stops.
                for c in line.chars().take(col.saturating_sub(1) as usize) {
                    write!(f, "{}", if c == '\t' { '\t' } else { ' ' })?;
                }
                writeln!(f, "^")?;
            }
        }
        write!(f, "{message}")
    }
}

pub struct OptionalRenderedSource<'a, T> {
    snippet: Option<&'a SourceSnippet>,
    message: &'a T,
}

impl<T: std::fmt::Display> std::fmt::Display for OptionalRenderedSource<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(snippet) = self.snippet {
            snippet.fmt_with(f, self.message)
        } else {
            self.message.fmt(f)
        }
    }
}

pub const fn render_opt<'a, T: std::fmt::Display>(
    snippet: Option<&'a SourceSnippet>,
    message: &'a T,
) -> OptionalRenderedSource<'a, T> {
    OptionalRenderedSource { snippet, message }
}

#[cfg(feature = "qjs-rt")]
mod native {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use indexmap::IndexMap;
    use rustc_hash::{FxHashMap, FxHashSet};
    use serde::{Deserialize, Deserializer, de};

    use super::{SourceLocation, SourceSnippet};
    use crate::{
        Diagnostic, GenerateError, NullCharacterLocation, NullCharacterSource, ParseGrammarError,
        ParseTableBuilderError, PrepareGrammarError, RedundantMergeableExternalReason,
        VariableInfoError,
        parse_grammar::{PrecedenceValueJSON, RuleJSON},
        prepare_grammar::{
            ExpandRepeatsError, ExpandRuleError, ExpandTokensError, ExtractTokensError,
            FlattenGrammarError, InternSymbolsError, ProcessInlinesError, ValidateExtrasError,
            ValidatePrecedenceError,
        },
    };

    #[derive(Debug, Default)]
    pub struct SourceStore {
        base_dir: PathBuf,
        files: FxHashMap<PathBuf, Arc<str>>,
        wrapped: FxHashSet<PathBuf>,
    }

    impl SourceStore {
        pub fn new(base_dir: PathBuf) -> Self {
            Self {
                base_dir,
                files: FxHashMap::default(),
                wrapped: FxHashSet::default(),
            }
        }

        pub fn insert(&mut self, file: PathBuf, contents: Arc<str>) {
            self.files.insert(file, contents);
        }

        pub fn get(&self, file: &Path) -> Option<Arc<str>> {
            self.files.get(file).cloned()
        }

        pub fn mark_wrapped(&mut self, file: PathBuf) {
            self.wrapped.insert(file);
        }

        pub fn line(&self, file: &Path, line: u32) -> Option<&str> {
            let index = line.checked_sub(1)? as usize;
            self.files
                .get(file)?
                .split('\n')
                .nth(index)
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
        }

        pub fn snippet(&self, raw: &SourceLocation) -> SourceSnippet {
            let line = if self.wrapped.contains(&raw.file) {
                raw.line.saturating_sub(1).max(1)
            } else {
                raw.line
            };
            let source_line = self.line(&raw.file, line);
            let column = source_line.map_or(raw.column, |l| byte_col_to_char_col(l, raw.column));
            let display_file = raw
                .file
                .strip_prefix(&self.base_dir)
                .unwrap_or(&raw.file)
                .to_path_buf();
            SourceSnippet {
                location: SourceLocation {
                    file: display_file,
                    line,
                    column,
                },
                source_line: source_line.map(Into::into),
                caret_column: source_line.map(|_| column),
            }
        }
    }

    /// Convert a 1-based UTF-8 byte column (as reported by `QuickJS`) to a 1-based char column.
    fn byte_col_to_char_col(line: &str, byte_col: u32) -> u32 {
        let mut end = (byte_col.saturating_sub(1) as usize).min(line.len());
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        (line[..end].chars().count() + 1) as u32
    }

    #[derive(Debug, Default, Deserialize)]
    struct SourceNode {
        #[serde(default)]
        loc: Option<SourceLocation>,
        #[serde(default)]
        content: Option<Box<Self>>,
        #[serde(default)]
        members: Vec<Self>,
    }

    #[derive(Debug, Default, Deserialize)]
    struct SourceTree {
        #[serde(default)]
        root: Option<SourceLocation>,
        #[serde(default)]
        word: Option<SourceLocation>,
        #[serde(default)]
        supertypes: Vec<Option<SourceLocation>>,
        #[serde(default)]
        inline: Vec<Option<SourceLocation>>,
        #[serde(default)]
        conflicts: Vec<Vec<Option<SourceLocation>>>,
        #[serde(default)]
        rules: FxHashMap<Box<str>, SourceNode>,
        #[serde(default)]
        extras: Vec<SourceNode>,
        #[serde(default)]
        externals: Vec<SourceNode>,
        #[serde(default)]
        mergeable_externals: Vec<SourceNode>,
        #[serde(default)]
        reserved: FxHashMap<Box<str>, Vec<SourceNode>>,
        #[serde(default)]
        precedences: Vec<Vec<SourceNode>>,
    }

    fn deserialize_ordered_rules<'de, D>(
        deserializer: D,
    ) -> Result<IndexMap<String, RuleJSON>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = IndexMap<String, RuleJSON>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of rule names to rules")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut rules = IndexMap::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((k, v)) = map.next_entry()? {
                    rules.insert(k, v);
                }
                Ok(rules)
            }
        }
        deserializer.deserialize_map(Visitor)
    }

    #[derive(Deserialize)]
    struct ParsedGrammar {
        #[serde(default, deserialize_with = "deserialize_ordered_rules")]
        rules: IndexMap<String, RuleJSON>,
        #[serde(default)]
        precedences: Vec<Vec<RuleJSON>>,
        #[serde(default)]
        conflicts: Vec<Vec<String>>,
        #[serde(default)]
        externals: Vec<RuleJSON>,
        #[serde(default)]
        mergeable_externals: Vec<RuleJSON>,
        #[serde(default)]
        extras: Vec<RuleJSON>,
        #[serde(default)]
        inline: Vec<String>,
        #[serde(default)]
        supertypes: Vec<String>,
        #[serde(default)]
        reserved: FxHashMap<String, Vec<RuleJSON>>,
    }

    struct ResolvedData {
        grammar: ParsedGrammar,
        tree: SourceTree,
    }

    enum SourceState {
        /// Raw source-tree JSON emitted by `dsl.js`, not yet deserialized.
        Unresolved(String),
        /// Lazily parsed grammar and parallel source tree (`None` if deserialization failed).
        Resolved(Option<Box<ResolvedData>>),
    }

    impl SourceState {
        fn resolve(&mut self, grammar_json: &str) -> Option<&ResolvedData> {
            if let Self::Unresolved(ref sources_json) = *self {
                let resolved = serde_json::from_str::<ParsedGrammar>(grammar_json)
                    .ok()
                    .and_then(|grammar| {
                        let tree = serde_json::from_str::<SourceTree>(sources_json).ok()?;
                        Some(Box::new(ResolvedData { grammar, tree }))
                    });
                *self = Self::Resolved(resolved);
            }
            match self {
                Self::Resolved(data) => data.as_deref(),
                Self::Unresolved(_) => unreachable!(),
            }
        }
    }

    /// Lazy cold-path source resolver retained alongside native grammar evaluation.
    ///
    /// Deserialization is deferred until [`Self::enrich_error`] or [`Self::enrich_diagnostics`]
    /// actually needs a source location.
    pub struct SourceContext {
        /// Raw or lazily deserialized source-location tree and grammar structure.
        state: SourceState,
        /// In-memory file contents and wrapper metadata captured during `QuickJS` evaluation.
        sources: SourceStore,
    }

    impl SourceContext {
        pub const fn new(sources_json: String, sources: SourceStore) -> Self {
            Self {
                state: SourceState::Unresolved(sources_json),
                sources,
            }
        }

        pub fn enrich_error(&mut self, grammar_json: &str, error: &mut GenerateError) {
            let target_slot = match error {
                GenerateError::ParseGrammar { source, .. }
                | GenerateError::Prepare { source, .. }
                | GenerateError::VariableInfo { source, .. }
                | GenerateError::BuildTables { source, .. }
                | GenerateError::SuperTypeCycle { source, .. } => {
                    if source.is_some() {
                        return;
                    }
                    true
                }
                _ => false,
            };
            if !target_slot {
                return;
            }
            let Some(data) = self.state.resolve(grammar_json) else {
                return;
            };
            let Some(loc) = resolve_error_location(&data.grammar, &data.tree, error) else {
                return;
            };
            let snippet = self.sources.snippet(loc);
            match error {
                GenerateError::ParseGrammar { source, .. }
                | GenerateError::Prepare { source, .. }
                | GenerateError::VariableInfo { source, .. }
                | GenerateError::BuildTables { source, .. }
                | GenerateError::SuperTypeCycle { source, .. } => *source = Some(snippet),
                _ => {}
            }
        }

        pub fn enrich_diagnostics(&mut self, grammar_json: &str, diagnostics: &mut [Diagnostic]) {
            if diagnostics.is_empty() {
                return;
            }
            let Some(data) = self.state.resolve(grammar_json) else {
                return;
            };
            let mut claimed = FxHashSet::default();
            for diag in diagnostics.iter_mut() {
                if diag.source().is_some() {
                    continue;
                }
                let Some((id, loc)) =
                    resolve_diagnostic_location(&data.grammar, &data.tree, diag, &claimed)
                else {
                    continue;
                };
                if let Some(id) = id {
                    claimed.insert(id);
                }
                if let Some(slot) = diag.source_mut() {
                    *slot = Some(self.sources.snippet(loc));
                }
            }
        }
    }

    fn resolve_rule_name<'a>(grammar: &'a ParsedGrammar, name: &'a str) -> Option<&'a str> {
        if grammar.rules.contains_key(name) {
            return Some(name);
        }
        // Auxiliary tokens extracted from rule `foo` are named `foo_token1`, `foo_token2`, etc.
        if let Some((base, suffix)) = name.rsplit_once("_token")
            && !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && grammar.rules.contains_key(base)
        {
            return Some(base);
        }
        None
    }

    fn rule_root_loc<'a>(tree: &'a SourceTree, name: &str) -> Option<&'a SourceLocation> {
        tree.rules
            .get(name)
            .and_then(|n| n.loc.as_ref())
            .or(tree.root.as_ref())
    }

    fn find_in_rule<'a>(
        rule: &'a RuleJSON,
        src: Option<&'a SourceNode>,
        fallback: Option<&'a SourceLocation>,
        claimed: &FxHashSet<usize>,
        in_token: bool,
        pred: &impl Fn(&RuleJSON, bool) -> bool,
    ) -> Option<(usize, &'a SourceLocation)> {
        let loc = src.and_then(|s| s.loc.as_ref()).or(fallback);
        let id = std::ptr::from_ref(rule) as usize;
        if pred(rule, in_token) && !claimed.contains(&id) {
            return loc.map(|l| (id, l));
        }
        match rule {
            #[rustfmt::skip]
        RuleJSON::ALIAS { content, .. } | RuleJSON::FIELD { content, .. }
        | RuleJSON::REPEAT { content } | RuleJSON::REPEAT1 { content }
        | RuleJSON::PREC_DYNAMIC { content, .. } | RuleJSON::PREC_LEFT { content, .. }
        | RuleJSON::PREC_RIGHT { content, .. } | RuleJSON::PREC { content, .. }
        | RuleJSON::RESERVED { content, .. } => find_in_rule(
            content,
            src.and_then(|s| s.content.as_deref()),
            loc,
            claimed,
            in_token,
            pred,
        ),
            RuleJSON::TOKEN { content } | RuleJSON::IMMEDIATE_TOKEN { content } => find_in_rule(
                content,
                src.and_then(|s| s.content.as_deref()),
                loc,
                claimed,
                true,
                pred,
            ),
            RuleJSON::CHOICE { members } | RuleJSON::SEQ { members } => {
                let member_srcs = src.map_or(&[][..], |s| s.members.as_slice());
                for (i, member) in members.iter().enumerate() {
                    if let Some(found) =
                        find_in_rule(member, member_srcs.get(i), loc, claimed, in_token, pred)
                    {
                        return Some(found);
                    }
                }
                None
            }
            #[rustfmt::skip]
        RuleJSON::BLANK | RuleJSON::STRING { .. } | RuleJSON::PATTERN { .. }
        | RuleJSON::SYMBOL { .. } | RuleJSON::EOF => None,
        }
    }

    fn find_in_list<'a>(
        rules: &'a [RuleJSON],
        srcs: &'a [SourceNode],
        fallback: Option<&'a SourceLocation>,
        claimed: &FxHashSet<usize>,
        pred: &impl Fn(&RuleJSON, bool) -> bool,
    ) -> Option<(usize, &'a SourceLocation)> {
        for (i, rule) in rules.iter().enumerate() {
            if let Some(found) = find_in_rule(rule, srcs.get(i), fallback, claimed, false, pred) {
                return Some(found);
            }
        }
        None
    }

    fn find_in_named_rule<'a>(
        grammar: &'a ParsedGrammar,
        tree: &'a SourceTree,
        name: &str,
        claimed: &FxHashSet<usize>,
        pred: impl Fn(&RuleJSON, bool) -> bool,
    ) -> Option<(usize, &'a SourceLocation)> {
        let rule = grammar.rules.get(name)?;
        find_in_rule(
            rule,
            tree.rules.get(name),
            tree.root.as_ref(),
            claimed,
            false,
            &pred,
        )
    }

    fn find_in_all_rules<'a>(
        grammar: &'a ParsedGrammar,
        tree: &'a SourceTree,
        claimed: &FxHashSet<usize>,
        pred: &impl Fn(&RuleJSON, bool) -> bool,
    ) -> Option<(usize, &'a SourceLocation)> {
        for (name, rule) in &grammar.rules {
            if let Some(found) = find_in_rule(
                rule,
                tree.rules.get(name.as_str()),
                tree.root.as_ref(),
                claimed,
                false,
                pred,
            ) {
                return Some(found);
            }
        }
        None
    }

    fn find_symbol_in_list<'a>(
        rules: &'a [RuleJSON],
        srcs: &'a [SourceNode],
        fallback: Option<&'a SourceLocation>,
        symbol: &str,
    ) -> Option<&'a SourceLocation> {
        let empty = FxHashSet::default();
        find_in_list(
            rules,
            srcs,
            fallback,
            &empty,
            &|r, _| matches!(r, RuleJSON::SYMBOL { name } if name == symbol),
        )
        .map(|(_, loc)| loc)
    }

    fn find_expand_rule_node<'a>(
        rule: &'a RuleJSON,
        src: Option<&'a SourceNode>,
        fallback: Option<&'a SourceLocation>,
        err: &ExpandRuleError,
    ) -> Option<&'a SourceLocation> {
        let empty = FxHashSet::default();
        match err {
        ExpandRuleError::UnexpectedEof => {
            find_in_rule(rule, src, fallback, &empty, false, &|r, _| {
                matches!(r, RuleJSON::EOF)
            })
        }
        ExpandRuleError::Parse(regex_err) => {
            find_in_rule(rule, src, fallback, &empty, false, &|r, _| {
                matches!(r, RuleJSON::PATTERN { value, .. } if value == regex_err.pattern.as_ref())
            })
            .or_else(|| {
                find_in_rule(rule, src, fallback, &empty, false, &|r, _| {
                    matches!(r, RuleJSON::PATTERN { .. })
                })
            })
        }
        ExpandRuleError::ExpandRegex(_) => {
            find_in_rule(rule, src, fallback, &empty, false, &|r, _| {
                matches!(r, RuleJSON::PATTERN { .. })
            })
        }
        _ => None,
    }
    .map(|(_, loc)| loc)
    }

    fn find_list_name_loc<'a>(
        names: &[String],
        srcs: &'a [Option<SourceLocation>],
        target: &str,
    ) -> Option<&'a SourceLocation> {
        let i = names.iter().position(|n| n == target)?;
        srcs.get(i)?.as_ref()
    }

    fn resolve_error_location<'a>(
        grammar: &'a ParsedGrammar,
        tree: &'a SourceTree,
        error: &GenerateError,
    ) -> Option<&'a SourceLocation> {
        let empty = FxHashSet::default();
        let root = tree.root.as_ref();
        match error {
        GenerateError::ParseGrammar { error: err, .. } => match err {
            ParseGrammarError::InvalidExtra => find_in_list(
                &grammar.extras,
                &tree.extras,
                root,
                &empty,
                &|r, _| matches!(r, RuleJSON::STRING { value } if value.is_empty()),
            )
            .map(|(_, l)| l)
            .or(root),
            ParseGrammarError::Unexpected => {
                for (i, list) in grammar.precedences.iter().enumerate() {
                    let srcs = tree.precedences.get(i).map_or(&[][..], Vec::as_slice);
                    if let Some((_, l)) = find_in_list(list, srcs, root, &empty, &|r, _| {
                        !matches!(r, RuleJSON::STRING { .. } | RuleJSON::SYMBOL { .. })
                    }) {
                        return Some(l);
                    }
                }
                root
            }
            ParseGrammarError::UnexpectedRule { symbol, rule } => {
                find_in_named_rule(grammar, tree, rule, &empty, |r, in_token| {
                    in_token && matches!(r, RuleJSON::SYMBOL { name } if name == symbol.as_ref())
                })
                .map(|(_, l)| l)
                .or_else(|| rule_root_loc(tree, rule))
            }
            ParseGrammarError::UnexpectedRuleInExtra(symbol) => find_in_list(
                &grammar.extras,
                &tree.extras,
                root,
                &empty,
                &|r, in_token| {
                    in_token && matches!(r, RuleJSON::SYMBOL { name } if name == symbol.as_ref())
                },
            )
            .map(|(_, l)| l)
            .or(root),
            ParseGrammarError::UnexpectedRuleInExternal(symbol) => find_in_list(
                &grammar.externals,
                &tree.externals,
                root,
                &empty,
                &|r, in_token| {
                    in_token && matches!(r, RuleJSON::SYMBOL { name } if name == symbol.as_ref())
                },
            )
            .map(|(_, l)| l)
            .or(root),
            ParseGrammarError::UnexpectedRuleInMergeableExternal(symbol) => find_in_list(
                &grammar.mergeable_externals,
                &tree.mergeable_externals,
                root,
                &empty,
                &|r, in_token| {
                    in_token && matches!(r, RuleJSON::SYMBOL { name } if name == symbol.as_ref())
                },
            )
            .map(|(_, l)| l)
            .or(root),
            ParseGrammarError::UnexpectedRuleInReserved {
                symbol,
                reserved_word_set,
            } => grammar
                .reserved
                .get(reserved_word_set.as_ref())
                .and_then(|set| {
                    let srcs = tree
                        .reserved
                        .get(reserved_word_set.as_ref())
                        .map_or(&[][..], Vec::as_slice);
                    find_in_list(set, srcs, root, &empty, &|r, in_token| {
                        in_token && matches!(r, RuleJSON::SYMBOL { name } if name == symbol.as_ref())
                    })
                    .map(|(_, l)| l)
                })
                .or(root),
            ParseGrammarError::InvalidReservedWordSet(_) | ParseGrammarError::Serialization(_) => {
                None
            }
        },
        GenerateError::Prepare { error: err, .. } => match err {
            PrepareGrammarError::ValidatePrecedences(ValidatePrecedenceError::Undeclared(u)) => {
                find_in_named_rule(grammar, tree, &u.rule, &empty, |r, _| {
                    matches!(
                        r,
                        RuleJSON::PREC { value: PrecedenceValueJSON::Name(n), .. }
                        | RuleJSON::PREC_LEFT { value: PrecedenceValueJSON::Name(n), .. }
                        | RuleJSON::PREC_RIGHT { value: PrecedenceValueJSON::Name(n), .. }
                        if n == u.precedence.as_ref()
                    )
                })
                .map(|(_, l)| l)
                .or_else(|| rule_root_loc(tree, &u.rule))
            }
            PrepareGrammarError::ValidatePrecedences(ValidatePrecedenceError::Ordering(o)) => {
                for (i, list) in grammar.precedences.iter().enumerate() {
                    let srcs = tree.precedences.get(i).map_or(&[][..], Vec::as_slice);
                    if let Some((_, l)) = find_in_list(list, srcs, root, &empty, &|r, _| {
                        matches!(
                            r,
                            RuleJSON::STRING { value } if value == o.precedence_1.as_ref()
                        ) || matches!(
                            r,
                            RuleJSON::SYMBOL { name } if name == o.precedence_1.as_ref()
                        )
                    }) {
                        return Some(l);
                    }
                }
                root
            }
            PrepareGrammarError::ValidateSingleSymbolCycles(c) => {
                c.0.first().and_then(|n| rule_root_loc(tree, n))
            }
            PrepareGrammarError::InternSymbols(e) => match e {
                InternSymbolsError::HiddenStartRule => grammar
                    .rules
                    .keys()
                    .next()
                    .and_then(|k| rule_root_loc(tree, k)),
                InternSymbolsError::Undefined { symbol, rule } => {
                    find_in_named_rule(grammar, tree, rule, &empty, |r, _| {
                        matches!(r, RuleJSON::SYMBOL { name } if name == symbol.as_ref())
                    })
                    .map(|(_, l)| l)
                    .or_else(|| rule_root_loc(tree, rule))
                }
                InternSymbolsError::UndefinedExtra(symbol) => {
                    find_symbol_in_list(&grammar.extras, &tree.extras, root, symbol).or(root)
                }
                InternSymbolsError::UndefinedExternal(symbol) => {
                    find_symbol_in_list(&grammar.externals, &tree.externals, root, symbol).or(root)
                }
                InternSymbolsError::UndefinedMergeableExternal(symbol) => find_symbol_in_list(&grammar.mergeable_externals, &tree.mergeable_externals, root, symbol).or(root),
                InternSymbolsError::UndefinedReservedWord {
                    symbol,
                    reserved_word_set,
                } => grammar
                    .reserved
                    .get(reserved_word_set.as_ref())
                    .and_then(|set| {
                        let srcs = tree
                            .reserved
                            .get(reserved_word_set.as_ref())
                            .map_or(&[][..], Vec::as_slice);
                        find_symbol_in_list(set, srcs, root, symbol)
                    })
                    .or(root),
                InternSymbolsError::UndefinedSupertype(sym) => {
                    find_list_name_loc(&grammar.supertypes, &tree.supertypes, sym).or(root)
                }
                InternSymbolsError::UndefinedConflict(sym) => {
                    for (i, set) in grammar.conflicts.iter().enumerate() {
                        if let Some(j) = set.iter().position(|n| n == sym.as_ref())
                            && let Some(l) = tree.conflicts.get(i).and_then(|s| s.get(j)).and_then(Option::as_ref)
                        {
                            return Some(l);
                        }
                    }
                    root
                }
                InternSymbolsError::UndefinedWordToken(_) => tree.word.as_ref().or(root),
            },
            PrepareGrammarError::ExtractTokens(e) => match e {
                ExtractTokensError::EmptyString(rule) => {
                    find_in_named_rule(grammar, tree, rule, &empty, |r, _| {
                        matches!(r, RuleJSON::STRING { value } if value.is_empty())
                    })
                    .map(|(_, l)| l)
                    .or_else(|| rule_root_loc(tree, rule))
                }
                ExtractTokensError::SupertypeTerminal(name) => {
                    find_list_name_loc(&grammar.supertypes, &tree.supertypes, name)
                        .or_else(|| rule_root_loc(tree, name))
                }
                ExtractTokensError::ExternalTokenNonTerminal(name) => {
                    find_symbol_in_list(&grammar.externals, &tree.externals, root, name)
                        .or_else(|| rule_root_loc(tree, name))
                }
                ExtractTokensError::NonSymbolExternalToken => find_in_list(
                    &grammar.externals,
                    &tree.externals,
                    root,
                    &empty,
                    &|r, _| !matches!(r, RuleJSON::SYMBOL { .. }),
                )
                .map(|(_, l)| l)
                .or(root),
                ExtractTokensError::NonSymbolMergeableExternal => find_in_list(
                    &grammar.mergeable_externals,
                    &tree.mergeable_externals,
                    root,
                    &empty,
                    &|r, _| {
                        !matches!(
                            r,
                            RuleJSON::SYMBOL { .. }
                                | RuleJSON::STRING { .. }
                                | RuleJSON::PATTERN { .. }
                                | RuleJSON::TOKEN { .. }
                                | RuleJSON::IMMEDIATE_TOKEN { .. }
                        )
                    },
                )
                .map(|(_, l)| l)
                .or(root),
                ExtractTokensError::NonExternalMergeableExternal(name) => find_in_list(
                    &grammar.mergeable_externals,
                    &tree.mergeable_externals,
                    root,
                    &empty,
                    &|r, _| match r {
                        RuleJSON::SYMBOL { name: n }
                        | RuleJSON::STRING { value: n }
                        | RuleJSON::PATTERN { value: n, .. } => n == name.as_ref(),
                        RuleJSON::TOKEN { .. } | RuleJSON::IMMEDIATE_TOKEN { .. } => {
                            name.as_ref() == "token(...)"
                        }
                        _ => false,
                    },
                )
                .map(|(_, l)| l)
                .or(root),
                ExtractTokensError::WordToken(w) => {
                    tree.word.as_ref().or_else(|| rule_root_loc(tree, &w.symbol_name))
                }
                ExtractTokensError::NonTokenReservedWord(name) => {
                    for (set_name, set) in &grammar.reserved {
                        let srcs = tree
                            .reserved
                            .get(set_name.as_str())
                            .map_or(&[][..], Vec::as_slice);
                        if let Some(l) = find_symbol_in_list(set, srcs, root, name) {
                            return Some(l);
                        }
                    }
                    rule_root_loc(tree, name)
                }
            },
            PrepareGrammarError::ExpandTokens(e) => match e {
                ExpandTokensError::EmptyString(rule) => {
                    resolve_rule_name(grammar, rule).and_then(|n| rule_root_loc(tree, n))
                }
                ExpandTokensError::Processing(p) => {
                    let base = resolve_rule_name(grammar, &p.rule)?;
                    grammar
                        .rules
                        .get(base)
                        .and_then(|r| find_expand_rule_node(r, tree.rules.get(base), root, &p.error))
                        .or_else(|| rule_root_loc(tree, base))
                }
                ExpandTokensError::ExpandRule(err) => {
                    for (i, extra) in grammar.extras.iter().enumerate() {
                        if let Some(l) = find_expand_rule_node(extra, tree.extras.get(i), root, err)
                        {
                            return Some(l);
                        }
                    }
                    root
                }
            },
            PrepareGrammarError::ExpandRepeats(
                ExpandRepeatsError::EmptyString(rule) | ExpandRepeatsError::EmptyStringAtEof(rule),
            ) => find_in_named_rule(grammar, tree, rule, &empty, |r, _| {
                matches!(r, RuleJSON::REPEAT { .. } | RuleJSON::REPEAT1 { .. })
            })
            .map(|(_, l)| l)
            .or_else(|| rule_root_loc(tree, rule)),
            PrepareGrammarError::FlattenGrammar(e) => match e {
                FlattenGrammarError::NoReservedWordSet { name, rule } => {
                    find_in_named_rule(grammar, tree, rule, &empty, |r, _| {
                        matches!(r, RuleJSON::RESERVED { context_name, .. } if context_name == name.as_ref())
                    })
                    .map(|(_, l)| l)
                    .or_else(|| rule_root_loc(tree, rule))
                }
                FlattenGrammarError::EmptyString(r)
                | FlattenGrammarError::RecursiveInline(r)
                | FlattenGrammarError::NoReachableProductions(r) => rule_root_loc(tree, r),
                FlattenGrammarError::TooManyReservedWordSets(_) => root,
            },
            PrepareGrammarError::ProcessInlines(
                ProcessInlinesError::ExternalToken(n)
                | ProcessInlinesError::Token(n)
                | ProcessInlinesError::FirstRule(n)
                | ProcessInlinesError::NoReachableProductions(n),
            ) => find_list_name_loc(&grammar.inline, &tree.inline, n)
                .or_else(|| rule_root_loc(tree, n)),
            PrepareGrammarError::ValidateExtras(ValidateExtrasError::EmptyString(err)) => {
                resolve_rule_name(grammar, &err.0)
                    .and_then(|n| rule_root_loc(tree, n))
                    .or(root)
            }
            PrepareGrammarError::ValidateExtras(ValidateExtrasError::EofEnding(err)) => {
                find_in_named_rule(grammar, tree, &err.rule, &empty, |r, _| {
                    matches!(r, RuleJSON::EOF)
                })
                .map(|(_, l)| l)
                .or_else(|| rule_root_loc(tree, &err.rule))
            }
        },
        GenerateError::VariableInfo {
            error: VariableInfoError::InvalidSupertype(e),
            ..
        } => rule_root_loc(tree, &e.supertype),
        GenerateError::VariableInfo {
            error: VariableInfoError::SupertypeAliasCollision(name),
            ..
        } => find_in_all_rules(grammar, tree, &empty, &|r, _| {
            matches!(r, RuleJSON::ALIAS { value, .. } if value == name.as_ref())
        })
        .map(|(_, l)| l)
        .or_else(|| rule_root_loc(tree, name)),
        GenerateError::SuperTypeCycle { error: e, .. } => {
            e.items.first().and_then(|n| rule_root_loc(tree, n))
        }
        GenerateError::BuildTables {
            error: ParseTableBuilderError::ImproperNonTerminalExtra(r),
            ..
        } => rule_root_loc(tree, r),
        GenerateError::BuildTables {
            error: ParseTableBuilderError::AmbiguousExtra(e),
            ..
        } => e
            .parent_symbols
            .first()
            .and_then(|n| rule_root_loc(tree, n))
            .or(root),
        _ => None,
    }
    }

    fn resolve_diagnostic_location<'a>(
        grammar: &'a ParsedGrammar,
        tree: &'a SourceTree,
        diagnostic: &Diagnostic,
        claimed: &FxHashSet<usize>,
    ) -> Option<(Option<usize>, &'a SourceLocation)> {
        let root = tree.root.as_ref();
        match diagnostic {
            Diagnostic::UnsupportedRegexFlag {
                flag,
                pattern,
                rule,
                ..
            } => {
                let pred = |r: &RuleJSON, _: bool| {
                    matches!(
                        r,
                        RuleJSON::PATTERN { value, flags: Some(f) }
                        if value == pattern.as_ref() && f.contains(*flag)
                    )
                };
                if let Some(rule_name) = rule.as_deref() {
                    find_in_named_rule(grammar, tree, rule_name, claimed, pred)
                        .map(|(id, l)| (Some(id), l))
                        .or_else(|| rule_root_loc(tree, rule_name).map(|l| (None, l)))
                } else {
                    find_in_list(&grammar.extras, &tree.extras, root, claimed, &pred)
                        .or_else(|| {
                            find_in_list(&grammar.externals, &tree.externals, root, claimed, &pred)
                        })
                        .or_else(|| {
                            find_in_list(
                                &grammar.mergeable_externals,
                                &tree.mergeable_externals,
                                root,
                                claimed,
                                &pred,
                            )
                        })
                        .or_else(|| {
                            grammar.reserved.iter().find_map(|(k, set)| {
                                let srcs =
                                    tree.reserved.get(k.as_str()).map_or(&[][..], Vec::as_slice);
                                find_in_list(set, srcs, root, claimed, &pred)
                            })
                        })
                        .map(|(id, l)| (Some(id), l))
                        .or_else(|| root.map(|l| (None, l)))
                }
            }
            Diagnostic::UnaryChoice { name, .. } => {
                let pred = |r: &RuleJSON, _: bool| matches!(r, RuleJSON::CHOICE { members } if members.len() == 1);
                match name.as_deref() {
                    Some(rule_name) => find_in_named_rule(grammar, tree, rule_name, claimed, pred)
                        .map(|(id, l)| (Some(id), l))
                        .or_else(|| rule_root_loc(tree, rule_name).map(|l| (None, l))),
                    None => find_in_all_rules(grammar, tree, claimed, &pred)
                        .map(|(id, l)| (Some(id), l)),
                }
            }
            Diagnostic::UnarySeq { name, .. } => {
                let pred = |r: &RuleJSON, _: bool| matches!(r, RuleJSON::SEQ { members } if members.len() == 1);
                match name.as_deref() {
                    Some(rule_name) => find_in_named_rule(grammar, tree, rule_name, claimed, pred)
                        .map(|(id, l)| (Some(id), l))
                        .or_else(|| rule_root_loc(tree, rule_name).map(|l| (None, l))),
                    None => find_in_all_rules(grammar, tree, claimed, &pred)
                        .map(|(id, l)| (Some(id), l)),
                }
            }
            Diagnostic::SupertypeInlined { name, .. } => {
                find_list_name_loc(&grammar.supertypes, &tree.supertypes, name)
                    .or_else(|| rule_root_loc(tree, name))
                    .map(|l| (None, l))
            }
            Diagnostic::NullCharacter {
                kind: src,
                location: loc,
                ..
            } => {
                let pred = |r: &RuleJSON, _: bool| match src {
                    NullCharacterSource::String(_) => {
                        matches!(r, RuleJSON::STRING { value } if value.contains('\0'))
                    }
                    NullCharacterSource::Pattern(pat) => matches!(
                        r,
                        RuleJSON::PATTERN { value, .. }
                        if value == pat.as_ref() || value.replace('\0', "\\0") == pat.as_ref()
                    ),
                };
                match loc {
                    Some(NullCharacterLocation::Rule(name)) => {
                        let base = resolve_rule_name(grammar, name);
                        base.and_then(|n| find_in_named_rule(grammar, tree, n, claimed, pred))
                            .map(|(id, l)| (Some(id), l))
                            .or_else(|| {
                                base.and_then(|n| rule_root_loc(tree, n)).map(|l| (None, l))
                            })
                    }
                    Some(NullCharacterLocation::Extras) => {
                        find_in_list(&grammar.extras, &tree.extras, root, claimed, &pred)
                            .map(|(id, l)| (Some(id), l))
                            .or_else(|| root.map(|l| (None, l)))
                    }
                    None => find_in_all_rules(grammar, tree, claimed, &pred)
                        .map(|(id, l)| (Some(id), l)),
                }
            }
            Diagnostic::RedundantMergeableExternal { name, reason, .. } => {
                let mut seen_first = false;
                for (i, rule) in grammar.mergeable_externals.iter().enumerate() {
                    let matches = match rule {
                        RuleJSON::SYMBOL { name: n }
                        | RuleJSON::STRING { value: n }
                        | RuleJSON::PATTERN { value: n, .. } => n == name.as_ref(),
                        _ => false,
                    };
                    if !matches {
                        continue;
                    }
                    if *reason == RedundantMergeableExternalReason::Duplicate && !seen_first {
                        seen_first = true;
                        continue;
                    }
                    let id = std::ptr::from_ref(rule) as usize;
                    if !claimed.contains(&id) {
                        let loc = tree
                            .mergeable_externals
                            .get(i)
                            .and_then(|s| s.loc.as_ref())
                            .or(root);
                        return loc.map(|l| (Some(id), l));
                    }
                }
                root.map(|l| (None, l))
            }
            Diagnostic::UnnecessaryConflicts(_) | Diagnostic::AllExternalsValidAfterMerge => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn snippet_renders_utf8_tabs_and_missing_source() {
            let mut store = SourceStore::new(PathBuf::from("/repo"));
            store.insert(
                PathBuf::from("/repo/grammar.js"),
                "\t/* é */ seq($.a)\n".into(),
            );
            // `\t` (1) + `/* ` (3) + `é` (2 UTF-8 bytes) + ` */ ` (4) -> `seq` is byte col 11, char
            // col 10.
            let snippet = store.snippet(&SourceLocation {
                file: PathBuf::from("/repo/grammar.js"),
                line: 1,
                column: 11,
            });
            assert_eq!(snippet.location.file, PathBuf::from("grammar.js"));
            assert_eq!(snippet.location.column, 10);
            assert_eq!(snippet.caret_column, Some(10));
            assert_eq!(
                super::super::render_opt(Some(&snippet), &"boom").to_string(),
                "grammar.js:1:10\n  \t/* é */ seq($.a)\n  \t        ^\nboom"
            );

            let missing = store.snippet(&SourceLocation {
                file: PathBuf::from("/repo/missing.js"),
                line: 3,
                column: 4,
            });
            assert_eq!(
                super::super::render_opt(Some(&missing), &"boom").to_string(),
                "missing.js:3:4\nboom"
            );
        }
    }
}

#[cfg(feature = "qjs-rt")]
pub use native::{SourceContext, SourceStore};
