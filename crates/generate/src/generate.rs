use std::path::PathBuf;
#[cfg(feature = "load")]
use std::{
    env, fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use bitflags::bitflags;
use node_types::VariableInfo;
#[cfg(feature = "load")]
use semver::Version;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Marker for types with the exact layout of an initialized `u32` (4 bytes,
/// 4-byte aligned, no padding, no interior mutability).
///
/// # Safety
/// Every bit pattern of an implementing type must be 4 initialized bytes with
/// size 4, alignment 4, and no interior mutability.
pub(crate) unsafe trait U32Word: Copy {}
// SAFETY: `u32` is 4 initialized bytes with alignment 4 and no interior mutability.
unsafe impl U32Word for u32 {}
// SAFETY: `NonZeroU32` is `#[repr(transparent)]` over `u32`.
unsafe impl U32Word for std::num::NonZeroU32 {}

/// Implements [`std::hash::Hash`] for a single-field 32-bit newtype so hashing a
/// slice (`&[T]` / `Vec<T>`) hashes the backing `u32` words in bulk via
/// `u32::hash_slice` instead of hashing element by element.
macro_rules! impl_u32_slice_hash {
    ($ty:ty) => {
        const _: () = assert!(::std::mem::size_of::<$ty>() == ::std::mem::size_of::<u32>());
        const _: () = assert!(::std::mem::align_of::<$ty>() == ::std::mem::align_of::<u32>());
        const _: () = assert!(::std::mem::offset_of!($ty, 0) == 0);

        // SAFETY: The `const` assertions above and `let Self(inner) = *self` +
        // `assert_u32_word(&inner)` below prove at compile time that `$ty` is a
        // single-field wrapper around a `U32Word` at offset 0 with size 4 and
        // alignment 4, leaving no padding bytes or interior mutability.
        unsafe impl crate::U32Word for $ty {}

        impl ::std::hash::Hash for $ty {
            #[inline]
            fn hash<H: ::std::hash::Hasher>(&self, state: &mut H) {
                #[inline]
                const fn assert_u32_word<T: crate::U32Word>(_: &T) {}
                let Self(inner) = *self;
                assert_u32_word(&inner);
                inner.hash(state);
            }

            #[inline]
            fn hash_slice<H: ::std::hash::Hasher>(data: &[Self], state: &mut H) {
                // SAFETY: Verified above that every element of `data` is a single
                // `U32Word` at offset 0 with `size_of == 4` and `align_of == 4`,
                // so `data` has the exact layout and alignment of `&[u32]`.
                let words = unsafe {
                    ::std::slice::from_raw_parts(data.as_ptr().cast::<u32>(), data.len())
                };
                u32::hash_slice(words, state);
            }
        }
    };
}

pub(crate) use impl_u32_slice_hash;

mod bitvec;
mod build_tables;
mod grammars;
mod nfa;
mod node_types;
mod nonmax;
pub mod parse_grammar;
mod prepare_grammar;
#[cfg(feature = "qjs-rt")]
mod quickjs;
mod render;
mod rules;
mod source;
mod strpool;
mod tables;

use build_tables::build_tables;
pub use build_tables::{AmbiguousExtraError, ConflictError, ParseTableBuilderError};
use grammars::{InlinedProductionMap, LexicalGrammar, SyntaxGrammar};
pub use node_types::{InvalidSupertypeError, SuperTypeCycleError, VariableInfoError};
pub use parse_grammar::ParseGrammarError;
use parse_grammar::parse_grammar;
use prepare_grammar::prepare_grammar;
pub use prepare_grammar::{
    ConflictingPrecedenceOrderingError, EmptyStringExtraError, EofEndingExtraError,
    ExpandRegexError, ExpandRepeatsError, ExpandRuleError, ExpandTokensError,
    ExpandTokensProcessingError, ExtractTokensError, FlattenGrammarError, InternSymbolsError,
    NonAsciiByteClassError, NonTerminalWordTokenError, PatternSpan, PrepareGrammarError,
    ProcessInlinesError, RegexError, RegexErrorKind, SingleSymbolCycleError,
    UndeclaredPrecedenceError, ValidateExtrasError, ValidatePrecedenceError,
};
use render::render_c_code;
pub use render::{ABI_VERSION_MAX, ABI_VERSION_MIN, RenderError};
use source::render_opt;
pub use source::{SourceLocation, SourceSnippet};

use crate::{
    grammars::InputGrammar, prepare_grammar::PreparedGrammar, rules::AliasMap, strpool::StrPool,
};

struct JSONOutput {
    #[cfg(feature = "load")]
    node_types_json: String,
    syntax_grammar: SyntaxGrammar,
    lexical_grammar: LexicalGrammar,
    inlines: InlinedProductionMap,
    simple_aliases: AliasMap,
    variable_info: Vec<VariableInfo>,
    str_pool: StrPool,
}

struct GeneratedParser {
    c_code: String,
    #[cfg(feature = "load")]
    node_types_json: String,
}

// NOTE: This constant must be kept in sync with the definition of
// `TREE_SITTER_LANGUAGE_VERSION` in `lib/include/tree_sitter/api.h`.
const LANGUAGE_VERSION: usize = 15;

pub const ALLOC_HEADER: &str = include_str!("templates/alloc.h");
pub const ARRAY_HEADER: &str = include_str!("templates/array.h");
pub const PARSER_HEADER: &str = include_str!("parser.h.inc");

pub type GenerateResult<T> = Result<T, GenerateError>;

#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum GenerateError {
    #[error("Error with specified path -- {0}")]
    GrammarPath(IoError),
    #[error(transparent)]
    IO(IoError),
    #[cfg(feature = "load")]
    #[error(transparent)]
    LoadGrammarFile(#[from] LoadGrammarError),
    #[error("Grammar file `{0}` not found")]
    GrammarFileNotFound(PathBuf),
    #[error("{}", render_opt(source.as_ref(), error))]
    ParseGrammar {
        #[source]
        error: ParseGrammarError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    #[error("{}", render_opt(source.as_ref(), error))]
    Prepare {
        #[source]
        error: PrepareGrammarError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    #[error("{}", render_opt(source.as_ref(), error))]
    VariableInfo {
        #[source]
        error: VariableInfoError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    #[error("{}", render_opt(source.as_ref(), error))]
    BuildTables {
        #[source]
        error: ParseTableBuilderError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    #[error(transparent)]
    Render(#[from] RenderError),
    #[cfg(feature = "load")]
    #[error(transparent)]
    ParseVersion(#[from] ParseVersionError),
    #[error("{}", render_opt(source.as_ref(), error))]
    SuperTypeCycle {
        #[source]
        error: SuperTypeCycleError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
}

macro_rules! impl_located_error_from {
    ($($ty:ty => $variant:ident),* $(,)?) => {
        $(impl From<$ty> for GenerateError {
            fn from(error: $ty) -> Self {
                Self::$variant { error, source: None }
            }
        })*
    };
}

impl_located_error_from! {
    ParseGrammarError => ParseGrammar,
    PrepareGrammarError => Prepare,
    VariableInfoError => VariableInfo,
    ParseTableBuilderError => BuildTables,
    SuperTypeCycleError => SuperTypeCycle,
}

#[derive(Debug, Error)]
pub struct IoError {
    pub error: std::io::Error,
    pub path: Option<PathBuf>,
}

impl PartialEq for IoError {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.error.kind() == other.error.kind()
            && self.error.raw_os_error() == other.error.raw_os_error()
    }
}

impl Eq for IoError {}

#[cfg(feature = "load")]
impl IoError {
    fn new(error: std::io::Error, path: Option<&Path>) -> Self {
        Self {
            error,
            path: path.map(Path::to_path_buf),
        }
    }
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)?;
        if let Some(ref path) = self.path {
            write!(f, " ({})", path.display())?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct IoErrorRepr {
    message: String,
    raw_os_error: Option<i32>,
    path: Option<PathBuf>,
}

impl Serialize for IoError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        IoErrorRepr {
            message: self.error.to_string(),
            raw_os_error: self.error.raw_os_error(),
            path: self.path.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for IoError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let repr = IoErrorRepr::deserialize(deserializer)?;
        let error = repr.raw_os_error.map_or_else(
            || std::io::Error::other(repr.message),
            std::io::Error::from_raw_os_error,
        );
        Ok(Self {
            error,
            path: repr.path,
        })
    }
}

#[cfg(feature = "load")]
pub type LoadGrammarFileResult<T> = Result<T, LoadGrammarError>;

#[cfg(feature = "load")]
#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum LoadGrammarError {
    InvalidPath,
    LoadJSGrammarFile(#[from] JSError),
    IO(IoError),
    FileExtension(PathBuf),
}

#[cfg(feature = "load")]
impl LoadGrammarError {
    /// Source location associated with this error, if captured.
    #[must_use]
    pub const fn source(&self) -> Option<&SourceSnippet> {
        cfg_select! {
            feature = "qjs-rt" => match self {
                Self::LoadJSGrammarFile(JSError::QuickJS(QuickJSError::Exception {
                    source,
                    ..
                })) => source.as_ref(),
                _ => None,
            },
            _ => None,
        }
    }
}

#[cfg(feature = "load")]
impl std::fmt::Display for LoadGrammarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPath => {
                write!(
                    f,
                    "Path to a grammar file with `.js` or `.json` extension is required"
                )
            }
            Self::LoadJSGrammarFile(err) => {
                if let Some(source) = self.source() {
                    source.fmt_with(f, &format_args!("Failed to load grammar.js -- {err}"))
                } else {
                    write!(f, "Failed to load grammar.js -- {err}")
                }
            }
            Self::IO(err) => write!(f, "Failed to load grammar.json -- {err}"),
            Self::FileExtension(path) => {
                write!(f, "Unknown grammar file extension: {}", path.display())
            }
        }
    }
}

#[cfg(feature = "load")]
#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum ParseVersionError {
    #[error("{0}")]
    Version(Box<str>),
    #[error("{0}")]
    JSON(Box<str>),
    #[error(transparent)]
    IO(IoError),
}

#[cfg(feature = "load")]
pub type JSResult<T> = Result<T, JSError>;

#[cfg(feature = "load")]
#[derive(Debug, Error, Serialize, Deserialize, PartialEq, Eq)]
pub enum JSError {
    #[error("Failed to run `{runtime}` -- {error}")]
    JSRuntimeSpawn { runtime: Box<str>, error: Box<str> },
    #[error("Got invalid UTF8 from `{runtime}` -- {error}")]
    JSRuntimeUtf8 { runtime: Box<str>, error: Box<str> },
    #[error("`{runtime}` process exited with status {code}")]
    JSRuntimeExit { runtime: Box<str>, code: i32 },
    #[error("Failed to open stdin for `{runtime}`")]
    JSRuntimeStdin { runtime: Box<str> },
    #[error("Failed to write {item} to `{runtime}`'s stdin -- {error}")]
    JSRuntimeWrite {
        runtime: Box<str>,
        item: Box<str>,
        error: Box<str>,
    },
    #[error("Failed to read output from `{runtime}` -- {error}")]
    JSRuntimeRead { runtime: Box<str>, error: Box<str> },
    #[error(transparent)]
    IO(IoError),
    #[error("Could not parse this package's version as semver -- {0}")]
    Semver(Box<str>),
    #[error("Failed to serialize grammar JSON -- {0}")]
    Serialization(Box<str>),
    #[cfg(feature = "qjs-rt")]
    #[error("QuickJS error: {0}")]
    QuickJS(#[from] QuickJSError),
}

#[cfg(feature = "qjs-rt")]
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum QuickJSError {
    Runtime(Box<str>),
    Thrown(Box<str>),
    Exception {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stack: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
}

#[cfg(feature = "qjs-rt")]
impl std::fmt::Display for QuickJSError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Runtime(msg) | Self::Thrown(msg) => write!(f, "{msg}"),
            Self::Exception {
                name,
                message,
                stack,
                ..
            } => {
                let mut first = true;
                for (label, value) in [
                    ("Message", message.as_deref()),
                    ("Stack", stack.as_deref()),
                    ("Type", name.as_deref()),
                ] {
                    if let Some(value) = value {
                        if !first {
                            writeln!(f)?;
                        }
                        write!(f, "{label}: {value}")?;
                        first = false;
                    }
                }
                Ok(())
            }
        }
    }
}

#[cfg(feature = "qjs-rt")]
impl std::error::Error for QuickJSError {}

#[cfg(feature = "load")]
impl From<serde_json::Error> for JSError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialization(value.to_string().into())
    }
}

#[cfg(feature = "load")]
impl From<semver::Error> for JSError {
    fn from(value: semver::Error) -> Self {
        Self::Semver(value.to_string().into())
    }
}

#[cfg(feature = "qjs-rt")]
impl From<rquickjs::Error> for JSError {
    fn from(value: rquickjs::Error) -> Self {
        Self::QuickJS(QuickJSError::Runtime(value.to_string().into()))
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct OptLevel: u32 {
        const MergeStates = 1 << 0;
        const MergeExternals = 1 << 1;
    }
}

impl Default for OptLevel {
    fn default() -> Self {
        Self::MergeStates | Self::MergeExternals
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Diagnostic {
    UnnecessaryConflicts(Box<[Box<[Box<str>]>]>),
    UnaryChoice {
        name: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    UnarySeq {
        name: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    UnsupportedRegexFlag {
        flag: char,
        pattern: Box<str>,
        rule: Option<Box<str>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    SupertypeInlined {
        name: Box<str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    // TODO: Remove during the 0.29 release cycle, when the null character stops matching the end
    // of input.
    NullCharacter {
        kind: NullCharacterSource,
        location: Option<NullCharacterLocation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    RedundantMergeableExternal {
        name: Box<str>,
        reason: RedundantMergeableExternalReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<SourceSnippet>,
    },
    AllExternalsValidAfterMerge,
}

impl Diagnostic {
    /// Source location associated with this diagnostic, if captured.
    #[must_use]
    pub const fn source(&self) -> Option<&SourceSnippet> {
        match self {
            Self::UnaryChoice { source, .. }
            | Self::UnarySeq { source, .. }
            | Self::UnsupportedRegexFlag { source, .. }
            | Self::SupertypeInlined { source, .. }
            | Self::NullCharacter { source, .. }
            | Self::RedundantMergeableExternal { source, .. } => source.as_ref(),
            Self::UnnecessaryConflicts(_) | Self::AllExternalsValidAfterMerge => None,
        }
    }

    #[cfg(feature = "qjs-rt")]
    pub(crate) const fn source_mut(&mut self) -> Option<&mut Option<SourceSnippet>> {
        match self {
            Self::UnaryChoice { source, .. }
            | Self::UnarySeq { source, .. }
            | Self::UnsupportedRegexFlag { source, .. }
            | Self::SupertypeInlined { source, .. }
            | Self::NullCharacter { source, .. }
            | Self::RedundantMergeableExternal { source, .. } => Some(source),
            Self::UnnecessaryConflicts(_) | Self::AllExternalsValidAfterMerge => None,
        }
    }

    fn fmt_body(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnnecessaryConflicts(conflicts) => {
                writeln!(f, "unnecessary conflicts:")?;
                for (i, conflict) in conflicts.iter().enumerate() {
                    write!(f, "  ")?;
                    for (j, symbol) in conflict.iter().enumerate() {
                        write!(f, "`{symbol}`")?;
                        if j < conflict.len() - 1 {
                            write!(f, ", ")?;
                        }
                    }
                    if i < conflicts.len() - 1 {
                        writeln!(f)?;
                    }
                }
            }
            Self::UnaryChoice { name, .. } => {
                write!(
                    f,
                    "rule {} contains a `choice` rule with a single element. this is unnecessary.",
                    name.as_deref().unwrap_or("<ANONYMOUS>")
                )?;
            }
            Self::UnarySeq { name, .. } => {
                write!(
                    f,
                    "rule {} contains a `seq` rule with a single element. this is unnecessary.",
                    name.as_deref().unwrap_or("<ANONYMOUS>")
                )?;
            }
            Self::UnsupportedRegexFlag {
                flag,
                pattern,
                rule,
                ..
            } => {
                write!(f, "unsupported regex flag `{flag}` in pattern `{pattern}`")?;
                if let Some(rule) = rule {
                    write!(f, " in rule `{rule}`")?;
                }
            }
            Self::SupertypeInlined { name, .. } => {
                write!(
                    f,
                    "rule `{name}` is both a supertype and inlined. the supertype is ignored."
                )?;
            }
            Self::NullCharacter { kind, location, .. } => {
                let verb = match kind {
                    NullCharacterSource::String(string) => {
                        write!(f, "the string `'{string}'`")?;
                        "contains"
                    }
                    NullCharacterSource::Pattern(pattern) => {
                        write!(f, "the pattern `/{pattern}/`")?;
                        "matches"
                    }
                };
                match location {
                    Some(NullCharacterLocation::Rule(name)) => write!(f, " in rule `{name}`")?,
                    Some(NullCharacterLocation::Extras) => write!(f, " in `extras`")?,
                    None => {}
                }
                write!(
                    f,
                    " {verb} the null character `\\0`, which can also match the end of input. In 0.29 \
                     it will only match a null byte.\nTo match end of input, use the `eof()` builtin."
                )?;
            }
            Self::RedundantMergeableExternal { name, reason, .. } => {
                type R = RedundantMergeableExternalReason;
                let detail = match reason {
                    R::Duplicate => "listed more than once in `mergeable_externals`",
                    R::Extra => "in `extras`, so it is already valid in every parse state",
                    R::Unused => "unused in the grammar, so it is only valid in the error state",
                };
                write!(
                    f,
                    "external token `{name}` in `mergeable_externals` is {detail}. This entry has no effect."
                )?;
            }
            Self::AllExternalsValidAfterMerge => {
                write!(
                    f,
                    "merging external tokens caused a non-error parse state to mark all external \
                    tokens as valid simultaneously. if the scanner detects error recovery by \
                    checking whether all `valid_symbols` are true, add a dedicated unused \
                    error-sentinel token to `externals`."
                )?;
            }
        }
        Ok(())
    }
}

/// The string or pattern in a [`Diagnostic::NullCharacter`], as written in the grammar.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum NullCharacterSource {
    String(Box<str>),
    Pattern(Box<str>),
}

/// Why an entry in `mergeable_externals` has no effect in a
/// [`Diagnostic::RedundantMergeableExternal`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum RedundantMergeableExternalReason {
    Duplicate,
    Extra,
    Unused,
}

/// Where the string or pattern in a [`Diagnostic::NullCharacter`] is, if it isn't a token on its
/// own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum NullCharacterLocation {
    Rule(Box<str>),
    Extras,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct Body<'a>(&'a Diagnostic);
        impl std::fmt::Display for Body<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt_body(f)
            }
        }
        render_opt(self.source(), &Body(self)).fmt(f)
    }
}

#[cfg(feature = "load")]
#[expect(
    clippy::too_many_arguments,
    reason = "all parameters are required for parser generation"
)]
pub fn generate_parser_in_directory<T, U, V>(
    repo_path: T,
    out_path: Option<U>,
    grammar_path: Option<V>,
    abi_version: usize,
    report_symbol_name: Option<&str>,
    js_runtime: Option<&str>,
    generate_parser: bool,
    optimizations: OptLevel,
    diagnostics: &mut Vec<Diagnostic>,
) -> GenerateResult<()>
where
    T: Into<PathBuf>,
    U: Into<PathBuf>,
    V: Into<PathBuf>,
{
    let mut repo_path: PathBuf = repo_path.into();

    // Populate a new empty grammar directory.
    let grammar_path = if let Some(path) = grammar_path {
        let path_buf: PathBuf = path.into();
        if !path_buf
            .try_exists()
            .map_err(|e| GenerateError::GrammarPath(IoError::new(e, Some(&path_buf))))?
        {
            // A nonexistent path with an extension (i.e. tree-sitter-foo/grammar.json)
            // is a missing input file, not a directory to create.
            if path_buf.extension().is_some() {
                return Err(GenerateError::GrammarFileNotFound(path_buf));
            }
            fs::create_dir_all(&path_buf)
                .map_err(|e| GenerateError::IO(IoError::new(e, Some(path_buf.as_path()))))?;
            repo_path = path_buf;
            repo_path.join("grammar.js")
        } else {
            // Given an _explicit_ path to an input file, derive the repo root from the
            // conventional locations:
            //     - grammar.js sits inside <root>/
            //     - grammar.json sits inside <root>/src/
            let repo_root = match path_buf.extension() {
                Some(e) if e == "js" => path_buf.parent(),
                Some(e) if e == "json" => path_buf.parent().and_then(Path::parent),
                _ => None,
            };
            if let Some(root) = repo_root {
                repo_path = root.to_path_buf();
            }
            path_buf
        }
    } else {
        repo_path.join("grammar.js")
    };

    // Read the grammar file.
    let (grammar_json, mut native_sources) = cfg_select! {
        feature = "qjs-rt" => {
            if js_runtime == Some("native")
                && grammar_path.extension().and_then(|e| e.to_str()) == Some("js")
            {
                let canonical = dunce::canonicalize(&grammar_path).map_err(|e| {
                    LoadGrammarError::LoadJSGrammarFile(JSError::IO(IoError::new(
                        e,
                        Some(&grammar_path),
                    )))
                })?;
                let native = quickjs::execute_native_runtime(&canonical)
                    .map_err(LoadGrammarError::LoadJSGrammarFile)?;
                (native.json, Some(native.source_context))
            } else {
                (load_grammar_file(&grammar_path, js_runtime)?, None)
            }
        }
        _ => (load_grammar_file(&grammar_path, js_runtime)?, ()),
    };

    let src_path = out_path.map_or_else(|| repo_path.join("src"), std::convert::Into::into);
    let header_path = src_path.join("tree_sitter");

    // Ensure that the output directory exists
    fs::create_dir_all(&src_path)
        .map_err(|e| GenerateError::IO(IoError::new(e, Some(src_path.as_path()))))?;

    if grammar_path.file_name().unwrap() != "grammar.json" {
        fs::write(src_path.join("grammar.json"), &grammar_json)
            .map_err(|e| GenerateError::IO(IoError::new(e, Some(src_path.as_path()))))?;
    }

    let diag_start = diagnostics.len();
    #[cfg_attr(not(feature = "qjs-rt"), expect(unused_mut))]
    let mut result = (|| -> GenerateResult<()> {
        // If our job is only to generate `grammar.json` and not `parser.c`, stop here.
        let input_grammar = parse_grammar(&grammar_json, diagnostics)?;

        if !generate_parser {
            let node_types_json =
                generate_node_types_from_grammar(input_grammar, diagnostics)?.node_types_json;
            write_file(&src_path.join("node-types.json"), node_types_json)?;
            return Ok(());
        }

        let semantic_version = read_grammar_version(&repo_path)?;

        // Generate the parser and related files.
        let GeneratedParser {
            c_code,
            node_types_json,
        } = generate_parser_for_grammar_with_opts(
            input_grammar,
            abi_version,
            semantic_version.map(|v| (v.major as u8, v.minor as u8, v.patch as u8)),
            report_symbol_name,
            optimizations,
            diagnostics,
        )?;

        write_file(&src_path.join("parser.c"), c_code)?;
        write_file(&src_path.join("node-types.json"), node_types_json)?;
        fs::create_dir_all(&header_path)
            .map_err(|e| GenerateError::IO(IoError::new(e, Some(header_path.as_path()))))?;
        write_file(&header_path.join("alloc.h"), ALLOC_HEADER)?;
        write_file(&header_path.join("array.h"), ARRAY_HEADER)?;
        write_file(&header_path.join("parser.h"), PARSER_HEADER)?;

        Ok(())
    })();

    cfg_select! {
        feature = "qjs-rt" => {
            if let Some(ref mut sources) = native_sources {
                sources.enrich_diagnostics(&grammar_json, &mut diagnostics[diag_start..]);
                if let Err(ref mut err) = result {
                    sources.enrich_error(&grammar_json, err);
                }
            }
        }
        _ => {
            let _ = (&mut native_sources, diag_start);
        }
    }

    result
}

