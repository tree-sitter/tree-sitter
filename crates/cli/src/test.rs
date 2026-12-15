use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt::{Display as _, Write as _},
    fs,
    io::{self, Write},
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::Duration,
};

use anstyle::AnsiColor;
use anyhow::{Context, Result, anyhow};
use clap::ValueEnum;
use indoc::indoc;
use log::warn;
use regex::Regex;
use serde::Serialize;
use similar::{ChangeTag, TextDiff};
use tree_sitter::{Language, LogType, Parser, Query, Tree, format_sexp};
use walkdir::WalkDir;

use super::util;
use crate::{
    paint::{color_enabled, paint},
    parse::{
        ParseDebugType, ParseFileOptions, ParseOutput, ParseStats, ParseTheme, Stats, render_cst,
    },
};

/// Check if a line consists of 3+ repetitions of `c` followed by an optional suffix.
///
/// Returns `Some((delim_len, suffix))` if so, where `suffix` is the part after the
/// repeated characters without trailing whitespace, if any. Returns `None` otherwise.
fn parse_delimiter_line(line: &str, c: char) -> Option<(usize, Option<&str>)> {
    let delim_len = line.len() - line.trim_start_matches(c).len();
    if delim_len < 3 {
        return None;
    }
    let suffix = line[delim_len..].trim_end();
    Some((delim_len, (!suffix.is_empty()).then_some(suffix)))
}

/// Normalize expected sexp output: remove comment lines (lines starting with `;`),
/// collapse whitespace, and remove spaces before closing parens.
fn normalize_sexp_output(raw: &str) -> (String, bool) {
    let mut result = String::with_capacity(raw.len());
    let mut prev_was_space = false;

    for line in raw.lines() {
        // Skip comment lines: lines whose first non-whitespace character is `;`
        if line.trim_start().starts_with(';') {
            continue;
        }
        for ch in line.chars() {
            if ch.is_whitespace() {
                if !prev_was_space && !result.is_empty() {
                    result.push(' ');
                    prev_was_space = true;
                }
            } else {
                if ch == ')' && prev_was_space {
                    result.pop(); // remove trailing space before `)`
                }
                result.push(ch);
                prev_was_space = false;
            }
        }
        // Line boundary counts as whitespace
        if !result.is_empty() && !prev_was_space {
            result.push(' ');
            prev_was_space = true;
        }
    }

    // No leading whitespace
    let result = result.trim_end().to_string();
    let has_fields = result.contains(": (");

    (result, has_fields)
}

#[derive(Debug, PartialEq, Eq)]
pub enum TestEntry {
    Group {
        name: String,
        children: Vec<Self>,
        file_path: Option<PathBuf>,
        suffix: Option<String>,
    },
    Example {
        name: String,
        input: Vec<u8>,
        output: String,
        header_delim_len: usize,
        divider_delim_len: usize,
        has_fields: bool,
        attributes_str: String,
        attributes: TestAttributes,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestAttributes {
    pub platform: bool,
    pub fail_fast: bool,
    pub expectation: TestExpectation,
    /// Whether the `:fails` attribute is set, inverting the test's outcome: it passes
    /// if the actual output does *not* match the expected output, and fails if it does.
    pub fails: bool,
    pub cst: bool,
    pub languages: Vec<Box<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestExpectation {
    Pass,
    Error,
    Skip,
}

impl TestAttributes {
    #[must_use]
    fn skip(&self) -> bool {
        self.expectation == TestExpectation::Skip
    }

    #[must_use]
    fn error(&self) -> bool {
        self.expectation == TestExpectation::Error
    }
}

impl Default for TestEntry {
    fn default() -> Self {
        Self::Group {
            name: String::new(),
            children: Vec::new(),
            file_path: None,
            suffix: None,
        }
    }
}

impl Default for TestAttributes {
    fn default() -> Self {
        Self {
            platform: true,
            fail_fast: false,
            expectation: TestExpectation::Pass,
            fails: false,
            cst: false,
            languages: vec!["".into()],
        }
    }
}

#[derive(ValueEnum, Default, Debug, Copy, Clone, PartialEq, Eq, Serialize)]
pub enum TestStats {
    All,
    #[default]
    OutliersAndTotal,
    TotalOnly,
}

pub struct TestOptions<'a> {
    pub path: PathBuf,
    pub debug: bool,
    pub debug_graph: bool,
    pub include: Option<Regex>,
    pub exclude: Option<Regex>,
    pub file_name: Option<String>,
    pub update: bool,
    pub open_log: bool,
    pub languages: BTreeMap<&'a str, &'a Language>,
    pub show_fields: bool,
}

/// A stateful object used to collect results from running a grammar's test suite
#[derive(Debug, Default, Serialize)]
#[cfg_attr(json_schema, derive(schemars::JsonSchema))]
pub struct TestSummary {
    // Parse test results and associated data
    #[cfg_attr(json_schema, schemars(with = "Vec<TestResult>"))]
    #[serde(serialize_with = "serialize_as_array")]
    pub parse_results: TestResultHierarchy,
    pub parse_failures: Vec<TestFailure>,
    pub parse_stats: Stats,
    #[serde(skip)]
    pub has_parse_errors: bool,
    #[serde(skip)]
    pub parse_stat_display: TestStats,

    // Other test results
    #[cfg_attr(json_schema, schemars(with = "Vec<TestResult>"))]
    #[serde(serialize_with = "serialize_as_array")]
    pub highlight_results: TestResultHierarchy,
    #[cfg_attr(json_schema, schemars(with = "Vec<TestResult>"))]
    #[serde(serialize_with = "serialize_as_array")]
    pub tag_results: TestResultHierarchy,
    #[cfg_attr(json_schema, schemars(with = "Vec<TestResult>"))]
    #[serde(serialize_with = "serialize_as_array")]
    pub query_results: TestResultHierarchy,

    // Data used during construction
    #[serde(skip)]
    pub test_num: usize,
    // Options passed in from the CLI which control how the summary is displayed
    #[serde(skip)]
    pub use_markers: bool,
    #[serde(skip)]
    pub overview_only: bool,
    #[serde(skip)]
    pub update: bool,
}

impl TestSummary {
    #[must_use]
    pub fn new(stat_display: TestStats, parse_update: bool, overview_only: bool) -> Self {
        Self {
            parse_stat_display: stat_display,
            update: parse_update,
            overview_only,
            test_num: 1,
            ..Default::default()
        }
    }

    /// Parse rates vary from test run to test run. Provide a means to clear them so
    /// equality assertions can be reliable.
    #[cfg(test)]
    fn clear_parse_rates(&mut self) {
        for result in &mut self.parse_results.root_group {
            result.clear_parse_rate();
        }
        self.parse_stats.total_duration = Duration::from_secs(0);
    }
}

#[derive(Debug, Default)]
pub struct TestResultHierarchy {
    root_group: Vec<TestResult>,
    traversal_idxs: Vec<usize>,
    pending_groups: Vec<String>,
}

fn serialize_as_array<S>(results: &TestResultHierarchy, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    results.root_group.serialize(serializer)
}

/// Stores arbitrarily nested parent test groups and child cases. Supports creation
/// in DFS traversal order
impl TestResultHierarchy {
    /// Starts a group inside the current group. The group is added with its first case, so a
    /// group without cases is left out. Must be paired with [`TestResultHierarchy::end_group`].
    pub fn begin_group(&mut self, group_name: &str) {
        self.pending_groups.push(group_name.to_string());
    }

    pub fn end_group(&mut self) {
        if self.pending_groups.pop().is_none() {
            self.traversal_idxs.pop();
        }
    }

    /// Adds a new test example as a child of the current group.
    /// Asserts that `test_case.info` is not [`TestInfo::Group`].
    pub fn add_case(&mut self, test_case: TestResult) {
        assert!(!matches!(test_case.info, TestInfo::Group { .. }));
        for name in self.pending_groups.drain(..) {
            let group = Self::group_at(&mut self.root_group, &self.traversal_idxs);
            self.traversal_idxs.push(group.len());
            group.push(TestResult {
                name,
                info: TestInfo::Group {
                    children: Vec::new(),
                },
            });
        }
        Self::group_at(&mut self.root_group, &self.traversal_idxs).push(test_case);
    }

    /// Returns the children of the group that `path` leads to from the root.
    fn group_at<'a>(
        root_group: &'a mut Vec<TestResult>,
        path: &[usize],
    ) -> &'a mut Vec<TestResult> {
        let mut group = root_group;
        for &idx in path {
            // INVARIANT: the path only goes through groups.
            let TestInfo::Group { children } = &mut group[idx].info else {
                unreachable!()
            };
            group = children;
        }
        group
    }

    #[expect(
        clippy::iter_without_into_iter,
        reason = "IntoIterator not needed for this internal type"
    )]
    #[must_use]
    pub fn iter(&self) -> TestResultIterWithDepth<'_> {
        let mut stack = Vec::with_capacity(self.root_group.len());
        for child in self.root_group.iter().rev() {
            stack.push((0, child));
        }
        TestResultIterWithDepth { stack }
    }
}

pub struct TestResultIterWithDepth<'a> {
    stack: Vec<(usize, &'a TestResult)>,
}

