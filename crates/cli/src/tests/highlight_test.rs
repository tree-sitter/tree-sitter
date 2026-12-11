use std::{
    ffi::CString,
    fs,
    ops::Range,
    os::raw::c_char,
    ptr, slice,
    sync::{
        LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use tree_sitter::{Parser, Point, Tree};
use tree_sitter_highlight::{
    Encoded, Encoding, Error, Highlight, HighlightConfiguration, HighlightEvent, HighlightSource,
    Highlighter, HtmlRenderer, c,
};

use super::helpers::fixtures::{
    get_highlight_config, get_language, get_language_queries_path, get_test_fixture_language,
};

static JS_HIGHLIGHT: LazyLock<HighlightConfiguration> =
    LazyLock::new(|| get_highlight_config("javascript", Some("injections.scm"), &HIGHLIGHT_NAMES));

static JSDOC_HIGHLIGHT: LazyLock<HighlightConfiguration> =
    LazyLock::new(|| get_highlight_config("jsdoc", None, &HIGHLIGHT_NAMES));

static HTML_HIGHLIGHT: LazyLock<HighlightConfiguration> =
    LazyLock::new(|| get_highlight_config("html", Some("injections.scm"), &HIGHLIGHT_NAMES));

static EJS_HIGHLIGHT: LazyLock<HighlightConfiguration> = LazyLock::new(|| {
    get_highlight_config(
        "embedded-template",
        Some("injections-ejs.scm"),
        &HIGHLIGHT_NAMES,
    )
});

static RUST_HIGHLIGHT: LazyLock<HighlightConfiguration> =
    LazyLock::new(|| get_highlight_config("rust", Some("injections.scm"), &HIGHLIGHT_NAMES));

static HIGHLIGHT_NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "attribute",
        "boolean",
        "carriage-return",
        "comment",
        "constant",
        "constant.builtin",
        "constructor",
        "embedded",
        "function",
        "function.builtin",
        "keyword",
        "module",
        "number",
        "operator",
        "property",
        "property.builtin",
        "punctuation",
        "punctuation.bracket",
        "punctuation.delimiter",
        "punctuation.special",
        "string",
        "string.special",
        "tag",
        "type",
        "type.builtin",
        "variable",
        "variable.builtin",
        "variable.parameter",
    ]
    .iter()
    .copied()
    .map(String::from)
    .collect()
});

static HTML_ATTRS: LazyLock<Vec<String>> = LazyLock::new(|| {
    HIGHLIGHT_NAMES
        .iter()
        .map(|s| format!("class={s}"))
        .collect()
});

#[test]
fn test_highlighting_javascript() {
    let source = "const a = function(b) { return b + c; }";
    assert_eq!(
        &to_token_vector(source, &JS_HIGHLIGHT).unwrap(),
        &[vec![
            ("const", vec!["keyword"]),
            (" ", vec![]),
            ("a", vec!["function"]),
            (" ", vec![]),
            ("=", vec!["operator"]),
            (" ", vec![]),
            ("function", vec!["keyword"]),
            ("(", vec!["punctuation.bracket"]),
            ("b", vec!["variable"]),
            (")", vec!["punctuation.bracket"]),
            (" ", vec![]),
            ("{", vec!["punctuation.bracket"]),
            (" ", vec![]),
            ("return", vec!["keyword"]),
            (" ", vec![]),
            ("b", vec!["variable"]),
            (" ", vec![]),
            ("+", vec!["operator"]),
            (" ", vec![]),
            ("c", vec!["variable"]),
            (";", vec!["punctuation.delimiter"]),
            (" ", vec![]),
            ("}", vec!["punctuation.bracket"]),
        ]]
    );
}

#[test]
fn test_highlighting_injected_html_in_javascript() {
    let source = ["const s = html `<div>${a < b}</div>`;"].join("\n");

    assert_eq!(
        &to_token_vector(&source, &JS_HIGHLIGHT).unwrap(),
        &[vec![
            ("const", vec!["keyword"]),
            (" ", vec![]),
            ("s", vec!["variable"]),
            (" ", vec![]),
            ("=", vec!["operator"]),
            (" ", vec![]),
            ("html", vec!["function"]),
            (" ", vec![]),
            ("`", vec!["string"]),
            ("<", vec!["string", "punctuation.bracket"]),
            ("div", vec!["string", "tag"]),
            (">", vec!["string", "punctuation.bracket"]),
            ("${", vec!["string", "embedded", "punctuation.special"]),
            ("a", vec!["string", "embedded", "variable"]),
            (" ", vec!["string", "embedded"]),
            ("<", vec!["string", "embedded", "operator"]),
            (" ", vec!["string", "embedded"]),
            ("b", vec!["string", "embedded", "variable"]),
            ("}", vec!["string", "embedded", "punctuation.special"]),
            ("</", vec!["string", "punctuation.bracket"]),
            ("div", vec!["string", "tag"]),
            (">", vec!["string", "punctuation.bracket"]),
            ("`", vec!["string"]),
            (";", vec!["punctuation.delimiter"]),
        ]]
    );
}