pub fn generate_parser_for_grammar(
    grammar_json: &str,
    semantic_version: Option<(u8, u8, u8)>,
    optimizations: OptLevel,
    diagnostics: &mut Vec<Diagnostic>,
) -> GenerateResult<(String, String)> {
    let input_grammar = parse_grammar(grammar_json, diagnostics)?;
    let name = input_grammar.pool.resolve(input_grammar.name).to_string();
    let parser = generate_parser_for_grammar_with_opts(
        input_grammar,
        LANGUAGE_VERSION,
        semantic_version,
        None,
        optimizations,
        diagnostics,
    )?;
    Ok((name, parser.c_code))
}

fn generate_node_types_from_grammar(
    input_grammar: InputGrammar,
    diagnostics: &mut Vec<Diagnostic>,
) -> GenerateResult<JSONOutput> {
    let PreparedGrammar {
        syntax_grammar,
        lexical_grammar,
        inlines,
        default_aliases,
        str_pool,
    } = prepare_grammar(input_grammar, diagnostics)?;
    let variable_info = node_types::get_variable_info(
        &syntax_grammar,
        &lexical_grammar,
        &default_aliases,
        &inlines,
        &str_pool,
    )?;

    #[cfg(feature = "load")]
    let node_types_json = node_types::generate_node_types_json(
        &syntax_grammar,
        &lexical_grammar,
        &default_aliases,
        &variable_info,
        &inlines,
        &str_pool,
    )?;
    Ok(JSONOutput {
        #[cfg(feature = "load")]
        node_types_json,
        syntax_grammar,
        lexical_grammar,
        inlines,
        simple_aliases: default_aliases,
        variable_info,
        str_pool,
    })
}

