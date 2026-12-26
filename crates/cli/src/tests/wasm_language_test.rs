use std::{fs, sync::mpsc};

use streaming_iterator::StreamingIterator;
use tree_sitter::{
    Language, LogType, Parser, Query, QueryCursor, WasmError, WasmErrorKind, WasmStore,
};

use crate::tests::helpers::{
    allocations,
    fixtures::{ENGINE, WASM_DIR, get_language, get_test_fixture_language_wasm},
};

fn assert_language_eq(wasm: &Language, native: &Language) {
    assert_eq!(wasm.abi_version(), native.abi_version(), "ABI version");
    assert_eq!(wasm.name(), native.name(), "language name");
    let metadata = |language: &Language| {
        language
            .metadata()
            .map(|m| (m.major_version, m.minor_version, m.patch_version))
    };
    assert_eq!(metadata(wasm), metadata(native), "language metadata");
    assert_eq!(
        wasm.node_kind_count(),
        native.node_kind_count(),
        "node kind count"
    );
    assert_eq!(
        wasm.parse_state_count(),
        native.parse_state_count(),
        "parse state count"
    );
    assert_eq!(wasm.field_count(), native.field_count(), "field count");

    for symbol in 0..native.node_kind_count() {
        let symbol = symbol as u16;
        assert_eq!(
            (
                wasm.node_kind_for_id(symbol),
                wasm.node_kind_is_named(symbol),
                wasm.node_kind_is_visible(symbol),
                wasm.node_kind_is_supertype(symbol),
            ),
            (
                native.node_kind_for_id(symbol),
                native.node_kind_is_named(symbol),
                native.node_kind_is_visible(symbol),
                native.node_kind_is_supertype(symbol),
            ),
            "node kind {symbol}",
        );
        let name = native.node_kind_for_id(symbol).unwrap();
        for named in [false, true] {
            assert_eq!(
                wasm.id_for_node_kind(name, named),
                native.id_for_node_kind(name, named),
                "symbol lookup for {name:?}, named={named}",
            );
        }
    }

    for field in 0..=native.field_count() {
        let field = field as u16;
        let name = native.field_name_for_id(field);
        assert_eq!(wasm.field_name_for_id(field), name, "field {field}");
        if let Some(name) = name {
            assert_eq!(
                wasm.field_id_for_name(name),
                native.field_id_for_name(name),
                "field lookup for {name:?}"
            );
        }
    }

    assert_eq!(wasm.supertypes(), native.supertypes(), "supertypes");
    for &supertype in native.supertypes() {
        assert_eq!(
            wasm.subtypes_for_supertype(supertype),
            native.subtypes_for_supertype(supertype),
            "subtypes for {:?}",
            native.node_kind_for_id(supertype),
        );
    }
}

#[test]
fn test_wasm_stdlib_symbols() {
    let symbols = tree_sitter::wasm_stdlib_symbols().collect::<Vec<_>>();
    assert_eq!(
        symbols,
        {
            let mut symbols = symbols.clone();
            symbols.sort_unstable();
            symbols
        },
        "symbols aren't sorted"
    );

    assert!(symbols.contains(&"malloc"));
    assert!(symbols.contains(&"free"));
    assert!(symbols.contains(&"memset"));
    assert!(symbols.contains(&"memcpy"));
}

#[test]
fn test_load_wasm_ruby_language() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-ruby.wasm")).unwrap();
        let wasm_language = store.load_language("ruby", &wasm).unwrap();
        let native_language = get_language("ruby");
        assert_language_eq(&wasm_language, &native_language);
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&wasm_language).unwrap();
        let tree = parser.parse("class A; end", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(program (class name: (constant)))"
        );
    });
}

#[test]
fn test_load_wasm_html_language() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-html.wasm")).unwrap();
        let wasm_language = store.load_language("html", &wasm).unwrap();
        let native_language = get_language("html");
        assert_language_eq(&wasm_language, &native_language);
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&wasm_language).unwrap();
        let tree = parser
            .parse("<div><span></span><p></p></div>", None)
            .unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(document (element (start_tag (tag_name)) (element (start_tag (tag_name)) (end_tag (tag_name))) (element (start_tag (tag_name)) (end_tag (tag_name))) (end_tag (tag_name))))"
        );
    });
}