#[test]
fn test_highlighting_injected_javascript_in_html_mini() {
    let source = "<script>const x = new Thing();</script>";

    assert_eq!(
        &to_token_vector(source, &HTML_HIGHLIGHT).unwrap(),
        &[vec![
            ("<", vec!["punctuation.bracket"]),
            ("script", vec!["tag"]),
            (">", vec!["punctuation.bracket"]),
            ("const", vec!["keyword"]),
            (" ", vec![]),
            ("x", vec!["variable"]),
            (" ", vec![]),
            ("=", vec!["operator"]),
            (" ", vec![]),
            ("new", vec!["keyword"]),
            (" ", vec![]),
            ("Thing", vec!["constructor"]),
            ("(", vec!["punctuation.bracket"]),
            (")", vec!["punctuation.bracket"]),
            (";", vec!["punctuation.delimiter"]),
            ("</", vec!["punctuation.bracket"]),
            ("script", vec!["tag"]),
            (">", vec!["punctuation.bracket"]),
        ],]
    );
}

#[test]
fn test_highlighting_injected_javascript_in_html() {
    let source = [
        "<body>",
        "  <script>",
        "    const x = new Thing();",
        "  </script>",
        "</body>",
    ]
    .join("\n");

    assert_eq!(
        &to_token_vector(&source, &HTML_HIGHLIGHT).unwrap(),
        &[
            vec![
                ("<", vec!["punctuation.bracket"]),
                ("body", vec!["tag"]),
                (">", vec!["punctuation.bracket"]),
            ],
            vec![
                ("  ", vec![]),
                ("<", vec!["punctuation.bracket"]),
                ("script", vec!["tag"]),
                (">", vec!["punctuation.bracket"]),
            ],
            vec![
                ("    ", vec![]),
                ("const", vec!["keyword"]),
                (" ", vec![]),
                ("x", vec!["variable"]),
                (" ", vec![]),
                ("=", vec!["operator"]),
                (" ", vec![]),
                ("new", vec!["keyword"]),
                (" ", vec![]),
                ("Thing", vec!["constructor"]),
                ("(", vec!["punctuation.bracket"]),
                (")", vec!["punctuation.bracket"]),
                (";", vec!["punctuation.delimiter"]),
            ],
            vec![
                ("  ", vec![]),
                ("</", vec!["punctuation.bracket"]),
                ("script", vec!["tag"]),
                (">", vec!["punctuation.bracket"]),
            ],
            vec![
                ("</", vec!["punctuation.bracket"]),
                ("body", vec!["tag"]),
                (">", vec!["punctuation.bracket"]),
            ],
        ]
    );
}

#[test]
fn test_highlighting_multiline_nodes_to_html() {
    let source = [
        "const SOMETHING = `",
        "  one ${",
        "    two()",
        "  } three",
        "`",
        "",
    ]
    .join("\n");

    assert_eq!(
        &to_html(&source, &JS_HIGHLIGHT).unwrap(),
        &[
            "<span class=keyword>const</span> <span class=constant>SOMETHING</span> <span class=operator>=</span> <span class=string>`</span>\n".to_string(),
            "<span class=string>  one <span class=embedded><span class=punctuation.special>${</span></span></span>\n".to_string(),
            "<span class=string><span class=embedded>    <span class=function>two</span><span class=punctuation.bracket>(</span><span class=punctuation.bracket>)</span></span></span>\n".to_string(),
            "<span class=string><span class=embedded>  <span class=punctuation.special>}</span></span> three</span>\n".to_string(),
            "<span class=string>`</span>\n".to_string(),
        ]
    );
}