impl<'a> Iterator for TestResultIterWithDepth<'a> {
    type Item = (usize, &'a TestResult);

    fn next(&mut self) -> Option<Self::Item> {
        self.stack.pop().inspect(|(depth, result)| {
            if let TestInfo::Group { children } = &result.info {
                for child in children.iter().rev() {
                    self.stack.push((depth + 1, child));
                }
            }
        })
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(json_schema, derive(schemars::JsonSchema))]
pub struct TestResult {
    pub name: String,
    #[serde(flatten)]
    pub info: TestInfo,
}

impl TestResult {
    /// Parse rates vary from test run to test run. Provide a means to clear them so
    /// equality assertions can be reliable.
    #[cfg(test)]
    fn clear_parse_rate(&mut self) {
        match &mut self.info {
            TestInfo::Group { children } => {
                for child in children {
                    child.clear_parse_rate();
                }
            }
            TestInfo::ParseTest {
                outcome: TestOutcome::Skipped | TestOutcome::Platform,
                parse_rate,
                ..
            } => assert!(parse_rate.is_none()),
            TestInfo::ParseTest { parse_rate, .. } => {
                assert!(parse_rate.is_some());
                *parse_rate = None;
            }
            TestInfo::AssertionTest { .. } => panic!("Unexpected test result"),
        }
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(json_schema, derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum TestInfo {
    Group {
        children: Vec<TestResult>,
    },
    ParseTest {
        outcome: TestOutcome,
        // True parse rate, adjusted parse rate
        #[cfg_attr(json_schema, schemars(schema_with = "parse_rate_schema"))]
        #[serde(serialize_with = "serialize_parse_rates")]
        parse_rate: Option<(f64, f64)>,
        test_num: usize,
    },
    AssertionTest {
        outcome: TestOutcome,
        test_num: usize,
    },
}

#[expect(
    clippy::ref_option,
    reason = "signature required by serde serialize_with"
)]
fn serialize_parse_rates<S>(
    parse_rate: &Option<(f64, f64)>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match parse_rate {
        None => serializer.serialize_none(),
        Some((first, _)) => serializer.serialize_some(first),
    }
}

#[cfg(json_schema)]
fn parse_rate_schema(schema_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schema_gen.subschema_for::<Option<f64>>()
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
#[cfg_attr(json_schema, derive(schemars::JsonSchema))]
pub enum TestOutcome {
    // Parse outcomes
    Passed,
    Failed,
    Updated,
    Skipped,
    // A `:fails` test whose output did not match, as expected.
    Xfail,
    Platform,

    // Highlight/Tag/Query outcomes
    AssertionPassed { assertion_count: usize },
    AssertionFailed { error: String },
}

impl TestSummary {
    fn fmt_parse_results(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (count, total_adj_parse_time) = self
            .parse_results
            .iter()
            .filter_map(|(_, result)| match result.info {
                TestInfo::Group { .. } => None,
                TestInfo::ParseTest { parse_rate, .. } => parse_rate,
                TestInfo::AssertionTest { .. } => unreachable!(),
            })
            .fold((0usize, 0.0f64), |(count, rate_accum), (_, adj_rate)| {
                (count + 1, rate_accum + adj_rate)
            });

        let avg = total_adj_parse_time / count as f64;
        let std_dev = {
            let variance = self
                .parse_results
                .iter()
                .filter_map(|(_, result)| match result.info {
                    TestInfo::Group { .. } => None,
                    TestInfo::ParseTest { parse_rate, .. } => parse_rate,
                    TestInfo::AssertionTest { .. } => unreachable!(),
                })
                .map(|(_, rate_i)| (rate_i - avg).powi(2))
                .sum::<f64>()
                / count as f64;
            variance.sqrt()
        };

        for (depth, entry) in self.parse_results.iter() {
            write!(f, "{}", "  ".repeat(depth + 1))?;
            match &entry.info {
                TestInfo::Group { .. } => writeln!(f, "{}:", entry.name)?,
                TestInfo::ParseTest {
                    outcome,
                    parse_rate,
                    test_num,
                } => {
                    let (color, result_char) = match outcome {
                        TestOutcome::Passed => (AnsiColor::Green, "✓"),
                        TestOutcome::Failed => (AnsiColor::Red, "✗"),
                        TestOutcome::Updated => (AnsiColor::Blue, "✓"),
                        TestOutcome::Skipped => (AnsiColor::Yellow, "⌀"),
                        TestOutcome::Xfail => (AnsiColor::Cyan, "✓"),
                        TestOutcome::Platform => (AnsiColor::Magenta, "⌀"),
                        _ => unreachable!(),
                    };
                    let stat_display = match (self.parse_stat_display, parse_rate) {
                        (TestStats::TotalOnly, _) | (_, None) => String::new(),
                        (display, Some((true_rate, adj_rate))) => {
                            let mut stats = if display == TestStats::All {
                                format!(" ({true_rate:.3} bytes/ms)")
                            } else {
                                String::new()
                            };
                            // 3 standard deviations below the mean, aka the "Empirical Rule"
                            if *adj_rate < 3.0f64.mul_add(-std_dev, avg) {
                                let _ = write!(
                                    stats,
                                    "{}",
                                    paint(
                                        Some(AnsiColor::Yellow),
                                        format_args!(
                                            " -- Warning: Slow parse rate ({true_rate:.3} bytes/ms)"
                                        ),
                                    )
                                );
                            }
                            stats
                        }
                    };
                    writeln!(
                        f,
                        "{test_num:>3}. {result_char} {}{stat_display}",
                        paint(Some(color), &entry.name),
                    )?;
                }
                TestInfo::AssertionTest { .. } => unreachable!(),
            }
        }

        // Expected failure count
        let expected_failures = self
            .parse_results
            .iter()
            .filter(|(_, result)| {
                matches!(
                    result.info,
                    TestInfo::ParseTest {
                        outcome: TestOutcome::Xfail,
                        ..
                    }
                )
            })
            .count();
        if expected_failures > 0 {
            writeln!(
                f,
                "\n{expected_failures} expected failure{}",
                if expected_failures == 1 { "" } else { "s" }
            )?;
        }

        // Parse failure info
        if !self.parse_failures.is_empty() && self.update && !self.has_parse_errors {
            writeln!(
                f,
                "\n{} update{}:\n",
                self.parse_failures.len(),
                if self.parse_failures.len() == 1 {
                    ""
                } else {
                    "s"
                }
            )?;

            for (i, TestFailure { name, .. }) in self.parse_failures.iter().enumerate() {
                writeln!(f, "  {}. {name}", i + 1)?;
            }
        } else if !self.parse_failures.is_empty() && !self.overview_only {
            if !self.has_parse_errors {
                writeln!(
                    f,
                    "\n{} failure{}:",
                    self.parse_failures.len(),
                    if self.parse_failures.len() == 1 {
                        ""
                    } else {
                        "s"
                    }
                )?;
            }

            if color_enabled() {
                DiffKey.fmt(f)?;
            }
            for (
                i,
                TestFailure {
                    name,
                    actual,
                    expected,
                    is_cst,
                    xfail,
                },
            ) in self.parse_failures.iter().enumerate()
            {
                if *xfail {
                    writeln!(f, "\n  {}. {name}:\n", i + 1)?;
                    if expected == "NO ERROR" {
                        writeln!(f, "  Expected no ERROR node, but got:")?;
                    } else {
                        writeln!(f, "  Expected the test to fail, but it passed:")?;
                    }
                    let actual = format_output(actual, *is_cst, 2);
                    writeln!(f, "  {}", paint(Some(AnsiColor::Red), actual))?;
                } else if expected == "NO ERROR" {
                    writeln!(f, "\n  {}. {name}:\n", i + 1)?;
                    writeln!(f, "  Expected an ERROR node, but got:")?;
                    let actual = format_output(actual, *is_cst, 2);
                    writeln!(f, "  {}", paint(Some(AnsiColor::Red), actual))?;
                } else {
                    writeln!(f, "\n  {}. {name}:", i + 1)?;
                    let (actual, expected) = (
                        format_output(actual, *is_cst, 2),
                        format_output(expected, *is_cst, 2),
                    );
                    let diff = TestDiff::new(&actual, &expected).with_markers(self.use_markers);
                    writeln!(f, "{diff}")?;
                }
            }
        } else {
            writeln!(f)?;
        }

        Ok(())
    }
}

impl std::fmt::Display for TestSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_parse_results(f)?;

        let mut render_assertion_results =
            |name: &str, results: &TestResultHierarchy| -> std::fmt::Result {
                writeln!(f, "{name}:")?;
                for (depth, entry) in results.iter() {
                    write!(f, "{}", "  ".repeat(depth + 2))?;
                    match &entry.info {
                        TestInfo::Group { .. } => writeln!(f, "{}", entry.name)?,
                        TestInfo::AssertionTest { outcome, test_num } => match outcome {
                            TestOutcome::AssertionPassed { assertion_count } => writeln!(
                                f,
                                "{:>3}. ✓ {} ({assertion_count} assertions)",
                                test_num,
                                paint(Some(AnsiColor::Green), &entry.name)
                            )?,
                            TestOutcome::AssertionFailed { error } => {
                                writeln!(
                                    f,
                                    "{:>3}. ✗ {}",
                                    test_num,
                                    paint(Some(AnsiColor::Red), &entry.name)
                                )?;
                                writeln!(f, "{}  {error}", "  ".repeat(depth + 1))?;
                            }
                            _ => unreachable!(),
                        },
                        TestInfo::ParseTest { .. } => unreachable!(),
                    }
                }
                Ok(())
            };

        if !self.highlight_results.root_group.is_empty() {
            render_assertion_results("syntax highlighting", &self.highlight_results)?;
        }

        if !self.tag_results.root_group.is_empty() {
            render_assertion_results("tags", &self.tag_results)?;
        }

        if !self.query_results.root_group.is_empty() {
            render_assertion_results("queries", &self.query_results)?;
        }

        write!(f, "{}", self.parse_stats)?;

        Ok(())
    }
}

pub fn run_tests_at_path(
    parser: &mut Parser,
    opts: &TestOptions,
    test_summary: &mut TestSummary,
) -> Result<()> {
    let test_entry = parse_tests(&opts.path)?;

    let _log_session = if opts.debug_graph {
        Some(util::log_graphs(parser, "log.html", opts.open_log)?)
    } else {
        None
    };
    if opts.debug {
        parser.set_logger(Some(Box::new(|log_type, message| {
            if log_type == LogType::Lex {
                io::stderr().write_all(b"  ").unwrap();
            }
            writeln!(&mut io::stderr(), "{message}").unwrap();
        })));
    }

    TestRunner::new(parser, opts, test_summary).run(test_entry)?;

    parser.stop_printing_dot_graphs();

    if test_summary.parse_failures.is_empty() || (opts.update && !test_summary.has_parse_errors) {
        Ok(())
    } else if opts.update && test_summary.has_parse_errors {
        Err(anyhow!(indoc! {"
                Some tests failed to parse with unexpected `ERROR` or `MISSING` nodes, as shown above, and cannot be updated automatically.
                Either fix the grammar or manually update the tests if this is expected."}))
    } else {
        Err(anyhow!(""))
    }
}

pub fn check_queries_at_path(language: &Language, path: &Path) -> Result<()> {
    for entry in WalkDir::new(path)
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|e| {
            e.file_type().is_file()
                && e.path().extension().and_then(OsStr::to_str) == Some("scm")
                && !e.path().starts_with(".")
        })
    {
        let filepath = entry.file_name().to_str().unwrap_or("");
        let content = fs::read_to_string(entry.path())
            .with_context(|| format!("Error reading query file {filepath:?}"))?;
        Query::new(language, &content)
            .with_context(|| format!("Error in query file {filepath:?}"))?;
    }
    Ok(())
}

pub struct DiffKey;

impl std::fmt::Display for DiffKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "\ncorrect / {} / {}",
            paint(Some(AnsiColor::Green), "expected"),
            paint(Some(AnsiColor::Red), "unexpected")
        )?;
        Ok(())
    }
}

impl DiffKey {
    /// Writes [`DiffKey`] to stdout
    pub fn print() {
        println!("{Self}");
    }
}

pub struct TestDiff<'a> {
    pub actual: &'a str,
    pub expected: &'a str,
    /// Force `+`/`-` markers even when color is enabled. Markers are always
    /// shown when color is disabled, regardless of this flag.
    pub use_markers: bool,
}