#[test]
fn test_load_wasm_rust_language() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-rust.wasm")).unwrap();
        let wasm_language = store.load_language("rust", &wasm).unwrap();
        let native_language = get_language("rust");
        assert_language_eq(&wasm_language, &native_language);
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&wasm_language).unwrap();
        let tree = parser.parse("fn main() {}", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(source_file (function_item name: (identifier) parameters: (parameters) body: (block)))"
        );
    });
}

#[test]
fn test_load_wasm_javascript_language() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-javascript.wasm")).unwrap();
        let wasm_language = store.load_language("javascript", &wasm).unwrap();
        let native_language = get_language("javascript");
        assert_language_eq(&wasm_language, &native_language);
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&wasm_language).unwrap();
        let tree = parser.parse("const a = b\nconst c = d", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(program (lexical_declaration (variable_declarator name: (identifier) value: (identifier))) (lexical_declaration (variable_declarator name: (identifier) value: (identifier))))"
        );
    });
}

#[test]
fn test_load_wasm_python_language() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-python.wasm")).unwrap();
        let wasm_language = store.load_language("python", &wasm).unwrap();
        let native_language = get_language("python");
        assert_language_eq(&wasm_language, &native_language);
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&wasm_language).unwrap();
        let tree = parser.parse("a = b\nc = d", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(module (expression_statement (assignment left: (identifier) right: (identifier))) (expression_statement (assignment left: (identifier) right: (identifier))))"
        );
    });
}

#[test]
fn test_load_fixture_language_wasm() {
    allocations::record(|| {
        let store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let language = get_test_fixture_language_wasm("epsilon_external_tokens");
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&language).unwrap();
        let tree = parser.parse("hello", None).unwrap();
        assert_eq!(tree.root_node().to_sexp(false), "(document (zero_width))");
    });
}

#[test]
fn test_wasm_scanner_logging() {
    allocations::record(|| {
        let mut parser = Parser::new();
        parser
            .set_wasm_store(WasmStore::new(&ENGINE).unwrap())
            .unwrap();
        parser
            .set_language(&get_test_fixture_language_wasm("external_tokens"))
            .unwrap();
        let source = "x + %(sup (external) scanner?)";

        // The scanner calls `lexer->log` whether or not a logger is set.
        let tree = parser.parse(source, None).unwrap();
        assert!(!tree.root_node().has_error());

        let (sender, receiver) = mpsc::channel();
        parser.set_logger(Some(Box::new(move |log_type, message| {
            if log_type == LogType::Lex
                && (message == "failed to format log message"
                    || message.starts_with("Found a percent string")
                    || message.starts_with("Lengths:"))
            {
                sender.send(message.to_owned()).unwrap();
            }
        })));

        // Messages that can't be formatted are logged as placeholders, without
        // failing the parse.
        let logged_tree = parser.parse(source, None).unwrap();
        assert_eq!(
            logged_tree.root_node().to_sexp(),
            tree.root_node().to_sexp()
        );
        assert_eq!(
            receiver.try_iter().collect::<Vec<_>>(),
            [
                "failed to format log message",
                "failed to format log message",
                "Found a percent string delimited by '(' and ')'",
                "Lengths: -1 2 -3 -17179869184 5, widths: [7   ] [ab]",
            ]
        );
    });
}

#[test]
fn test_wasm_realloc_smaller_size() {
    allocations::record(|| {
        let store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let language = get_test_fixture_language_wasm("wasm_realloc_overflow_heap");
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&language).unwrap();
        let tree = parser.parse("hello", None).unwrap();
        assert_eq!(tree.root_node().to_sexp(false), "(document (zero_width))");
    });
}

#[test]
fn test_wasm_realloc_clobber_region() {
    allocations::record(|| {
        let store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let language = get_test_fixture_language_wasm("wasm_realloc_clobber_region");
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&language).unwrap();
        let tree = parser.parse("hello", None).unwrap();
        assert_eq!(tree.root_node().to_sexp(false), "(document (zero_width))");
    });
}

