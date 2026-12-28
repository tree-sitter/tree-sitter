use std::{
    cmp,
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    hash::{BuildHasher, Hash, Hasher},
    mem::swap,
};

use hashbrown::{HashTable, hash_table};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet, FxHasher};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{
    LANGUAGE_VERSION,
    build_tables::Tables,
    grammars::{LexicalGrammar, SyntaxGrammar, VariableType},
    nfa::CharacterSet,
    node_types::ChildType,
    rules::{Alias, AliasMap, Symbol, SymbolType, SymbolView, TokenSet},
    strpool::{StrId, StrPool},
    tables::{
        AdvanceAction, FieldLocation, LexState, LexTable, ParseAction, ParseStateId, ParseTable,
    },
};
use crate::tables::{ActionListId, ActionListPool};

const SMALL_STATE_THRESHOLD: usize = 64;
const LARGE_LEX_STATE_THRESHOLD: usize = 300;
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

#[clippy::format_args]
macro_rules! add {
    ($this: tt, $($arg: tt)*) => {{
        $this.buffer.write_fmt(format_args!($($arg)*)).unwrap();
    }}
}

macro_rules! add_whitespace {
    ($this:tt) => {{
        for _ in 0..$this.indent_level {
            write!(&mut $this.buffer, "  ").unwrap();
        }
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
struct Generator {
    buffer: String,
    indent_level: usize,
    language_name: String,
    parse_table: ParseTable,
    main_lex_table: LexTable,
    keyword_lex_table: LexTable,
    large_character_sets: Vec<(Option<Symbol>, CharacterSet)>,
    large_character_set_info: Vec<LargeCharacterSetInfo>,
    large_state_count: usize,
    syntax_grammar: SyntaxGrammar,
    lexical_grammar: LexicalGrammar,
    default_aliases: AliasMap,
    symbol_order: FxHashMap<Symbol, usize>,
    symbol_ids: FxHashMap<Symbol, String>,
    alias_ids: FxHashMap<Alias, String>,
    unique_aliases: Vec<Alias>,
    symbol_map: FxHashMap<Symbol, Symbol>,
    reserved_word_sets: Vec<TokenSet>,
    reserved_word_set_ids_by_parse_state: Vec<usize>,
    field_names: Vec<StrId>,
    supertype_symbol_map: BTreeMap<Symbol, Vec<ChildType>>,
    supertype_map: BTreeMap<String, Vec<ChildType>>,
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

        if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS && !self.supertype_map.is_empty() {
            self.add_supertype_map();
        }

        let buffer_offset_before_lex_functions = self.buffer.len();

        let mut main_lex_table = LexTable::default();
        swap(&mut main_lex_table, &mut self.main_lex_table);
        if main_lex_table.states.len() <= LARGE_LEX_STATE_THRESHOLD
            || !self.add_table_lex_function("ts_lex", &main_lex_table)
        {
            if main_lex_table.states.len() > LARGE_LEX_STATE_THRESHOLD {
                add_line!(self, "#ifdef _MSC_VER");
                add_line!(self, "#pragma optimize(\"\", off)");
                add_line!(self, "#elif defined(__clang__)");
                add_line!(self, "#pragma clang optimize off");
                add_line!(self, "#elif defined(__GNUC__)");
                add_line!(self, "#pragma GCC optimize (\"O0\", \"jump-tables\")");
                add_line!(self, "#endif");
                add_line!(self, "");
            }
            self.add_lex_function("ts_lex", main_lex_table);
        }

        if self.syntax_grammar.word_token.is_some() {
            let mut keyword_lex_table = LexTable::default();
            swap(&mut keyword_lex_table, &mut self.keyword_lex_table);
            self.add_lex_function("ts_lex_keywords", keyword_lex_table);
        }

        // Once the lex functions are generated, and we've determined which large
        // character sets are actually used, we can generate the large character set
        // constants. Insert them into the output buffer before the lex functions.
        let lex_functions = self.buffer[buffer_offset_before_lex_functions..].to_string();
        self.buffer.truncate(buffer_offset_before_lex_functions);
        for ix in 0..self.large_character_sets.len() {
            self.add_character_set(ix);
        }
        self.buffer.push_str(&lex_functions);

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
        let mut symbol_identifiers = FxHashSet::default();
        for i in 0..self.parse_table.symbols.len() {
            self.assign_symbol_id(self.parse_table.symbols[i], &mut symbol_identifiers);
        }
        self.symbol_ids.insert(
            Symbol::EndOfNonTerminalExtra,
            self.symbol_ids[&Symbol::End].clone(),
        );

        self.symbol_map = FxHashMap::default();

        for symbol in &self.parse_table.symbols {
            let mut mapping = symbol;

            // There can be multiple symbols in the grammar that have the same name and kind,
            // due to simple aliases. When that happens, ensure that they map to the same
            // public-facing symbol. If one of the symbols is not aliased, choose that one
            // to be the public-facing symbol. Otherwise, pick the symbol with the lowest
            // numeric value.
            if let Some(alias) = self.default_aliases.get(symbol) {
                let kind = alias.kind();
                for other_symbol in &self.parse_table.symbols {
                    if let Some(other_alias) = self.default_aliases.get(other_symbol) {
                        if other_symbol < mapping && other_alias == alias {
                            mapping = other_symbol;
                        }
                    } else if self.metadata_for_symbol(*other_symbol) == (alias.value, kind) {
                        mapping = other_symbol;
                        break;
                    }
                }
            }
            // Two anonymous tokens with different flags but the same string value
            // should be represented with the same symbol in the public API. Examples:
            // * "<" and token(prec(1, "<"))
            // * "(" and token.immediate("(")
            else if matches!(symbol.view(), SymbolView::Terminal(_)) {
                let metadata = self.metadata_for_symbol(*symbol);
                for other_symbol in &self.parse_table.symbols {
                    let other_metadata = self.metadata_for_symbol(*other_symbol);
                    if other_metadata == metadata {
                        if let Some(mapped) = self.symbol_map.get(other_symbol)
                            && mapped == symbol
                        {
                            break;
                        }
                        mapping = other_symbol;
                        break;
                    }
                }
            }

            self.symbol_map.insert(*symbol, *mapping);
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
                // Some aliases match an existing symbol in the grammar.
                let alias_id = if let Some(existing_symbol) = self.symbols_for_alias(alias).first()
                {
                    self.symbol_ids[&self.symbol_map[existing_symbol]].clone()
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

                    if alias.is_named {
                        format!("alias_sym_{}", self.sanitize_identifier(alias.value))
                    } else {
                        format!("anon_alias_sym_{}", self.sanitize_identifier(alias.value))
                    }
                };

                self.alias_ids.entry(alias).or_insert(alias_id);
            }
        }

        let symbol_count = self.parse_table.symbols.len() + self.unique_aliases.len();
        if symbol_count > MAX_SYMBOL_COUNT {
            Err(RenderError::SymbolCount(symbol_count))?;
        }

        for (ix, (symbol, _)) in self.large_character_sets.iter().enumerate() {
            let count = self.large_character_sets[0..ix]
                .iter()
                .filter(|(sym, _)| sym == symbol)
                .count()
                + 1;
            let constant_name = if let Some(symbol) = symbol {
                format!("{}_character_set_{}", self.symbol_ids[symbol], count)
            } else {
                format!("extras_character_set_{count}")
            };
            self.large_character_set_info.push(LargeCharacterSetInfo {
                constant_name,
                is_used: false,
            });
        }

        // Assign an id to each unique reserved word set
        self.reserved_word_sets.push(TokenSet::new());
        for state in &self.parse_table.states {
            let id = if let Some(ix) = self
                .reserved_word_sets
                .iter()
                .position(|set| *set == state.reserved_words)
            {
                ix
            } else {
                self.reserved_word_sets.push(state.reserved_words.clone());
                self.reserved_word_sets.len() - 1
            };
            self.reserved_word_set_ids_by_parse_state.push(id);
        }

        if self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS {
            for (supertype, subtypes) in &self.supertype_symbol_map {
                if let Some(supertype) = self.symbol_ids.get(supertype) {
                    self.supertype_map
                        .entry(supertype.clone())
                        .or_insert_with(|| subtypes.clone());
                }
            }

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
        add_line!(self, "#define SUPERTYPE_COUNT {}", self.supertype_map.len());
        add_line!(self, "");
    }

    fn add_symbol_enum(&mut self) {
        add_line!(self, "enum ts_symbol_identifiers {{");
        indent!(self);
        self.symbol_order.insert(Symbol::End, 0);
        let mut i = 1;
        for symbol in &self.parse_table.symbols {
            if *symbol != Symbol::End {
                self.symbol_order.insert(*symbol, i);
                add_line!(self, "{} = {i},", self.symbol_ids[symbol]);
                i += 1;
            }
        }
        for alias in &self.unique_aliases {
            add_line!(self, "{} = {i},", self.alias_ids[alias]);
            i += 1;
        }
        dedent!(self);
        add_line!(self, "}};");
        add_line!(self, "");
    }

    fn add_symbol_names_list(&mut self) {
        add_line!(self, "static const char * const ts_symbol_names[] = {{");
        indent!(self);
        for symbol in &self.parse_table.symbols {
            let name = self.sanitize_string(
                self.default_aliases
                    .get(symbol)
                    .map_or_else(|| self.metadata_for_symbol(*symbol).0, |alias| alias.value),
            );
            add_line!(self, "[{}] = \"{name}\",", self.symbol_ids[symbol]);
        }
        for alias in &self.unique_aliases {
            add_line!(
                self,
                "[{}] = \"{}\",",
                self.alias_ids[alias],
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
        for symbol in &self.parse_table.symbols {
            add_line!(
                self,
                "[{}] = {},",
                self.symbol_ids[symbol],
                self.symbol_ids[&self.symbol_map[symbol]],
            );
        }

        for alias in &self.unique_aliases {
            add_line!(
                self,
                "[{}] = {},",
                self.alias_ids[alias],
                self.alias_ids[alias],
            );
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
        for symbol in &self.parse_table.symbols {
            add_line!(self, "[{}] = {{", self.symbol_ids[symbol]);
            indent!(self);
            if let Some(Alias { is_named, .. }) = self.default_aliases.get(symbol) {
                add_line!(self, ".visible = true,");
                add_line!(self, ".named = {is_named},");
            } else {
                match self.metadata_for_symbol(*symbol).1 {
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
                        if self.syntax_grammar.supertype_symbols.contains(symbol) {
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
            add_line!(self, "[{}] = {{", self.alias_ids[alias]);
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
                    add_line!(self, "[{j}] = {},", self.alias_ids[alias]);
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
                && self.symbol_ids.contains_key(&step.symbol())
                && let Some(alias_id) = self.alias_ids.get(&alias)
            {
                let alias_ids = alias_ids_by_symbol
                    .entry(step.symbol())
                    .or_insert(Vec::new());
                if let Err(i) = alias_ids.binary_search(&alias_id) {
                    alias_ids.insert(i, alias_id);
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
        for (symbol, alias_ids) in alias_ids_by_symbol {
            let symbol_id = &self.symbol_ids[symbol];
            let public_symbol_id = &self.symbol_ids[&self.symbol_map[symbol]];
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
        let mut flat_field_maps = vec![];
        let mut next_flat_field_map_index = 0;
        Self::get_field_map_id(
            Vec::new(),
            &mut flat_field_maps,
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
        add_line!(
            self,
            "static const TSSymbol ts_supertype_symbols[SUPERTYPE_COUNT] = {{"
        );
        indent!(self);
        for supertype in self.supertype_map.keys() {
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
        let mut supertype_ids = vec![0];
        let mut supertype_string_map = BTreeMap::new();
        for (supertype, subtypes) in &self.supertype_map {
            supertype_string_map.insert(
                supertype,
                subtypes
                    .iter()
                    .flat_map(|s| match s {
                        ChildType::Normal(symbol) => vec![self.symbol_ids.get(symbol).cloned()],
                        ChildType::Aliased(alias) => {
                            self.alias_ids.get(alias).cloned().map_or_else(
                                || {
                                    self.symbols_for_alias(*alias)
                                        .into_iter()
                                        .map(|s| self.symbol_ids.get(&s).cloned())
                                        .collect()
                                },
                                |a| vec![Some(a)],
                            )
                        }
                    })
                    .flatten()
                    .collect::<BTreeSet<String>>(),
            );
        }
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

    fn add_table_lex_function(&mut self, name: &str, lex_table: &LexTable) -> bool {
        #[derive(Clone, PartialEq, Eq, Hash)]
        enum CodeWord {
            Num(u16),
            Sym(Symbol),
        }

        const OP_END: u16 = 0x0000;
        const OP_ACCEPT: u16 = 0x1000;
        const OP_EOF: u16 = 0x2000;
        const OP_CHAR_MAP: u16 = 0x3000;
        const OP_CHAR1: u16 = 0x4000;
        const OP_RANGE_BMP: u16 = 0x5000;
        const OP_RANGE_WIDE: u16 = 0x6000;
        const OP_LARGE_SET: u16 = 0x7000;
        const OP_ANY: u16 = 0x8000;
        const OP_NOT_CHARS: u16 = 0x9000;
        const OP_LARGE_SET_EXCL: u16 = 0xa000;
        const SKIP_BIT: u16 = 0x0800;

        let state_count = lex_table.states.len();
        if state_count == 0 || u16::try_from(state_count).is_err() {
            return false;
        }

        let mut code = Vec::<CodeWord>::new();
        let mut state_offsets = Vec::<u32>::with_capacity(state_count);
        let mut dedup_table = HashTable::<(u32, u32)>::new();
        let mut state_code = Vec::<CodeWord>::new();
        let mut used_char_sets = Vec::<usize>::new();
        let mut char_set_map = FxHashMap::<usize, u16>::default();
        let mut chars_copy = CharacterSet::empty();
        let mut large_set = CharacterSet::empty();

        let emit_positive_ranges =
            |out: &mut Vec<CodeWord>, chars: &CharacterSet, skip_flag: u16, target: u16| {
                let mut single_chars = Vec::<u16>::new();
                let mut bmp_ranges = Vec::<(u16, u16)>::new();
                let mut wide_ranges = Vec::<(u32, u32)>::new();
                for range in chars.ranges() {
                    let start = *range.start() as u32;
                    let end = *range.end() as u32;
                    if u16::try_from(end).is_ok() {
                        if start == end {
                            single_chars.push(start as u16);
                        } else if end == start + 1 {
                            single_chars.push(start as u16);
                            single_chars.push(end as u16);
                        } else {
                            bmp_ranges.push((start as u16, end as u16));
                        }
                    } else {
                        wide_ranges.push((start, end));
                    }
                }
                if single_chars.len() == 1 && single_chars[0] <= 0x07ff {
                    out.push(CodeWord::Num(OP_CHAR1 | skip_flag | single_chars[0]));
                    out.push(CodeWord::Num(target));
                } else if !single_chars.is_empty() {
                    for chunk in single_chars.chunks(0x07ff) {
                        out.push(CodeWord::Num(
                            OP_CHAR_MAP | skip_flag | (chunk.len() as u16),
                        ));
                        for &ch in chunk {
                            out.push(CodeWord::Num(ch));
                            out.push(CodeWord::Num(target));
                        }
                    }
                }
                for chunk in bmp_ranges.chunks(0x07ff) {
                    out.push(CodeWord::Num(
                        OP_RANGE_BMP | skip_flag | (chunk.len() as u16),
                    ));
                    for &(lo, hi) in chunk {
                        out.push(CodeWord::Num(lo));
                        out.push(CodeWord::Num(hi));
                        out.push(CodeWord::Num(target));
                    }
                }
                for (lo, hi) in wide_ranges {
                    let hi_parts = ((lo >> 16) as u16) | (((hi >> 16) as u16) << 5);
                    out.push(CodeWord::Num(OP_RANGE_WIDE | skip_flag));
                    out.push(CodeWord::Num(hi_parts));
                    out.push(CodeWord::Num((lo & 0xffff) as u16));
                    out.push(CodeWord::Num((hi & 0xffff) as u16));
                    out.push(CodeWord::Num(target));
                }
            };

        for state in &lex_table.states {
            state_code.clear();

            if let Some(accept_action) = state.accept_action {
                state_code.push(CodeWord::Num(OP_ACCEPT));
                state_code.push(CodeWord::Sym(accept_action));
            }

            let mut leading_simple_count = 0;
            let mut leading_simple_ranges = 0;
            for (chars, action) in &state.advance_actions {
                if action.in_main_token
                    && chars.ranges().all(|r| {
                        let start = *r.start() as u32;
                        let end = *r.end() as u32;
                        end <= start + 1 && u16::try_from(end).is_ok()
                    })
                {
                    leading_simple_count += 1;
                    leading_simple_ranges += chars.range_count();
                } else {
                    break;
                }
            }

            let mut eof_target = state.eof_action.as_ref().map(|a| a.state);
            if eof_target.is_none() && leading_simple_ranges >= 8 {
                for (chars, action) in &state.advance_actions[..leading_simple_count] {
                    if chars.contains('\0') {
                        eof_target = Some(action.state);
                        break;
                    }
                }
            }
            if let Some(target) = eof_target {
                let Ok(target_u16) = u16::try_from(target) else {
                    return false;
                };
                state_code.push(CodeWord::Num(OP_EOF));
                state_code.push(CodeWord::Num(target_u16));
            }

            let mut ruled_out_chars = CharacterSet::empty();

            if leading_simple_count > 0 {
                let mut pairs = Vec::<(u16, u16)>::new();
                for (chars, action) in &state.advance_actions[..leading_simple_count] {
                    let Ok(target_u16) = u16::try_from(action.state) else {
                        return false;
                    };
                    for range in chars.ranges() {
                        let start = *range.start() as u16;
                        let end = *range.end() as u16;
                        pairs.push((start, target_u16));
                        if end > start {
                            pairs.push((end, target_u16));
                        }
                    }
                    ruled_out_chars = ruled_out_chars.add(chars);
                }
                pairs.sort_unstable_by_key(|&(ch, _)| ch);
                if pairs.len() == 1 && pairs[0].0 <= 0x07ff {
                    state_code.push(CodeWord::Num(OP_CHAR1 | pairs[0].0));
                    state_code.push(CodeWord::Num(pairs[0].1));
                } else {
                    for chunk in pairs.chunks(0x07ff) {
                        state_code.push(CodeWord::Num(OP_CHAR_MAP | (chunk.len() as u16)));
                        for &(ch, target) in chunk {
                            state_code.push(CodeWord::Num(ch));
                            state_code.push(CodeWord::Num(target));
                        }
                    }
                }
            }

            for (chars, action) in &state.advance_actions[leading_simple_count..] {
                let Ok(target_u16) = u16::try_from(action.state) else {
                    return false;
                };
                let skip_flag = if action.in_main_token { 0 } else { SKIP_BIT };
                let simplified_chars = chars.simplify_ignoring(&ruled_out_chars);

                let mut best_large_char_set: Option<(usize, CharacterSet, CharacterSet)> = None;
                if simplified_chars.range_count()
                    >= super::build_tables::LARGE_CHARACTER_RANGE_COUNT
                {
                    for (ix, (_, set)) in self.large_character_sets.iter().enumerate().rev() {
                        chars_copy.assign(&simplified_chars);
                        large_set.assign(set);
                        let intersection = chars_copy.remove_intersection(&mut large_set);
                        if !intersection.is_empty() {
                            let additions = chars_copy.simplify_ignoring(&ruled_out_chars);
                            let removals = large_set.simplify_ignoring(&ruled_out_chars);
                            if !removals
                                .ranges()
                                .all(|r| u16::try_from(*r.end() as u32).is_ok())
                            {
                                continue;
                            }
                            let total_range_count =
                                additions.range_count() + removals.range_count();
                            if total_range_count >= simplified_chars.range_count() {
                                continue;
                            }
                            if let Some((_, best_additions, best_removals)) = &best_large_char_set {
                                let best_range_count =
                                    best_additions.range_count() + best_removals.range_count();
                                if best_range_count <= total_range_count {
                                    continue;
                                }
                            }
                            best_large_char_set = Some((ix, additions, removals));
                            if total_range_count == 0 {
                                break;
                            }
                        }
                    }
                }

                ruled_out_chars = ruled_out_chars.add(chars);

                if let Some((char_set_ix, additions, removals)) = best_large_char_set {
                    let local_ix = if let Some(&id) = char_set_map.get(&char_set_ix) {
                        id
                    } else {
                        let Ok(id) = u16::try_from(used_char_sets.len()) else {
                            return false;
                        };
                        if id > 0x07ff {
                            return false;
                        }
                        used_char_sets.push(char_set_ix);
                        char_set_map.insert(char_set_ix, id);
                        id
                    };
                    if removals.is_empty() {
                        state_code.push(CodeWord::Num(OP_LARGE_SET | skip_flag | local_ix));
                    } else {
                        let Ok(excl_len) = u16::try_from(removals.range_count()) else {
                            return false;
                        };
                        state_code.push(CodeWord::Num(OP_LARGE_SET_EXCL | skip_flag | local_ix));
                        state_code.push(CodeWord::Num(excl_len));
                        for range in removals.ranges() {
                            state_code.push(CodeWord::Num(*range.start() as u16));
                            state_code.push(CodeWord::Num(*range.end() as u16));
                        }
                    }
                    state_code.push(CodeWord::Num(target_u16));
                    if !additions.is_empty() {
                        emit_positive_ranges(&mut state_code, &additions, skip_flag, target_u16);
                    }
                } else if simplified_chars.is_empty() {
                    state_code.push(CodeWord::Num(OP_ANY | skip_flag));
                    state_code.push(CodeWord::Num(target_u16));
                } else if simplified_chars.contains(char::MAX) {
                    let excluded = simplified_chars.clone().negate();
                    if excluded.is_empty() {
                        state_code.push(CodeWord::Num(OP_ANY | skip_flag));
                        state_code.push(CodeWord::Num(target_u16));
                    } else {
                        let mut excl_chars = Vec::<u16>::new();
                        let mut fits = true;
                        for range in excluded.ranges() {
                            let start = *range.start() as u32;
                            let end = *range.end() as u32;
                            if u16::try_from(end).is_err() || end - start + 1 > 8 {
                                fits = false;
                                break;
                            }
                            for c in start..=end {
                                excl_chars.push(c as u16);
                                if excl_chars.len() > 8 {
                                    fits = false;
                                    break;
                                }
                            }
                            if !fits {
                                break;
                            }
                        }
                        if fits {
                            state_code.push(CodeWord::Num(
                                OP_NOT_CHARS | skip_flag | (excl_chars.len() as u16),
                            ));
                            for ch in excl_chars {
                                state_code.push(CodeWord::Num(ch));
                            }
                            state_code.push(CodeWord::Num(target_u16));
                        } else {
                            emit_positive_ranges(
                                &mut state_code,
                                &simplified_chars,
                                skip_flag,
                                target_u16,
                            );
                        }
                    }
                } else {
                    emit_positive_ranges(&mut state_code, &simplified_chars, skip_flag, target_u16);
                }
            }

            state_code.push(CodeWord::Num(OP_END));

            let hash = FxBuildHasher.hash_one(state_code.as_slice());
            let slice_at =
                |&(off, len): &(u32, u32)| &code[off as usize..off as usize + len as usize];
            let off = match dedup_table.entry(
                hash,
                |entry| slice_at(entry) == state_code.as_slice(),
                |entry| FxBuildHasher.hash_one(slice_at(entry)),
            ) {
                hash_table::Entry::Occupied(entry) => entry.get().0,
                hash_table::Entry::Vacant(entry) => {
                    let Ok(off) = u32::try_from(code.len()) else {
                        return false;
                    };
                    let len = state_code.len() as u32;
                    code.extend(state_code.iter().cloned());
                    entry.insert((off, len));
                    off
                }
            };
            state_offsets.push(off);
        }

        for &ix in &used_char_sets {
            self.large_character_set_info[ix].is_used = true;
        }

        let offset_type = if state_offsets.iter().all(|&v| u16::try_from(v).is_ok()) {
            "uint16_t"
        } else {
            "uint32_t"
        };

        add_line!(
            self,
            "static bool {name}(TSLexer *lexer, TSStateId state) {{"
        );
        indent!(self);

        add_line!(self, "static const uint16_t code[] = {{");
        indent!(self);
        for chunk in code.chunks(16) {
            add_whitespace!(self);
            for (i, w) in chunk.iter().enumerate() {
                if i > 0 {
                    add!(self, " ");
                }
                match w {
                    CodeWord::Num(v) => add!(self, "{v},"),
                    CodeWord::Sym(sym) => add!(self, "{},", self.symbol_ids[sym]),
                }
            }
            add!(self, "\n");
        }
        dedent!(self);
        add_line!(self, "}};");

        add_line!(self, "static const {offset_type} state_offsets[] = {{");
        indent!(self);
        for chunk in state_offsets.chunks(16) {
            add_whitespace!(self);
            for (i, &v) in chunk.iter().enumerate() {
                if i > 0 {
                    add!(self, " ");
                }
                add!(self, "{v},");
            }
            add!(self, "\n");
        }
        dedent!(self);
        add_line!(self, "}};");

        if !used_char_sets.is_empty() {
            add_line!(
                self,
                "static const struct {{ const TSCharacterRange *ranges; uint32_t len; }} char_sets[] = {{"
            );
            indent!(self);
            for &ix in &used_char_sets {
                let set = &self.large_character_sets[ix].1;
                let info = &self.large_character_set_info[ix];
                add_line!(
                    self,
                    "{{{name}, {len}}},",
                    name = info.constant_name,
                    len = set.range_count()
                );
            }
            dedent!(self);
            add_line!(self, "}};");
        }

        add_line!(self, "bool result = false;");
        add_line!(self, "if (state >= {state_count}) return false;");
        add_line!(self, "for (;;) {{");
        indent!(self);
        add_line!(self, "uint32_t pc = state_offsets[state];");
        add_line!(self, "uint16_t op = code[pc++];");
        add_line!(self, "if (op == 0x1000) {{");
        indent!(self);
        add_line!(self, "ACCEPT_TOKEN(code[pc++]);");
        add_line!(self, "op = code[pc++];");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "int32_t lookahead = lexer->lookahead;");
        add_line!(self, "bool eof = lookahead == 0 && lexer->eof(lexer);");
        add_line!(self, "if (op == 0x2000) {{");
        indent!(self);
        add_line!(self, "uint16_t target = code[pc++];");
        add_line!(self, "if (eof) {{");
        indent!(self);
        add_line!(self, "state = target;");
        add_line!(self, "lexer->advance(lexer, false);");
        add_line!(self, "continue;");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "op = code[pc++];");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "if (eof) return result;");
        add_line!(self, "int32_t c = lookahead < 0 ? 0x10ffff : lookahead;");
        add_line!(self, "bool skip = false;");
        add_line!(self, "for (;;) {{");
        indent!(self);
        add_line!(self, "uint32_t tag = op >> 12;");
        add_line!(self, "if (tag == 0) return result;");
        add_line!(self, "skip = (op & 0x0800) != 0;");
        add_line!(self, "uint32_t arg = op & 0x07ff;");
        add_line!(self, "if (tag == 3) {{");
        indent!(self);
        add_line!(self, "if (arg <= 4) {{");
        indent!(self);
        add_line!(self, "for (uint32_t i = 0; i < arg; i++) {{");
        indent!(self);
        add_line!(self, "if (code[pc + i * 2] == c) {{");
        indent!(self);
        add_line!(self, "state = code[pc + i * 2 + 1];");
        add_line!(self, "goto advance;");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}} else {{");
        indent!(self);
        add_line!(self, "uint32_t lo = 0, hi = arg;");
        add_line!(self, "while (lo < hi) {{");
        indent!(self);
        add_line!(self, "uint32_t mid = lo + (hi - lo) / 2;");
        add_line!(self, "int32_t mc = code[pc + mid * 2];");
        add_line!(self, "if (mc == c) {{");
        indent!(self);
        add_line!(self, "state = code[pc + mid * 2 + 1];");
        add_line!(self, "goto advance;");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "if (mc < c) lo = mid + 1;");
        add_line!(self, "else hi = mid;");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "pc += arg * 2;");
        dedent!(self);
        add_line!(self, "}} else if (tag == 4) {{");
        indent!(self);
        add_line!(self, "uint16_t target = code[pc++];");
        add_line!(self, "if (c == (int32_t)arg) {{");
        indent!(self);
        add_line!(self, "state = target;");
        add_line!(self, "goto advance;");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}} else if (tag == 5) {{");
        indent!(self);
        add_line!(self, "for (uint32_t i = 0; i < arg; i++) {{");
        indent!(self);
        add_line!(self, "int32_t rlo = code[pc];");
        add_line!(self, "int32_t rhi = code[pc + 1];");
        add_line!(self, "uint16_t target = code[pc + 2];");
        add_line!(self, "pc += 3;");
        add_line!(self, "if (c >= rlo && c <= rhi) {{");
        indent!(self);
        add_line!(self, "state = target;");
        add_line!(self, "goto advance;");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}} else if (tag == 6) {{");
        indent!(self);
        add_line!(self, "uint32_t hi_parts = code[pc];");
        add_line!(
            self,
            "int32_t rlo = ((int32_t)(hi_parts & 0x1f) << 16) | code[pc + 1];"
        );
        add_line!(
            self,
            "int32_t rhi = ((int32_t)(hi_parts >> 5) << 16) | code[pc + 2];"
        );
        add_line!(self, "uint16_t target = code[pc + 3];");
        add_line!(self, "pc += 4;");
        add_line!(self, "if (c >= rlo && c <= rhi) {{");
        indent!(self);
        add_line!(self, "state = target;");
        add_line!(self, "goto advance;");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        if !used_char_sets.is_empty() {
            add_line!(self, "}} else if (tag == 7) {{");
            indent!(self);
            add_line!(self, "uint16_t target = code[pc++];");
            add_line!(
                self,
                "if (set_contains(char_sets[arg].ranges, char_sets[arg].len, lookahead)) {{"
            );
            indent!(self);
            add_line!(self, "state = target;");
            add_line!(self, "goto advance;");
            dedent!(self);
            add_line!(self, "}}");
            dedent!(self);
        }
        add_line!(self, "}} else if (tag == 8) {{");
        indent!(self);
        add_line!(self, "state = code[pc++];");
        add_line!(self, "goto advance;");
        dedent!(self);
        add_line!(self, "}} else if (tag == 9) {{");
        indent!(self);
        add_line!(self, "bool matched = true;");
        add_line!(self, "for (uint32_t i = 0; i < arg; i++) {{");
        indent!(self);
        add_line!(self, "if (c == code[pc + i]) {{");
        indent!(self);
        add_line!(self, "matched = false;");
        add_line!(self, "break;");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "pc += arg;");
        add_line!(self, "uint16_t target = code[pc++];");
        add_line!(self, "if (matched) {{");
        indent!(self);
        add_line!(self, "state = target;");
        add_line!(self, "goto advance;");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        if !used_char_sets.is_empty() {
            add_line!(self, "}} else if (tag == 10) {{");
            indent!(self);
            add_line!(self, "uint32_t excl_count = code[pc++];");
            add_line!(self, "uint32_t excl_pc = pc;");
            add_line!(self, "pc += excl_count * 2;");
            add_line!(self, "uint16_t target = code[pc++];");
            add_line!(
                self,
                "if (set_contains(char_sets[arg].ranges, char_sets[arg].len, lookahead)) {{"
            );
            indent!(self);
            add_line!(self, "bool excluded = false;");
            add_line!(self, "for (uint32_t i = 0; i < excl_count; i++) {{");
            indent!(self);
            add_line!(
                self,
                "if (c >= code[excl_pc + i * 2] && c <= code[excl_pc + i * 2 + 1]) {{"
            );
            indent!(self);
            add_line!(self, "excluded = true;");
            add_line!(self, "break;");
            dedent!(self);
            add_line!(self, "}}");
            dedent!(self);
            add_line!(self, "}}");
            add_line!(self, "if (!excluded) {{");
            indent!(self);
            add_line!(self, "state = target;");
            add_line!(self, "goto advance;");
            dedent!(self);
            add_line!(self, "}}");
            dedent!(self);
            add_line!(self, "}}");
            dedent!(self);
        }
        add_line!(self, "}}");
        add_line!(self, "op = code[pc++];");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "advance:");
        add_line!(self, "lexer->advance(lexer, skip);");
        dedent!(self);
        add_line!(self, "}}");
        dedent!(self);
        add_line!(self, "}}");
        add_line!(self, "");

        true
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
        for (i, state) in lex_table.states.into_iter().enumerate() {
            add_line!(self, "case {i}:");
            indent!(self);
            self.add_lex_state(i, state);
            dedent!(self);
        }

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

    fn add_lex_state(&mut self, _state_ix: usize, state: LexState) {
        if let Some(accept_action) = state.accept_action {
            add_line!(self, "ACCEPT_TOKEN({});", self.symbol_ids[&accept_action]);
        }

        if let Some(eof_action) = state.eof_action {
            add_line!(self, "if (eof) ADVANCE({});", eof_action.state);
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

        for (chars, action) in &state.advance_actions[leading_simple_transition_count..] {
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
                    chars_copy.assign(&simplified_chars);
                    large_set.assign(set);
                    let intersection = chars_copy.remove_intersection(&mut large_set);
                    if !intersection.is_empty() {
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
                        best_large_char_set = Some((ix, additions, removals));
                        if total_range_count == 0 {
                            break;
                        }
                    }
                }
            }

            // Add this transition's character set to the set of ruled out characters,
            // which don't need to be checked for subsequent transitions in this state.
            ruled_out_chars = ruled_out_chars.add(chars);

            let mut large_char_set_ix = None;
            let mut asserted_chars = simplified_chars;
            let mut negated_chars = CharacterSet::empty();
            if let Some((char_set_ix, additions, removals)) = best_large_char_set {
                asserted_chars = additions;
                negated_chars = removals;
                large_char_set_ix = Some(char_set_ix);
            }

            let line_break = format!("\n{}", "  ".repeat(self.indent_level + 2));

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
                    self.add_character_range_conditions(&asserted_chars, true, &line_break);
                } else {
                    // A null character in the set matches a null byte, but not the end of input,
                    // where the lookahead is also 0. Without one, the negation excludes both.
                    let check_eof = asserted_chars.contains('\0');
                    let excluded = asserted_chars.negate();
                    if excluded.is_empty() {
                        // Every character, so only the end of input is ruled out.
                        add!(self, "!eof");
                    } else {
                        if check_eof {
                            add!(self, "(!eof && ");
                        }
                        self.add_character_range_conditions(&excluded, false, &line_break);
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
                self.add_character_range_conditions(&negated_chars, false, &line_break);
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
        characters: &CharacterSet,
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
        let characters = self.large_character_sets[ix].1.clone();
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
        for (ix, range) in characters.ranges().enumerate() {
            let column = ix % 8;
            if column == 0 {
                if ix > 0 {
                    add!(self, "\n");
                }
                add_whitespace!(self);
            } else {
                add!(self, " ");
            }
            add!(self, "{{");
            self.add_character(*range.start());
            add!(self, ", ");
            self.add_character(*range.end());
            add!(self, "}},");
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
                add_line!(self, "{},", self.symbol_ids[&token]);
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
                self.symbol_ids[&id_token],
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

    fn add_parse_table(&mut self) -> RenderResult<()> {
        let mut parse_table_entries = FxHashMap::default();
        let mut next_parse_action_list_index = 0u32;

        // Parse action lists zero is for the default value, when a symbol is not valid.
        // `canonicalize` guarantees pool index 0 is the empty list.
        Self::get_parse_action_list_id(
            ActionListId::new(0, false),
            &self.parse_table.action_lists,
            &mut parse_table_entries,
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

            // Emit terminals in generated symbol order.
            terminal_entries.clear();
            terminal_entries.extend(state.terminal_entries.iter(&self.parse_table.symbol_lists));
            terminal_entries.sort_unstable_by_key(|e| self.symbol_order.get(e.0));

            for (symbol, action) in state.nonterminal_entries.iter() {
                add_line!(
                    self,
                    "[{}] = STATE({}),",
                    self.symbol_ids[symbol],
                    action.target_state(i as ParseStateId)
                );
            }

            for (symbol, id) in &terminal_entries {
                let entry_id = Self::get_parse_action_list_id(
                    **id,
                    &self.parse_table.action_lists,
                    &mut parse_table_entries,
                    &mut next_parse_action_list_index,
                );
                add_line!(self, "[{}] = ACTIONS({entry_id}),", self.symbol_ids[symbol]);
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
            let mut symbols_by_value = FxHashMap::<(u32, SymbolType), Vec<Symbol>>::default();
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

                symbols_by_value.clear();

                terminal_entries.clear();
                terminal_entries
                    .extend(state.terminal_entries.iter(&self.parse_table.symbol_lists));
                terminal_entries.sort_unstable_by_key(|e| self.symbol_order.get(e.0));

                // In a given parse state, many lookahead symbols have the same actions.
                // So in the "small state" representation, group symbols by their action
                // in order to avoid repeating the action.
                for (symbol, entry) in &terminal_entries {
                    let entry_id = Self::get_parse_action_list_id(
                        **entry,
                        &self.parse_table.action_lists,
                        &mut parse_table_entries,
                        &mut next_parse_action_list_index,
                    );
                    symbols_by_value
                        .entry((entry_id, SymbolType::Terminal))
                        .or_default()
                        .push(**symbol);
                }
                for (symbol, action) in state.nonterminal_entries.iter() {
                    let target_state = action.target_state(state_id);
                    symbols_by_value
                        .entry((target_state, SymbolType::NonTerminal))
                        .or_default()
                        .push(*symbol);
                }

                let mut values_with_symbols = symbols_by_value.drain().collect::<Vec<_>>();
                values_with_symbols.sort_unstable_by_key(|((value, kind), symbols)| {
                    (symbols.len(), *kind, *value, symbols[0])
                });

                add_line!(
                    self,
                    "[{next_table_index}] = {},",
                    values_with_symbols.len()
                );
                indent!(self);
                next_table_index += 1;

                for ((value, kind), symbols) in &mut values_with_symbols {
                    next_table_index += 2 + symbols.len();
                    if *kind == SymbolType::NonTerminal {
                        add_line!(self, "STATE({value}), {},", symbols.len());
                    } else {
                        add_line!(self, "ACTIONS({value}), {},", symbols.len());
                    }

                    symbols.sort_unstable();
                    indent!(self);
                    for symbol in symbols {
                        add_line!(self, "{},", self.symbol_ids[symbol]);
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

        let mut parse_table_entries = parse_table_entries
            .into_iter()
            .map(|(id, i)| (i, id))
            .collect::<Vec<_>>();
        parse_table_entries.sort_by_key(|(index, _)| *index);
        self.add_parse_action_list(parse_table_entries);

        Ok(())
    }

    fn add_parse_action_list(&mut self, parse_table_entries: Vec<(u32, ActionListId)>) {
        add_line!(
            self,
            "static const TSParseActionEntry ts_parse_actions[] = {{"
        );
        indent!(self);
        for (i, id) in parse_table_entries {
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
                            self.symbol_ids[&symbol]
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
        if !self.supertype_map.is_empty() && self.abi_version >= ABI_VERSION_WITH_RESERVED_WORDS {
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
                self.symbol_ids[&keyword_capture_token]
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

    fn get_parse_action_list_id(
        id: ActionListId,
        pool: &ActionListPool,
        parse_action_list_offsets: &mut FxHashMap<ActionListId, u32>,
        next_parse_action_list_index: &mut u32,
    ) -> u32 {
        if let Some(&index) = parse_action_list_offsets.get(&id) {
            index
        } else {
            let result = *next_parse_action_list_index;
            parse_action_list_offsets.insert(id, result);
            *next_parse_action_list_index += 1 + pool.get(id).len() as u32;
            result
        }
    }

    fn get_field_map_id(
        flat_field_map: Vec<(StrId, FieldLocation)>,
        flat_field_maps: &mut Vec<(usize, Vec<(StrId, FieldLocation)>)>,
        next_flat_field_map_index: &mut usize,
    ) -> usize {
        if let Some((index, _)) = flat_field_maps.iter().find(|(_, e)| *e == *flat_field_map) {
            return *index;
        }

        let result = *next_flat_field_map_index;
        *next_flat_field_map_index += flat_field_map.len();
        flat_field_maps.push((result, flat_field_map));
        result
    }

    fn external_token_id(&self, token_idx: usize) -> String {
        let token = &self.syntax_grammar.external_tokens[token_idx];
        format!("ts_external_token_{}", self.sanitize_identifier(token.name))
    }

    fn assign_symbol_id(&mut self, symbol: Symbol, used_identifiers: &mut FxHashSet<String>) {
        let mut id;
        if symbol == Symbol::End {
            id = "ts_builtin_sym_end".to_string();
        } else {
            let (name, kind) = self.metadata_for_symbol(symbol);
            id = match kind {
                VariableType::Auxiliary => format!("aux_sym_{}", self.sanitize_identifier(name)),
                VariableType::Anonymous => format!("anon_sym_{}", self.sanitize_identifier(name)),
                VariableType::Hidden | VariableType::Named => {
                    format!("sym_{}", self.sanitize_identifier(name))
                }
            };

            let mut suffix_number = 1;
            let mut suffix = String::new();
            while used_identifiers.contains(&id) {
                id.drain(id.len() - suffix.len()..);
                suffix_number += 1;
                suffix = suffix_number.to_string();
                id += &suffix;
            }
        }

        used_identifiers.insert(id.clone());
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
                    if !result.is_empty() && !result.ends_with('_') {
                        result.push('_');
                    }
                    result += replacement;
                }
            }
        }
        result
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
        match c {
            '\'' => add!(self, "'\\''"),
            '\\' => add!(self, "'\\\\'"),
            '\u{000c}' => add!(self, "'\\f'"),
            '\n' => add!(self, "'\\n'"),
            '\t' => add!(self, "'\\t'"),
            '\r' => add!(self, "'\\r'"),
            _ => {
                if c == '\0' {
                    add!(self, "0");
                } else if c == ' ' || c.is_ascii_graphic() {
                    add!(self, "'{c}'");
                } else {
                    add!(self, "0x{:02x}", c as u32);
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
