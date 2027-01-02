use std::{
    borrow::Cow,
    cmp,
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    hash::{BuildHasher as _, Hash, Hasher},
    mem::swap,
};

use hashbrown::{HashTable, hash_table};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet, FxHasher};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{
    LANGUAGE_VERSION,
    build_tables::{SymbolIndexer, Tables},
    grammars::{LexicalGrammar, SyntaxGrammar, VariableType},
    nfa::{CharacterSet, CharacterSetPool, CharacterSlice},
    node_types::ChildType,
    nonmax::NonMaxU32,
    rules::{Alias, AliasMap, Symbol, SymbolType, SymbolView, TokenSet},
    strpool::{StrId, StrPool},
    tables::{
        ActionListId, ActionListPool, AdvanceAction, FieldLocation, LexState, LexTable,
        ParseAction, ParseState, ParseStateId, ParseTable,
    },
};

const INDENT_SPACES: &str = "                                ";
const LINE_BREAKS: &str = "\n                                ";

const SMALL_STATE_THRESHOLD: usize = 64;
/// The two highest symbol IDs are reserved for `ERROR` and `_ERROR`.
const MAX_SYMBOL_COUNT: usize = u16::MAX as usize - 1;
pub const ABI_VERSION_MIN: usize = 14;
pub const ABI_VERSION_MAX: usize = LANGUAGE_VERSION;
const ABI_VERSION_WITH_RESERVED_WORDS: usize = 15;

pub type RenderResult<T> = Result<T, RenderError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum RenderError {
    #[error("Parse table action count {0} exceeds maximum value of {max}", max=u16::MAX)]
    ParseTable(usize),
    #[error("Symbol count {0} exceeds maximum value of {MAX_SYMBOL_COUNT}")]
    SymbolCount(usize),
    #[error(
        "This version of Tree-sitter can only generate parsers with ABI version {ABI_VERSION_MIN} - {ABI_VERSION_MAX}, not {0}"
    )]
    ABI(usize),
}

#[inline]
fn push_indent(buffer: &mut String, indent_level: usize) {
    let spaces = indent_level * 2;
    if let Some(s) = INDENT_SPACES.get(..spaces) {
        buffer.push_str(s);
    } else {
        for _ in 0..indent_level {
            buffer.push_str("  ");
        }
    }
}

#[clippy::format_args]
macro_rules! add {
    ($this: tt, $($arg: tt)*) => {{
        $this.buffer.write_fmt(format_args!($($arg)*)).unwrap();
    }}
}

macro_rules! add_whitespace {
    ($this:tt) => {{
        push_indent(&mut $this.buffer, $this.indent_level);
    }};
}

#[clippy::format_args]
macro_rules! add_line {
    ($this: tt, $($arg: tt)*) => {
        add_whitespace!($this);
        $this.buffer.write_fmt(format_args!($($arg)*)).unwrap();
        $this.buffer += "\n";
    }
}

macro_rules! indent {
    ($this:tt) => {
        $this.indent_level += 1;
    };
}

macro_rules! dedent {
    ($this:tt) => {
        assert_ne!($this.indent_level, 0);
        $this.indent_level -= 1;
    };
}

#[derive(Default)]
struct SymbolIdTable {
    indexer: SymbolIndexer,
    ids: Vec<Option<StrId>>,
}

impl SymbolIdTable {
    fn new(indexer: SymbolIndexer) -> Self {
        Self {
            indexer,
            ids: vec![None; indexer.symbol_count() as usize],
        }
    }

    #[inline]
    fn get(&self, symbol: Symbol) -> Option<StrId> {
        self.ids[self.indexer.index(symbol)]
    }

    #[inline]
    fn id(&self, symbol: Symbol) -> StrId {
        self.ids[self.indexer.index(symbol)].unwrap()
    }

    #[inline]
    fn insert(&mut self, symbol: Symbol, id: StrId) {
        self.ids[self.indexer.index(symbol)] = Some(id);
    }

    #[inline]
    fn contains_key(&self, symbol: Symbol) -> bool {
        self.ids[self.indexer.index(symbol)].is_some()
    }
}

#[derive(Default)]
struct Generator {
    buffer: String,
    indent_level: usize,
    language_name: String,
    parse_table: ParseTable,
    main_lex_table: LexTable,
    keyword_lex_table: LexTable,
    large_character_sets: Vec<(Option<Symbol>, CharacterSet)>,
    large_character_set_info: Vec<LargeCharacterSetInfo>,
    char_sets: CharacterSetPool,
    large_state_count: usize,
    syntax_grammar: SyntaxGrammar,
    lexical_grammar: LexicalGrammar,
    default_aliases: AliasMap,
    symbol_ids: SymbolIdTable,
    alias_ids: FxHashMap<Alias, StrId>,
    unique_aliases: Vec<Alias>,
    symbol_map: FxHashMap<Symbol, Symbol>,
    reserved_word_sets: Vec<TokenSet>,
    reserved_word_set_ids_by_parse_state: Vec<usize>,
    field_names: Vec<StrId>,
    supertype_symbol_map: BTreeMap<Symbol, Vec<ChildType>>,
    abi_version: usize,
    metadata: Option<Metadata>,
    str_pool: StrPool,
}

struct LargeCharacterSetInfo {
    constant_name: String,
    is_used: bool,
}

#[derive(Clone, Copy, Default)]
struct Metadata {
    major: u8,
    minor: u8,
    patch: u8,
}

impl Generator {
    fn generate(mut self) -> RenderResult<String> {
        self.init()?;
        self.add_header();
        self.add_includes();
        self.add_pragmas();
        self.add_stats();
        self.add_symbol_enum();
        self.add_symbol_names_list();
        self.add_unique_symbol_map();
        self.add_symbol_metadata_list();

        if !self.field_names.is_empty() {
            self.add_field_name_enum();
            self.add_field_name_names_list();
            self.add_field_sequences();
        }

        if !self.parse_table.production_infos.is_empty() {
            self.add_alias_sequences();
        }

        self.add_non_terminal_alias_map();
        self.add_primary_state_id_list();

        if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS
            && !self.supertype_symbol_map.is_empty()
        {
            self.add_supertype_map();
        }

        // Render lex functions into a separate buffer so we know which large
        // character sets are used before emitting their definitions ahead of
        // the lex functions, avoiding a slice copy of the lex text.
        let mut lex_buffer = String::new();
        swap(&mut self.buffer, &mut lex_buffer);

        let mut main_lex_table = LexTable::default();
        swap(&mut main_lex_table, &mut self.main_lex_table);
        self.add_lex_function("ts_lex", main_lex_table);

        if self.syntax_grammar.word_token.is_some() {
            let mut keyword_lex_table = LexTable::default();
            swap(&mut keyword_lex_table, &mut self.keyword_lex_table);
            self.add_lex_function("ts_lex_keywords", keyword_lex_table);
        }

        swap(&mut self.buffer, &mut lex_buffer);
        for ix in 0..self.large_character_sets.len() {
            self.add_character_set(ix);
        }
        self.buffer.push_str(&lex_buffer);
        drop(lex_buffer);

        self.add_lex_modes();

        if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS && self.reserved_word_sets.len() > 1
        {
            self.add_reserved_word_sets();
        }

        self.add_parse_table()?;

        if !self.syntax_grammar.external_tokens.is_empty() {
            self.add_external_token_enum();
            self.add_external_scanner_symbol_map();
            self.add_external_scanner_states_list();
        }

        self.add_parser_export();

        Ok(self.buffer)
    }