#[test]
fn test_highlighting_with_local_variable_tracking() {
    let source = [
        "module.exports = function a(b) {",
        "  const module = c;",
        "  console.log(module, b);",
        "}",
    ]
    .join("\n");

    assert_eq!(
        &to_token_vector(&source, &JS_HIGHLIGHT).unwrap(),
        &[
            vec![
                ("module", vec!["variable.builtin"]),
                (".", vec!["punctuation.delimiter"]),
                ("exports", vec!["function"]),
                (" ", vec![]),
                ("=", vec!["operator"]),
                (" ", vec![]),
                ("function", vec!["keyword"]),
                (" ", vec![]),
                ("a", vec!["function"]),
                ("(", vec!["punctuation.bracket"]),
                ("b", vec!["variable"]),
                (")", vec!["punctuation.bracket"]),
                (" ", vec![]),
                ("{", vec!["punctuation.bracket"])
            ],
            vec![
                ("  ", vec![]),
                ("const", vec!["keyword"]),
                (" ", vec![]),
                ("module", vec!["variable"]),
                (" ", vec![]),
                ("=", vec!["operator"]),
                (" ", vec![]),
                ("c", vec!["variable"]),
                (";", vec!["punctuation.delimiter"])
            ],
            vec![
                ("  ", vec![]),
                ("console", vec!["variable.builtin"]),
                (".", vec!["punctuation.delimiter"]),
                ("log", vec!["function"]),
                ("(", vec!["punctuation.bracket"]),
                // Not a builtin, because `module` was defined as a variable above.
                ("module", vec!["variable"]),
                (",", vec!["punctuation.delimiter"]),
                (" ", vec![]),
                // A parameter, because `b` was defined as a parameter above.
                ("b", vec!["variable"]),
                (")", vec!["punctuation.bracket"]),
                (";", vec!["punctuation.delimiter"]),
            ],
            vec![("}", vec!["punctuation.bracket"])]
        ],
    );
}

#[test]
fn test_highlighting_empty_lines() {
    let source = [
        "class A {",
        "",
        "  b(c) {",
        "",
        "    d(e)",
        "",
        "  }",
        "",
        "}",
    ]
    .join("\n");

    assert_eq!(
        &to_html(&source, &JS_HIGHLIGHT).unwrap(),
        &[
            "<span class=keyword>class</span> <span class=constructor>A</span> <span class=punctuation.bracket>{</span>\n".to_string(),
            "\n".to_string(),
            "  <span class=function>b</span><span class=punctuation.bracket>(</span><span class=variable>c</span><span class=punctuation.bracket>)</span> <span class=punctuation.bracket>{</span>\n".to_string(),
            "\n".to_string(),
            "    <span class=function>d</span><span class=punctuation.bracket>(</span><span class=variable>e</span><span class=punctuation.bracket>)</span>\n".to_string(),
            "\n".to_string(),
            "  <span class=punctuation.bracket>}</span>\n".to_string(),
            "\n".to_string(),
            "<span class=punctuation.bracket>}</span>\n".to_string(),
        ]
    );
}

#[test]
fn test_highlighting_carriage_returns() {
    let source = "a = \"a\rb\"\r\nb\r";

    assert_eq!(
        &to_html(source, &JS_HIGHLIGHT).unwrap(),
        &[
            "<span class=variable>a</span> <span class=operator>=</span> <span class=string>&quot;a<span class=carriage-return></span><span class=variable>b</span>&quot;</span>\n",
            "<span class=variable>b</span><span class=carriage-return></span>\n",
        ],
    );
}

#[test]
fn test_highlighting_ejs_with_html_and_javascript() {
    let source = ["<div><% foo() %></div><script> bar() </script>"].join("\n");

    assert_eq!(
        &to_token_vector(&source, &EJS_HIGHLIGHT).unwrap(),
        &[[
            ("<", vec!["punctuation.bracket"]),
            ("div", vec!["tag"]),
            (">", vec!["punctuation.bracket"]),
            ("<%", vec!["keyword"]),
            (" ", vec![]),
            ("foo", vec!["function"]),
            ("(", vec!["punctuation.bracket"]),
            (")", vec!["punctuation.bracket"]),
            (" ", vec![]),
            ("%>", vec!["keyword"]),
            ("</", vec!["punctuation.bracket"]),
            ("div", vec!["tag"]),
            (">", vec!["punctuation.bracket"]),
            ("<", vec!["punctuation.bracket"]),
            ("script", vec!["tag"]),
            (">", vec!["punctuation.bracket"]),
            (" ", vec![]),
            ("bar", vec!["function"]),
            ("(", vec!["punctuation.bracket"]),
            (")", vec!["punctuation.bracket"]),
            (" ", vec![]),
            ("</", vec!["punctuation.bracket"]),
            ("script", vec!["tag"]),
            (">", vec!["punctuation.bracket"]),
        ]],
    );
}

#[test]
fn test_highlighting_javascript_with_jsdoc() {
    // Regression test: the middle comment has no highlights. This should not prevent
    // later injections from highlighting properly.
    let source = ["a /* @see a */ b; /* nothing */ c; /* @see b */"].join("\n");

    assert_eq!(
        &to_token_vector(&source, &JS_HIGHLIGHT).unwrap(),
        &[[
            ("a", vec!["variable"]),
            (" ", vec![]),
            ("/* ", vec!["comment"]),
            ("@see", vec!["comment", "keyword"]),
            (" a */", vec!["comment"]),
            (" ", vec![]),
            ("b", vec!["variable"]),
            (";", vec!["punctuation.delimiter"]),
            (" ", vec![]),
            ("/* nothing */", vec!["comment"]),
            (" ", vec![]),
            ("c", vec!["variable"]),
            (";", vec!["punctuation.delimiter"]),
            (" ", vec![]),
            ("/* ", vec!["comment"]),
            ("@see", vec!["comment", "keyword"]),
            (" b */", vec!["comment"])
        ]],
    );
}