impl<'a> TestDiff<'a> {
    #[must_use]
    pub const fn new(actual: &'a str, expected: &'a str) -> Self {
        Self {
            actual,
            expected,
            use_markers: false,
        }
    }

    #[must_use]
    pub const fn with_markers(mut self, use_markers: bool) -> Self {
        self.use_markers = use_markers;
        self
    }
}

impl std::fmt::Display for TestDiff<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let use_markers = !color_enabled() || self.use_markers;
        let text_diff = TextDiff::from_lines(self.actual, self.expected);
        for diff in text_diff.iter_all_changes() {
            let tag = diff.tag();
            let (symbol, color) = match tag {
                ChangeTag::Equal => (' ', None),
                ChangeTag::Insert => ('+', Some(AnsiColor::Green)),
                ChangeTag::Delete => ('-', Some(AnsiColor::Red)),
            };
            match (color, use_markers) {
                (Some(color), true) => {
                    write!(f, "{}", paint(Some(color), format!("{symbol}{diff}")))?;
                }
                (Some(color), false) => {
                    write!(f, "{}", paint(Some(color), diff))?;
                }
                (None, true) => write!(f, "{symbol}{diff}")?,
                (None, false) => write!(f, "{diff}")?,
            }
        }

        Ok(())
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(json_schema, derive(schemars::JsonSchema))]
pub struct TestFailure {
    name: String,
    actual: String,
    expected: String,
    is_cst: bool,
    xfail: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct TestCorrection {
    name: String,
    input: String,
    output: String,
    attributes_str: String,
    header_delim_len: usize,
    divider_delim_len: usize,
}

/// Runs corpus tests and records their results in a [`TestSummary`].
struct TestRunner<'a> {
    parser: &'a mut Parser,
    opts: &'a TestOptions<'a>,
    summary: &'a mut TestSummary,
    default_language: Language,
}

impl<'a> TestRunner<'a> {
    fn new(
        parser: &'a mut Parser,
        opts: &'a TestOptions<'a>,
        summary: &'a mut TestSummary,
    ) -> Self {
        // INVARIANT: the caller sets the parser's default language before running tests.
        let default_language = parser.language().unwrap().clone();
        Self {
            parser,
            opts,
            summary,
            default_language,
        }
    }

    fn run(&mut self, corpus: TestEntry) -> Result<()> {
        // The corpus itself is not listed as a group.
        let _ = match corpus {
            TestEntry::Group {
                children,
                file_path,
                suffix,
                ..
            } => self.run_group(children, file_path.as_deref(), suffix.as_deref())?,
            test @ TestEntry::Example { .. } => self.run_entry(test, None)?.0,
        };
        // Highlight and tag tests reuse the parser.
        self.parser.set_language(&self.default_language)?;
        Ok(())
    }

    /// Runs a test or a group of tests, where `file_name` is the name of a test's file. Returns
    /// `Break` once a failing `:fail-fast` test stops the run. For a test, also returns the test as
    /// `--update` writes it back.
    fn run_entry(
        &mut self,
        entry: TestEntry,
        file_name: Option<&str>,
    ) -> Result<(ControlFlow<()>, Option<TestCorrection>)> {
        match entry {
            TestEntry::Group {
                name,
                children,
                file_path,
                suffix,
            } => {
                self.summary.parse_results.begin_group(&name);
                let flow = self.run_group(children, file_path.as_deref(), suffix.as_deref())?;
                self.summary.parse_results.end_group();
                Ok((flow, None))
            }
            TestEntry::Example {
                name,
                input,
                output,
                header_delim_len,
                divider_delim_len,
                has_fields,
                attributes_str,
                attributes,
            } => {
                let (flow, updated_output) = if self.matches_filter(&name, file_name) {
                    self.run_test(&name, &input, &output, has_fields, &attributes)?
                } else {
                    (ControlFlow::Continue(()), None)
                };
                self.summary.test_num += 1;
                let correction = self.opts.update.then(|| TestCorrection {
                    name,
                    input: String::from_utf8(input).unwrap(),
                    output: format_output(
                        updated_output.as_ref().unwrap_or(&output),
                        attributes.cst,
                        0,
                    ),
                    attributes_str,
                    header_delim_len,
                    divider_delim_len,
                });
                Ok((flow, correction))
            }
        }
    }

    /// Runs a group's tests and subgroups, then rewrites the group's file if `--update` is set.
    fn run_group(
        &mut self,
        children: Vec<TestEntry>,
        file_path: Option<&Path>,
        suffix: Option<&str>,
    ) -> Result<ControlFlow<()>> {
        let file_name = file_path
            .and_then(Path::file_name)
            .map(OsStr::to_string_lossy);
        let mut corrections = Vec::new();
        for child in children {
            let (flow, correction) = self.run_entry(child, file_name.as_deref())?;
            corrections.extend(correction);
            if flow.is_break() {
                return Ok(flow);
            }
        }
        // A file without tests is left alone, as rewriting it would empty it.
        if self.opts.update
            && let Some(file_path) = file_path
            && !corrections.is_empty()
        {
            write_tests(&mut fs::File::create(file_path)?, suffix, &corrections)?;
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Runs a test with each of its languages. Returns `Break` if it fails with `:fail-fast`, and
    /// its actual output if `--update` updates it.
    fn run_test(
        &mut self,
        name: &str,
        input: &[u8],
        output: &str,
        has_fields: bool,
        attributes: &TestAttributes,
    ) -> Result<(ControlFlow<()>, Option<String>)> {
        if attributes.skip() {
            self.record(name, TestOutcome::Skipped, None);
            return Ok((ControlFlow::Continue(()), None));
        }
        if !attributes.platform {
            self.record(name, TestOutcome::Platform, None);
            return Ok((ControlFlow::Continue(()), None));
        }
        let mut updated_output = None;
        for language in &attributes.languages {
            let (tree, parse_rate) = self.parse(language, input)?;
            if attributes.error() {
                // `:fails` inverts the error assertion: the test passes when the tree
                // contains no error.
                if tree.root_node().has_error() != attributes.fails {
                    self.record(
                        name,
                        if attributes.fails {
                            TestOutcome::Xfail
                        } else {
                            TestOutcome::Passed
                        },
                        parse_rate,
                    );
                    continue;
                }
                self.record(name, TestOutcome::Failed, parse_rate);
                let actual = render_test_output(input, &tree, attributes.cst, true)?;
                self.summary.parse_failures.push(TestFailure {
                    name: name.to_string(),
                    actual,
                    expected: "NO ERROR".to_string(),
                    is_cst: attributes.cst,
                    xfail: attributes.fails,
                });
            } else {
                let actual = render_test_output(
                    input,
                    &tree,
                    attributes.cst,
                    self.opts.show_fields || has_fields,
                )?;
                if (actual == output) != attributes.fails {
                    // The output agrees with the test's expectation: it matched for a
                    // passing test, or did not match for a `:fails` test.
                    self.record(
                        name,
                        if attributes.fails {
                            TestOutcome::Xfail
                        } else {
                            TestOutcome::Passed
                        },
                        parse_rate,
                    );
                    continue;
                }
                if attributes.fails {
                    // An unexpected pass. The expected output already matches the
                    // actual output, so `--update` has nothing to rewrite.
                    self.record(name, TestOutcome::Failed, parse_rate);
                } else if !self.opts.update {
                    self.record(name, TestOutcome::Failed, parse_rate);
                } else if tree.root_node().has_error() {
                    // Keep the expected output: a tree with an error is not written back.
                    self.summary.has_parse_errors = true;
                } else {
                    updated_output = Some(actual.clone());
                    self.record(name, TestOutcome::Updated, parse_rate);
                }
                self.summary.parse_failures.push(TestFailure {
                    name: name.to_string(),
                    actual,
                    expected: output.to_string(),
                    is_cst: attributes.cst,
                    xfail: attributes.fails,
                });
            }
            if attributes.fail_fast {
                return Ok((ControlFlow::Break(()), updated_output));
            }
        }
        Ok((ControlFlow::Continue(()), updated_output))
    }

    /// Parses `input` with a test's language, or the default language if `language` is empty.
    fn parse(&mut self, language: &str, input: &[u8]) -> Result<(Tree, Option<(f64, f64)>)> {
        let language = if language.is_empty() {
            &self.default_language
        } else {
            self.opts
                .languages
                .get(language)
                .ok_or_else(|| anyhow!("Language not found: {language}"))?
        };
        self.parser.set_language(language)?;
        let start = std::time::Instant::now();
        let tree = self.parser.parse(input, None).unwrap();
        let parse_time = start.elapsed();
        let byte_len = tree.root_node().byte_range().len();
        self.summary.parse_stats.total_parses += 1;
        self.summary.parse_stats.total_duration += parse_time;
        self.summary.parse_stats.total_bytes += byte_len;
        let parse_rate = (
            byte_len as f64 / (parse_time.as_nanos() as f64 / 1_000_000.0),
            adjusted_parse_rate(&tree, parse_time),
        );
        Ok((tree, Some(parse_rate)))
    }

    fn matches_filter(&self, name: &str, file_name: Option<&str>) -> bool {
        if let (Some(test_file_path), Some(filter_file_name)) = (file_name, &self.opts.file_name)
            && filter_file_name != test_file_path
        {
            return false;
        }
        if let Some(include) = &self.opts.include {
            include.is_match(name)
        } else if let Some(exclude) = &self.opts.exclude {
            !exclude.is_match(name)
        } else {
            true
        }
    }

    fn record(&mut self, name: &str, outcome: TestOutcome, parse_rate: Option<(f64, f64)>) {
        if matches!(outcome, TestOutcome::Passed | TestOutcome::Xfail) {
            self.summary.parse_stats.successful_parses += 1;
        }
        self.summary.parse_results.add_case(TestResult {
            name: name.to_string(),
            info: TestInfo::ParseTest {
                outcome,
                parse_rate,
                test_num: self.summary.test_num,
            },
        });
    }
}

/// Convenience wrapper to render a CST for a test entry.
fn render_test_cst(input: &[u8], tree: &Tree) -> io::Result<String> {
    let mut rendered_cst: Vec<u8> = Vec::new();
    let mut cursor = tree.walk();
    let opts = ParseFileOptions {
        edits: &[],
        output: ParseOutput::Cst,
        stats: &mut ParseStats::default(),
        print_time: false,
        timeout: 0,
        debug: ParseDebugType::Quiet,
        debug_graph: false,
        cancellation_flag: None,
        encoding: None,
        open_log: false,
        no_ranges: false,
        parse_theme: &ParseTheme::empty(),
    };
    render_cst(input, tree, &mut cursor, &opts, &mut rendered_cst)?;
    Ok(String::from_utf8_lossy(&rendered_cst).trim().to_string())
}

/// Render a parsed tree in the output format expected by a corpus test.
pub(crate) fn render_test_output(
    input: &[u8],
    tree: &Tree,
    cst: bool,
    include_fields: bool,
) -> io::Result<String> {
    if cst {
        render_test_cst(input, tree)
    } else {
        let out = tree.root_node().to_sexp();
        Ok(if include_fields {
            out
        } else {
            strip_sexp_fields(&out)
        })
    }
}

/// Formats a test's output for a corpus file or a diff, indenting S-expressions by `indent`.
fn format_output(output: &str, cst: bool, indent: usize) -> String {
    if cst {
        output.to_string()
    } else {
        format_sexp(output, indent)
    }
}

// Parse time is interpreted in ns before converting to ms to avoid truncation issues
// Parse rates often have several outliers, leading to a large standard deviation. Taking
// the log of these rates serves to "flatten" out the distribution, yielding a more
// usable standard deviation for finding statistically significant slow parse rates
// NOTE: This is just a heuristic
#[must_use]
pub fn adjusted_parse_rate(tree: &Tree, parse_time: Duration) -> f64 {
    f64::ln(
        tree.root_node().byte_range().len() as f64 / (parse_time.as_nanos() as f64 / 1_000_000.0),
    )
}

fn write_tests(
    buffer: &mut impl Write,
    suffix: Option<&str>,
    corrected_entries: &[TestCorrection],
) -> Result<()> {
    let suffix = suffix.unwrap_or_default();
    for (
        i,
        TestCorrection {
            name,
            input,
            output,
            attributes_str,
            header_delim_len,
            divider_delim_len,
        },
    ) in corrected_entries.iter().enumerate()
    {
        if i > 0 {
            writeln!(buffer)?;
        }
        writeln!(
            buffer,
            "{}{suffix}\n{name}\n{}{}{suffix}\n{input}\n{}{suffix}\n\n{}",
            "=".repeat(*header_delim_len),
            if attributes_str.is_empty() {
                attributes_str.clone()
            } else {
                format!("{attributes_str}\n")
            },
            "=".repeat(*header_delim_len),
            "-".repeat(*divider_delim_len),
            output.trim()
        )?;
    }
    Ok(())
}

pub fn parse_tests(path: &Path) -> Result<TestEntry> {
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if path.is_dir() {
        let mut children = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let hidden = entry.file_name().to_str().unwrap_or("").starts_with('.');
            if !hidden {
                children.push(entry.path());
            }
        }
        children.sort_by(|a, b| {
            a.file_name()
                .unwrap_or_default()
                .cmp(b.file_name().unwrap_or_default())
        });
        let children = children
            .iter()
            .map(|path| parse_tests(path))
            .collect::<Result<Vec<TestEntry>>>()?;
        Ok(TestEntry::Group {
            name,
            children,
            file_path: None,
            suffix: None,
        })
    } else {
        let content = fs::read_to_string(path)?;
        parse_test_content(name, &content, Some(path.to_path_buf()))
            .with_context(|| format!("Error in test file {}", path.display()))
    }
}

/// Replace ` word: (` with ` (` throughout the string.
/// Intended to operate on `to_sexp()` output where elements are separated by single spaces.
#[must_use]
pub fn strip_sexp_fields(sexp: &str) -> String {
    let mut result = String::with_capacity(sexp.len());
    let mut remaining = sexp;
    while let Some(pos) = remaining.find(": (") {
        // Walk backwards from the `:` to find the field name and preceding space.
        if let Some(space_pos) = remaining[..pos].rfind(' ') {
            let word = &remaining[space_pos + 1..pos];
            if !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                // Emit everything up to and including the space, then `(`
                result.push_str(&remaining[..=space_pos]);
                result.push('(');
                remaining = &remaining[pos + 3..];
                continue;
            }
        }
        // Not a field pattern — emit through `: (` and keep going
        result.push_str(&remaining[..pos + 3]);
        remaining = &remaining[pos + 3..];
    }
    result.push_str(remaining);
    result
}