    fn init(&mut self) -> RenderResult<()> {
        self.symbol_ids = SymbolIdTable::new(SymbolIndexer::new(
            &self.syntax_grammar,
            &self.lexical_grammar,
        ));
        let mut symbol_identifiers = FxHashSet::default();
        let mut id_scratch = String::new();
        for i in 0..self.parse_table.symbols.len() {
            self.assign_symbol_id(
                self.parse_table.symbols[i],
                &mut symbol_identifiers,
                &mut id_scratch,
            );
        }
        self.symbol_ids.insert(
            Symbol::EndOfNonTerminalExtra,
            self.symbol_ids.id(Symbol::End),
        );

        // Pre-index symbols by metadata and default alias.
        let mut unaliased_by_meta: FxHashMap<(StrId, VariableType), Symbol> = FxHashMap::default();
        let mut first_by_meta: FxHashMap<(StrId, VariableType), Symbol> = FxHashMap::default();
        let mut min_by_alias: FxHashMap<Alias, Symbol> = FxHashMap::default();
        let mut first_by_alias: FxHashMap<Alias, Symbol> = FxHashMap::default();
        for &symbol in &self.parse_table.symbols {
            let metadata = self.metadata_for_symbol(symbol);
            first_by_meta.entry(metadata).or_insert(symbol);
            if let Some(&alias) = self.default_aliases.get(&symbol) {
                min_by_alias
                    .entry(alias)
                    .and_modify(|min| {
                        if symbol < *min {
                            *min = symbol;
                        }
                    })
                    .or_insert(symbol);
                first_by_alias.entry(alias).or_insert(symbol);
            } else {
                unaliased_by_meta.entry(metadata).or_insert(symbol);
                if matches!(metadata.1, VariableType::Named | VariableType::Anonymous) {
                    let alias = Alias {
                        value: metadata.0,
                        is_named: metadata.1 == VariableType::Named,
                    };
                    first_by_alias.entry(alias).or_insert(symbol);
                }
            }
        }

        self.symbol_map = FxHashMap::default();
        for &symbol in &self.parse_table.symbols {
            let mut mapping = symbol;

            // There can be multiple symbols in the grammar that have the same name and kind,
            // due to simple aliases. When that happens, ensure that they map to the same
            // public-facing symbol. If one of the symbols is not aliased, choose that one
            // to be the public-facing symbol. Otherwise, pick the symbol with the lowest
            // numeric value.
            if let Some(&alias) = self.default_aliases.get(&symbol) {
                if let Some(&unaliased) = unaliased_by_meta.get(&(alias.value, alias.kind())) {
                    mapping = unaliased;
                } else if let Some(&min_sym) = min_by_alias.get(&alias)
                    && min_sym < mapping
                {
                    mapping = min_sym;
                }
            }
            // Two anonymous tokens with different flags but the same string value
            // should be represented with the same symbol in the public API. Examples:
            // * "<" and token(prec(1, "<"))
            // * "(" and token.immediate("(")
            else if matches!(symbol.view(), SymbolView::Terminal(_)) {
                let metadata = self.metadata_for_symbol(symbol);
                if let Some(&other_symbol) = first_by_meta.get(&metadata)
                    && self.symbol_map.get(&other_symbol) != Some(&symbol)
                {
                    mapping = other_symbol;
                }
            }

            self.symbol_map.insert(symbol, mapping);
        }

        for production_info in &self.parse_table.production_infos {
            // Build a list of all field names
            for &field_name in production_info.field_map.keys() {
                if let Err(i) = self.field_names.binary_search_by(|&sid| {
                    self.str_pool
                        .resolve(sid)
                        .cmp(self.str_pool.resolve(field_name))
                }) {
                    self.field_names.insert(i, field_name);
                }
            }

            // Generate a mapping from aliases to C identifiers.
            for &alias in production_info.alias_sequence.iter().flatten() {
                if self.alias_ids.contains_key(&alias) {
                    continue;
                }
                // Some aliases match an existing symbol in the grammar.
                let alias_id = if let Some(existing_symbol) = first_by_alias.get(&alias) {
                    self.symbol_ids.id(self.symbol_map[existing_symbol])
                }
                // Other aliases don't match any existing symbol, and need their own
                // identifiers.
                else {
                    if let Err(i) = self.unique_aliases.binary_search_by(|candidate| {
                        self.str_pool
                            .resolve(candidate.value)
                            .cmp(self.str_pool.resolve(alias.value))
                            .then_with(|| candidate.is_named.cmp(&alias.is_named))
                    }) {
                        self.unique_aliases.insert(i, alias);
                    }

                    id_scratch.clear();
                    id_scratch.push_str(if alias.is_named {
                        "alias_sym_"
                    } else {
                        "anon_alias_sym_"
                    });
                    Self::sanitize_identifier_into(
                        self.str_pool.resolve(alias.value),
                        &mut id_scratch,
                    );
                    self.str_pool.intern(&id_scratch)
                };

                self.alias_ids.insert(alias, alias_id);
            }
        }

        let symbol_count = self.parse_table.symbols.len() + self.unique_aliases.len();
        if symbol_count > MAX_SYMBOL_COUNT {
            Err(RenderError::SymbolCount(symbol_count))?;
        }

        let mut large_set_counts: FxHashMap<Option<Symbol>, usize> = FxHashMap::default();
        for (symbol, _) in &self.large_character_sets {
            let count = large_set_counts.entry(*symbol).or_insert(0);
            *count += 1;
            let constant_name = if let Some(symbol) = symbol {
                format!(
                    "{}_character_set_{count}",
                    self.str_pool.resolve(self.symbol_ids.id(*symbol))
                )
            } else {
                format!("extras_character_set_{count}")
            };
            self.large_character_set_info.push(LargeCharacterSetInfo {
                constant_name,
                is_used: false,
            });
        }

        // Assign an id to each unique reserved word set.
        self.reserved_word_sets.push(TokenSet::new());
        let mut reserved_word_set_ids: HashTable<usize> = HashTable::new();
        reserved_word_set_ids.insert_unique(
            FxBuildHasher.hash_one(&self.reserved_word_sets[0]),
            0,
            |&ix| FxBuildHasher.hash_one(&self.reserved_word_sets[ix]),
        );
        self.reserved_word_set_ids_by_parse_state
            .reserve(self.parse_table.states.len());
        for state in &self.parse_table.states {
            let sets = &self.reserved_word_sets;
            let hash = FxBuildHasher.hash_one(&state.reserved_words);
            let id = match reserved_word_set_ids.entry(
                hash,
                |&ix| sets[ix] == state.reserved_words,
                |&ix| FxBuildHasher.hash_one(&sets[ix]),
            ) {
                hash_table::Entry::Occupied(entry) => *entry.get(),
                hash_table::Entry::Vacant(entry) => {
                    let ix = self.reserved_word_sets.len();
                    self.reserved_word_sets.push(state.reserved_words.clone());
                    entry.insert(ix);
                    ix
                }
            };
            self.reserved_word_set_ids_by_parse_state.push(id);
        }

        if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS {
            let symbol_ids = &self.symbol_ids;
            self.supertype_symbol_map
                .retain(|supertype, _| symbol_ids.contains_key(*supertype));
        } else {
            self.supertype_symbol_map.clear();
        }

        // Determine which states should use the "small state" representation, and which should
        // use the normal array representation.
        let threshold = cmp::min(SMALL_STATE_THRESHOLD, self.parse_table.symbols.len() / 2);
        self.large_state_count = self
            .parse_table
            .states
            .iter()
            .enumerate()
            .take_while(|(i, s)| {
                *i <= 1 || s.terminal_entries.len() + s.nonterminal_entries.len() > threshold
            })
            .count();

        Ok(())
    }

    fn add_header(&mut self) {
        add_line!(self, "/* Automatically @generated by tree-sitter */");
        add_line!(self, "");
    }

    fn add_includes(&mut self) {
        add_line!(self, "#include \"tree_sitter/parser.h\"");
        add_line!(self, "");
    }

    fn add_pragmas(&mut self) {
        add_line!(self, "#if defined(__GNUC__) || defined(__clang__)");
        add_line!(
            self,
            "#pragma GCC diagnostic ignored \"-Wmissing-field-initializers\""
        );
        add_line!(self, "#endif");
        add_line!(self, "");

        // Compiling large lexer functions with optimization can be very slow, so
        // disable most optimizations for large lexers. GCC 15 and later also
        // disable jump tables at O0, which makes the lexer much slower at runtime.
        if self.main_lex_table.states.len() > 300 {
            add_line!(self, "#ifdef _MSC_VER");
            add_line!(self, "#pragma optimize(\"\", off)");
            add_line!(self, "#elif defined(__clang__)");
            add_line!(self, "#pragma clang optimize off");
            add_line!(self, "#elif defined(__GNUC__)");
            add_line!(self, "#pragma GCC optimize (\"O0\", \"jump-tables\")");
            add_line!(self, "#endif");
            add_line!(self, "");
        }
    }

    fn add_stats(&mut self) {
        let token_count = self
            .parse_table
            .symbols
            .iter()
            .filter(|symbol| match symbol.view() {
                SymbolView::Terminal(_) | SymbolView::End => true,
                SymbolView::External(index) => self.syntax_grammar.external_tokens
                    [usize::from(index)]
                .corresponding_internal_token
                .is_none(),
                SymbolView::EndOfNonTerminalExtra | SymbolView::NonTerminal(_) => false,
            })
            .count();

        add_line!(self, "#define LANGUAGE_VERSION {}", self.abi_version);
        add_line!(
            self,
            "#define STATE_COUNT {}",
            self.parse_table.states.len()
        );
        add_line!(self, "#define LARGE_STATE_COUNT {}", self.large_state_count);

        add_line!(
            self,
            "#define SYMBOL_COUNT {}",
            self.parse_table.symbols.len()
        );
        add_line!(self, "#define ALIAS_COUNT {}", self.unique_aliases.len());
        add_line!(self, "#define TOKEN_COUNT {token_count}");
        add_line!(
            self,
            "#define EXTERNAL_TOKEN_COUNT {}",
            self.syntax_grammar.external_tokens.len()
        );
        add_line!(self, "#define FIELD_COUNT {}", self.field_names.len());
        add_line!(
            self,
            "#define MAX_ALIAS_SEQUENCE_LENGTH {}",
            self.parse_table.max_aliased_production_length
        );
        add_line!(
            self,
            "#define MAX_RESERVED_WORD_SET_SIZE {}",
            self.reserved_word_sets
                .iter()
                .map(TokenSet::len)
                .max()
                .unwrap()
        );

        add_line!(
            self,
            "#define PRODUCTION_ID_COUNT {}",
            self.parse_table.production_infos.len()
        );
        add_line!(
            self,
            "#define SUPERTYPE_COUNT {}",
            self.supertype_symbol_map.len()
        );
        add_line!(self, "");
    }