fn generate_parser_for_grammar_with_opts(
    input_grammar: InputGrammar,
    abi_version: usize,
    semantic_version: Option<(u8, u8, u8)>,
    report_symbol_name: Option<&str>,
    optimizations: OptLevel,
    diagnostics: &mut Vec<Diagnostic>,
) -> GenerateResult<GeneratedParser> {
    let grammar_name = input_grammar.name;
    let JSONOutput {
        syntax_grammar,
        lexical_grammar,
        mut inlines,
        simple_aliases,
        variable_info,
        #[cfg(feature = "load")]
        node_types_json,
        str_pool,
    } = generate_node_types_from_grammar(input_grammar, diagnostics)?;
    let supertype_symbol_map =
        node_types::get_supertype_symbol_map(&syntax_grammar, &variable_info);
    inlines.discard_fully_inlined();
    let tables = build_tables(
        &syntax_grammar,
        &lexical_grammar,
        &simple_aliases,
        &variable_info,
        &inlines,
        &str_pool,
        report_symbol_name,
        optimizations,
        diagnostics,
    )?;
    let c_code = render_c_code(
        grammar_name,
        tables,
        syntax_grammar,
        lexical_grammar,
        simple_aliases,
        str_pool,
        abi_version,
        semantic_version,
        supertype_symbol_map,
    )?;
    Ok(GeneratedParser {
        c_code,
        #[cfg(feature = "load")]
        node_types_json,
    })
}