/// Remove `[row, col]` point annotations from sexp strings, including surrounding whitespace.
/// Matches the pattern: `\s* [ \s* digits \s* , \s* digits \s* ] \s*`
#[must_use]
pub fn strip_points(sexp: &str) -> String {
    let mut result = String::with_capacity(sexp.len());
    let mut skip_until = 0;
    for (i, c) in sexp.char_indices() {
        if i < skip_until {
            continue;
        }
        if let Some(point_len) = try_match_point(&sexp[i..]) {
            skip_until = i + point_len;
        } else {
            result.push(c);
        }
    }
    result
}

/// Try to match `\s*[\s*\d+\s*,\s*\d+\s*]\s*` from the start of `text`.
/// Returns the length of the match, or `None` if no match.
fn try_match_point(text: &str) -> Option<usize> {
    let mut j = count_whitespace(text);
    j += expect_char(&text[j..], '[')?;
    j += count_whitespace(&text[j..]);
    j += expect_digits(&text[j..])?;
    j += count_whitespace(&text[j..]);
    j += expect_char(&text[j..], ',')?;
    j += count_whitespace(&text[j..]);
    j += expect_digits(&text[j..])?;
    j += count_whitespace(&text[j..]);
    j += expect_char(&text[j..], ']')?;
    Some(j + count_whitespace(&text[j..]))
}

fn count_whitespace(text: &str) -> usize {
    text.char_indices()
        .take_while(|(_, c)| c.is_whitespace())
        .last()
        .map_or(0, |(i, c)| i + c.len_utf8())
}

fn expect_char(text: &str, expected: char) -> Option<usize> {
    text.starts_with(expected).then_some(expected.len_utf8())
}

fn expect_digits(text: &str) -> Option<usize> {
    let end = text
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, c)| i + c.len_utf8())?;
    Some(end)
}

/// Parsed header info stored between iterations while we wait to discover the body boundaries.
struct PendingTest {
    name: String,
    attributes_str: String,
    header_delim_len: usize,
    attributes: TestAttributes,
    body_start_line: usize,
}

/// Whether a header line is an attribute line: it starts with `:`, with no whitespace before its
/// first `(` or its end.
fn is_attribute_line(line: &str) -> bool {
    let line = line.trim_end();
    let name = line.split('(').next().unwrap();
    line.starts_with(':') && !name.contains(char::is_whitespace)
}

/// If `token` matches the shape of one of the known test attributes,
/// then return the prefix
fn known_attribute(token: &str) -> Option<&str> {
    let head = token.split('(').next().unwrap_or(token);
    matches!(
        head,
        ":skip" | ":error" | ":fails" | ":fail-fast" | ":cst" | ":platform" | ":language"
    )
    .then_some(head)
}

/// Returns the parameter of an attribute line like `:language(json)`, or `None` if the line is
/// not `name` followed by a non-empty parameter in parentheses.
fn attribute_parameter<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let parameter = line
        .strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')?
        .trim();
    (!parameter.is_empty()).then_some(parameter)
}

#[derive(thiserror::Error, Debug, PartialEq, Eq)]
enum TestFileError {
    #[error("Line {line}: `{attribute}` takes a non-empty parameter in parentheses")]
    MissingParameter { line: usize, attribute: String },
    #[error("Line {line}: `{attribute}` does not take a parameter")]
    UnexpectedParameter { line: usize, attribute: String },
    #[error("Line {line}: `{attribute}` is not a test attribute")]
    UnknownAttribute { line: usize, attribute: String },
    #[error("Line {line}: `{text}` follows an attribute, but is not one")]
    NotAnAttribute { line: usize, text: String },
    #[error("Line {line}: the test has no `---` line")]
    MissingDivider { line: usize },
}

/// Try to parse a header block (opening `===`, name/markers, closing `===`) starting at
/// `lines[start_line]`. Returns the parsed header and the line index after the closing `===`,
/// or `None` if `lines[start_line]` isn't a matching `===` delimiter.
///
/// # Errors
///
/// Returns `Err` if the header has a malformed or unknown attribute, or a line after its
/// attributes that is not one.
fn parse_header(
    lines: &[&str],
    first_suffix: Option<&str>,
    start_line: usize,
) -> Result<Option<(PendingTest, usize)>, TestFileError> {
    let Some((header_delim_len, suffix)) = parse_delimiter_line(lines[start_line], '=') else {
        return Ok(None);
    };
    if suffix != first_suffix {
        return Ok(None);
    }

    // Collect name and attribute lines until the closing `===` line.
    let mut test_name = String::new();
    let mut seen_marker = false;
    let mut seen_skip = false;
    let mut seen_error = false;
    let mut seen_fails = false;
    let (mut platform, mut fail_fast, mut cst, mut languages) = (None, false, false, vec![]);
    let mut attribute_error = None;

    let mut line_num = start_line + 1; // start past opening === line
    while line_num < lines.len() {
        if let Some((_, closing_suffix)) = parse_delimiter_line(lines[line_num], '=')
            && closing_suffix == first_suffix
        {
            break;
        }
        let trimmed = lines[line_num].trim_end();
        let is_attribute = is_attribute_line(trimmed);
        // Reject a blank line in the name region so a literal `===` inside a
        // test body can't be mistaken for an opening delimiter. Blank lines
        // are allowed as visual separators before an attribute line and
        // between attributes.
        if trimmed.is_empty() && !seen_marker {
            let next_line = lines[line_num..]
                .iter()
                .skip(1)
                .find(|line| !line.trim_end().is_empty());
            if !next_line.is_some_and(|line| is_attribute_line(line)) {
                return Ok(None);
            }
        }
        // Any attribute line ends the name, even a malformed one.
        seen_marker |= is_attribute;
        let attribute = trimmed.split('(').next().unwrap();
        match attribute {
            ":skip" | ":fail-fast" | ":error" | ":fails" | ":cst" if attribute != trimmed => {
                attribute_error = Some(TestFileError::UnexpectedParameter {
                    line: line_num + 1,
                    attribute: attribute.to_string(),
                });
            }
            ":skip" => seen_skip = true,
            ":platform" => {
                if let Some(platforms) = attribute_parameter(trimmed, ":platform") {
                    platform = Some(platform.unwrap_or(false) || platforms == std::env::consts::OS);
                } else {
                    attribute_error = Some(TestFileError::MissingParameter {
                        line: line_num + 1,
                        attribute: attribute.to_string(),
                    });
                }
            }
            ":fail-fast" => fail_fast = true,
            ":error" => seen_error = true,
            ":fails" => seen_fails = true,
            ":language" => {
                if let Some(lang) = attribute_parameter(trimmed, ":language") {
                    languages.push(lang.into());
                } else {
                    attribute_error = Some(TestFileError::MissingParameter {
                        line: line_num + 1,
                        attribute: attribute.to_string(),
                    });
                }
            }
            ":cst" => cst = true,
            _ if is_attribute => {
                attribute_error = Some(TestFileError::UnknownAttribute {
                    line: line_num + 1,
                    attribute: attribute.to_string(),
                });
            }
            _ if trimmed.is_empty() => {}
            _ if !seen_marker => {
                // This line is part of the test name. If it contains a token that
                // looks like an attribute marker, warn the user.
                for token in trimmed.split_whitespace() {
                    if let Some(attr) = known_attribute(token) {
                        warn!(
                            "Test header line `{trimmed}` contains `{attr}`, \
                             which looks like a test attribute but won't be \
                             recognized as one. Attributes must appear at the \
                             start of their own line(s) below the test name."
                        );
                    }
                }
                test_name.push_str(lines[line_num]);
            }
            _ => {
                attribute_error = Some(TestFileError::NotAnAttribute {
                    line: line_num + 1,
                    text: trimmed.to_string(),
                });
            }
        }
        line_num += 1;
    }

    if line_num >= lines.len() {
        warn!("No closing `===` line found for {}", test_name.trim_end());
        return Ok(None); // No closing `===` line found.
    }

    // The closing `===` line shows that this block is a header, so its malformed attribute is an
    // error. A block without a closing line is part of a test body.
    if let Some(error) = attribute_error {
        return Err(error);
    }

    let expectation = match (seen_skip, seen_error) {
        (true, true) => {
            warn!(
                "Test '{}' specifies both `:skip` and `:error`. The `:error` attribute will be dropped.",
                test_name.trim_end()
            );
            TestExpectation::Skip
        }
        (false, false) => TestExpectation::Pass,
        (true, false) => TestExpectation::Skip,
        (false, true) => TestExpectation::Error,
    };

    // `:skip` takes precedence over `:fails`.
    let fails = if seen_skip && seen_fails {
        warn!(
            "Test '{}' specifies both `:skip` and `:fails`. The `:fails` attribute will be dropped.",
            test_name.trim_end()
        );
        false
    } else {
        seen_fails
    };

    // Build attributes string from the content between test name and closing delimiter.
    let name_and_markers: String = lines[start_line + 1..line_num].iter().copied().collect();
    let attributes_str = name_and_markers
        .strip_prefix(&test_name)
        .unwrap_or("")
        .trim_end()
        .to_string();

    if languages.is_empty() {
        languages.push("".into());
    }

    let pending = PendingTest {
        name: test_name.trim_end().to_string(),
        attributes_str,
        header_delim_len,
        attributes: TestAttributes {
            platform: platform.unwrap_or(true),
            fail_fast,
            expectation,
            fails,
            cst,
            languages,
        },
        body_start_line: line_num + 1,
    };

    Ok(Some((pending, line_num + 1))) // +1 to consume the closing `===` line
}