#[test]
fn test_highlighting_with_content_children_included() {
    let source = ["assert!(", "    a.b.c() < D::e::<F>()", ");"].join("\n");

    assert_eq!(
        &to_token_vector(&source, &RUST_HIGHLIGHT).unwrap(),
        &[
            vec![
                ("assert", vec!["function"]),
                ("!", vec!["function"]),
                ("(", vec!["punctuation.bracket"]),
            ],
            vec![
                ("    a", vec![]),
                (".", vec!["punctuation.delimiter"]),
                ("b", vec!["property"]),
                (".", vec!["punctuation.delimiter"]),
                ("c", vec!["function"]),
                ("(", vec!["punctuation.bracket"]),
                (")", vec!["punctuation.bracket"]),
                (" < ", vec![]),
                ("D", vec!["type"]),
                ("::", vec!["punctuation.delimiter"]),
                ("e", vec!["function"]),
                ("::", vec!["punctuation.delimiter"]),
                ("<", vec!["punctuation.bracket"]),
                ("F", vec!["type"]),
                (">", vec!["punctuation.bracket"]),
                ("(", vec!["punctuation.bracket"]),
                (")", vec!["punctuation.bracket"]),
            ],
            vec![
                (")", vec!["punctuation.bracket"]),
                (";", vec!["punctuation.delimiter"]),
            ]
        ],
    );
}

#[test]
fn test_highlighting_cancellation() {
    // An HTML document with a large injected JavaScript document:
    let mut source = "<script>\n".to_string();
    for _ in 0..500 {
        source += "function a() { console.log('hi'); }\n";
    }
    source += "</script>\n";

    // Cancel the highlighting before parsing the injected document.
    let cancellation_flag = AtomicUsize::new(0);
    let injection_callback = |name: &str| {
        cancellation_flag.store(1, Ordering::SeqCst);
        test_language_for_injection_string(name)
    };

    // The initial `highlight` call, which eagerly parses the outer document, should not fail.
    let mut highlighter = Highlighter::new();
    let mut events = highlighter
        .highlight(
            &HTML_HIGHLIGHT,
            source.as_bytes(),
            None,
            Some(&cancellation_flag),
            injection_callback,
        )
        .unwrap();

    // Iterating the scopes should not panic. It should return an error once the
    // cancellation is detected.
    let found_cancellation_error = events.any(|event| match event {
        Ok(_) => false,
        Err(Error::Cancelled) => true,
        Err(Error::InvalidLanguage(_) | Error::LanguageMismatch | Error::Unknown) => {
            unreachable!("Unexpected error type while iterating events")
        }
    });

    assert!(
        found_cancellation_error,
        "Expected a cancellation error while iterating events"
    );
}