/// This will read the `tree-sitter.json` config file and attempt to extract the version.
///
/// If the file is not found in the current directory or any of its parent directories, this will
/// return `None` to maintain backwards compatibility. If the file is found but the version cannot
/// be parsed as semver, this will return an error.
#[cfg(feature = "load")]
fn read_grammar_version(repo_path: &Path) -> Result<Option<Version>, ParseVersionError> {
    #[derive(Deserialize)]
    struct TreeSitterJson {
        metadata: Metadata,
    }

    #[derive(Deserialize)]
    struct Metadata {
        version: String,
    }

    let filename = "tree-sitter.json";
    let mut path = repo_path.join(filename);

    loop {
        let json = path
            .exists()
            .then(|| {
                let contents = fs::read_to_string(path.as_path())
                    .map_err(|e| ParseVersionError::IO(IoError::new(e, Some(path.as_path()))))?;
                serde_json::from_str::<TreeSitterJson>(&contents).map_err(|e| {
                    ParseVersionError::JSON(
                        format!("Failed to parse `{}` -- {e}", path.display()).into(),
                    )
                })
            })
            .transpose()?;
        if let Some(json) = json {
            return Version::parse(&json.metadata.version)
                .map_err(|e| {
                    ParseVersionError::Version(
                        format!(
                            "Failed to parse `{}` version as semver -- {e}",
                            path.display()
                        )
                        .into(),
                    )
                })
                .map(Some);
        }
        path.pop(); // filename
        if !path.pop() {
            return Ok(None);
        }
        path.push(filename);
    }
}