    fn add_symbol_enum(&mut self) {
        add_line!(self, "enum ts_symbol_identifiers {{");
        indent!(self);
        let mut i = 1;
        for &symbol in &self.parse_table.symbols {
            if symbol != Symbol::End {
                add_line!(
                    self,
                    "{} = {i},",
                    self.str_pool.resolve(self.symbol_ids.id(symbol))
                );
                i += 1;
            }
        }
        for alias in &self.unique_aliases {
            add_line!(
                self,
                "{} = {i},",
                self.str_pool.resolve(self.alias_ids[alias])
            );
            i += 1;
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_symbol_names_list(&mut self) {
        add_line!(self, "static const char * const ts_symbol_names[] = {{");
        indent!(self);
        for &symbol in &self.parse_table.symbols {
            let name = self.sanitize_string(
                self.default_aliases
                    .get(&symbol)
                    .map_or_else(|| self.metadata_for_symbol(symbol).0, |alias| alias.value),
            );
            add_line!(
                self,
                "[{}] = \"{name}\",",
                self.str_pool.resolve(self.symbol_ids.id(symbol))
            );
        }
        for alias in &self.unique_aliases {
            add_line!(
                self,
                "[{}] = \"{}\",",
                self.str_pool.resolve(self.alias_ids[alias]),
                self.sanitize_string(alias.value)
            );
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_unique_symbol_map(&mut self) {
        add_line!(self, "static const TSSymbol ts_symbol_map[] = {{");
        indent!(self);
        for &symbol in &self.parse_table.symbols {
            add_line!(
                self,
                "[{}] = {},",
                self.str_pool.resolve(self.symbol_ids.id(symbol)),
                self.str_pool
                    .resolve(self.symbol_ids.id(self.symbol_map[&symbol])),
            );
        }

        for alias in &self.unique_aliases {
            let alias_id = self.str_pool.resolve(self.alias_ids[alias]);
            add_line!(self, "[{alias_id}] = {alias_id},");
        }

        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_field_name_enum(&mut self) {
        add_line!(self, "enum ts_field_identifiers {{");
        indent!(self);
        for (i, &field_name) in self.field_names.iter().enumerate() {
            add_line!(
                self,
                "{} = {},",
                Self::field_id(self.str_pool.resolve(field_name)),
                i + 1
            );
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_field_name_names_list(&mut self) {
        add_line!(self, "static const char * const ts_field_names[] = {{");
        indent!(self);
        add_line!(self, "[0] = NULL,");
        for &field_name in &self.field_names {
            let field_name = self.str_pool.resolve(field_name);
            add_line!(self, "[{}] = \"{field_name}\",", Self::field_id(field_name));
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_symbol_metadata_list(&mut self) {
        add_line!(
            self,
            "static const TSSymbolMetadata ts_symbol_metadata[] = {{"
        );
        indent!(self);
        for &symbol in &self.parse_table.symbols {
            add_line!(
                self,
                "[{}] = {{",
                self.str_pool.resolve(self.symbol_ids.id(symbol))
            );
            indent!(self);
            if let Some(Alias { is_named, .. }) = self.default_aliases.get(&symbol) {
                add_line!(self, ".visible = true,");
                add_line!(self, ".named = {is_named},");
            } else {
                match self.metadata_for_symbol(symbol).1 {
                    VariableType::Named => {
                        add_line!(self, ".visible = true,");
                        add_line!(self, ".named = true,");
                    }
                    VariableType::Anonymous => {
                        add_line!(self, ".visible = true,");
                        add_line!(self, ".named = false,");
                    }
                    VariableType::Hidden => {
                        add_line!(self, ".visible = false,");
                        add_line!(self, ".named = true,");
                        if self.syntax_grammar.supertype_symbols.contains(&symbol) {
                            add_line!(self, ".supertype = true,");
                        }
                    }
                    VariableType::Auxiliary => {
                        add_line!(self, ".visible = false,");
                        add_line!(self, ".named = false,");
                    }
                }
            }
            dedent!(self);
            add_line!(self, "}},");
        }
        for alias in &self.unique_aliases {
            add_line!(
                self,
                "[{}] = {{",
                self.str_pool.resolve(self.alias_ids[alias])
            );
            indent!(self);
            add_line!(self, ".visible = true,");
            add_line!(self, ".named = {},", alias.is_named);
            dedent!(self);
            add_line!(self, "}},");
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_alias_sequences(&mut self) {
        add_line!(
            self,
            "static const TSSymbol ts_alias_sequences[PRODUCTION_ID_COUNT][MAX_ALIAS_SEQUENCE_LENGTH] = {{",
        );
        indent!(self);
        for (i, production_info) in self.parse_table.production_infos.iter().enumerate() {
            if production_info.alias_sequence.is_empty() {
                // Work around MSVC's intolerance of empty array initializers by
                // explicitly zero-initializing the first element.
                if i == 0 {
                    add_line!(self, "[0] = {{0}},");
                }
                continue;
            }

            add_line!(self, "[{i}] = {{");
            indent!(self);
            for (j, alias) in production_info.alias_sequence.iter().enumerate() {
                if let Some(alias) = alias {
                    add_line!(
                        self,
                        "[{j}] = {},",
                        self.str_pool.resolve(self.alias_ids[alias])
                    );
                }
            }
            dedent!(self);
            add_line!(self, "}},");
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_non_terminal_alias_map(&mut self) {
        let mut alias_ids_by_symbol = FxHashMap::default();
        // Include appended productions, where inlining can copy an alias onto
        // the symbols that replace the inlined step.
        for step in &self.syntax_grammar.steps {
            if let Some(alias) = step.alias()
                && matches!(step.symbol().view(), SymbolView::NonTerminal(_))
                && Some(alias) != self.default_aliases.get(&step.symbol()).copied()
                && self.symbol_ids.contains_key(step.symbol())
                && let Some(&alias_id) = self.alias_ids.get(&alias)
            {
                let alias_name = self.str_pool.resolve(alias_id);
                let alias_ids = alias_ids_by_symbol
                    .entry(step.symbol())
                    .or_insert(Vec::new());
                if let Err(i) = alias_ids.binary_search(&alias_name) {
                    alias_ids.insert(i, alias_name);
                }
            }
        }

        let mut alias_ids_by_symbol = alias_ids_by_symbol.iter().collect::<Vec<_>>();
        alias_ids_by_symbol.sort_unstable_by_key(|e| e.0);

        add_line!(
            self,
            "static const uint16_t ts_non_terminal_alias_map[] = {{"
        );
        indent!(self);
        for (&symbol, alias_ids) in alias_ids_by_symbol {
            let symbol_id = self.str_pool.resolve(self.symbol_ids.id(symbol));
            let public_symbol_id = self
                .str_pool
                .resolve(self.symbol_ids.id(self.symbol_map[&symbol]));
            add_line!(self, "{symbol_id}, {},", 1 + alias_ids.len());
            indent!(self);
            add_line!(self, "{public_symbol_id},");
            for alias_id in alias_ids {
                add_line!(self, "{alias_id},");
            }
            dedent!(self);
        }
        add_line!(self, "0,");
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    /// Produces a list of the "primary state" for every state in the grammar.
    ///
    /// The "primary state" for a given state is the first encountered state that behaves
    /// identically with respect to query analysis. We derive this by keeping track of the `core_id`
    /// for each state and treating the first state with a given `core_id` as primary.
    fn add_primary_state_id_list(&mut self) {
        add_line!(
            self,
            "static const TSStateId ts_primary_state_ids[STATE_COUNT] = {{"
        );
        indent!(self);
        let mut first_state_for_each_core_id = FxHashMap::default();
        for (idx, state) in self.parse_table.states.iter().enumerate() {
            let primary_state = first_state_for_each_core_id
                .entry(state.core_id)
                .or_insert(idx);
            add_line!(self, "[{idx}] = {primary_state},");
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_field_sequences(&mut self) {
        let mut flat_field_maps: Vec<(usize, Vec<(StrId, FieldLocation)>)> = Vec::new();
        let mut flat_field_map_ids: HashTable<usize> = HashTable::new();
        let mut next_flat_field_map_index = 0;
        Self::get_field_map_id(
            Vec::new(),
            &mut flat_field_maps,
            &mut flat_field_map_ids,
            &mut next_flat_field_map_index,
        );

        let mut field_map_ids = Vec::with_capacity(self.parse_table.production_infos.len());
        for production_info in &self.parse_table.production_infos {
            if production_info.field_map.is_empty() {
                field_map_ids.push((0, 0));
            } else {
                let mut flat_field_map = Vec::with_capacity(production_info.field_map.len());
                for (field_name, locations) in &production_info.field_map {
                    for location in locations {
                        flat_field_map.push((*field_name, *location));
                    }
                }
                flat_field_map.sort_by(|(a, _), (b, _)| {
                    self.str_pool.resolve(*a).cmp(self.str_pool.resolve(*b))
                });
                let field_map_len = flat_field_map.len();
                field_map_ids.push((
                    Self::get_field_map_id(
                        flat_field_map,
                        &mut flat_field_maps,
                        &mut flat_field_map_ids,
                        &mut next_flat_field_map_index,
                    ),
                    field_map_len,
                ));
            }
        }

        add_line!(
            self,
            "static const TSMapSlice ts_field_map_slices[PRODUCTION_ID_COUNT] = {{",
        );
        indent!(self);
        for (production_id, (row_id, length)) in field_map_ids.into_iter().enumerate() {
            if length > 0 {
                add_line!(
                    self,
                    "[{production_id}] = {{.index = {row_id}, .length = {length}}},",
                );
            }
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");

        add_line!(
            self,
            "static const TSFieldMapEntry ts_field_map_entries[] = {{",
        );
        indent!(self);
        for (row_index, field_pairs) in flat_field_maps.into_iter().skip(1) {
            add_line!(self, "[{row_index}] =");
            indent!(self);
            for (field_name, location) in field_pairs {
                add_whitespace!(self);
                add!(
                    self,
                    "{{{}, {}",
                    Self::field_id(self.str_pool.resolve(field_name)),
                    location.index
                );
                if location.inherited {
                    add!(self, ", .inherited = true");
                }
                add!(self, "}},\n");
            }
            dedent!(self);
        }

        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_supertype_map(&mut self) {
        let mut supertype_string_map: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (&supertype, subtypes) in &self.supertype_symbol_map {
            let supertype_id = self.str_pool.resolve(self.symbol_ids.id(supertype));
            let entries = supertype_string_map.entry(supertype_id).or_default();
            for s in subtypes {
                match s {
                    ChildType::Normal(symbol) => {
                        if let Some(id) = self.symbol_ids.get(*symbol) {
                            entries.insert(self.str_pool.resolve(id));
                        }
                    }
                    ChildType::Aliased(alias) => {
                        if let Some(&a) = self.alias_ids.get(alias) {
                            entries.insert(self.str_pool.resolve(a));
                        } else {
                            for sym in self.symbols_for_alias(*alias) {
                                if let Some(id) = self.symbol_ids.get(sym) {
                                    entries.insert(self.str_pool.resolve(id));
                                }
                            }
                        }
                    }
                }
            }
        }

        add_line!(
            self,
            "static const TSSymbol ts_supertype_symbols[SUPERTYPE_COUNT] = {{"
        );
        indent!(self);
        for supertype in supertype_string_map.keys() {
            add_line!(self, "{supertype},");
        }
        dedent!(self);
        add_line!(self, "}};\n");

        add_line!(
            self,
            "static const TSMapSlice ts_supertype_map_slices[] = {{",
        );
        indent!(self);
        let mut row_id = 0;
        let mut supertype_ids = Vec::with_capacity(supertype_string_map.len() + 1);
        supertype_ids.push(0);
        for (supertype, subtypes) in &supertype_string_map {
            let length = subtypes.len();
            add_line!(
                self,
                "[{supertype}] = {{.index = {row_id}, .length = {length}}},",
            );
            row_id += length;
            supertype_ids.push(row_id);
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");

        add_line!(
            self,
            "static const TSSymbol ts_supertype_map_entries[] = {{",
        );
        indent!(self);
        for (i, (_, subtypes)) in supertype_string_map.iter().enumerate() {
            let row_index = supertype_ids[i];
            add_line!(self, "[{row_index}] =");
            indent!(self);
            for subtype in subtypes {
                add_whitespace!(self);
                add!(self, "{subtype},\n");
            }
            dedent!(self);
        }

        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_lex_function(&mut self, name: &str, lex_table: LexTable) {
        add_line!(
            self,
            "static bool {name}(TSLexer *lexer, TSStateId state) {{",
        );
        indent!(self);

        add_line!(self, "START_LEXER();");
        add_line!(self, "eof = lexer->eof(lexer);");
        add_line!(self, "switch (state) {{");

        indent!(self);
        let char_sets = std::mem::take(&mut self.char_sets);
        for (i, state) in lex_table.states.into_iter().enumerate() {
            add_line!(self, "case {i}:");
            indent!(self);
            self.add_lex_state(&state, &char_sets);
            dedent!(self);
        }
        self.char_sets = char_sets;

        add_line!(self, "default:");
        indent!(self);
        add_line!(self, "return false;");
        dedent!(self);

        dedent!(self);
        add_line!(self, "}}");

        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "");
    }

    fn add_lex_state(&mut self, state: &LexState, char_sets: &CharacterSetPool) {
        if let Some(accept_action) = state.accept_action {
            add_line!(
                self,
                "ACCEPT_TOKEN({});",
                self.str_pool.resolve(self.symbol_ids.id(accept_action))
            );
        }

        if let Some(eof_state) = state.eof_state {
            add_line!(self, "if (eof) ADVANCE({eof_state});");
        }

        let mut chars_copy = CharacterSet::empty();
        let mut large_set = CharacterSet::empty();
        let mut ruled_out_chars = CharacterSet::empty();

        // The transitions in a lex state are sorted with the single-character
        // transitions first. If there are many single-character transitions,
        // then implement them using an array of (lookahead character, state)
        // pairs, instead of individual if statements, in order to reduce compile
        // time.
        let mut leading_simple_transition_count = 0;
        let mut leading_simple_transition_range_count = 0;
        for (chars, action) in &state.advance_actions {
            let chars = char_sets.get(*chars);
            if action.in_main_token
                && chars.ranges().all(|r| {
                    let start = *r.start() as u32;
                    let end = *r.end() as u32;
                    end <= start + 1 && u16::try_from(end).is_ok()
                })
            {
                leading_simple_transition_count += 1;
                leading_simple_transition_range_count += chars.range_count();
            } else {
                break;
            }
        }

        // A null character in the map also matches the end of input, which grammars that use `'\0'`
        // for it rely on (see `Diagnostic::NullCharacter`).
        // TODO: During the 0.29 release cycle, keep it out of the map, so it goes through an `!eof`
        // check like everywhere else.
        if leading_simple_transition_range_count >= 8 {
            add_line!(self, "ADVANCE_MAP(");
            indent!(self);
            for (chars, action) in &state.advance_actions[0..leading_simple_transition_count] {
                let chars = char_sets.get(*chars);
                for range in chars.ranges() {
                    add_whitespace!(self);
                    self.add_character(*range.start());
                    add!(self, ", {},\n", action.state);
                    if range.end() > range.start() {
                        add_whitespace!(self);
                        self.add_character(*range.end());
                        add!(self, ", {},\n", action.state);
                    }
                }
                ruled_out_chars = ruled_out_chars.add(chars);
            }
            dedent!(self);
            add_line!(self, ");");
        } else {
            leading_simple_transition_count = 0;
        }

        let remaining = &state.advance_actions[leading_simple_transition_count..];
        let line_break_owned;
        let line_break: &str = if let Some(s) = LINE_BREAKS.get(..1 + (self.indent_level + 2) * 2) {
            s
        } else {
            line_break_owned = format!("\n{}", "  ".repeat(self.indent_level + 2));
            &line_break_owned
        };
        for (idx, (chars, action)) in remaining.iter().enumerate() {
            let chars = char_sets.get(*chars);
            add_whitespace!(self);

            // The lex state's advance actions are represented with disjoint
            // sets of characters. When translating these disjoint sets into a
            // sequence of checks, we don't need to re-check conditions that
            // have already been checked due to previous transitions.
            //
            // Note that this simplification may result in an empty character set.
            // That means that the transition is guaranteed (nothing further needs to
            // be checked), not that this transition is impossible.
            let simplified_chars = chars.simplify_ignoring(&ruled_out_chars);

            // For large character sets, find the best matching character set from
            // a pre-selected list of large character sets, which are based on the
            // state transitions for individual tokens. This transition may not exactly
            // match one of the pre-selected character sets. In that case, determine
            // the additional checks that need to be performed to match this transition.
            let mut best_large_char_set: Option<(usize, CharacterSet, CharacterSet)> = None;
            if simplified_chars.range_count() >= super::build_tables::LARGE_CHARACTER_RANGE_COUNT {
                // Prefer the last candidate on ties. Searching backwards lets
                // us stop as soon as a match needs no additional checks.
                for (ix, (_, set)) in self.large_character_sets.iter().enumerate().rev() {
                    if *simplified_chars == **set {
                        best_large_char_set =
                            Some((ix, CharacterSet::empty(), CharacterSet::empty()));
                        break;
                    }
                    if simplified_chars.symmetric_split(set, &mut chars_copy, &mut large_set) {
                        let additions = chars_copy.simplify_ignoring(&ruled_out_chars);
                        let removals = large_set.simplify_ignoring(&ruled_out_chars);
                        let total_range_count = additions.range_count() + removals.range_count();
                        if total_range_count >= simplified_chars.range_count() {
                            continue;
                        }
                        if let Some((_, best_additions, best_removals)) = &best_large_char_set {
                            let best_range_count =
                                best_additions.range_count() + best_removals.range_count();
                            // Only a set that needs fewer checks replaces the best one, so on
                            // a tie the set found first wins.
                            if best_range_count <= total_range_count {
                                continue;
                            }
                        }
                        best_large_char_set =
                            Some((ix, additions.into_owned(), removals.into_owned()));
                        if total_range_count == 0 {
                            break;
                        }
                    }
                }
            }

            // Add this transition's character set to the set of ruled out characters,
            // which don't need to be checked for subsequent transitions in this state.
            if idx + 1 < remaining.len() {
                ruled_out_chars = ruled_out_chars.add(chars);
            }

            let mut large_char_set_ix = None;
            let mut asserted_chars = simplified_chars;
            let mut negated_chars = CharacterSet::empty();
            if let Some((char_set_ix, additions, removals)) = best_large_char_set {
                asserted_chars = Cow::Owned(additions);
                negated_chars = removals;
                large_char_set_ix = Some(char_set_ix);
            }

            let has_positive_condition = large_char_set_ix.is_some() || !asserted_chars.is_empty();
            let has_negative_condition = !negated_chars.is_empty();
            let has_condition = has_positive_condition || has_negative_condition;
            if has_condition {
                add!(self, "if (");
                if has_positive_condition && has_negative_condition {
                    add!(self, "(");
                }
            }

            if let Some(large_char_set_ix) = large_char_set_ix {
                let large_set = &self.large_character_sets[large_char_set_ix].1;

                // If the character set contains the null character, check that we
                // are not at the end of the file.
                let check_eof = large_set.contains('\0');
                if check_eof {
                    add!(self, "(!eof && ");
                }

                let char_set_info = &mut self.large_character_set_info[large_char_set_ix];
                char_set_info.is_used = true;
                add!(
                    self,
                    "set_contains({}, {}, lookahead)",
                    char_set_info.constant_name,
                    large_set.range_count(),
                );
                if check_eof {
                    add!(self, ")");
                }
            }

            if !asserted_chars.is_empty() {
                if large_char_set_ix.is_some() {
                    add!(self, " ||{line_break}");
                }

                // If the character set contains the max character, then it probably
                // corresponds to a negated character class in a regex, so it will be more
                // concise and readable to express it in terms of negated ranges.
                let is_included = !asserted_chars.contains(char::MAX);
                if is_included {
                    self.add_character_range_conditions(&asserted_chars, true, line_break);
                } else {
                    // A null character in the set matches a null byte, but not the end of input,
                    // where the lookahead is also 0. Without one, the negation excludes both.
                    let check_eof = asserted_chars.contains('\0');
                    let excluded = asserted_chars.into_owned().negate();
                    if excluded.is_empty() {
                        // Every character, so only the end of input is ruled out.
                        add!(self, "!eof");
                    } else {
                        if check_eof {
                            add!(self, "(!eof && ");
                        }
                        self.add_character_range_conditions(&excluded, false, line_break);
                        if check_eof {
                            add!(self, ")");
                        }
                    }
                }
            }

            if has_negative_condition {
                if has_positive_condition {
                    add!(self, ") &&{line_break}");
                }
                self.add_character_range_conditions(&negated_chars, false, line_break);
            }

            if has_condition {
                add!(self, ") ");
            }

            self.add_advance_action(action);
            add!(self, "\n");
        }

        add_line!(self, "END_STATE();");
    }

    fn add_character_range_conditions(
        &mut self,
        characters: &CharacterSlice,
        is_included: bool,
        line_break: &str,
    ) {
        for (i, range) in characters.ranges().enumerate() {
            let start = *range.start();
            let end = *range.end();
            if is_included {
                if i > 0 {
                    add!(self, " ||{line_break}");
                }

                if start == '\0' {
                    add!(self, "(!eof && ");
                    if end == '\0' {
                        add!(self, "lookahead == 0");
                    } else {
                        add!(self, "lookahead <= ");
                    }
                    self.add_character(end);
                    add!(self, ")");
                } else if end == start {
                    add!(self, "lookahead == ");
                    self.add_character(start);
                } else if end as u32 == start as u32 + 1 {
                    add!(self, "lookahead == ");
                    self.add_character(start);
                    add!(self, " ||{line_break}lookahead == ");
                    self.add_character(end);
                } else {
                    add!(self, "(");
                    self.add_character(start);
                    add!(self, " <= lookahead && lookahead <= ");
                    self.add_character(end);
                    add!(self, ")");
                }
            } else {
                if i > 0 {
                    add!(self, " &&{line_break}");
                }
                if end == start {
                    add!(self, "lookahead != ");
                    self.add_character(start);
                } else if end as u32 == start as u32 + 1 {
                    add!(self, "lookahead != ");
                    self.add_character(start);
                    add!(self, " &&{line_break}lookahead != ");
                    self.add_character(end);
                } else if start != '\0' {
                    add!(self, "(lookahead < ");
                    self.add_character(start);
                    add!(self, " || ");
                    self.add_character(end);
                    add!(self, " < lookahead)");
                } else {
                    add!(self, "lookahead > ");
                    self.add_character(end);
                }
            }
        }
    }

    fn add_character_set(&mut self, ix: usize) {
        let info = &self.large_character_set_info[ix];
        if !info.is_used {
            return;
        }

        add_line!(
            self,
            "static const TSCharacterRange {}[] = {{",
            info.constant_name
        );

        indent!(self);
        let indent = self.indent_level;
        for (i, range) in self.large_character_sets[ix].1.ranges().enumerate() {
            let column = i % 8;
            if column == 0 {
                if i > 0 {
                    self.buffer.push('\n');
                }
                push_indent(&mut self.buffer, indent);
            } else {
                self.buffer.push(' ');
            }
            self.buffer.push('{');
            Self::push_character(&mut self.buffer, *range.start());
            self.buffer.push_str(", ");
            Self::push_character(&mut self.buffer, *range.end());
            self.buffer.push_str("},");
        }
        add!(self, "\n");
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_advance_action(&mut self, action: &AdvanceAction) {
        if action.in_main_token {
            add!(self, "ADVANCE({});", action.state);
        } else {
            add!(self, "SKIP({});", action.state);
        }
    }

    fn add_lex_modes(&mut self) {
        add_line!(
            self,
            "static const {} ts_lex_modes[STATE_COUNT] = {{",
            if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS {
                "TSLexerMode"
            } else {
                "TSLexMode"
            }
        );
        indent!(self);
        for (i, state) in self.parse_table.states.iter().enumerate() {
            add_whitespace!(self);
            add!(self, "[{i}] = {{");
            if state.is_end_of_non_terminal_extra(&self.parse_table.symbol_lists) {
                add!(self, "(TSStateId)(-1),");
            } else {
                add!(self, ".lex_state = {}", state.lex_state_id);

                if state.external_lex_state_id > 0 {
                    add!(
                        self,
                        ", .external_lex_state = {}",
                        state.external_lex_state_id
                    );
                }

                if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS {
                    let reserved_word_set_id = self.reserved_word_set_ids_by_parse_state[i];
                    if reserved_word_set_id != 0 {
                        add!(self, ", .reserved_word_set_id = {reserved_word_set_id}");
                    }
                }
            }

            add!(self, "}},\n");
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_reserved_word_sets(&mut self) {
        add_line!(
            self,
            "static const TSSymbol ts_reserved_words[{}][MAX_RESERVED_WORD_SET_SIZE] = {{",
            self.reserved_word_sets.len(),
        );
        indent!(self);
        for (id, set) in self.reserved_word_sets.iter().enumerate() {
            if id == 0 {
                continue;
            }
            add_line!(self, "[{id}] = {{");
            indent!(self);
            for token in set.iter() {
                add_line!(
                    self,
                    "{},",
                    self.str_pool.resolve(self.symbol_ids.id(token))
                );
            }
            dedent!(self);
            add_line!(self, "}},");
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_external_token_enum(&mut self) {
        add_line!(self, "enum ts_external_scanner_symbol_identifiers {{");
        indent!(self);
        for i in 0..self.syntax_grammar.external_tokens.len() {
            add_line!(self, "{} = {i},", self.external_token_id(i));
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_external_scanner_symbol_map(&mut self) {
        add_line!(
            self,
            "static const TSSymbol ts_external_scanner_symbol_map[EXTERNAL_TOKEN_COUNT] = {{"
        );
        indent!(self);
        for i in 0..self.syntax_grammar.external_tokens.len() {
            let token = &self.syntax_grammar.external_tokens[i];
            let id_token = token
                .corresponding_internal_token
                .unwrap_or_else(|| Symbol::external(i));
            add_line!(
                self,
                "[{}] = {},",
                self.external_token_id(i),
                self.str_pool.resolve(self.symbol_ids.id(id_token)),
            );
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_external_scanner_states_list(&mut self) {
        add_line!(
            self,
            "static const bool ts_external_scanner_states[{}][EXTERNAL_TOKEN_COUNT] = {{",
            self.parse_table.external_lex_states.len(),
        );
        indent!(self);
        for i in 0..self.parse_table.external_lex_states.len() {
            if !self.parse_table.external_lex_states[i].is_empty() {
                add_line!(self, "[{i}] = {{");
                indent!(self);
                for index in self.parse_table.external_lex_states[i].externals() {
                    add_line!(
                        self,
                        "[{}] = true,",
                        self.external_token_id(usize::from(index))
                    );
                }
                dedent!(self);
                add_line!(self, "}},");
            }
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    /// Collects `state`'s terminal entries into `out` in generated symbol order
    /// (`EndOfNonTerminalExtra`, `End`, `word_token` if terminal, other terminals, externals).
    ///
    /// `state.terminal_entries` is already sorted by `Symbol` (`External`, `End`,
    /// `EndOfNonTerminalExtra`, `Terminal`), so reordering is a single linear pass.
    fn collect_terminal_entries_in_symbol_order(
        &self,
        state: &ParseState,
        out: &mut Vec<(Symbol, ActionListId)>,
    ) {
        out.clear();
        let keys = state.terminal_entries.keys(&self.parse_table.symbol_lists);
        let ids = state.terminal_entries.ids();
        let ext_end = keys.partition_point(|s| s.kind() == SymbolType::External);
        let term_start =
            ext_end + keys[ext_end..].partition_point(|s| s.kind() != SymbolType::Terminal);
        debug_assert!(keys[ext_end..term_start].iter().all(|s| matches!(
            s.kind(),
            SymbolType::End | SymbolType::EndOfNonTerminalExtra
        )));
        let word_token = self
            .syntax_grammar
            .word_token
            .filter(|s| s.kind() == SymbolType::Terminal);

        // `EndOfNonTerminalExtra` sorts before `End` (absent from `parse_table.symbols`).
        for idx in (ext_end..term_start).rev() {
            out.push((keys[idx], ids[idx]));
        }
        if let Some(word) = word_token
            && let Ok(rel) = keys[term_start..].binary_search(&word)
        {
            let word_idx = term_start + rel;
            out.push((keys[word_idx], ids[word_idx]));
            for idx in (term_start..word_idx).chain((word_idx + 1)..keys.len()) {
                out.push((keys[idx], ids[idx]));
            }
        } else {
            for idx in term_start..keys.len() {
                out.push((keys[idx], ids[idx]));
            }
        }
        for idx in 0..ext_end {
            out.push((keys[idx], ids[idx]));
        }
    }

    fn add_parse_table(&mut self) -> RenderResult<()> {
        let mut parse_action_list_offsets =
            vec![None::<NonMaxU32>; self.parse_table.action_lists.len() * 2];
        let mut ordered_parse_table_entries = Vec::new();
        let mut next_parse_action_list_index = 0u32;

        // Parse action lists zero is for the default value, when a symbol is not valid.
        // `canonicalize` guarantees pool index 0 is the empty list.
        Self::get_parse_action_list_id(
            ActionListId::new(0, false),
            &self.parse_table.action_lists,
            &mut parse_action_list_offsets,
            &mut ordered_parse_table_entries,
            &mut next_parse_action_list_index,
        );

        add_line!(
            self,
            "static const uint16_t ts_parse_table[LARGE_STATE_COUNT][SYMBOL_COUNT] = {{",
        );
        indent!(self);

        let mut terminal_entries = Vec::new();

        for (i, state) in self
            .parse_table
            .states
            .iter()
            .enumerate()
            .take(self.large_state_count)
        {
            add_line!(self, "[STATE({i})] = {{");
            indent!(self);

            self.collect_terminal_entries_in_symbol_order(state, &mut terminal_entries);

            for (&symbol, action) in state.nonterminal_entries.iter() {
                add_line!(
                    self,
                    "[{}] = STATE({}),",
                    self.str_pool.resolve(self.symbol_ids.id(symbol)),
                    action.target_state(i as ParseStateId)
                );
            }

            for &(symbol, id) in &terminal_entries {
                let entry_id = Self::get_parse_action_list_id(
                    id,
                    &self.parse_table.action_lists,
                    &mut parse_action_list_offsets,
                    &mut ordered_parse_table_entries,
                    &mut next_parse_action_list_index,
                );
                add_line!(
                    self,
                    "[{}] = ACTIONS({entry_id}),",
                    self.str_pool.resolve(self.symbol_ids.id(symbol))
                );
            }

            dedent!(self);
            add_line!(self, "}},");
        }

        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");

        let states = &self.parse_table.states;
        let small_states = &states[self.large_state_count..];
        if !small_states.is_empty() {
            add_line!(self, "static const uint16_t ts_small_parse_table[] = {{");
            indent!(self);

            let mut next_table_index = 0;
            let mut small_state_indices = Vec::with_capacity(small_states.len());
            // States with identical terminal entries (interned symbol lists + canonicalized
            // action lists) and resolved non-terminal gotos emit identical small-table rows,
            // even when their lex modes or reserved words differ.
            let mut seen_small_states =
                HashTable::<ParseStateId>::with_capacity(small_states.len());
            let hash_small_state = |state_id: ParseStateId| {
                let state = &states[state_id as usize];
                let mut hasher = FxHasher::default();
                state.terminal_entries.hash(&mut hasher);
                state.nonterminal_entries.len().hash(&mut hasher);
                for &(symbol, action) in state.nonterminal_entries.as_slice() {
                    symbol.hash(&mut hasher);
                    action.target_state(state_id).hash(&mut hasher);
                }
                hasher.finish()
            };
            let small_states_equal = |a_id: ParseStateId, b_id: ParseStateId| {
                let a = &states[a_id as usize];
                let b = &states[b_id as usize];
                a.terminal_entries == b.terminal_entries
                    && a.nonterminal_entries.len() == b.nonterminal_entries.len()
                    && a.nonterminal_entries
                        .as_slice()
                        .iter()
                        .zip(b.nonterminal_entries.as_slice())
                        .all(|(&(sa, aa), &(sb, ab))| {
                            (sa, aa.target_state(a_id)) == (sb, ab.target_state(b_id))
                        })
            };
            let mut grouped_entries: Vec<(SymbolType, u32, Symbol)> = Vec::new();
            let mut group_spans: Vec<(usize, usize)> = Vec::new();
            for (offset, state) in small_states.iter().enumerate() {
                let state_id = (self.large_state_count + offset) as ParseStateId;
                match seen_small_states.entry(
                    hash_small_state(state_id),
                    |&other_id| small_states_equal(other_id, state_id),
                    |&other_id| hash_small_state(other_id),
                ) {
                    hash_table::Entry::Occupied(entry) => {
                        let existing_small_idx = *entry.get() as usize - self.large_state_count;
                        small_state_indices.push(small_state_indices[existing_small_idx]);
                        continue;
                    }
                    hash_table::Entry::Vacant(entry) => {
                        entry.insert(state_id);
                        small_state_indices.push(next_table_index);
                    }
                }

                grouped_entries.clear();
                group_spans.clear();

                self.collect_terminal_entries_in_symbol_order(state, &mut terminal_entries);

                // In a given parse state, many lookahead symbols have the same actions.
                // So in the "small state" representation, group symbols by their action
                // in order to avoid repeating the action.
                for (symbol, entry) in &terminal_entries {
                    let entry_id = Self::get_parse_action_list_id(
                        *entry,
                        &self.parse_table.action_lists,
                        &mut parse_action_list_offsets,
                        &mut ordered_parse_table_entries,
                        &mut next_parse_action_list_index,
                    );
                    grouped_entries.push((SymbolType::Terminal, entry_id, *symbol));
                }
                for (symbol, action) in state.nonterminal_entries.iter() {
                    let target_state = action.target_state(state_id);
                    grouped_entries.push((SymbolType::NonTerminal, target_state, *symbol));
                }

                // Sort by (kind, value, symbol) to group identical actions and sort each
                // group's symbols simultaneously.
                grouped_entries.sort_unstable();
                let mut offset = 0;
                for group in grouped_entries.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
                    group_spans.push((offset, group.len()));
                    offset += group.len();
                }
                group_spans.sort_unstable_by_key(|&(start, len)| {
                    let (kind, value, _) = grouped_entries[start];
                    (len, kind, value)
                });

                add_line!(self, "[{next_table_index}] = {},", group_spans.len());
                indent!(self);
                next_table_index += 1;

                for &(start, len) in &group_spans {
                    let (kind, value, _) = grouped_entries[start];
                    next_table_index += 2 + len;
                    if kind == SymbolType::NonTerminal {
                        add_line!(self, "STATE({value}), {len},");
                    } else {
                        add_line!(self, "ACTIONS({value}), {len},");
                    }

                    indent!(self);
                    for &(_, _, symbol) in &grouped_entries[start..start + len] {
                        add_line!(
                            self,
                            "{},",
                            self.str_pool.resolve(self.symbol_ids.id(symbol))
                        );
                    }
                    dedent!(self);
                }

                dedent!(self);
            }

            dedent!(self);
            add_line!(self, "}};");
            add_line!(self, "");

            add_line!(
                self,
                "static const uint32_t ts_small_parse_table_map[] = {{"
            );
            indent!(self);
            for (i, table_index) in (self.large_state_count..).zip(small_state_indices) {
                add_line!(self, "[SMALL_STATE({i})] = {table_index},");
            }
            dedent!(self);
            add_line!(self, "}};");
            add_line!(self, "");
        }
        if next_parse_action_list_index >= u32::from(u16::MAX) {
            Err(RenderError::ParseTable(
                next_parse_action_list_index as usize,
            ))?;
        }

        self.add_parse_action_list(&ordered_parse_table_entries);

        Ok(())
    }

    fn add_parse_action_list(&mut self, parse_table_entries: &[(u32, ActionListId)]) {
        add_line!(
            self,
            "static const TSParseActionEntry ts_parse_actions[] = {{"
        );
        indent!(self);
        for &(i, id) in parse_table_entries {
            let actions = self.parse_table.action_lists.get(id);
            add!(
                self,
                "  [{i}] = {{.entry = {{.count = {}, .reusable = {}}}}},",
                actions.len(),
                id.reusable(),
            );
            for action in actions {
                add!(self, " ");
                match *action {
                    ParseAction::Accept => add!(self, " ACCEPT_INPUT()"),
                    ParseAction::Recover => add!(self, "RECOVER()"),
                    ParseAction::ShiftExtra => add!(self, "SHIFT_EXTRA()"),
                    ParseAction::Shift {
                        state,
                        is_repetition,
                    } => {
                        if is_repetition {
                            add!(self, "SHIFT_REPEAT({state})");
                        } else {
                            add!(self, "SHIFT({state})");
                        }
                    }
                    ParseAction::Reduce {
                        symbol,
                        child_count,
                        dynamic_precedence,
                        production_id,
                        ..
                    } => {
                        add!(
                            self,
                            "REDUCE({}, {child_count}, {dynamic_precedence}, {production_id})",
                            self.str_pool.resolve(self.symbol_ids.id(symbol))
                        );
                    }
                }
                add!(self, ",");
            }
            add!(self, "\n");
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_parser_export(&mut self) {
        let language_function_name = format!("tree_sitter_{}", self.language_name);
        let external_scanner_name = format!("{language_function_name}_external_scanner");

        add_line!(self, "#ifdef __cplusplus");
        add_line!(self, r#"extern "C" {{"#);
        add_line!(self, "#endif");

        if !self.syntax_grammar.external_tokens.is_empty() {
            add_line!(self, "void *{external_scanner_name}_create(void);");
            add_line!(self, "void {external_scanner_name}_destroy(void *);");
            add_line!(
                self,
                "bool {external_scanner_name}_scan(void *, TSLexer *, const bool *);",
            );
            add_line!(
                self,
                "unsigned {external_scanner_name}_serialize(void *, char *);",
            );
            add_line!(
                self,
                "void {external_scanner_name}_deserialize(void *, const char *, unsigned);",
            );
            add_line!(self, "");
        }

        add_line!(self, "#ifdef TREE_SITTER_HIDE_SYMBOLS");
        add_line!(self, "#define TS_PUBLIC");
        add_line!(self, "#elif defined(_WIN32)");
        add_line!(self, "#define TS_PUBLIC __declspec(dllexport)");
        add_line!(self, "#else");
        add_line!(
            self,
            "#define TS_PUBLIC __attribute__((visibility(\"default\")))"
        );
        add_line!(self, "#endif");
        add_line!(self, "");

        add_line!(
            self,
            "TS_PUBLIC const TSLanguage *{language_function_name}(void) {{",
        );
        indent!(self);
        add_line!(self, "static const TSLanguage language = {{");
        indent!(self);
        add_line!(self, ".abi_version = LANGUAGE_VERSION,");

        // Quantities
        add_line!(self, ".symbol_count = SYMBOL_COUNT,");
        add_line!(self, ".alias_count = ALIAS_COUNT,");
        add_line!(self, ".token_count = TOKEN_COUNT,");
        add_line!(self, ".external_token_count = EXTERNAL_TOKEN_COUNT,");
        add_line!(self, ".state_count = STATE_COUNT,");
        add_line!(self, ".large_state_count = LARGE_STATE_COUNT,");
        add_line!(self, ".production_id_count = PRODUCTION_ID_COUNT,");
        if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS {
            add_line!(self, ".supertype_count = SUPERTYPE_COUNT,");
        }
        add_line!(self, ".field_count = FIELD_COUNT,");
        add_line!(
            self,
            ".max_alias_sequence_length = MAX_ALIAS_SEQUENCE_LENGTH,"
        );

        // Parse table
        add_line!(self, ".parse_table = &ts_parse_table[0][0],");
        if self.large_state_count < self.parse_table.states.len() {
            add_line!(self, ".small_parse_table = ts_small_parse_table,");
            add_line!(self, ".small_parse_table_map = ts_small_parse_table_map,");
        }
        add_line!(self, ".parse_actions = ts_parse_actions,");

        // Metadata
        add_line!(self, ".symbol_names = ts_symbol_names,");
        if !self.field_names.is_empty() {
            add_line!(self, ".field_names = ts_field_names,");
            add_line!(self, ".field_map_slices = ts_field_map_slices,");
            add_line!(self, ".field_map_entries = ts_field_map_entries,");
        }
        if !self.supertype_symbol_map.is_empty()
            && self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS
        {
            add_line!(self, ".supertype_map_slices = ts_supertype_map_slices,");
            add_line!(self, ".supertype_map_entries = ts_supertype_map_entries,");
            add_line!(self, ".supertype_symbols = ts_supertype_symbols,");
        }
        add_line!(self, ".symbol_metadata = ts_symbol_metadata,");
        add_line!(self, ".public_symbol_map = ts_symbol_map,");
        add_line!(self, ".alias_map = ts_non_terminal_alias_map,");
        if !self.parse_table.production_infos.is_empty() {
            add_line!(self, ".alias_sequences = &ts_alias_sequences[0][0],");
        }

        // Lexing
        add_line!(self, ".lex_modes = (const void*)ts_lex_modes,");
        add_line!(self, ".lex_fn = ts_lex,");
        if let Some(keyword_capture_token) = self.syntax_grammar.word_token {
            add_line!(self, ".keyword_lex_fn = ts_lex_keywords,");
            add_line!(
                self,
                ".keyword_capture_token = {},",
                self.str_pool
                    .resolve(self.symbol_ids.id(keyword_capture_token))
            );
        }

        if !self.syntax_grammar.external_tokens.is_empty() {
            add_line!(self, ".external_scanner = {{");
            indent!(self);
            add_line!(self, "&ts_external_scanner_states[0][0],");
            add_line!(self, "ts_external_scanner_symbol_map,");
            add_line!(self, "{external_scanner_name}_create,");
            add_line!(self, "{external_scanner_name}_destroy,");
            add_line!(self, "{external_scanner_name}_scan,");
            add_line!(self, "{external_scanner_name}_serialize,");
            add_line!(self, "{external_scanner_name}_deserialize,");
            dedent!(self);
            add_line!(self, "}},");
        }

        add_line!(self, ".primary_state_ids = ts_primary_state_ids,");

        if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS {
            add_line!(self, ".name = \"{}\",", self.language_name);

            if self.reserved_word_sets.len() > 1 {
                add_line!(self, ".reserved_words = &ts_reserved_words[0][0],");
            }

            add_line!(
                self,
                ".max_reserved_word_set_size = {},",
                self.reserved_word_sets
                    .iter()
                    .map(TokenSet::len)
                    .max()
                    .unwrap()
            );

            let metadata = self.metadata.unwrap_or_default();

            add_line!(self, ".metadata = {{");
            indent!(self);
            add_line!(self, ".major_version = {},", metadata.major);
            add_line!(self, ".minor_version = {},", metadata.minor);
            add_line!(self, ".patch_version = {},", metadata.patch);
            dedent!(self);
            add_line!(self, "}},");
        }

        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "return &language;");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "#ifdef __cplusplus");
        add_line!(self, "}}");
        add_line!(self, "#endif");
    }

    #[inline]
    fn get_parse_action_list_id(
        id: ActionListId,
        pool: &ActionListPool,
        offsets: &mut [Option<NonMaxU32>],
        ordered_entries: &mut Vec<(u32, ActionListId)>,
        next_parse_action_list_index: &mut u32,
    ) -> u32 {
        let slot = (id.index() << 1) | usize::from(id.reusable());
        if let Some(index) = offsets[slot] {
            index.get()
        } else {
            let result = *next_parse_action_list_index;
            offsets[slot] = NonMaxU32::new(result);
            ordered_entries.push((result, id));
            *next_parse_action_list_index += 1 + pool.get(id).len() as u32;
            result
        }
    }

    fn get_field_map_id(
        flat_field_map: Vec<(StrId, FieldLocation)>,
        flat_field_maps: &mut Vec<(usize, Vec<(StrId, FieldLocation)>)>,
        flat_field_map_ids: &mut HashTable<usize>,
        next_flat_field_map_index: &mut usize,
    ) -> usize {
        let hash = FxBuildHasher.hash_one(&flat_field_map);
        match flat_field_map_ids.entry(
            hash,
            |&ix| flat_field_maps[ix].1 == flat_field_map,
            |&ix| FxBuildHasher.hash_one(&flat_field_maps[ix].1),
        ) {
            hash_table::Entry::Occupied(entry) => flat_field_maps[*entry.get()].0,
            hash_table::Entry::Vacant(entry) => {
                let result = *next_flat_field_map_index;
                *next_flat_field_map_index += flat_field_map.len();
                let ix = flat_field_maps.len();
                flat_field_maps.push((result, flat_field_map));
                entry.insert(ix);
                result
            }
        }
    }

    fn external_token_id(&self, token_idx: usize) -> String {
        let token = &self.syntax_grammar.external_tokens[token_idx];
        format!("ts_external_token_{}", self.sanitize_identifier(token.name))
    }

    fn assign_symbol_id(
        &mut self,
        symbol: Symbol,
        used_identifiers: &mut FxHashSet<StrId>,
        scratch: &mut String,
    ) {
        scratch.clear();
        if symbol == Symbol::End {
            scratch.push_str("ts_builtin_sym_end");
        } else {
            let (name, kind) = self.metadata_for_symbol(symbol);
            scratch.push_str(match kind {
                VariableType::Auxiliary => "aux_sym_",
                VariableType::Anonymous => "anon_sym_",
                VariableType::Hidden | VariableType::Named => "sym_",
            });
            Self::sanitize_identifier_into(self.str_pool.resolve(name), scratch);

            let base_len = scratch.len();
            let mut suffix_number = 1;
            while self
                .str_pool
                .get(scratch)
                .is_some_and(|id| used_identifiers.contains(&id))
            {
                scratch.truncate(base_len);
                suffix_number += 1;
                write!(scratch, "{suffix_number}").unwrap();
            }
        }

        let id = self.str_pool.intern(scratch);
        used_identifiers.insert(id);
        self.symbol_ids.insert(symbol, id);
    }

    fn field_id(field_name: &str) -> String {
        format!("field_{field_name}")
    }

    fn metadata_for_symbol(&self, symbol: Symbol) -> (StrId, VariableType) {
        match symbol.view() {
            SymbolView::End | SymbolView::EndOfNonTerminalExtra => {
                (StrPool::END_NAME_ID, VariableType::Hidden)
            }
            SymbolView::NonTerminal(index) => {
                let variable = &self.syntax_grammar.variables[usize::from(index)];
                (variable.name, variable.kind)
            }
            SymbolView::Terminal(index) => {
                let variable = &self.lexical_grammar.variables[usize::from(index)];
                (variable.name, variable.kind)
            }
            SymbolView::External(index) => {
                let token = &self.syntax_grammar.external_tokens[usize::from(index)];
                (token.name, token.kind)
            }
        }
    }

    fn symbols_for_alias(&self, alias: Alias) -> Vec<Symbol> {
        self.parse_table
            .symbols
            .iter()
            .copied()
            .filter(move |symbol| {
                self.default_aliases.get(symbol).map_or_else(
                    || {
                        let (name, kind) = self.metadata_for_symbol(*symbol);
                        name == alias.value && kind == alias.kind()
                    },
                    |&default_alias| default_alias == alias,
                )
            })
            .collect()
    }

    fn sanitize_identifier(&self, name: StrId) -> String {
        let name = self.str_pool.resolve(name);
        let mut result = String::with_capacity(name.len());
        Self::sanitize_identifier_into(name, &mut result);
        result
    }

    fn sanitize_identifier_into(name: &str, result: &mut String) {
        let start_len = result.len();
        result.reserve(name.len());
        for c in name.chars() {
            if c.is_ascii_alphanumeric() || c == '_' {
                result.push(c);
            } else {
                'special_chars: {
                    let replacement = match c {
                        ' ' if name.len() == 1 => "SPACE",
                        '~' => "TILDE",
                        '`' => "BQUOTE",
                        '!' => "BANG",
                        '@' => "AT",
                        '#' => "POUND",
                        '$' => "DOLLAR",
                        '%' => "PERCENT",
                        '^' => "CARET",
                        '&' => "AMP",
                        '*' => "STAR",
                        '(' => "LPAREN",
                        ')' => "RPAREN",
                        '-' => "DASH",
                        '+' => "PLUS",
                        '=' => "EQ",
                        '{' => "LBRACE",
                        '}' => "RBRACE",
                        '[' => "LBRACK",
                        ']' => "RBRACK",
                        '\\' => "BSLASH",
                        '|' => "PIPE",
                        ':' => "COLON",
                        ';' => "SEMI",
                        '"' => "DQUOTE",
                        '\'' => "SQUOTE",
                        '<' => "LT",
                        '>' => "GT",
                        ',' => "COMMA",
                        '.' => "DOT",
                        '?' => "QMARK",
                        '/' => "SLASH",
                        '\n' => "LF",
                        '\r' => "CR",
                        '\t' => "TAB",
                        '\0' => "NULL",
                        '\u{0001}' => "SOH",
                        '\u{0002}' => "STX",
                        '\u{0003}' => "ETX",
                        '\u{0004}' => "EOT",
                        '\u{0005}' => "ENQ",
                        '\u{0006}' => "ACK",
                        '\u{0007}' => "BEL",
                        '\u{0008}' => "BS",
                        '\u{000b}' => "VTAB",
                        '\u{000c}' => "FF",
                        '\u{000e}' => "SO",
                        '\u{000f}' => "SI",
                        '\u{0010}' => "DLE",
                        '\u{0011}' => "DC1",
                        '\u{0012}' => "DC2",
                        '\u{0013}' => "DC3",
                        '\u{0014}' => "DC4",
                        '\u{0015}' => "NAK",
                        '\u{0016}' => "SYN",
                        '\u{0017}' => "ETB",
                        '\u{0018}' => "CAN",
                        '\u{0019}' => "EM",
                        '\u{001a}' => "SUB",
                        '\u{001b}' => "ESC",
                        '\u{001c}' => "FS",
                        '\u{001d}' => "GS",
                        '\u{001e}' => "RS",
                        '\u{001f}' => "US",
                        '\u{007F}' => "DEL",
                        '\u{FEFF}' => "BOM",
                        '\u{0080}'..='\u{FFFF}' => {
                            write!(result, "u{:04x}", c as u32).unwrap();
                            break 'special_chars;
                        }
                        '\u{10000}'..='\u{10FFFF}' => {
                            write!(result, "U{:08x}", c as u32).unwrap();
                            break 'special_chars;
                        }
                        '0'..='9' | 'a'..='z' | 'A'..='Z' | '_' => unreachable!(),
                        ' ' => break 'special_chars,
                    };
                    if result.len() > start_len && !result.ends_with('_') {
                        result.push('_');
                    }
                    result.push_str(replacement);
                }
            }
        }
    }

    fn sanitize_string(&self, name: StrId) -> String {
        let name = self.str_pool.resolve(name);
        let mut result = String::with_capacity(name.len());
        for c in name.chars() {
            match c {
                '\"' => result += "\\\"",
                '?' => result += "\\?",
                '\\' => result += "\\\\",
                '\u{0007}' => result += "\\a",
                '\u{0008}' => result += "\\b",
                '\u{000b}' => result += "\\v",
                '\u{000c}' => result += "\\f",
                '\n' => result += "\\n",
                '\r' => result += "\\r",
                '\t' => result += "\\t",
                '\0' => result += "\\0",
                '\u{0001}'..='\u{001f}' => write!(result, "\\x{:02x}", c as u32).unwrap(),
                '\u{007F}'..='\u{FFFF}' => write!(result, "\\u{:04x}", c as u32).unwrap(),
                '\u{10000}'..='\u{10FFFF}' => write!(result, "\\U{:08x}", c as u32).unwrap(),
                _ => result.push(c),
            }
        }
        result
    }

    fn add_character(&mut self, c: char) {
        Self::push_character(&mut self.buffer, c);
    }

    #[inline]
    fn push_character(buffer: &mut String, c: char) {
        match c {
            '\'' => buffer.push_str("'\\''"),
            '\\' => buffer.push_str("'\\\\'"),
            '\u{000c}' => buffer.push_str("'\\f'"),
            '\n' => buffer.push_str("'\\n'"),
            '\t' => buffer.push_str("'\\t'"),
            '\r' => buffer.push_str("'\\r'"),
            _ => {
                if c == '\0' {
                    buffer.push('0');
                } else if c == ' ' || c.is_ascii_graphic() {
                    write!(buffer, "'{c}'").unwrap();
                } else {
                    write!(buffer, "0x{:02x}", c as u32).unwrap();
                }
            }
        }
    }
}

/// Returns a String of C code for the given components of a parser.
///
/// # Arguments
///
/// * `name` - A string slice containing the name of the language
/// * `parse_table` - The generated parse table for the language
/// * `main_lex_table` - The generated lexing table for the language
/// * `keyword_lex_table` - The generated keyword lexing table for the language
/// * `keyword_capture_token` - A symbol indicating which token is used for keyword capture, if any.
/// * `syntax_grammar` - The syntax grammar extracted from the language's grammar
/// * `lexical_grammar` - The lexical grammar extracted from the language's grammar
/// * `default_aliases` - A map describing the global rename rules that should apply. the keys are
///   symbols that are *always* aliased in the same way, and the values are the aliases that are
///   applied to those symbols.
/// * `str_pool` - A backing pool for `StrId`-identified strings within `syntax_grammar`,
///   `lexical_grammar`, and `default_aliases`.
/// * `abi_version` - The language ABI version that should be generated. Usually you want
///   Tree-sitter's current version, but right after making an ABI change, it may be useful to
///   generate code with the previous ABI.
#[expect(
    clippy::too_many_arguments,
    reason = "all parameters are required for code generation"
)]
pub fn render_c_code(
    name: StrId,
    tables: Tables,
    syntax_grammar: SyntaxGrammar,
    lexical_grammar: LexicalGrammar,
    default_aliases: AliasMap,
    str_pool: StrPool,
    abi_version: usize,
    semantic_version: Option<(u8, u8, u8)>,
    supertype_symbol_map: BTreeMap<Symbol, Vec<ChildType>>,
) -> RenderResult<String> {
    if !(ABI_VERSION_MIN..=ABI_VERSION_MAX).contains(&abi_version) {
        Err(RenderError::ABI(abi_version))?;
    }

    Generator {
        language_name: str_pool.resolve(name).to_string(),
        parse_table: tables.parse_table,
        main_lex_table: tables.main_lex_table,
        keyword_lex_table: tables.keyword_lex_table,
        large_character_sets: tables.large_character_sets,
        large_character_set_info: Vec::new(),
        char_sets: tables.char_sets,
        syntax_grammar,
        lexical_grammar,
        default_aliases,
        abi_version,
        metadata: semantic_version.map(|(major, minor, patch)| Metadata {
            major,
            minor,
            patch,
        }),
        supertype_symbol_map,
        str_pool,
        ..Default::default()
    }
    .generate()
}