fn parse_test_content(
    name: String,
    content: &str,
    file_path: Option<PathBuf>,
) -> Result<TestEntry, TestFileError> {
    let mut children = Vec::new();
    let lines = content.split_inclusive('\n').collect::<Vec<_>>();

    // The first header in the file sets the suffix that every header and divider must carry.
    let mut first_header = None;
    for (line_num, line) in lines.iter().enumerate() {
        let Some((_, suffix)) = parse_delimiter_line(line, '=') else {
            continue;
        };
        if let Some((pending, body_start_line)) = parse_header(&lines, suffix, line_num)? {
            first_header = Some((suffix, pending, body_start_line));
            break;
        }
    }
    let Some((first_suffix, mut prev_test, mut line_num)) = first_header else {
        return Ok(TestEntry::Group {
            name,
            children,
            file_path,
            suffix: None,
        });
    };

    // Scan for header blocks and build test entries from the bodies between them.
    while line_num < lines.len() {
        let Some((pending, body_start_line)) = parse_header(&lines, first_suffix, line_num)? else {
            line_num += 1;
            continue;
        };

        let opening_line = line_num;
        line_num = body_start_line;

        // Process the PREVIOUS test's body now that we know where it ends.
        children.push(build_test_entry(
            &lines[prev_test.body_start_line..opening_line],
            first_suffix,
            prev_test,
        )?);

        prev_test = pending;
    }

    // Process the last test's body (terminated by end of content).
    children.push(build_test_entry(
        &lines[prev_test.body_start_line..],
        first_suffix,
        prev_test,
    )?);

    Ok(TestEntry::Group {
        name,
        children,
        file_path,
        suffix: first_suffix.map(str::to_string),
    })
}