#[test]
fn test_load_multiple_wasm_languages() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();

        let wasm_cpp = fs::read(WASM_DIR.join("tree-sitter-cpp.wasm")).unwrap();
        let wasm_rs = fs::read(WASM_DIR.join("tree-sitter-rust.wasm")).unwrap();
        let wasm_rb = fs::read(WASM_DIR.join("tree-sitter-ruby.wasm")).unwrap();
        let wasm_typescript = fs::read(WASM_DIR.join("tree-sitter-typescript.wasm")).unwrap();

        let language_rust = store.load_language("rust", &wasm_rs).unwrap();
        let language_cpp = store.load_language("cpp", &wasm_cpp).unwrap();
        let language_ruby = store.load_language("ruby", &wasm_rb).unwrap();
        let language_typescript = store.load_language("typescript", &wasm_typescript).unwrap();
        parser.set_wasm_store(store).unwrap();

        let mut parser2 = Parser::new();
        parser2
            .set_wasm_store(WasmStore::new(&ENGINE).unwrap())
            .unwrap();
        let mut query_cursor = QueryCursor::new();

        // First, parse with the store that originally loaded the languages.
        // Then parse with a new parser and Wasm store, so that the languages
        // are added one-by-one, in between parses.
        for mut parser in [parser, parser2] {
            for _ in 0..2 {
                let query_rust = Query::new(&language_rust, "(const_item) @foo").unwrap();
                let query_typescript =
                    Query::new(&language_typescript, "(class_declaration) @foo").unwrap();

                parser.set_language(&language_cpp).unwrap();
                let tree = parser.parse("A<B> c = d();", None).unwrap();
                assert_eq!(
                    tree.root_node().to_sexp(false),
                    "(translation_unit (declaration type: (template_type name: (type_identifier) arguments: (template_argument_list (type_descriptor type: (type_identifier)))) declarator: (init_declarator declarator: (identifier) value: (call_expression function: (identifier) arguments: (argument_list)))))"
                );

                parser.set_language(&language_rust).unwrap();
                let source = "const A: B = c();";
                let tree = parser.parse(source, None).unwrap();
                assert_eq!(
                    tree.root_node().to_sexp(false),
                    "(source_file (const_item name: (identifier) type: (type_identifier) value: (call_expression function: (identifier) arguments: (arguments))))"
                );
                assert_eq!(
                    query_cursor
                        .matches(&query_rust, tree.root_node(), source.as_bytes())
                        .count(),
                    1
                );

                parser.set_language(&language_ruby).unwrap();
                let tree = parser.parse("class A; end", None).unwrap();
                assert_eq!(
                    tree.root_node().to_sexp(false),
                    "(program (class name: (constant)))"
                );

                parser.set_language(&language_typescript).unwrap();
                let tree = parser.parse("class A {}", None).unwrap();
                assert_eq!(
                    tree.root_node().to_sexp(false),
                    "(program (class_declaration name: (type_identifier) body: (class_body)))"
                );
                assert_eq!(
                    query_cursor
                        .matches(&query_typescript, tree.root_node(), source.as_bytes())
                        .count(),
                    1
                );
            }
        }
    });
}

#[test]
fn test_load_and_reload_wasm_language() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();

        let wasm_rust = fs::read(WASM_DIR.join("tree-sitter-rust.wasm")).unwrap();
        let wasm_typescript = fs::read(WASM_DIR.join("tree-sitter-typescript.wasm")).unwrap();

        let language_rust = store.load_language("rust", &wasm_rust).unwrap();
        let language_typescript = store.load_language("typescript", &wasm_typescript).unwrap();
        assert_eq!(store.language_count(), 2);

        // When a language is dropped, stores can release their instances of that language.
        drop(language_rust);
        assert_eq!(store.language_count(), 1);

        let language_rust = store.load_language("rust", &wasm_rust).unwrap();
        assert_eq!(store.language_count(), 2);

        drop(language_rust);
        drop(language_typescript);
        assert_eq!(store.language_count(), 0);
    });
}