#[cfg(feature = "load")]
pub fn load_grammar_file(
    grammar_path: &Path,
    js_runtime: Option<&str>,
) -> LoadGrammarFileResult<String> {
    if grammar_path.is_dir() {
        Err(LoadGrammarError::InvalidPath)?;
    }
    match grammar_path.extension().and_then(|e| e.to_str()) {
        Some("js") => Ok(load_js_grammar_file(grammar_path, js_runtime)?),
        Some("json") => Ok(fs::read_to_string(grammar_path)
            .map_err(|e| LoadGrammarError::IO(IoError::new(e, Some(grammar_path))))?),
        _ => Err(LoadGrammarError::FileExtension(grammar_path.to_owned()))?,
    }
}

#[cfg(feature = "load")]
fn load_js_grammar_file(grammar_path: &Path, js_runtime: Option<&str>) -> JSResult<String> {
    let grammar_path = dunce::canonicalize(grammar_path)
        .map_err(|e| JSError::IO(IoError::new(e, Some(grammar_path))))?;

    #[cfg(feature = "qjs-rt")]
    if js_runtime == Some("native") {
        return quickjs::execute_native_runtime(&grammar_path).map(|native| native.json);
    }

    let js_runtime = js_runtime.unwrap_or("node");

    // The "file:///" prefix is incompatible with the quickjs runtime, but is required
    // for node and bun
    #[cfg(windows)]
    let grammar_path = if js_runtime == "qjs" {
        grammar_path
    } else {
        PathBuf::from(format!("file:///{}", grammar_path.display()))
    };

    let mut js_command = Command::new(js_runtime);
    match js_runtime {
        "node" => {
            js_command.args(["--input-type=module", "-"]);
        }
        "bun" => {
            js_command.arg("-");
        }
        "deno" => {
            js_command.args(["run", "--allow-all", "-"]);
        }
        "qjs" => {
            js_command.args(["--std", "--module", "-"]);
        }
        _ => {}
    }

    let mut js_process = js_command
        .env("TREE_SITTER_GRAMMAR_PATH", grammar_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| JSError::JSRuntimeSpawn {
            runtime: js_runtime.to_string().into(),
            error: e.to_string().into(),
        })?;

    let mut js_stdin = js_process
        .stdin
        .take()
        .ok_or_else(|| JSError::JSRuntimeStdin {
            runtime: js_runtime.to_string().into(),
        })?;

    let cli_version = Version::parse(env!("CARGO_PKG_VERSION"))?;
    write!(
        js_stdin,
        "globalThis.TREE_SITTER_CLI_VERSION_MAJOR = {};
         globalThis.TREE_SITTER_CLI_VERSION_MINOR = {};
         globalThis.TREE_SITTER_CLI_VERSION_PATCH = {};",
        cli_version.major, cli_version.minor, cli_version.patch,
    )
    .map_err(|e| JSError::JSRuntimeWrite {
        runtime: js_runtime.to_string().into(),
        item: "tree-sitter version".to_string().into(),
        error: e.to_string().into(),
    })?;
    js_stdin
        .write(include_bytes!("./dsl.js"))
        .map_err(|e| JSError::JSRuntimeWrite {
            runtime: js_runtime.to_string().into(),
            item: "grammar dsl".to_string().into(),
            error: e.to_string().into(),
        })?;
    drop(js_stdin);

    let output = js_process
        .wait_with_output()
        .map_err(|e| JSError::JSRuntimeRead {
            runtime: js_runtime.to_string().into(),
            error: e.to_string().into(),
        })?;
    match output.status.code() {
        Some(0) => {
            let stdout = String::from_utf8(output.stdout).map_err(|e| JSError::JSRuntimeUtf8 {
                runtime: js_runtime.to_string().into(),
                error: e.to_string().into(),
            })?;

            let mut grammar_json = &stdout[..];

            if let Some(pos) = stdout.rfind('\n') {
                // If there's a newline, split the last line from the rest of the output
                let node_output = &stdout[..pos];
                grammar_json = &stdout[pos + 1..];

                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(node_output.as_bytes())
                    .map_err(|e| JSError::IO(IoError::new(e, None)))?;
                stdout
                    .write_all(b"\n")
                    .map_err(|e| JSError::IO(IoError::new(e, None)))?;
                stdout
                    .flush()
                    .map_err(|e| JSError::IO(IoError::new(e, None)))?;
            }

            Ok(serde_json::to_string_pretty(&serde_json::from_str::<
                serde_json::Value,
            >(grammar_json)?)?)
        }
        Some(code) => Err(JSError::JSRuntimeExit {
            runtime: js_runtime.to_string().into(),
            code,
        }),
        None => Err(JSError::JSRuntimeExit {
            runtime: js_runtime.to_string().into(),
            code: -1,
        }),
    }
}