#[test]
fn test_highlighting_via_c_api() {
    let highlights = [
        "class=tag\0",
        "class=function\0",
        "class=string\0",
        "class=keyword\0",
    ];
    let highlight_names = highlights
        .iter()
        .map(|h| h["class=".len()..].as_ptr().cast::<c_char>())
        .collect::<Vec<_>>();
    let highlight_attrs = highlights
        .iter()
        .map(|h| h.as_bytes().as_ptr().cast::<c_char>())
        .collect::<Vec<_>>();
    let highlighter = unsafe {
        c::ts_highlighter_new(
            std::ptr::addr_of!(highlight_names[0]),
            std::ptr::addr_of!(highlight_attrs[0]),
            highlights.len() as u32,
        )
    };

    let source = "<script>\nconst a = b('c');\nc.d();\n</script>";

    let js_scope = c_string("source.js");
    let js_injection_regex = c_string("^javascript");
    let language = get_language("javascript");
    let lang_name = c_string("javascript");
    let queries = get_language_queries_path("javascript");
    let highlights_query = fs::read_to_string(queries.join("highlights.scm")).unwrap();
    let injections_query = fs::read_to_string(queries.join("injections.scm")).unwrap();
    let locals_query = fs::read_to_string(queries.join("locals.scm")).unwrap();
    unsafe {
        c::ts_highlighter_add_language(
            highlighter,
            lang_name.as_ptr(),
            js_scope.as_ptr(),
            js_injection_regex.as_ptr(),
            language,
            highlights_query.as_ptr().cast::<c_char>(),
            injections_query.as_ptr().cast::<c_char>(),
            locals_query.as_ptr().cast::<c_char>(),
            highlights_query.len() as u32,
            injections_query.len() as u32,
            locals_query.len() as u32,
        );
    }

    let html_scope = c_string("text.html.basic");
    let html_injection_regex = c_string("^html");
    let language = get_language("html");
    let lang_name = c_string("html");
    let queries = get_language_queries_path("html");
    let highlights_query = fs::read_to_string(queries.join("highlights.scm")).unwrap();
    let injections_query = fs::read_to_string(queries.join("injections.scm")).unwrap();
    unsafe {
        c::ts_highlighter_add_language(
            highlighter,
            lang_name.as_ptr(),
            html_scope.as_ptr(),
            html_injection_regex.as_ptr(),
            language,
            highlights_query.as_ptr().cast::<c_char>(),
            injections_query.as_ptr().cast::<c_char>(),
            ptr::null(),
            highlights_query.len() as u32,
            injections_query.len() as u32,
            0,
        );
    }

    let buffer = c::ts_highlight_buffer_new();
    let highlight = |source: &[u8], encoding: Encoding| {
        let highlight = match encoding {
            Encoding::Utf8 => c::ts_highlighter_highlight,
            Encoding::Utf16Le => c::ts_highlighter_highlight_utf16_le,
            Encoding::Utf16Be => c::ts_highlighter_highlight_utf16_be,
        };
        unsafe {
            highlight(
                highlighter,
                html_scope.as_ptr(),
                source.as_ptr().cast::<c_char>(),
                source.len() as u32,
                buffer,
                ptr::null_mut(),
            );
        }

        let output_bytes = unsafe { c::ts_highlight_buffer_content(buffer) };
        let output_line_offsets = unsafe { c::ts_highlight_buffer_line_offsets(buffer) };
        let output_len = unsafe { c::ts_highlight_buffer_len(buffer) };
        let output_line_count = unsafe { c::ts_highlight_buffer_line_count(buffer) };

        let output_bytes = unsafe { slice::from_raw_parts(output_bytes, output_len as usize) };
        let output_line_offsets =
            unsafe { slice::from_raw_parts(output_line_offsets, output_line_count as usize) };

        let mut lines = Vec::with_capacity(output_line_count as usize);
        for i in 0..(output_line_count as usize) {
            let line_start = output_line_offsets[i] as usize;
            let line_end = output_line_offsets
                .get(i + 1)
                .map_or(output_bytes.len(), |x| *x as usize);
            lines.push(
                str::from_utf8(&output_bytes[line_start..line_end])
                    .unwrap()
                    .to_string(),
            );
        }
        lines
    };

    let expected = vec![
        "&lt;<span class=tag>script</span>&gt;\n",
        "<span class=keyword>const</span> a = <span class=function>b</span>(<span class=string>&#39;c&#39;</span>);\n",
        "c.<span class=function>d</span>();\n",
        "&lt;/<span class=tag>script</span>&gt;\n",
    ];
    let utf16_le: Vec<u8> = source.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let utf16_be: Vec<u8> = source.encode_utf16().flat_map(u16::to_be_bytes).collect();
    assert_eq!(highlight(source.as_bytes(), Encoding::Utf8), expected);
    assert_eq!(highlight(&utf16_le, Encoding::Utf16Le), expected);
    assert_eq!(highlight(&utf16_be, Encoding::Utf16Be), expected);

    unsafe {
        c::ts_highlighter_delete(highlighter);
        c::ts_highlight_buffer_delete(buffer);
    }
}