#[test]
fn test_reset_wasm_store() {
    allocations::record(|| {
        let mut language_store = WasmStore::new(&ENGINE).unwrap();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-rust.wasm")).unwrap();
        let language = language_store.load_language("rust", &wasm).unwrap();

        let mut parser = Parser::new();
        let parser_store = WasmStore::new(&ENGINE).unwrap();
        parser.set_wasm_store(parser_store).unwrap();
        parser.set_language(&language).unwrap();
        let tree = parser.parse("fn main() {}", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(source_file (function_item name: (identifier) parameters: (parameters) body: (block)))"
        );

        let parser_store = WasmStore::new(&ENGINE).unwrap();
        parser.set_wasm_store(parser_store).unwrap();
        let tree = parser.parse("fn main() {}", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(source_file (function_item name: (identifier) parameters: (parameters) body: (block)))"
        );
    });
}

#[test]
fn test_load_wasm_errors() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-rust.wasm")).unwrap();

        let bad_wasm = &wasm[1..];
        assert_eq!(
            store.load_language("rust", bad_wasm).unwrap_err(),
            WasmError {
                kind: WasmErrorKind::Parse,
                message: "failed to parse dylink section of Wasm module".into(),
            }
        );

        assert_eq!(
            store.load_language("not_rust", &wasm).unwrap_err(),
            WasmError {
                kind: WasmErrorKind::Instantiate,
                message: "module did not contain language function: tree_sitter_not_rust".into(),
            }
        );

        let mut bad_wasm = wasm.clone();
        bad_wasm[300..500].iter_mut().for_each(|b| *b = 0);
        assert_eq!(
            store.load_language("rust", &bad_wasm).unwrap_err().kind,
            WasmErrorKind::Compile,
        );
    });
}

#[test]
fn test_load_wasm_language_with_reserved_words() {
    // This test exercises a grammar with multiple reserved word sets loaded via WASM.
    allocations::record(|| {
        let store = WasmStore::new(&ENGINE).unwrap();
        let language = get_test_fixture_language_wasm("reserved_words");

        let mut parser = Parser::new();
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&language).unwrap();

        // "if" and "while" are globally reserved, so using them as identifiers
        // should produce an error recovery.
        let tree = parser
            .parse("var a =\n\nif (something) {\n  c();\n}", None)
            .unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            concat!(
                "(program ",
                "(ERROR (identifier)) ",
                "(if_statement (parenthesized_expression (identifier)) ",
                "(block (expression_statement (call_expression (identifier))))))",
            )
        );

        // "if" and "while" are NOT reserved in the 'property' context, so they
        // can appear as object keys without error.
        let tree = parser
            .parse("var x = {\n  if: a,\n  while: b,\n};", None)
            .unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            concat!(
                "(program (var_declaration (identifier) (object ",
                "(pair (identifier) (identifier)) (pair (identifier) (identifier)))))"
            )
        );

        // "var" IS reserved in the 'property' context, so using it as a property
        // key triggers error recovery.
        let tree = parser.parse("var x = {\nvar y = z;", None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(program (ERROR (identifier)) (var_declaration (identifier) (identifier)))"
        );
    });
}

#[test]
fn test_wasm_oom() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let mut parser = Parser::new();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-html.wasm")).unwrap();
        let language = store.load_language("html", &wasm).unwrap();
        parser.set_wasm_store(store).unwrap();
        parser.set_language(&language).unwrap();

        let tag_name = "a-b".repeat(2 * 1024 * 1024);
        let code = format!("<{tag_name}>hello world</{tag_name}>");
        assert!(parser.parse(&code, None).is_none());

        let tag_name = "a-b".repeat(20);
        let code = format!("<{tag_name}>hello world</{tag_name}>");
        parser.set_language(&language).unwrap();
        let tree = parser.parse(&code, None).unwrap();
        assert_eq!(
            tree.root_node().to_sexp(false),
            "(document (element (start_tag (tag_name)) (text) (end_tag (tag_name))))"
        );
    });
}

#[test]
fn test_lookahead_iterator_outlives_wasm_language() {
    allocations::record(|| {
        let mut store = WasmStore::new(&ENGINE).unwrap();
        let wasm = fs::read(WASM_DIR.join("tree-sitter-ruby.wasm")).unwrap();
        let language = store.load_language("ruby", &wasm).unwrap();

        let mut lookahead = language.lookahead_iterator(0).unwrap();
        drop(language);

        // The iterator retains the language, so the names are still live.
        assert!(lookahead.iter_names().count() > 0);
    });
}