#[cfg(feature = "load")]
pub fn write_file(path: &Path, body: impl AsRef<[u8]>) -> GenerateResult<()> {
    fs::write(path, body).map_err(|e| GenerateError::IO(IoError::new(e, Some(path))))
}

#[cfg(test)]
mod tests {
    use super::{LANGUAGE_VERSION, PARSER_HEADER};
    #[test]
    fn test_language_versions_are_in_sync() {
        let api_h = include_str!("../../../lib/include/tree_sitter/api.h");
        let api_language_version = api_h
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("#define TREE_SITTER_LANGUAGE_VERSION ")
                    .and_then(|v| v.parse::<usize>().ok())
            })
            .expect("Failed to find TREE_SITTER_LANGUAGE_VERSION definition in api.h");
        assert_eq!(LANGUAGE_VERSION, api_language_version);
    }

    #[test]
    fn test_parser_header_in_sync() {
        let parser_h = include_str!("../../../lib/src/parser.h");
        assert!(
            parser_h == PARSER_HEADER,
            "parser.h.inc is out of sync with lib/src/parser.h. Run: cp lib/src/parser.h crates/generate/src/parser.h.inc"
        );
    }

    #[test]
    fn test_external_word_token_outside_terminal_range() {
        let grammar_json = r#"{
            "name": "external_word_token_out_of_bounds",
            "word": "ext_word",
            "rules": {
                "program": {"type": "REPEAT", "content": {"type": "SYMBOL", "name": "item"}},
                "item": {"type": "CHOICE", "members": [
                    {"type": "SEQ", "members": [
                        {"type": "STRING", "value": "{"},
                        {"type": "SYMBOL", "name": "ext_word"},
                        {"type": "SYMBOL", "name": "ext_a"}
                    ]},
                    {"type": "SEQ", "members": [
                        {"type": "STRING", "value": "let"},
                        {"type": "SYMBOL", "name": "ext_word"},
                        {"type": "SYMBOL", "name": "ext_b"}
                    ]}
                ]}
            },
            "externals": [
                {"type": "SYMBOL", "name": "ext_a"},
                {"type": "SYMBOL", "name": "ext_b"},
                {"type": "SYMBOL", "name": "ext_word"}
            ]
        }"#;

        // An external word token must not index the internal terminal table.
        super::generate_parser_for_grammar(
            grammar_json,
            None,
            super::OptLevel::default(),
            &mut Vec::new(),
        )
        .unwrap();
    }
}