#[test]
fn test_highlighting_with_all_captures_applied() {
    let source = "fn main(a: u32, b: u32) -> { let c = a + b; }";
    let language = get_language("rust");
    let highlights_query = indoc::indoc! {"
        [
          \"fn\"
          \"let\"
        ] @keyword
        (identifier) @variable
        (function_item name: (identifier) @function)
        (parameter pattern: (identifier) @variable.parameter)
        (primitive_type) @type.builtin
        \"=\" @operator
        [ \"->\" \":\" \";\" ] @punctuation.delimiter
        [ \"{\" \"}\" \"(\" \")\" ] @punctuation.bracket
    "};
    let mut rust_highlight_reverse =
        HighlightConfiguration::new(language, "rust", highlights_query, "", "").unwrap();
    rust_highlight_reverse.configure(&HIGHLIGHT_NAMES);

    assert_eq!(
        &to_token_vector(source, &rust_highlight_reverse).unwrap(),
        &[[
            ("fn", vec!["keyword"]),
            (" ", vec![]),
            ("main", vec!["function"]),
            ("(", vec!["punctuation.bracket"]),
            ("a", vec!["variable.parameter"]),
            (":", vec!["punctuation.delimiter"]),
            (" ", vec![]),
            ("u32", vec!["type.builtin"]),
            (", ", vec![]),
            ("b", vec!["variable.parameter"]),
            (":", vec!["punctuation.delimiter"]),
            (" ", vec![]),
            ("u32", vec!["type.builtin"]),
            (")", vec!["punctuation.bracket"]),
            (" ", vec![]),
            ("->", vec!["punctuation.delimiter"]),
            (" ", vec![]),
            ("{", vec!["punctuation.bracket"]),
            (" ", vec![]),
            ("let", vec!["keyword"]),
            (" ", vec![]),
            ("c", vec!["variable"]),
            (" ", vec![]),
            ("=", vec!["operator"]),
            (" ", vec![]),
            ("a", vec!["variable"]),
            (" + ", vec![]),
            ("b", vec!["variable"]),
            (";", vec!["punctuation.delimiter"]),
            (" ", vec![]),
            ("}", vec!["punctuation.bracket"])
        ]],
    );
}

#[test]
fn test_highlighting_utf16() {
    let source = [
        "console.log(FOO_BAR, require('y'));",
        "const ü = function() {};",
        "x = ü;",
        "html`<b>${x}</b>`;",
    ]
    .join("\n");
    let utf16_le: Vec<u8> = source.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let utf16_be: Vec<u8> = source.encode_utf16().flat_map(u16::to_be_bytes).collect();

    // The UTF-8 offset of each UTF-16 code unit, to translate the offsets in UTF-16 events.
    let utf8_offsets = source
        .char_indices()
        .flat_map(|(offset, c)| std::iter::repeat_n(offset, c.len_utf16()))
        .chain([source.len()])
        .collect::<Vec<_>>();

    let mut highlighter = Highlighter::new();
    let mut events = |source_code: &[u8], encoding: Encoding| {
        highlighter
            .highlight(
                &JS_HIGHLIGHT,
                Encoded(source_code, encoding),
                None,
                None,
                &test_language_for_injection_string,
            )
            .unwrap()
            .map(|event| match event.unwrap() {
                HighlightEvent::Source { start, end } if encoding != Encoding::Utf8 => {
                    HighlightEvent::Source {
                        start: utf8_offsets[start / 2],
                        end: utf8_offsets[end / 2],
                    }
                }
                event => event,
            })
            .collect::<Vec<_>>()
    };

    let expected = events(source.as_bytes(), Encoding::Utf8);
    assert_eq!(events(&utf16_le, Encoding::Utf16Le), expected);
    assert_eq!(events(&utf16_be, Encoding::Utf16Be), expected);
}

#[test]
fn test_highlighting_utf16_surrogates() {
    let language = get_test_fixture_language("utf16_surrogate_oob");
    let query = "(supplementary) @string (surrogate) @keyword";
    let mut config =
        HighlightConfiguration::new(language, "utf16_surrogate_oob", query, "", "").unwrap();
    config.configure(&HIGHLIGHT_NAMES);
    let highlight = |name: &str| Highlight(HIGHLIGHT_NAMES.iter().position(|n| n == name).unwrap());

    // A surrogate pair, then an unpaired lead surrogate.
    let code_units = [0xD83D_u16, 0xDE00, 0xD83E];
    let utf16_le: Vec<u8> = code_units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let utf16_be: Vec<u8> = code_units.iter().flat_map(|u| u.to_be_bytes()).collect();

    let mut highlighter = Highlighter::new();
    for (source, encoding) in [(utf16_le, Encoding::Utf16Le), (utf16_be, Encoding::Utf16Be)] {
        let events = highlighter
            .highlight(&config, Encoded(&source, encoding), None, None, |_| None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            events,
            [
                HighlightEvent::HighlightStart(highlight("string")),
                HighlightEvent::Source { start: 0, end: 4 },
                HighlightEvent::HighlightEnd,
                HighlightEvent::HighlightStart(highlight("keyword")),
                HighlightEvent::Source { start: 4, end: 6 },
                HighlightEvent::HighlightEnd,
            ]
        );
    }
}

#[test]
fn test_highlighting_chunked_source() {
    for (config, text) in &sample_sources() {
        for encoding in [Encoding::Utf8, Encoding::Utf16Le] {
            let (bytes, char_len): (Vec<u8>, fn(char) -> usize) = match encoding {
                Encoding::Utf16Le => (
                    text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                    |c| 2 * c.len_utf16(),
                ),
                _ => (text.as_bytes().to_vec(), char::len_utf8),
            };
            let expected = highlight_events(config, Encoded(&bytes, encoding), None);
            for chunk_len in [1, 3, 64] {
                let bounds = chunk_bounds(text, char_len, chunk_len);
                let source = ChunkedSource {
                    bytes: &bytes,
                    bounds: &bounds,
                };
                assert_eq!(
                    highlight_events(config, Encoded(source, encoding), None),
                    expected,
                    "{encoding:?}, chunks of {chunk_len}"
                );
            }
        }
    }
}

#[test]
fn test_highlighting_existing_tree() {
    let mut parser = Parser::new();
    for (config, text) in &sample_sources() {
        parser.set_language(&config.language).unwrap();
        let tree = parser.parse(text, None).unwrap();
        assert_eq!(
            highlight_events(config, text.as_bytes(), Some(&tree)),
            highlight_events(config, text.as_bytes(), None),
        );

        let code_units: Vec<u16> = text.encode_utf16().map(u16::to_le).collect();
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let source = Encoded(&bytes, Encoding::Utf16Le);
        let tree = parser.parse_utf16_le(&code_units, None).unwrap();
        assert_eq!(
            highlight_events(config, source, Some(&tree)),
            highlight_events(config, source, None),
        );
    }

    parser.set_language(&RUST_HIGHLIGHT.language).unwrap();
    let tree = parser.parse("x", None).unwrap();
    let mut highlighter = Highlighter::new();
    let result = highlighter.highlight(&JS_HIGHLIGHT, "x", Some(&tree), None, |_| None);
    assert_eq!(result.err(), Some(Error::LanguageMismatch));
}

#[test]
fn test_highlighting_existing_tree_with_included_ranges() {
    // The tree leaves out `<i>`, so the injected HTML must leave it out too.
    let source = "html`<b><i></b>`;";
    let gap = source.find("<i>").unwrap();
    let range = |start: usize, end: usize| tree_sitter::Range {
        start_byte: start,
        end_byte: end,
        start_point: Point::new(0, start),
        end_point: Point::new(0, end),
    };
    let mut parser = Parser::new();
    parser.set_language(&JS_HIGHLIGHT.language).unwrap();
    parser
        .set_included_ranges(&[range(0, gap), range(gap + 3, source.len())])
        .unwrap();
    let tree = parser.parse(source, None).unwrap();

    assert_eq!(
        to_token_vector_with_tree(source, &JS_HIGHLIGHT, Some(&tree)).unwrap(),
        [vec![
            ("html", vec!["function"]),
            ("`", vec!["string"]),
            ("<", vec!["string", "punctuation.bracket"]),
            ("b", vec!["string", "tag"]),
            (">", vec!["string", "punctuation.bracket"]),
            ("<i>", vec!["string"]),
            ("</", vec!["string", "punctuation.bracket"]),
            ("b", vec!["string", "tag"]),
            (">", vec!["string", "punctuation.bracket"]),
            ("`", vec!["string"]),
            (";", vec!["punctuation.delimiter"]),
        ]]
    );
}

/// Sources with injections, combined injections, local variables and non-ASCII text.
fn sample_sources() -> [(&'static HighlightConfiguration, String); 4] {
    let example = |language: &str, file: &str| {
        let path = get_language_queries_path(language)
            .parent()
            .unwrap()
            .join("examples");
        fs::read_to_string(path.join(file)).unwrap()
    };
    let snippet = [
        "console.log(FOO_BAR, require('y'));",
        "const ü = function() {};",
        "x = ü; // 😀",
        "html`<b>${x}</b>`;",
    ]
    .join("\n");
    [
        (&*JS_HIGHLIGHT, example("javascript", "jquery.js")),
        (&*RUST_HIGHLIGHT, example("rust", "weird-exprs.rs")),
        (
            &*EJS_HIGHLIGHT,
            "<div><% foo() %></div><script> bar() </script>".to_string(),
        ),
        (&*JS_HIGHLIGHT, snippet),
    ]
}

fn highlight_events(
    config: &HighlightConfiguration,
    source: impl HighlightSource,
    tree: Option<&Tree>,
) -> Vec<HighlightEvent> {
    Highlighter::new()
        .highlight(
            config,
            source,
            tree,
            None,
            &test_language_for_injection_string,
        )
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Text split into chunks like a rope's, each ending at a character boundary.
#[derive(Clone, Copy)]
struct ChunkedSource<'a> {
    bytes: &'a [u8],
    // The start of each chunk, then the end of the text.
    bounds: &'a [usize],
}

impl<'a> HighlightSource for ChunkedSource<'a> {
    type Chunk = &'a [u8];
    type Chunks = std::vec::IntoIter<&'a [u8]>;

    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn chunk_at(&self, byte_offset: usize) -> &'a [u8] {
        if byte_offset >= self.bytes.len() {
            return &[];
        }
        let i = self.bounds.partition_point(|&bound| bound <= byte_offset);
        &self.bytes[byte_offset..self.bounds[i]]
    }

    fn chunks(&self, range: Range<usize>) -> Self::Chunks {
        let mut chunks = Vec::new();
        let mut start = range.start;
        while start < range.end {
            let end = (start + self.chunk_at(start).len()).min(range.end);
            chunks.push(&self.bytes[start..end]);
            start = end;
        }
        chunks.into_iter()
    }
}

/// Chunk boundaries for `text`, at least `chunk_len` bytes apart, where `char_len` gives each
/// character's encoded length.
fn chunk_bounds(text: &str, char_len: fn(char) -> usize, chunk_len: usize) -> Vec<usize> {
    let mut bounds = vec![0];
    let mut end = 0;
    for c in text.chars() {
        end += char_len(c);
        if end - bounds.last().unwrap() >= chunk_len {
            bounds.push(end);
        }
    }
    if *bounds.last().unwrap() < end {
        bounds.push(end);
    }
    bounds
}

#[test]
fn test_decode_utf8_lossy() {
    use tree_sitter::LossyUtf8;

    let parts = LossyUtf8::new(b"hi").collect::<Vec<_>>();
    assert_eq!(parts, vec!["hi"]);

    let parts = LossyUtf8::new(b"hi\xc0\xc1bye").collect::<Vec<_>>();
    assert_eq!(parts, vec!["hi", "\u{fffd}", "\u{fffd}", "bye"]);

    let parts = LossyUtf8::new(b"\xc0\xc1bye").collect::<Vec<_>>();
    assert_eq!(parts, vec!["\u{fffd}", "\u{fffd}", "bye"]);

    let parts = LossyUtf8::new(b"hello\xc0\xc1").collect::<Vec<_>>();
    assert_eq!(parts, vec!["hello", "\u{fffd}", "\u{fffd}"]);
}

fn c_string(s: &str) -> CString {
    CString::new(s.as_bytes().to_vec()).unwrap()
}

fn test_language_for_injection_string<'a>(string: &str) -> Option<&'a HighlightConfiguration> {
    match string {
        "javascript" => Some(&JS_HIGHLIGHT),
        "html" => Some(&HTML_HIGHLIGHT),
        "rust" => Some(&RUST_HIGHLIGHT),
        "jsdoc" => Some(&JSDOC_HIGHLIGHT),
        _ => None,
    }
}

fn to_html<'a>(
    src: &'a str,
    language_config: &'a HighlightConfiguration,
) -> Result<Vec<String>, Error> {
    let src = src.as_bytes();
    let mut renderer = HtmlRenderer::new();
    let mut highlighter = Highlighter::new();
    let events = highlighter.highlight(
        language_config,
        src,
        None,
        None,
        &test_language_for_injection_string,
    )?;

    renderer.set_carriage_return_highlight(
        HIGHLIGHT_NAMES
            .iter()
            .position(|s| s == "carriage-return")
            .map(Highlight),
    );
    renderer
        .render(events, src, &|highlight, output| {
            output.extend(HTML_ATTRS[highlight.0].as_bytes());
        })
        .unwrap();
    Ok(renderer
        .lines()
        .map(std::string::ToString::to_string)
        .collect())
}

type Tokens<'a> = Vec<Vec<(&'a str, Vec<&'static str>)>>;

fn to_token_vector<'a>(
    src: &'a str,
    language_config: &'a HighlightConfiguration,
) -> Result<Tokens<'a>, Error> {
    to_token_vector_with_tree(src, language_config, None)
}

fn to_token_vector_with_tree<'a>(
    src: &'a str,
    language_config: &'a HighlightConfiguration,
    tree: Option<&Tree>,
) -> Result<Tokens<'a>, Error> {
    let src = src.as_bytes();
    let mut highlighter = Highlighter::new();
    let mut lines = Vec::new();
    let mut highlights = Vec::new();
    let mut line = Vec::new();
    let events = highlighter.highlight(
        language_config,
        src,
        tree,
        None,
        &test_language_for_injection_string,
    )?;
    for event in events {
        match event? {
            HighlightEvent::HighlightStart(s) => highlights.push(HIGHLIGHT_NAMES[s.0].as_str()),
            HighlightEvent::HighlightEnd => {
                highlights.pop();
            }
            HighlightEvent::Source { start, end } => {
                let s = str::from_utf8(&src[start..end]).unwrap();
                for (i, l) in s.split('\n').enumerate() {
                    let l = l.trim_end_matches('\r');
                    if i > 0 {
                        lines.push(std::mem::take(&mut line));
                    }
                    if !l.is_empty() {
                        line.push((l, highlights.clone()));
                    }
                }
            }
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    Ok(lines)
}