/// Build a single test entry from the body lines between a header and the next header.
/// Finds the longest matching `---` divider to separate input from expected output.
fn build_test_entry(
    body_lines: &[&str],
    first_suffix: Option<&str>,
    pending: PendingTest,
) -> Result<TestEntry, TestFileError> {
    // Find the longest `---` divider line in the body whose suffix matches. For ties prefer the
    // later candidate, as an earlier same-length `---` is a literal in the input.
    let mut best_divider: Option<(usize, usize)> = None; // (delim_len, line_index)
    for (i, line) in body_lines.iter().enumerate() {
        if let Some((delim_len, suffix)) = parse_delimiter_line(line, '-')
            && suffix == first_suffix
            && best_divider.is_none_or(|(best_len, _)| delim_len >= best_len)
        {
            best_divider = Some((delim_len, i));
        }
    }

    let Some((divider_delim_len, divider_line)) = best_divider else {
        // `body_start_line` is the 1-based line of the header's closing `===`.
        return Err(TestFileError::MissingDivider {
            line: pending.body_start_line,
        });
    };

    // Input: lines before the divider (as bytes), with trailing newline stripped.
    let mut input = body_lines[..divider_line]
        .iter()
        .flat_map(|l| l.as_bytes())
        .copied()
        .collect::<Vec<_>>();
    // Remove trailing newline.
    if input.last() == Some(&b'\n') {
        input.pop();
    }
    if input.last() == Some(&b'\r') {
        input.pop();
    }

    // Output: lines after the divider.
    let output_str = body_lines[divider_line + 1..]
        .iter()
        .copied()
        .collect::<String>();

    let (output, has_fields) = if pending.attributes.cst {
        (output_str.trim().to_string(), false)
    } else {
        normalize_sexp_output(&output_str)
    };

    Ok(TestEntry::Example {
        name: pending.name,
        input,
        output,
        header_delim_len: pending.header_delim_len,
        divider_delim_len,
        has_fields,
        attributes_str: pending.attributes_str,
        attributes: pending.attributes,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::get_language;

    #[test]
    fn test_parse_test_content_simple() {
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
===============
The first test
===============

a b c

---

(a
    (b c))

================
The second test
================
d
---
(d)
        "
            .trim(),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![
                    TestEntry::Example {
                        name: "The first test".to_string(),
                        input: b"\na b c\n".to_vec(),
                        output: "(a (b c))".to_string(),
                        header_delim_len: 15,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "The second test".to_string(),
                        input: b"d".to_vec(),
                        output: "(d)".to_string(),
                        header_delim_len: 16,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                ],
                file_path: None,
                suffix: None,
            }
        );
    }

    #[test]
    fn test_parse_test_content_with_dashes_in_source_code() {
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
==================
Code with dashes
==================
abc
---
defg
----
hijkl
-------

(a (b))

=========================
Code ending with dashes
=========================
abc
-----------
-------------------

(c (d))
        "
            .trim(),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![
                    TestEntry::Example {
                        name: "Code with dashes".to_string(),
                        input: b"abc\n---\ndefg\n----\nhijkl".to_vec(),
                        output: "(a (b))".to_string(),
                        header_delim_len: 18,
                        divider_delim_len: 7,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Code ending with dashes".to_string(),
                        input: b"abc\n-----------".to_vec(),
                        output: "(c (d))".to_string(),
                        header_delim_len: 25,
                        divider_delim_len: 19,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                ],
                file_path: None,
                suffix: None,
            }
        );
    }

    #[test]
    fn test_parse_test_content_with_equals_in_source_code() {
        // A literal `===` inside a test body must not be mistaken for an
        // opening header
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
==========
First
==========
a
===
b
---
(a)

==========
Second
==========
c
---
(c)
        "
            .trim(),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![
                    TestEntry::Example {
                        name: "First".to_string(),
                        input: b"a\n===\nb".to_vec(),
                        output: "(a)".to_string(),
                        header_delim_len: 10,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Second".to_string(),
                        input: b"c".to_vec(),
                        output: "(c)".to_string(),
                        header_delim_len: 10,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                ],
                file_path: None,
                suffix: None,
            }
        );
    }

    #[test]
    fn test_parse_test_content_with_blank_line_before_attributes() {
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
==========
First
==========
a
---
(a)

==========
Second

:skip
==========
b
---
(b)
        "
            .trim(),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![
                    TestEntry::Example {
                        name: "First".to_string(),
                        input: b"a".to_vec(),
                        output: "(a)".to_string(),
                        header_delim_len: 10,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Second".to_string(),
                        input: b"b".to_vec(),
                        output: "(b)".to_string(),
                        header_delim_len: 10,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: "\n:skip".to_string(),
                        attributes: TestAttributes {
                            expectation: TestExpectation::Skip,
                            ..Default::default()
                        },
                    },
                ],
                file_path: None,
                suffix: None,
            }
        );
    }

    #[test]
    fn test_parse_test_content_header_lines() {
        for (header, tests) in [
            (
                "Test\n:skip  \n\n:error",
                vec![("Test", ":skip  \n\n:error")],
            ),
            (
                ":nth-child selectors\n:skip",
                vec![(":nth-child selectors", ":skip")],
            ),
            ("Test\n  :skip", vec![("Test\n  :skip", "")]),
            ("First\nsecond\n\n:skip", vec![("First\nsecond", "\n:skip")]),
            // A blank line before the attributes must be followed by one.
            ("Test\n\n: a note", vec![]),
        ] {
            let content = format!("==========\n{header}\n==========\na\n---\n(b)\n");
            let TestEntry::Group { children, .. } =
                parse_test_content(String::new(), &content, None).unwrap()
            else {
                unreachable!()
            };
            let actual = children
                .iter()
                .map(|child| match child {
                    TestEntry::Example {
                        name,
                        attributes_str,
                        ..
                    } => (name.as_str(), attributes_str.as_str()),
                    TestEntry::Group { .. } => unreachable!(),
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, tests, "{header:?}");
        }
    }

    #[test]
    fn test_parse_test_content_with_tied_divider_length() {
        // When two `---` lines in a body have the same length, the real
        // divider is the last one.
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
==========
Tied dashes
==========
a
---
b
---
(c)
        "
            .trim(),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![TestEntry::Example {
                    name: "Tied dashes".to_string(),
                    input: b"a\n---\nb".to_vec(),
                    output: "(c)".to_string(),
                    header_delim_len: 10,
                    divider_delim_len: 3,
                    has_fields: false,
                    attributes_str: String::new(),
                    attributes: TestAttributes::default(),
                }],
                file_path: None,
                suffix: None,
            }
        );
    }

    #[test]
    fn test_format_sexp() {
        assert_eq!(format_sexp("", 0), "");
        assert_eq!(
            format_sexp("(a b: (c) (d) e: (f (g (h (MISSING i)))))", 0),
            r"
(a
  b: (c)
  (d)
  e: (f
    (g
      (h
        (MISSING i)))))
"
            .trim()
        );
        assert_eq!(
            format_sexp("(program (ERROR (UNEXPECTED ' ')) (identifier))", 0),
            r"
(program
  (ERROR
    (UNEXPECTED ' '))
  (identifier))
"
            .trim()
        );
        assert_eq!(
            format_sexp(r#"(source_file (MISSING ")"))"#, 0),
            r#"
(source_file
  (MISSING ")"))
        "#
            .trim()
        );
        assert_eq!(
            format_sexp(
                r"(source_file (ERROR (UNEXPECTED 'f') (UNEXPECTED '+')))",
                0
            ),
            r"
(source_file
  (ERROR
    (UNEXPECTED 'f')
    (UNEXPECTED '+')))
"
            .trim()
        );
    }

    #[test]
    fn test_write_tests() {
        let mut buffer = Vec::new();
        let corrected_entries = vec![
            TestCorrection {
                name: "title 1".to_string(),
                input: "input 1".to_string(),
                output: "output 1".to_string(),
                attributes_str: String::new(),
                header_delim_len: 80,
                divider_delim_len: 80,
            },
            TestCorrection {
                name: "title 2".to_string(),
                input: "input 2".to_string(),
                output: "output 2".to_string(),
                attributes_str: String::new(),
                header_delim_len: 80,
                divider_delim_len: 80,
            },
        ];
        write_tests(&mut buffer, None, &corrected_entries).unwrap();
        assert_eq!(
            String::from_utf8(buffer).unwrap(),
            r"
================================================================================
title 1
================================================================================
input 1
--------------------------------------------------------------------------------

output 1

================================================================================
title 2
================================================================================
input 2
--------------------------------------------------------------------------------

output 2
"
            .trim_start()
            .to_string()
        );
    }

    #[test]
    fn test_write_tests_with_suffix() {
        let mut buffer = Vec::new();
        let corrected_entries = vec![TestCorrection {
            name: "title".to_string(),
            input: "input".to_string(),
            output: "output".to_string(),
            attributes_str: String::new(),
            header_delim_len: 3,
            divider_delim_len: 3,
        }];
        write_tests(&mut buffer, Some("|||"), &corrected_entries).unwrap();
        assert_eq!(
            String::from_utf8(buffer).unwrap(),
            r"
===|||
title
===|||
input
---|||

output
"
            .trim_start()
            .to_string()
        );
    }

    #[test]
    fn test_parse_test_content_with_comments_in_sexp() {
        let entry = parse_test_content(
            "the-filename".to_string(),
            r#"
==================
sexp with comment
==================
code
---

; Line start comment
(a (b))

==================
sexp with comment between
==================
code
---

; Line start comment
(a
; ignore this
    (b)
    ; also ignore this
)

=========================
sexp with ';'
=========================
code
---

(MISSING ";")
        "#
            .trim(),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![
                    TestEntry::Example {
                        name: "sexp with comment".to_string(),
                        input: b"code".to_vec(),
                        output: "(a (b))".to_string(),
                        header_delim_len: 18,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "sexp with comment between".to_string(),
                        input: b"code".to_vec(),
                        output: "(a (b))".to_string(),
                        header_delim_len: 18,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "sexp with ';'".to_string(),
                        input: b"code".to_vec(),
                        output: "(MISSING \";\")".to_string(),
                        header_delim_len: 25,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    }
                ],
                file_path: None,
                suffix: None,
            }
        );
    }

    #[test]
    fn test_parse_test_content_with_suffixes() {
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
==================asdf\()[]|{}*+?^$.-
First test
==================asdf\()[]|{}*+?^$.-

=========================
NOT A TEST HEADER
=========================
-------------------------

---asdf\()[]|{}*+?^$.-

(a)

==================asdf\()[]|{}*+?^$.-
Second test
==================asdf\()[]|{}*+?^$.-

=========================
NOT A TEST HEADER
=========================
-------------------------

---asdf\()[]|{}*+?^$.-

(a)

=========================asdf\()[]|{}*+?^$.-
Test name with = symbol
=========================asdf\()[]|{}*+?^$.-

=========================
NOT A TEST HEADER
=========================
-------------------------

---asdf\()[]|{}*+?^$.-

(a)

==============================asdf\()[]|{}*+?^$.-
Test containing equals
==============================asdf\()[]|{}*+?^$.-

===

------------------------------asdf\()[]|{}*+?^$.-

(a)

==============================asdf\()[]|{}*+?^$.-
Subsequent test containing equals
==============================asdf\()[]|{}*+?^$.-

===

------------------------------asdf\()[]|{}*+?^$.-

(a)
"
            .trim(),
            None,
        )
        .unwrap();

        let expected_input = b"\n=========================\n\
            NOT A TEST HEADER\n\
            =========================\n\
            -------------------------\n"
            .to_vec();
        pretty_assertions::assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![
                    TestEntry::Example {
                        name: "First test".to_string(),
                        input: expected_input.clone(),
                        output: "(a)".to_string(),
                        header_delim_len: 18,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Second test".to_string(),
                        input: expected_input.clone(),
                        output: "(a)".to_string(),
                        header_delim_len: 18,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Test name with = symbol".to_string(),
                        input: expected_input,
                        output: "(a)".to_string(),
                        header_delim_len: 25,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Test containing equals".to_string(),
                        input: "\n===\n".into(),
                        output: "(a)".into(),
                        header_delim_len: 30,
                        divider_delim_len: 30,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Subsequent test containing equals".to_string(),
                        input: "\n===\n".into(),
                        output: "(a)".into(),
                        header_delim_len: 30,
                        divider_delim_len: 30,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    }
                ],
                file_path: None,
                suffix: Some(r"asdf\()[]|{}*+?^$.-".to_string()),
            }
        );
    }

    #[test]
    fn test_parse_test_content_with_suffixed_equals_in_source_code() {
        // A suffixed `===` line inside a test body must not set the file's suffix
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
==========
First
==========
a
=== b
---
(a)

==========
Second
==========
c
---
(c)
        "
            .trim(),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                children: vec![
                    TestEntry::Example {
                        name: "First".to_string(),
                        input: b"a\n=== b".to_vec(),
                        output: "(a)".to_string(),
                        header_delim_len: 10,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "Second".to_string(),
                        input: b"c".to_vec(),
                        output: "(c)".to_string(),
                        header_delim_len: 10,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                ],
                file_path: None,
                suffix: None,
            }
        );
    }

    #[test]
    fn test_parse_test_content_with_newlines_in_test_names() {
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
===============
name
with
newlines
===============
a
---
(b)

====================
name with === signs
====================
code with ----
---
(d)
",
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                file_path: None,
                suffix: None,
                children: vec![
                    TestEntry::Example {
                        name: "name\nwith\nnewlines".to_string(),
                        input: b"a".to_vec(),
                        output: "(b)".to_string(),
                        header_delim_len: 15,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    },
                    TestEntry::Example {
                        name: "name with === signs".to_string(),
                        input: b"code with ----".to_vec(),
                        output: "(d)".to_string(),
                        header_delim_len: 20,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    }
                ]
            }
        );
    }

    #[test]
    fn test_parse_test_with_markers() {
        // do one with :skip, we should not see it in the entry output

        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
=====================
Test with skip marker
:skip
=====================
a
---
(b)
",
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                file_path: None,
                suffix: None,
                children: vec![TestEntry::Example {
                    name: "Test with skip marker".to_string(),
                    input: b"a".to_vec(),
                    output: "(b)".to_string(),
                    header_delim_len: 21,
                    divider_delim_len: 3,
                    has_fields: false,
                    attributes_str: ":skip".to_string(),
                    attributes: TestAttributes {
                        platform: true,
                        fail_fast: false,
                        expectation: TestExpectation::Skip,
                        fails: false,
                        cst: false,
                        languages: vec!["".into()]
                    },
                }]
            }
        );

        let entry = parse_test_content(
            "the-filename".to_string(),
            &format!(
                r"
=========================
Test with platform marker
:platform({})
:fail-fast
=========================
a
---
(b)

=============================
Test with bad platform marker
:platform({})

:language(foo)
=============================
a
---
(b)

====================
Test with cst marker
:cst
====================
1
---
0:0 - 1:0   source_file
0:0 - 0:1   expression
0:0 - 0:1     number_literal `1`
",
                std::env::consts::OS,
                if std::env::consts::OS == "linux" {
                    "macos"
                } else {
                    "linux"
                }
            ),
            None,
        )
        .unwrap();

        assert_eq!(
            entry,
            TestEntry::Group {
                name: "the-filename".to_string(),
                file_path: None,
                suffix: None,
                children: vec![
                    TestEntry::Example {
                        name: "Test with platform marker".to_string(),
                        input: b"a".to_vec(),
                        output: "(b)".to_string(),
                        header_delim_len: 25,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: format!(":platform({})\n:fail-fast", std::env::consts::OS),
                        attributes: TestAttributes {
                            platform: true,
                            fail_fast: true,
                            expectation: TestExpectation::Pass,
                            fails: false,
                            cst: false,
                            languages: vec!["".into()]
                        },
                    },
                    TestEntry::Example {
                        name: "Test with bad platform marker".to_string(),
                        input: b"a".to_vec(),
                        output: "(b)".to_string(),
                        header_delim_len: 29,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: if std::env::consts::OS == "linux" {
                            ":platform(macos)\n\n:language(foo)".to_string()
                        } else {
                            ":platform(linux)\n\n:language(foo)".to_string()
                        },
                        attributes: TestAttributes {
                            platform: false,
                            fail_fast: false,
                            expectation: TestExpectation::Pass,
                            fails: false,
                            cst: false,
                            languages: vec!["foo".into()]
                        },
                    },
                    TestEntry::Example {
                        name: "Test with cst marker".to_string(),
                        input: b"1".to_vec(),
                        output: "0:0 - 1:0   source_file
0:0 - 0:1   expression
0:0 - 0:1     number_literal `1`"
                            .to_string(),
                        header_delim_len: 20,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: ":cst".to_string(),
                        attributes: TestAttributes {
                            platform: true,
                            fail_fast: false,
                            expectation: TestExpectation::Pass,
                            fails: false,
                            cst: true,
                            languages: vec!["".into()]
                        },
                    }
                ]
            }
        );
    }

    #[test]
    fn test_parse_test_with_malformed_markers() {
        for (attributes, error) in [
            (
                ":skip(windows)",
                TestFileError::UnexpectedParameter {
                    line: 3,
                    attribute: ":skip".to_string(),
                },
            ),
            (
                ":fails(linux)",
                TestFileError::UnexpectedParameter {
                    line: 3,
                    attribute: ":fails".to_string(),
                },
            ),
            (
                ":language()",
                TestFileError::MissingParameter {
                    line: 3,
                    attribute: ":language".to_string(),
                },
            ),
            (
                ":skp",
                TestFileError::UnknownAttribute {
                    line: 3,
                    attribute: ":skp".to_string(),
                },
            ),
            (
                ":error\n:skp",
                TestFileError::UnknownAttribute {
                    line: 4,
                    attribute: ":skp".to_string(),
                },
            ),
            (
                ":language()\n\nmore",
                TestFileError::NotAnAttribute {
                    line: 5,
                    text: "more".to_string(),
                },
            ),
            (
                ":error\n  :skip",
                TestFileError::NotAnAttribute {
                    line: 4,
                    text: "  :skip".to_string(),
                },
            ),
            (
                ":error\n(a)",
                TestFileError::NotAnAttribute {
                    line: 4,
                    text: "(a)".to_string(),
                },
            ),
        ] {
            let content = format!("==========\nTest\n{attributes}\n==========\na\n---\n(b)\n");
            assert_eq!(
                parse_test_content("the-filename".to_string(), &content, None),
                Err(error)
            );
        }
    }

    #[test]
    fn test_parse_test_content_without_divider() {
        assert_eq!(
            parse_test_content(
                "the-filename".to_string(),
                "==========\nNo divider\n==========\na\n(a)\n",
                None,
            ),
            Err(TestFileError::MissingDivider { line: 3 })
        );
    }

    fn c_parser_and_language() -> (Parser, Language) {
        let mut parser = Parser::new();
        let language = get_language("c");
        parser
            .set_language(&language)
            .expect("Failed to set language");
        (parser, language)
    }

    fn c_test_options(language: &Language) -> TestOptions<'_> {
        let mut languages = BTreeMap::new();
        languages.insert("c", language);
        TestOptions {
            path: PathBuf::from("foo"),
            debug: true,
            debug_graph: false,
            include: None,
            exclude: None,
            file_name: None,
            update: false,
            open_log: false,
            languages,
            show_fields: false,
        }
    }

    #[test]
    fn run_tests_single_passing() {
        let (mut parser, language) = c_parser_and_language();
        let opts = c_test_options(&language);

        let test_entry = TestEntry::Group {
            name: "foo".to_string(),
            file_path: None,
            suffix: None,
            children: vec![TestEntry::Example {
                name: "C Test 1".to_string(),
                input: b"1;\n".to_vec(),
                output: "(translation_unit (expression_statement (number_literal)))".to_string(),
                header_delim_len: 25,
                divider_delim_len: 3,
                has_fields: false,
                attributes_str: String::new(),
                attributes: TestAttributes::default(),
            }],
        };

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        TestRunner::new(&mut parser, &opts, &mut test_summary)
            .run(test_entry)
            .expect("Failed to run tests");

        test_summary.clear_parse_rates();

        let json_results = serde_json::to_string(&test_summary).unwrap();

        assert_eq!(
            json_results,
            json!({
              "parse_results": [
                {
                  "name": "C Test 1",
                  "outcome": "Passed",
                  "parse_rate": null,
                  "test_num": 1
                }
              ],
              "parse_failures": [],
              "parse_stats": {
                "successful_parses": 1,
                "total_parses": 1,
                "total_bytes": 3,
                "total_duration": {
                  "secs": 0,
                  "nanos": 0,
                }
              },
              "highlight_results": [],
              "tag_results": [],
              "query_results": []
            })
            .to_string()
        );
    }

    #[test]
    fn run_tests_fail_fast() {
        let (mut parser, language) = c_parser_and_language();
        let opts = c_test_options(&language);

        let test_entry = TestEntry::Group {
            name: "corpus".to_string(),
            file_path: None,
            suffix: None,
            children: vec![
                TestEntry::Group {
                    name: "group1".to_string(),
                    // This test passes
                    children: vec![TestEntry::Example {
                        name: "C Test 1".to_string(),
                        input: b"1;\n".to_vec(),
                        output: "(translation_unit (expression_statement (number_literal)))"
                            .to_string(),
                        header_delim_len: 25,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    }],
                    file_path: None,
                    suffix: None,
                },
                TestEntry::Group {
                    name: "group2".to_string(),
                    children: vec![
                        // This test passes
                        TestEntry::Example {
                            name: "C Test 2".to_string(),
                            input: b"1;\n".to_vec(),
                            output: "(translation_unit (expression_statement (number_literal)))"
                                .to_string(),
                            header_delim_len: 25,
                            divider_delim_len: 3,
                            has_fields: false,
                            attributes_str: String::new(),
                            attributes: TestAttributes::default(),
                        },
                        // This test fails, and is marked with fail-fast
                        TestEntry::Example {
                            name: "C Test 3".to_string(),
                            input: b"1;\n".to_vec(),
                            output: "(translation_unit (expression_statement (string_literal)))"
                                .to_string(),
                            header_delim_len: 25,
                            divider_delim_len: 3,
                            has_fields: false,
                            attributes_str: String::new(),
                            attributes: TestAttributes {
                                fail_fast: true,
                                ..Default::default()
                            },
                        },
                    ],
                    file_path: None,
                    suffix: None,
                },
                // This group never runs because of the previous failure
                TestEntry::Group {
                    name: "group3".to_string(),
                    // This test fails, and is marked with fail-fast
                    children: vec![TestEntry::Example {
                        name: "C Test 4".to_string(),
                        input: b"1;\n".to_vec(),
                        output: "(translation_unit (expression_statement (number_literal)))"
                            .to_string(),
                        header_delim_len: 25,
                        divider_delim_len: 3,
                        has_fields: false,
                        attributes_str: String::new(),
                        attributes: TestAttributes::default(),
                    }],
                    file_path: None,
                    suffix: None,
                },
            ],
        };

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        TestRunner::new(&mut parser, &opts, &mut test_summary)
            .run(test_entry)
            .expect("Failed to run tests");

        // parse rates will always be different, so we need to clear out these
        // fields to reliably assert equality below
        test_summary.clear_parse_rates();

        let json_results = serde_json::to_string(&test_summary).unwrap();

        assert_eq!(
            json_results,
            json!({
              "parse_results": [
                {
                  "name": "group1",
                  "children": [
                    {
                      "name": "C Test 1",
                      "outcome": "Passed",
                      "parse_rate": null,
                      "test_num": 1
                    }
                  ]
                },
                {
                  "name": "group2",
                  "children": [
                    {
                      "name": "C Test 2",
                      "outcome": "Passed",
                      "parse_rate": null,
                      "test_num": 2
                    },
                    {
                      "name": "C Test 3",
                      "outcome": "Failed",
                      "parse_rate": null,
                      "test_num": 3
                    }
                  ]
                }
              ],
              "parse_failures": [
                {
                  "name": "C Test 3",
                  "actual": "(translation_unit (expression_statement (number_literal)))",
                  "expected": "(translation_unit (expression_statement (string_literal)))",
                  "is_cst": false,
                  "xfail": false,
                }
              ],
              "parse_stats": {
                "successful_parses": 2,
                "total_parses": 3,
                "total_bytes": 9,
                "total_duration": {
                  "secs": 0,
                  "nanos": 0,
                }
              },
              "highlight_results": [],
              "tag_results": [],
              "query_results": []
            })
            .to_string()
        );
    }

    #[test]
    fn run_tests_fail_fast_with_error_attribute() {
        let (mut parser, language) = c_parser_and_language();
        let opts = c_test_options(&language);

        let error_fail_fast = TestAttributes {
            fail_fast: true,
            expectation: TestExpectation::Error,
            ..Default::default()
        };
        let test_entry = TestEntry::Group {
            name: "corpus".to_string(),
            file_path: None,
            suffix: None,
            children: vec![
                // This test passes, so it does not stop the run
                TestEntry::Example {
                    name: "C Test 1".to_string(),
                    input: b"1\n".to_vec(),
                    output: String::new(),
                    header_delim_len: 25,
                    divider_delim_len: 3,
                    has_fields: false,
                    attributes_str: String::new(),
                    attributes: error_fail_fast.clone(),
                },
                // This test fails, and is marked with fail-fast
                TestEntry::Example {
                    name: "C Test 2".to_string(),
                    input: b"1;\n".to_vec(),
                    output: String::new(),
                    header_delim_len: 25,
                    divider_delim_len: 3,
                    has_fields: false,
                    attributes_str: String::new(),
                    attributes: error_fail_fast,
                },
                // This test never runs because of the previous failure
                TestEntry::Example {
                    name: "C Test 3".to_string(),
                    input: b"1;\n".to_vec(),
                    output: "(translation_unit (expression_statement (number_literal)))"
                        .to_string(),
                    header_delim_len: 25,
                    divider_delim_len: 3,
                    has_fields: false,
                    attributes_str: String::new(),
                    attributes: TestAttributes::default(),
                },
            ],
        };

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        TestRunner::new(&mut parser, &opts, &mut test_summary)
            .run(test_entry)
            .expect("Failed to run tests");

        test_summary.clear_parse_rates();

        let json_results = serde_json::to_string(&test_summary).unwrap();

        assert_eq!(
            json_results,
            json!({
              "parse_results": [
                {
                  "name": "C Test 1",
                  "outcome": "Passed",
                  "parse_rate": null,
                  "test_num": 1
                },
                {
                  "name": "C Test 2",
                  "outcome": "Failed",
                  "parse_rate": null,
                  "test_num": 2
                }
              ],
              "parse_failures": [
                {
                  "name": "C Test 2",
                  "actual": "(translation_unit (expression_statement (number_literal)))",
                  "expected": "NO ERROR",
                  "is_cst": false,
                  "xfail": false,
                }
              ],
              "parse_stats": {
                "successful_parses": 1,
                "total_parses": 2,
                "total_bytes": 5,
                "total_duration": {
                  "secs": 0,
                  "nanos": 0,
                }
              },
              "highlight_results": [],
              "tag_results": [],
              "query_results": []
            })
            .to_string()
        );
    }

    #[test]
    fn run_tests_update_keeps_every_test_once() {
        let (mut parser, language) = c_parser_and_language();
        let mut opts = c_test_options(&language);
        opts.update = true;

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        let mut runner = TestRunner::new(&mut parser, &opts, &mut test_summary);
        let output = "(translation_unit\n  (expression_statement\n    (number_literal)))";
        for (name, attributes) in [
            (
                "Skipped",
                TestAttributes {
                    expectation: TestExpectation::Skip,
                    ..Default::default()
                },
            ),
            (
                "Other platform",
                TestAttributes {
                    platform: false,
                    ..Default::default()
                },
            ),
            (
                "Two languages",
                TestAttributes {
                    languages: vec!["c".into(), "c".into()],
                    ..Default::default()
                },
            ),
        ] {
            let test = TestEntry::Example {
                name: name.to_string(),
                input: b"1;\n".to_vec(),
                output: "(translation_unit (expression_statement (number_literal)))".to_string(),
                header_delim_len: 25,
                divider_delim_len: 3,
                has_fields: false,
                attributes_str: String::new(),
                attributes,
            };
            assert_eq!(
                runner.run_entry(test, None).unwrap(),
                (
                    ControlFlow::Continue(()),
                    Some(TestCorrection {
                        name: name.to_string(),
                        input: "1;\n".to_string(),
                        output: output.to_string(),
                        attributes_str: String::new(),
                        header_delim_len: 25,
                        divider_delim_len: 3,
                    })
                )
            );
        }
    }

    #[test]
    fn run_tests_restores_default_language() {
        // `c` sorts before `json`, which is the default language here.
        let (c_language, json_language) = (get_language("c"), get_language("json"));
        let mut parser = Parser::new();
        parser.set_language(&json_language).unwrap();
        let mut opts = c_test_options(&c_language);
        opts.languages.insert("json", &json_language);

        let example = |name: &str, language: &str| TestEntry::Example {
            name: name.to_string(),
            input: b"1".to_vec(),
            output: "(document (number))".to_string(),
            header_delim_len: 25,
            divider_delim_len: 3,
            has_fields: false,
            attributes_str: String::new(),
            attributes: TestAttributes {
                languages: vec![language.into()],
                ..Default::default()
            },
        };
        let test_entry = TestEntry::Group {
            name: "corpus".to_string(),
            file_path: None,
            suffix: None,
            children: vec![
                example("Explicit language", "json"),
                example("Default language", ""),
            ],
        };

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        TestRunner::new(&mut parser, &opts, &mut test_summary)
            .run(test_entry)
            .expect("Failed to run tests");

        test_summary.clear_parse_rates();

        let json_results = serde_json::to_string(&test_summary).unwrap();

        assert_eq!(
            json_results,
            json!({
              "parse_results": [
                {
                  "name": "Explicit language",
                  "outcome": "Passed",
                  "parse_rate": null,
                  "test_num": 1
                },
                {
                  "name": "Default language",
                  "outcome": "Passed",
                  "parse_rate": null,
                  "test_num": 2
                }
              ],
              "parse_failures": [],
              "parse_stats": {
                "successful_parses": 2,
                "total_parses": 2,
                "total_bytes": 2,
                "total_duration": {
                  "secs": 0,
                  "nanos": 0,
                }
              },
              "highlight_results": [],
              "tag_results": [],
              "query_results": []
            })
            .to_string()
        );
    }

    #[test]
    fn test_parse_test_content_with_fails_attribute() {
        let entry = parse_test_content(
            "the-filename".to_string(),
            r"
==================
Expected failure
:fails
==================
a
---
(b)

==================
Expected no error
:error
:fails
==================
a
---
(b)

==================
Skipped and fails
:skip
:fails
==================
a
---
(b)
",
            None,
        )
        .unwrap();

        let TestEntry::Group { children, .. } = entry else {
            unreachable!()
        };
        let attributes_of = |index: usize| match &children[index] {
            TestEntry::Example { attributes, .. } => attributes.clone(),
            TestEntry::Group { .. } => unreachable!(),
        };

        let attributes = attributes_of(0);
        assert!(attributes.fails);
        assert_eq!(attributes.expectation, TestExpectation::Pass);

        let attributes = attributes_of(1);
        assert!(attributes.fails);
        assert_eq!(attributes.expectation, TestExpectation::Error);

        // `:skip` takes precedence over `:fails`.
        let attributes = attributes_of(2);
        assert!(!attributes.fails);
        assert_eq!(attributes.expectation, TestExpectation::Skip);
    }

    #[test]
    fn run_tests_fails_attribute() {
        let (mut parser, language) = c_parser_and_language();
        let opts = c_test_options(&language);

        let fails_test = |name: &str, output: &str| TestEntry::Example {
            name: name.to_string(),
            input: b"1;\n".to_vec(),
            output: output.to_string(),
            header_delim_len: 25,
            divider_delim_len: 3,
            has_fields: false,
            attributes_str: ":fails".to_string(),
            attributes: TestAttributes {
                fails: true,
                ..Default::default()
            },
        };

        let test_entry = TestEntry::Group {
            name: "corpus".to_string(),
            file_path: None,
            suffix: None,
            children: vec![
                // The output does not match, so the `:fails` test passes.
                fails_test(
                    "C Test 1",
                    "(translation_unit (expression_statement (string_literal)))",
                ),
                // The output matches, so the `:fails` test fails unexpectedly.
                fails_test(
                    "C Test 2",
                    "(translation_unit (expression_statement (number_literal)))",
                ),
            ],
        };

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        TestRunner::new(&mut parser, &opts, &mut test_summary)
            .run(test_entry)
            .expect("Failed to run tests");

        test_summary.clear_parse_rates();

        let json_results = serde_json::to_string(&test_summary).unwrap();

        assert_eq!(
            json_results,
            json!({
              "parse_results": [
                {
                  "name": "C Test 1",
                  "outcome": "Xfail",
                  "parse_rate": null,
                  "test_num": 1
                },
                {
                  "name": "C Test 2",
                  "outcome": "Failed",
                  "parse_rate": null,
                  "test_num": 2
                }
              ],
              "parse_failures": [
                {
                  "name": "C Test 2",
                  "actual": "(translation_unit (expression_statement (number_literal)))",
                  "expected": "(translation_unit (expression_statement (number_literal)))",
                  "is_cst": false,
                  "xfail": true,
                }
              ],
              "parse_stats": {
                "successful_parses": 1,
                "total_parses": 2,
                "total_bytes": 6,
                "total_duration": {
                  "secs": 0,
                  "nanos": 0,
                }
              },
              "highlight_results": [],
              "tag_results": [],
              "query_results": []
            })
            .to_string()
        );
    }

    #[test]
    fn run_tests_fails_with_error_attribute() {
        let (mut parser, language) = c_parser_and_language();
        let opts = c_test_options(&language);

        let error_fails = TestAttributes {
            expectation: TestExpectation::Error,
            fails: true,
            ..Default::default()
        };
        let test_entry = TestEntry::Group {
            name: "corpus".to_string(),
            file_path: None,
            suffix: None,
            children: vec![
                // The tree has an error, so the inverted assertion fails.
                TestEntry::Example {
                    name: "C Test 1".to_string(),
                    input: b"1\n".to_vec(),
                    output: String::new(),
                    header_delim_len: 25,
                    divider_delim_len: 3,
                    has_fields: false,
                    attributes_str: String::new(),
                    attributes: error_fails.clone(),
                },
                // The tree has no error, so the test passes.
                TestEntry::Example {
                    name: "C Test 2".to_string(),
                    input: b"1;\n".to_vec(),
                    output: String::new(),
                    header_delim_len: 25,
                    divider_delim_len: 3,
                    has_fields: false,
                    attributes_str: String::new(),
                    attributes: error_fails,
                },
            ],
        };

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        TestRunner::new(&mut parser, &opts, &mut test_summary)
            .run(test_entry)
            .expect("Failed to run tests");

        test_summary.clear_parse_rates();

        let json_results = serde_json::to_string(&test_summary).unwrap();

        assert_eq!(
            json_results,
            json!({
              "parse_results": [
                {
                  "name": "C Test 1",
                  "outcome": "Failed",
                  "parse_rate": null,
                  "test_num": 1
                },
                {
                  "name": "C Test 2",
                  "outcome": "Xfail",
                  "parse_rate": null,
                  "test_num": 2
                }
              ],
              "parse_failures": [
                {
                  "name": "C Test 1",
                  "actual": "(translation_unit (expression_statement (number_literal) (MISSING \";\")))",
                  "expected": "NO ERROR",
                  "is_cst": false,
                  "xfail": true,
                }
              ],
              "parse_stats": {
                "successful_parses": 1,
                "total_parses": 2,
                "total_bytes": 5,
                "total_duration": {
                  "secs": 0,
                  "nanos": 0,
                }
              },
              "highlight_results": [],
              "tag_results": [],
              "query_results": []
            })
            .to_string()
        );
    }

    #[test]
    fn run_tests_update_keeps_fails_output() {
        let (mut parser, language) = c_parser_and_language();
        let mut opts = c_test_options(&language);
        opts.update = true;

        let mut test_summary = TestSummary::new(TestStats::All, false, false);
        let mut runner = TestRunner::new(&mut parser, &opts, &mut test_summary);

        let fails_test = |name: &str, output: &str| TestEntry::Example {
            name: name.to_string(),
            input: b"1;\n".to_vec(),
            output: output.to_string(),
            header_delim_len: 25,
            divider_delim_len: 3,
            has_fields: false,
            attributes_str: ":fails".to_string(),
            attributes: TestAttributes {
                fails: true,
                ..Default::default()
            },
        };

        // The expected output is kept even though the actual output differs.
        assert_eq!(
            runner
                .run_entry(
                    fails_test(
                        "Expected failure",
                        "(translation_unit (expression_statement (string_literal)))",
                    ),
                    None,
                )
                .unwrap(),
            (
                ControlFlow::Continue(()),
                Some(TestCorrection {
                    name: "Expected failure".to_string(),
                    input: "1;\n".to_string(),
                    output: "(translation_unit\n  (expression_statement\n    (string_literal)))"
                        .to_string(),
                    attributes_str: ":fails".to_string(),
                    header_delim_len: 25,
                    divider_delim_len: 3,
                })
            )
        );

        // The expected output is kept even though the test unexpectedly passed.
        assert_eq!(
            runner
                .run_entry(
                    fails_test(
                        "Unexpected pass",
                        "(translation_unit (expression_statement (number_literal)))",
                    ),
                    None,
                )
                .unwrap(),
            (
                ControlFlow::Continue(()),
                Some(TestCorrection {
                    name: "Unexpected pass".to_string(),
                    input: "1;\n".to_string(),
                    output: "(translation_unit\n  (expression_statement\n    (number_literal)))"
                        .to_string(),
                    attributes_str: ":fails".to_string(),
                    header_delim_len: 25,
                    divider_delim_len: 3,
                })
            )
        );
    }
}
