use std::{
    fs,
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    str::FromStr as _,
};

use anyhow::{Context, Result, anyhow};
use heck::{ToKebabCase, ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use log::info;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tree_sitter_generate::write_file;
use tree_sitter_loader::{
    Author, Bindings, DEFAULT_HIGHLIGHTS_QUERY_FILE_NAME, DEFAULT_INJECTIONS_QUERY_FILE_NAME,
    DEFAULT_LOCALS_QUERY_FILE_NAME, DEFAULT_TAGS_QUERY_FILE_NAME, Grammar, Links, Metadata,
    PathsJSON, TreeSitterJSON,
};

const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");
const CLI_VERSION_PLACEHOLDER: &str = "CLI_VERSION";

const ABI_VERSION_MAX: usize = tree_sitter::LANGUAGE_VERSION;
const ABI_VERSION_MAX_PLACEHOLDER: &str = "ABI_VERSION_MAX";

const PARSER_NAME_PLACEHOLDER: &str = "PARSER_NAME";
const CAMEL_PARSER_NAME_PLACEHOLDER: &str = "CAMEL_PARSER_NAME";
const TITLE_PARSER_NAME_PLACEHOLDER: &str = "TITLE_PARSER_NAME";
const UPPER_PARSER_NAME_PLACEHOLDER: &str = "UPPER_PARSER_NAME";
const LOWER_PARSER_NAME_PLACEHOLDER: &str = "LOWER_PARSER_NAME";
const KEBAB_PARSER_NAME_PLACEHOLDER: &str = "KEBAB_PARSER_NAME";
const PARSER_CLASS_NAME_PLACEHOLDER: &str = "PARSER_CLASS_NAME";

const PARSER_DESCRIPTION_PLACEHOLDER: &str = "PARSER_DESCRIPTION";
const PARSER_LICENSE_PLACEHOLDER: &str = "PARSER_LICENSE";
const PARSER_NS_PLACEHOLDER: &str = "PARSER_NS";
const PARSER_NS_CLEANED_PLACEHOLDER: &str = "PARSER_NS_CLEANED";
const PARSER_URL_PLACEHOLDER: &str = "PARSER_URL";
const PARSER_URL_STRIPPED_PLACEHOLDER: &str = "PARSER_URL_STRIPPED";
const PARSER_VERSION_PLACEHOLDER: &str = "PARSER_VERSION";
const PARSER_FINGERPRINT_PLACEHOLDER: &str = "PARSER_FINGERPRINT";

const AUTHOR_NAME_PLACEHOLDER: &str = "PARSER_AUTHOR_NAME";
const AUTHOR_EMAIL_PLACEHOLDER: &str = "PARSER_AUTHOR_EMAIL";
const AUTHOR_URL_PLACEHOLDER: &str = "PARSER_AUTHOR_URL";

const AUTHOR_BLOCK_JS: &str = "\n  \"author\": {";
const AUTHOR_NAME_PLACEHOLDER_JS: &str = "\n    \"name\": \"PARSER_AUTHOR_NAME\",";
const AUTHOR_EMAIL_PLACEHOLDER_JS: &str = ",\n    \"email\": \"PARSER_AUTHOR_EMAIL\"";
const AUTHOR_URL_PLACEHOLDER_JS: &str = ",\n    \"url\": \"PARSER_AUTHOR_URL\"";

const AUTHOR_BLOCK_PY: &str = "\nauthors = [{";
const AUTHOR_NAME_PLACEHOLDER_PY: &str = "name = \"PARSER_AUTHOR_NAME\"";
const AUTHOR_EMAIL_PLACEHOLDER_PY: &str = ", email = \"PARSER_AUTHOR_EMAIL\"";

const AUTHOR_BLOCK_RS: &str = "\nauthors = [";
const AUTHOR_NAME_PLACEHOLDER_RS: &str = "PARSER_AUTHOR_NAME";
const AUTHOR_EMAIL_PLACEHOLDER_RS: &str = " PARSER_AUTHOR_EMAIL";

const AUTHOR_BLOCK_JAVA: &str = "\n    <developer>";
const AUTHOR_NAME_PLACEHOLDER_JAVA: &str = "\n      <name>PARSER_AUTHOR_NAME</name>";
const AUTHOR_EMAIL_PLACEHOLDER_JAVA: &str = "\n      <email>PARSER_AUTHOR_EMAIL</email>";
const AUTHOR_URL_PLACEHOLDER_JAVA: &str = "\n      <url>PARSER_AUTHOR_URL</url>";

const AUTHOR_BLOCK_GRAMMAR: &str = "\n * @author ";
const AUTHOR_NAME_PLACEHOLDER_GRAMMAR: &str = "PARSER_AUTHOR_NAME";
const AUTHOR_EMAIL_PLACEHOLDER_GRAMMAR: &str = " PARSER_AUTHOR_EMAIL";

const FUNDING_URL_PLACEHOLDER: &str = "FUNDING_URL";

const HIGHLIGHTS_QUERY_PATH_PLACEHOLDER: &str = "HIGHLIGHTS_QUERY_PATH";
const INJECTIONS_QUERY_PATH_PLACEHOLDER: &str = "INJECTIONS_QUERY_PATH";
const LOCALS_QUERY_PATH_PLACEHOLDER: &str = "LOCALS_QUERY_PATH";
const TAGS_QUERY_PATH_PLACEHOLDER: &str = "TAGS_QUERY_PATH";

const GRAMMAR_JS_TEMPLATE: &str = include_str!("./templates/grammar.js");
const PACKAGE_JSON_TEMPLATE: &str = include_str!("./templates/package.json");
const GITIGNORE_TEMPLATE: &str = include_str!("./templates/gitignore");
const GITATTRIBUTES_TEMPLATE: &str = include_str!("./templates/gitattributes");
const EDITORCONFIG_TEMPLATE: &str = include_str!("./templates/.editorconfig");

const RUST_BINDING_VERSION: &str = env!("CARGO_PKG_VERSION");
const RUST_BINDING_VERSION_PLACEHOLDER: &str = "RUST_BINDING_VERSION";

const LIB_RS_TEMPLATE: &str = include_str!("./templates/lib.rs");
const BUILD_RS_TEMPLATE: &str = include_str!("./templates/build.rs");
const CARGO_TOML_TEMPLATE: &str = include_str!("./templates/_cargo.toml");

const INDEX_JS_TEMPLATE: &str = include_str!("./templates/index.js");
const INDEX_D_TS_TEMPLATE: &str = include_str!("./templates/index.d.ts");
const JS_BINDING_CC_TEMPLATE: &str = include_str!("./templates/js-binding.cc");
const BINDING_GYP_TEMPLATE: &str = include_str!("./templates/binding.gyp");
const BINDING_TEST_JS_TEMPLATE: &str = include_str!("./templates/binding_test.js");

const MAKEFILE_TEMPLATE: &str = include_str!("./templates/makefile");
const CMAKELISTS_TXT_TEMPLATE: &str = include_str!("./templates/cmakelists.cmake");
const PARSER_NAME_H_TEMPLATE: &str = include_str!("./templates/PARSER_NAME.h");
const PARSER_NAME_PC_IN_TEMPLATE: &str = include_str!("./templates/PARSER_NAME.pc.in");

const GO_MOD_TEMPLATE: &str = include_str!("./templates/go.mod");
const BINDING_GO_TEMPLATE: &str = include_str!("./templates/binding.go");
const BINDING_TEST_GO_TEMPLATE: &str = include_str!("./templates/binding_test.go");

const SETUP_PY_TEMPLATE: &str = include_str!("./templates/setup.py");
const INIT_PY_TEMPLATE: &str = include_str!("./templates/__init__.py");
const INIT_PYI_TEMPLATE: &str = include_str!("./templates/__init__.pyi");
const PYPROJECT_TOML_TEMPLATE: &str = include_str!("./templates/pyproject.toml");
const PY_BINDING_C_TEMPLATE: &str = include_str!("./templates/py-binding.c");
const TEST_BINDING_PY_TEMPLATE: &str = include_str!("./templates/test_binding.py");

const PACKAGE_SWIFT_TEMPLATE: &str = include_str!("./templates/package.swift");
const TESTS_SWIFT_TEMPLATE: &str = include_str!("./templates/tests.swift");

const POM_XML_TEMPLATE: &str = include_str!("./templates/pom.xml");
const BINDING_JAVA_TEMPLATE: &str = include_str!("./templates/binding.java");
const TEST_JAVA_TEMPLATE: &str = include_str!("./templates/test.java");

const BUILD_ZIG_TEMPLATE: &str = include_str!("./templates/build.zig");
const BUILD_ZIG_ZON_TEMPLATE: &str = include_str!("./templates/build.zig.zon");
const ROOT_ZIG_TEMPLATE: &str = include_str!("./templates/root.zig");
const TEST_ZIG_TEMPLATE: &str = include_str!("./templates/test.zig");

pub const TREE_SITTER_JSON_SCHEMA: &str =
    "https://tree-sitter.github.io/tree-sitter/assets/schemas/config.schema.json";

#[derive(Serialize, Deserialize, Clone)]
pub struct JsonConfigOpts {
    pub name: String,
    pub camelcase: String,
    pub title: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub funding: Option<String>,
    pub scope: String,
    pub file_types: Vec<String>,
    pub version: Version,
    pub license: String,
    pub author: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub namespace: Option<String>,
    pub bindings: Bindings,
}

impl JsonConfigOpts {
    #[must_use]
    pub fn to_tree_sitter_json(self) -> TreeSitterJSON {
        let injection_regex = format!("^{}$", self.name);
        let class_name = format!("TreeSitter{}", self.name.to_upper_camel_case());
        let repository = self
            .repository
            .unwrap_or_else(|| format!("https://github.com/tree-sitter/tree-sitter-{}", self.name));
        TreeSitterJSON {
            schema: Some(TREE_SITTER_JSON_SCHEMA.to_string()),
            grammars: vec![Grammar {
                name: self.name,
                camelcase: Some(self.camelcase),
                title: Some(self.title),
                scope: self.scope,
                path: None,
                external_files: PathsJSON::Empty,
                file_types: Some(self.file_types),
                highlights: PathsJSON::Empty,
                injections: PathsJSON::Empty,
                locals: PathsJSON::Empty,
                tags: PathsJSON::Empty,
                injection_regex: Some(injection_regex),
                first_line_regex: None,
                content_regex: None,
                class_name: Some(class_name),
            }],
            metadata: Metadata {
                version: self.version,
                license: Some(self.license),
                description: Some(self.description),
                authors: Some(vec![Author {
                    name: self.author,
                    email: self.email,
                    url: self.url,
                }]),
                links: Some(Links {
                    repository,
                    funding: self.funding,
                }),
                namespace: self.namespace,
            },
            bindings: self.bindings,
        }
    }
}

impl Default for JsonConfigOpts {
    fn default() -> Self {
        Self {
            name: String::new(),
            camelcase: String::new(),
            title: String::new(),
            description: String::new(),
            repository: None,
            funding: None,
            scope: String::new(),
            file_types: vec![],
            version: Version::from_str("0.1.0").unwrap(),
            license: String::new(),
            author: String::new(),
            email: None,
            url: None,
            namespace: None,
            bindings: Bindings::default(),
        }
    }
}

struct GenerateOpts<'a> {
    author_name: Option<&'a str>,
    author_email: Option<&'a str>,
    author_url: Option<&'a str>,
    license: Option<&'a str>,
    description: Option<&'a str>,
    repository: Option<&'a str>,
    funding: Option<&'a str>,
    version: &'a Version,
    camel_parser_name: &'a str,
    title_parser_name: &'a str,
    class_name: &'a str,
    highlights_query_path: &'a str,
    injections_query_path: &'a str,
    locals_query_path: &'a str,
    tags_query_path: &'a str,
    namespace: Option<&'a str>,
}

struct InitContext<'a> {
    repo_path: &'a Path,
    language_name: &'a str,
    dashed_language_name: String,
    allow_update: bool,
    has_multiple_language_configs: bool,
}

pub fn generate_grammar_files(
    repo_path: &Path,
    language_name: &str,
    allow_update: bool,
    opts: Option<&JsonConfigOpts>,
) -> Result<()> {
    let dashed_language_name = language_name.to_kebab_case();

    let tree_sitter_config = missing_path_else(
        repo_path.join("tree-sitter.json"),
        true,
        |path| {
            // invariant: opts is always Some when `tree-sitter.json` doesn't exist
            let Some(opts) = opts else { unreachable!() };

            let tree_sitter_json = opts.clone().to_tree_sitter_json();
            write_file(path, serde_json::to_string_pretty(&tree_sitter_json)?)?;
            Ok(())
        },
        |path| {
            // updating the config, if needed
            if let Some(opts) = opts {
                let tree_sitter_json = opts.clone().to_tree_sitter_json();
                write_file(path, serde_json::to_string_pretty(&tree_sitter_json)?)?;
            }
            Ok(())
        },
    )?;

    let mut tree_sitter_config = serde_json::from_str::<TreeSitterJSON>(
        &fs::read_to_string(tree_sitter_config.as_path())
            .with_context(|| "Failed to read tree-sitter.json")?,
    )?;

    let camel_name = tree_sitter_config.grammars[0]
        .camelcase
        .take()
        .unwrap_or_else(|| language_name.to_upper_camel_case());
    let title_name = tree_sitter_config.grammars[0]
        .title
        .take()
        .unwrap_or_else(|| language_name.to_upper_camel_case());
    let class_name = tree_sitter_config.grammars[0]
        .class_name
        .take()
        .unwrap_or_else(|| format!("TreeSitter{}", language_name.to_upper_camel_case()));

    let authors = tree_sitter_config.metadata.authors.as_ref();

    let default_highlights_path = Path::new("queries").join(DEFAULT_HIGHLIGHTS_QUERY_FILE_NAME);
    let default_injections_path = Path::new("queries").join(DEFAULT_INJECTIONS_QUERY_FILE_NAME);
    let default_locals_path = Path::new("queries").join(DEFAULT_LOCALS_QUERY_FILE_NAME);
    let default_tags_path = Path::new("queries").join(DEFAULT_TAGS_QUERY_FILE_NAME);

    let generate_opts = GenerateOpts {
        author_name: authors
            .map(|a| a.first().map(|a| a.name.as_str()))
            .unwrap_or_default(),
        author_email: authors
            .map(|a| a.first().and_then(|a| a.email.as_deref()))
            .unwrap_or_default(),
        author_url: authors
            .map(|a| a.first().and_then(|a| a.url.as_deref()))
            .unwrap_or_default(),
        license: tree_sitter_config.metadata.license.as_deref(),
        description: tree_sitter_config.metadata.description.as_deref(),
        repository: tree_sitter_config
            .metadata
            .links
            .as_ref()
            .map(|l| l.repository.as_str()),
        funding: tree_sitter_config
            .metadata
            .links
            .as_ref()
            .and_then(|l| l.funding.as_deref()),
        version: &tree_sitter_config.metadata.version,
        camel_parser_name: &camel_name,
        title_parser_name: &title_name,
        class_name: &class_name,
        highlights_query_path: tree_sitter_config.grammars[0]
            .highlights
            .to_variable_value(&default_highlights_path),
        injections_query_path: tree_sitter_config.grammars[0]
            .injections
            .to_variable_value(&default_injections_path),
        locals_query_path: tree_sitter_config.grammars[0]
            .locals
            .to_variable_value(&default_locals_path),
        tags_query_path: tree_sitter_config.grammars[0]
            .tags
            .to_variable_value(&default_tags_path),
        namespace: tree_sitter_config.metadata.namespace.as_deref(),
    };

    let ctx = InitContext {
        repo_path,
        language_name,
        dashed_language_name,
        allow_update,
        has_multiple_language_configs: tree_sitter_config.has_multiple_language_configs(),
    };

    let bindings_dir = repo_path.join("bindings");

    generate_common_files(&ctx, &generate_opts)?;

    if tree_sitter_config.bindings.rust {
        generate_rust_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }
    if tree_sitter_config.bindings.node {
        generate_node_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }
    if tree_sitter_config.bindings.c {
        generate_c_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }
    if tree_sitter_config.bindings.go {
        generate_go_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }
    if tree_sitter_config.bindings.python {
        generate_python_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }
    if tree_sitter_config.bindings.swift {
        generate_swift_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }
    if tree_sitter_config.bindings.zig {
        generate_zig_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }
    if tree_sitter_config.bindings.java {
        generate_java_bindings(&ctx, &generate_opts, &bindings_dir)?;
    }

    Ok(())
}

fn generate_common_files(ctx: &InitContext, opts: &GenerateOpts) -> Result<()> {
    // Create package.json
    missing_path(ctx.repo_path.join("package.json"), |path| {
        generate_file(
            path,
            PACKAGE_JSON_TEMPLATE,
            ctx.dashed_language_name.as_str(),
            opts,
        )
    })?;

    // Do not create a grammar.js file in a repo with multiple language configs
    if !ctx.has_multiple_language_configs {
        missing_path(ctx.repo_path.join("grammar.js"), |path| {
            generate_file(path, GRAMMAR_JS_TEMPLATE, ctx.language_name, opts)
        })?;
    }

    // Write .gitignore file
    missing_path(ctx.repo_path.join(".gitignore"), |path| {
        generate_file(path, GITIGNORE_TEMPLATE, ctx.language_name, opts)
    })?;

    // Write .gitattributes file
    missing_path(ctx.repo_path.join(".gitattributes"), |path| {
        generate_file(path, GITATTRIBUTES_TEMPLATE, ctx.language_name, opts)
    })?;

    // Write .editorconfig file
    missing_path(ctx.repo_path.join(".editorconfig"), |path| {
        generate_file(path, EDITORCONFIG_TEMPLATE, ctx.language_name, opts)
    })?;

    Ok(())
}

fn generate_rust_bindings(
    ctx: &InitContext,
    opts: &GenerateOpts,
    bindings_dir: &Path,
) -> Result<()> {
    missing_path(bindings_dir.join("rust"), create_dir)?.apply(|path| {
        missing_path_else(
            path.join("lib.rs"),
            ctx.allow_update,
            |path| generate_file(path, LIB_RS_TEMPLATE, ctx.language_name, opts),
            update_rust_lib_rs,
        )?;

        missing_path_else(
            path.join("build.rs"),
            ctx.allow_update,
            |path| generate_file(path, BUILD_RS_TEMPLATE, ctx.language_name, opts),
            update_rust_build_rs,
        )?;

        missing_path(ctx.repo_path.join("Cargo.toml"), |path| {
            generate_file(
                path,
                CARGO_TOML_TEMPLATE,
                ctx.dashed_language_name.as_str(),
                opts,
            )
        })?;

        Ok(())
    })?;
    Ok(())
}

fn generate_node_bindings(
    ctx: &InitContext,
    opts: &GenerateOpts,
    bindings_dir: &Path,
) -> Result<()> {
    missing_path(bindings_dir.join("node"), create_dir)?.apply(|path| {
        missing_path_else(
            path.join("index.js"),
            ctx.allow_update,
            |path| generate_file(path, INDEX_JS_TEMPLATE, ctx.language_name, opts),
            |path| {
                regenerate_if_missing(
                    path,
                    "type: \"text\"",
                    INDEX_JS_TEMPLATE,
                    ctx.language_name,
                    opts,
                )
            },
        )?;

        missing_path_else(
            path.join("index.d.ts"),
            ctx.allow_update,
            |path| generate_file(path, INDEX_D_TS_TEMPLATE, ctx.language_name, opts),
            update_node_index_d_ts,
        )?;

        missing_path_else(
            path.join("binding_test.js"),
            ctx.allow_update,
            |path| generate_file(path, BINDING_TEST_JS_TEMPLATE, ctx.language_name, opts),
            update_node_binding_test_js,
        )?;

        missing_path(path.join("binding.cc"), |path| {
            generate_file(path, JS_BINDING_CC_TEMPLATE, ctx.language_name, opts)
        })?;

        missing_path_else(
            ctx.repo_path.join("binding.gyp"),
            ctx.allow_update,
            |path| generate_file(path, BINDING_GYP_TEMPLATE, ctx.language_name, opts),
            |path| update_binding_gyp(path, ctx.language_name, opts),
        )?;

        Ok(())
    })?;
    Ok(())
}

fn generate_c_bindings(ctx: &InitContext, opts: &GenerateOpts, bindings_dir: &Path) -> Result<()> {
    let kebab_case_name = ctx.language_name.to_kebab_case();
    missing_path(bindings_dir.join("c"), create_dir)?.apply(|path| {
        let header_name = format!("tree-sitter-{kebab_case_name}.h");
        let old_file = &path.join(&header_name);
        if ctx.allow_update && fs::exists(old_file).unwrap_or(false) {
            info!("Removing bindings/c/{header_name}");
            fs::remove_file(old_file)?;
        }
        missing_path(path.join("tree_sitter"), create_dir)?.apply(|include_path| {
            missing_path(include_path.join(&header_name), |path| {
                generate_file(path, PARSER_NAME_H_TEMPLATE, ctx.language_name, opts)
            })?;
            Ok(())
        })?;

        missing_path(
            path.join(format!("tree-sitter-{kebab_case_name}.pc.in")),
            |path| generate_file(path, PARSER_NAME_PC_IN_TEMPLATE, ctx.language_name, opts),
        )?;

        missing_path_else(
            ctx.repo_path.join("Makefile"),
            ctx.allow_update,
            |path| generate_file(path, MAKEFILE_TEMPLATE, ctx.language_name, opts),
            |path| update_c_makefile(path, opts),
        )?;

        missing_path_else(
            ctx.repo_path.join("CMakeLists.txt"),
            ctx.allow_update,
            |path| generate_file(path, CMAKELISTS_TXT_TEMPLATE, ctx.language_name, opts),
            |path| {
                regenerate_if_missing(
                    path,
                    "LINKER:-z,relro,-z,now",
                    CMAKELISTS_TXT_TEMPLATE,
                    ctx.language_name,
                    opts,
                )
            },
        )?;

        Ok(())
    })?;
    Ok(())
}

fn generate_go_bindings(ctx: &InitContext, opts: &GenerateOpts, bindings_dir: &Path) -> Result<()> {
    missing_path(bindings_dir.join("go"), create_dir)?.apply(|path| {
        missing_path(path.join("binding.go"), |path| {
            generate_file(path, BINDING_GO_TEMPLATE, ctx.language_name, opts)
        })?;

        missing_path(path.join("binding_test.go"), |path| {
            generate_file(path, BINDING_TEST_GO_TEMPLATE, ctx.language_name, opts)
        })?;

        missing_path(ctx.repo_path.join("go.mod"), |path| {
            generate_file(path, GO_MOD_TEMPLATE, ctx.language_name, opts)
        })?;

        Ok(())
    })?;
    Ok(())
}

fn generate_python_bindings(
    ctx: &InitContext,
    opts: &GenerateOpts,
    bindings_dir: &Path,
) -> Result<()> {
    missing_path(bindings_dir.join("python"), create_dir)?.apply(|path| {
        let snake_case_grammar_name = format!("tree_sitter_{}", ctx.language_name.to_snake_case());
        let lang_path = path.join(&snake_case_grammar_name);
        missing_path(&lang_path, create_dir)?;

        missing_path_else(
            lang_path.join("binding.c"),
            ctx.allow_update,
            |path| generate_file(path, PY_BINDING_C_TEMPLATE, ctx.language_name, opts),
            |path| {
                regenerate_if_missing(
                    path,
                    "PyModExport__binding",
                    PY_BINDING_C_TEMPLATE,
                    ctx.language_name,
                    opts,
                )
            },
        )?;

        missing_path(lang_path.join("__init__.py"), |path| {
            generate_file(path, INIT_PY_TEMPLATE, ctx.language_name, opts)
        })?;

        missing_path(lang_path.join("__init__.pyi"), |path| {
            generate_file(path, INIT_PYI_TEMPLATE, ctx.language_name, opts)
        })?;

        missing_path(lang_path.join("py.typed"), |path| {
            generate_file(path, "", ctx.language_name, opts) // py.typed is empty
        })?;

        missing_path(path.join("tests"), create_dir)?.apply(|path| {
            missing_path(path.join("test_binding.py"), |path| {
                generate_file(path, TEST_BINDING_PY_TEMPLATE, ctx.language_name, opts)
            })?;
            Ok(())
        })?;

        missing_path_else(
            ctx.repo_path.join("setup.py"),
            ctx.allow_update,
            |path| generate_file(path, SETUP_PY_TEMPLATE, ctx.language_name, opts),
            |path| {
                regenerate_if_missing(
                    path,
                    "-Wl,-z,relro,-z,now",
                    SETUP_PY_TEMPLATE,
                    ctx.language_name,
                    opts,
                )
            },
        )?;

        missing_path_else(
            ctx.repo_path.join("pyproject.toml"),
            ctx.allow_update,
            |path| {
                generate_file(
                    path,
                    PYPROJECT_TOML_TEMPLATE,
                    ctx.dashed_language_name.as_str(),
                    opts,
                )
            },
            update_python_pyproject_toml,
        )?;

        Ok(())
    })?;
    Ok(())
}

fn generate_swift_bindings(
    ctx: &InitContext,
    opts: &GenerateOpts,
    bindings_dir: &Path,
) -> Result<()> {
    missing_path(bindings_dir.join("swift"), create_dir)?.apply(|path| {
        let lang_path = path.join(opts.class_name);
        missing_path(&lang_path, create_dir)?;

        missing_path(lang_path.join(format!("{}.h", ctx.language_name)), |path| {
            generate_file(path, PARSER_NAME_H_TEMPLATE, ctx.language_name, opts)
        })?;

        missing_path(path.join(format!("{}Tests", opts.class_name)), create_dir)?.apply(
            |path| {
                missing_path(
                    path.join(format!("{}Tests.swift", opts.class_name)),
                    |path| generate_file(path, TESTS_SWIFT_TEMPLATE, ctx.language_name, opts),
                )?;

                Ok(())
            },
        )?;

        missing_path_else(
            ctx.repo_path.join("Package.swift"),
            ctx.allow_update,
            |path| generate_file(path, PACKAGE_SWIFT_TEMPLATE, ctx.language_name, opts),
            update_swift_package_swift,
        )?;

        Ok(())
    })?;
    Ok(())
}

fn generate_zig_bindings(
    ctx: &InitContext,
    opts: &GenerateOpts,
    bindings_dir: &Path,
) -> Result<()> {
    missing_path_else(
        ctx.repo_path.join("build.zig"),
        ctx.allow_update,
        |path| generate_file(path, BUILD_ZIG_TEMPLATE, ctx.language_name, opts),
        |path| {
            regenerate_if_missing(
                path,
                "b.root.access",
                BUILD_ZIG_TEMPLATE,
                ctx.language_name,
                opts,
            )
        },
    )?;

    missing_path_else(
        ctx.repo_path.join("build.zig.zon"),
        ctx.allow_update,
        |path| generate_file(path, BUILD_ZIG_ZON_TEMPLATE, ctx.language_name, opts),
        update_zig_build_zig_zon,
    )?;

    missing_path(bindings_dir.join("zig"), create_dir)?.apply(|path| {
        missing_path(path.join("root.zig"), |path| {
            generate_file(path, ROOT_ZIG_TEMPLATE, ctx.language_name, opts)
        })?;

        missing_path(path.join("test.zig"), |path| {
            generate_file(path, TEST_ZIG_TEMPLATE, ctx.language_name, opts)
        })?;

        Ok(())
    })?;
    Ok(())
}

fn generate_java_bindings(
    ctx: &InitContext,
    opts: &GenerateOpts,
    bindings_dir: &Path,
) -> Result<()> {
    missing_path(ctx.repo_path.join("pom.xml"), |path| {
        generate_file(path, POM_XML_TEMPLATE, ctx.language_name, opts)
    })?;

    missing_path(bindings_dir.join("java"), create_dir)?.apply(|path| {
        missing_path(path.join("main"), create_dir)?.apply(|path| {
            let package_path = opts
                .namespace
                .unwrap_or("io.github.treesitter")
                .replace(['-', '_'], "")
                .split('.')
                .fold(path.to_path_buf(), |path, dir| path.join(dir))
                .join("jtreesitter")
                .join(ctx.language_name.to_lowercase().replace('_', ""));
            missing_path(package_path, create_dir)?.apply(|path| {
                missing_path(path.join(format!("{}.java", opts.class_name)), |path| {
                    generate_file(path, BINDING_JAVA_TEMPLATE, ctx.language_name, opts)
                })?;

                Ok(())
            })?;

            Ok(())
        })?;

        missing_path(path.join("test"), create_dir)?.apply(|path| {
            missing_path(path.join(format!("{}Test.java", opts.class_name)), |path| {
                generate_file(path, TEST_JAVA_TEMPLATE, ctx.language_name, opts)
            })?;

            Ok(())
        })?;

        Ok(())
    })?;
    Ok(())
}

fn update_rust_lib_rs(path: &Path) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if !contents.contains("unsafe extern") {
        info!("Updating C import in lib.rs");
        contents = contents.replace("extern", "unsafe extern");
        write_file(path, contents)?;
    }
    Ok(())
}

fn update_rust_build_rs(path: &Path) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if contents.contains("DEP_TREE_SITTER_LANGUAGE_WASM_SRC") {
        info!("Updating Wasm sources in build.rs");
        contents = contents.replace(
r#"
        let Ok(wasm_src) =
            std::env::var("DEP_TREE_SITTER_LANGUAGE_WASM_SRC").map(std::path::PathBuf::from)
        else {
            panic!("Environment variable DEP_TREE_SITTER_LANGUAGE_WASM_SRC must be set by the language crate");
        };

        c_config.include(&wasm_headers);
        c_config.files([
            wasm_src.join("stdio.c"),
            wasm_src.join("stdlib.c"),
            wasm_src.join("string.c"),
        ]);"#, "\n        c_config.include(&wasm_headers);"
        );
        write_file(path, contents)?;
    }
    Ok(())
}

fn update_node_index_d_ts(path: &Path) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if contents.contains("Parser.Language.html") {
        info!("Updating API link in index.d.ts");
        contents = contents.replace("Parser.Language.html", "Language.html");
        write_file(path, contents)?;
    }
    Ok(())
}

fn update_node_binding_test_js(path: &Path) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if !contents.contains("await assert") {
        info!("Fixing async code in binding_test.js");
        contents = contents
            .replace(", () =>", ", async () =>")
            .replace("  assert", "  await assert");
        write_file(path, contents)?;
    }
    Ok(())
}

fn update_binding_gyp(path: &Path, language_name: &str, opts: &GenerateOpts) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if contents.contains("-Wl,-z,relro,-z,now") {
        return Ok(());
    }
    if contents.contains("\"conditions\": [") {
        info!("Adding full RELRO linker flags to binding.gyp");
        contents = contents.replace(
            "\"conditions\": [",
            concat!(
                "\"conditions\": [\n",
                "        [\"OS=='linux'\", {\n",
                "          \"ldflags\": [\n",
                "            \"-Wl,-z,relro,-z,now\",\n",
                "          ],\n",
                "        }],",
            ),
        );
        write_file(path, contents)?;
    } else {
        // Older `binding.gyp` files predate the `conditions` key, so replace
        // the whole file with the current template instead
        info!("Updating binding.gyp");
        generate_file(path, BINDING_GYP_TEMPLATE, language_name, opts)?;
    }
    Ok(())
}

fn update_c_makefile(path: &Path, opts: &GenerateOpts) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if !contents.contains("\nDESCRIPTION :=") {
        info!("Adding parser description to Makefile");
        let description = opts.description.map_or_else(
            || format!("{} grammar for tree-sitter", opts.camel_parser_name),
            str::to_string,
        );
        contents = contents.replace(
            "\n\n# repository",
            &format!("\nDESCRIPTION := {description}\n\n# repository"),
        );
        write_file(path, &contents)?;
    }
    if !contents.contains("-Wl,-z,relro,-z,now") {
        info!("Adding full RELRO linker flags to Makefile");
        contents = contents.replace(
            "\tLINKSHARED = -shared -Wl,-soname,lib$(LANGUAGE_NAME).$(SOEXTVER)\n",
            concat!(
                "\tLINKSHARED = -shared -Wl,-soname,lib$(LANGUAGE_NAME).$(SOEXTVER)\n",
                "ifneq ($(findstring linux,$(MACHINE)),)\n",
                "\tLINKSHARED += -Wl,-z,relro,-z,now\n",
                "endif\n",
            ),
        );
        write_file(path, &contents)?;
    }
    Ok(())
}

fn update_python_pyproject_toml(path: &Path) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if !contents.contains("cp315t-*") {
        info!("Updating versions in pyproject.toml");
        contents = contents
            .replace(r#"= "cp310-*""#, r#"= ["cp311-*", "cp315t-*"]"#)
            .replace(r#"= ">=3.10""#, r#"= ">=3.11""#)
            .replace("tree-sitter~=0.24", "tree-sitter~=0.25");
        write_file(path, contents)?;
    }
    Ok(())
}

fn update_swift_package_swift(path: &Path) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if !contents.contains("swift-tree-sitter") {
        info!("Updating dependency in Package.swift");
        contents = contents
            .replace("version: \"0.9.0\")", "version: \"0.10.0\")")
            .replace("(name: \"SwiftTreeSitter\", url:", "(url:")
            .replace(
                "    \"SwiftTreeSitter\"",
                "    .product(name: \"SwiftTreeSitter\", package: \"swift-tree-sitter\")",
            );
        write_file(path, contents)?;
    }
    Ok(())
}

fn update_zig_build_zig_zon(path: &Path) -> Result<()> {
    let mut contents = fs::read_to_string(path)?;
    if !contents.contains("0.17.0") {
        info!("Updating versions in build.zig.zon");
        if !contents.contains("minimum_zig_version") {
            contents =
                contents.replace(".version", ".minimum_zig_version = \"0.17.0\",\n  .version");
        }
        contents = contents
            .replace("0.16.0", "0.17.0")
            .replace(
                "b4b72c903e69998fc88e27e154a5e3cc9166551b",
                "0cf58172e61f6fdd16f681cde42b4acb531a23db",
            )
            .replace(
                "0.25.0-8heIf51vAQConvVIgvm-9mVIbqh7yabZYqPXfOpS3YoG",
                "0.26.0-8heIf3CaAQDeVTQc0DMSBhbQAEx5aF-dTen4_LPxMgrv",
            );
        write_file(path, contents)?;
    }
    Ok(())
}

fn regenerate_if_missing(
    path: &Path,
    marker: &str,
    template: &str,
    language_name: &str,
    opts: &GenerateOpts,
) -> Result<()> {
    let contents = fs::read_to_string(path)?;
    if !contents.contains(marker) {
        let filename = path.file_name().unwrap().to_str().unwrap();
        info!("Replacing {filename}");
        generate_file(path, template, language_name, opts)?;
    }
    Ok(())
}

pub fn get_root_path(path: &Path) -> Result<PathBuf> {
    let mut pathbuf = path.to_owned();
    let filename = path.file_name().unwrap().to_str().unwrap();
    let is_package_json = filename == "package.json";
    loop {
        let json = pathbuf
            .exists()
            .then(|| {
                let contents = fs::read_to_string(pathbuf.as_path())
                    .with_context(|| format!("Failed to read {filename}"))?;
                if is_package_json {
                    serde_json::from_str::<Map<String, Value>>(&contents)
                        .context(format!("Failed to parse {filename}"))
                        .map(|v| v.contains_key("tree-sitter"))
                } else {
                    serde_json::from_str::<TreeSitterJSON>(&contents)
                        .context(format!("Failed to parse {filename}"))
                        .map(|_| true)
                }
            })
            .transpose()?;
        if json == Some(true) {
            return Ok(pathbuf.parent().unwrap().to_path_buf());
        }
        pathbuf.pop(); // filename
        if !pathbuf.pop() {
            return Err(anyhow!(format!(
                concat!(
                    "Failed to locate a {} file,",
                    " please ensure you have one, and if you don't then consult the docs",
                ),
                filename
            )));
        }
        pathbuf.push(filename);
    }
}

fn generate_file(
    path: &Path,
    template: &str,
    language_name: &str,
    generate_opts: &GenerateOpts,
) -> Result<()> {
    let filename = path.file_name().unwrap().to_str().unwrap();

    let lower_parser_name = if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("java"))
    {
        language_name.to_snake_case().replace('_', "")
    } else {
        language_name.to_snake_case()
    };

    let mut replacement = template
        .replace(
            CAMEL_PARSER_NAME_PLACEHOLDER,
            generate_opts.camel_parser_name,
        )
        .replace(
            TITLE_PARSER_NAME_PLACEHOLDER,
            generate_opts.title_parser_name,
        )
        .replace(
            UPPER_PARSER_NAME_PLACEHOLDER,
            &language_name.to_shouty_snake_case(),
        )
        .replace(
            KEBAB_PARSER_NAME_PLACEHOLDER,
            &language_name.to_kebab_case(),
        )
        .replace(LOWER_PARSER_NAME_PLACEHOLDER, &lower_parser_name)
        .replace(PARSER_NAME_PLACEHOLDER, language_name)
        .replace(CLI_VERSION_PLACEHOLDER, CLI_VERSION)
        .replace(RUST_BINDING_VERSION_PLACEHOLDER, RUST_BINDING_VERSION)
        .replace(ABI_VERSION_MAX_PLACEHOLDER, &ABI_VERSION_MAX.to_string())
        .replace(
            PARSER_VERSION_PLACEHOLDER,
            &generate_opts.version.to_string(),
        )
        .replace(PARSER_CLASS_NAME_PLACEHOLDER, generate_opts.class_name)
        .replace(
            HIGHLIGHTS_QUERY_PATH_PLACEHOLDER,
            &generate_opts.highlights_query_path.replace('\\', "/"),
        )
        .replace(
            INJECTIONS_QUERY_PATH_PLACEHOLDER,
            &generate_opts.injections_query_path.replace('\\', "/"),
        )
        .replace(
            LOCALS_QUERY_PATH_PLACEHOLDER,
            &generate_opts.locals_query_path.replace('\\', "/"),
        )
        .replace(
            TAGS_QUERY_PATH_PLACEHOLDER,
            &generate_opts.tags_query_path.replace('\\', "/"),
        );

    if let Some(name) = generate_opts.author_name {
        replacement = replacement.replace(AUTHOR_NAME_PLACEHOLDER, name);
    } else {
        match filename {
            "package.json" => {
                replacement = replacement.replace(AUTHOR_NAME_PLACEHOLDER_JS, "");
            }
            "pyproject.toml" => {
                replacement = replacement.replace(AUTHOR_NAME_PLACEHOLDER_PY, "");
            }
            "grammar.js" => {
                replacement = replacement.replace(AUTHOR_NAME_PLACEHOLDER_GRAMMAR, "");
            }
            "Cargo.toml" => {
                replacement = replacement.replace(AUTHOR_NAME_PLACEHOLDER_RS, "");
            }
            "pom.xml" => {
                replacement = replacement.replace(AUTHOR_NAME_PLACEHOLDER_JAVA, "");
            }
            _ => {}
        }
    }

    if let Some(email) = generate_opts.author_email {
        replacement = match filename {
            "Cargo.toml" | "grammar.js" => {
                replacement.replace(AUTHOR_EMAIL_PLACEHOLDER, &format!("<{email}>"))
            }
            _ => replacement.replace(AUTHOR_EMAIL_PLACEHOLDER, email),
        }
    } else {
        match filename {
            "package.json" => {
                replacement = replacement.replace(AUTHOR_EMAIL_PLACEHOLDER_JS, "");
            }
            "pyproject.toml" => {
                replacement = replacement.replace(AUTHOR_EMAIL_PLACEHOLDER_PY, "");
            }
            "grammar.js" => {
                replacement = replacement.replace(AUTHOR_EMAIL_PLACEHOLDER_GRAMMAR, "");
            }
            "Cargo.toml" => {
                replacement = replacement.replace(AUTHOR_EMAIL_PLACEHOLDER_RS, "");
            }
            "pom.xml" => {
                replacement = replacement.replace(AUTHOR_EMAIL_PLACEHOLDER_JAVA, "");
            }
            _ => {}
        }
    }

    match (generate_opts.author_url, filename) {
        (Some(url), "package.json" | "pom.xml") => {
            replacement = replacement.replace(AUTHOR_URL_PLACEHOLDER, url);
        }
        (None, "package.json") => {
            replacement = replacement.replace(AUTHOR_URL_PLACEHOLDER_JS, "");
        }
        (None, "pom.xml") => {
            replacement = replacement.replace(AUTHOR_URL_PLACEHOLDER_JAVA, "");
        }
        _ => {}
    }

    if generate_opts.author_name.is_none()
        && generate_opts.author_email.is_none()
        && generate_opts.author_url.is_none()
    {
        match filename {
            "package.json" => {
                if let Some(start_idx) = replacement.find(AUTHOR_BLOCK_JS)
                    && let Some(end_idx) = replacement[start_idx..]
                        .find("},")
                        .map(|i| i + start_idx + 2)
                {
                    replacement.replace_range(start_idx..end_idx, "");
                }
            }
            "pom.xml" => {
                if let Some(start_idx) = replacement.find(AUTHOR_BLOCK_JAVA)
                    && let Some(end_idx) = replacement[start_idx..]
                        .find("</developer>")
                        .map(|i| i + start_idx + 12)
                {
                    replacement.replace_range(start_idx..end_idx, "");
                }
            }
            _ => {}
        }
    } else if generate_opts.author_name.is_none() && generate_opts.author_email.is_none() {
        match filename {
            "pyproject.toml" => {
                if let Some(start_idx) = replacement.find(AUTHOR_BLOCK_PY)
                    && let Some(end_idx) = replacement[start_idx..]
                        .find("}]")
                        .map(|i| i + start_idx + 2)
                {
                    replacement.replace_range(start_idx..end_idx, "");
                }
            }
            "grammar.js" => {
                if let Some(start_idx) = replacement.find(AUTHOR_BLOCK_GRAMMAR)
                    && let Some(end_idx) = replacement[start_idx..]
                        .find(" \n")
                        .map(|i| i + start_idx + 1)
                {
                    replacement.replace_range(start_idx..end_idx, "");
                }
            }
            "Cargo.toml" => {
                if let Some(start_idx) = replacement.find(AUTHOR_BLOCK_RS)
                    && let Some(end_idx) = replacement[start_idx..]
                        .find("\"]")
                        .map(|i| i + start_idx + 2)
                {
                    replacement.replace_range(start_idx..end_idx, "");
                }
            }
            _ => {}
        }
    }

    if let Some(license) = generate_opts.license {
        replacement = replacement.replace(PARSER_LICENSE_PLACEHOLDER, license);
    } else {
        replacement = replacement.replace(PARSER_LICENSE_PLACEHOLDER, "MIT");
    }

    if let Some(description) = generate_opts.description {
        replacement = replacement.replace(PARSER_DESCRIPTION_PLACEHOLDER, description);
    } else {
        replacement = replacement.replace(
            PARSER_DESCRIPTION_PLACEHOLDER,
            &format!(
                "{} grammar for tree-sitter",
                generate_opts.camel_parser_name,
            ),
        );
    }

    if let Some(repository) = generate_opts.repository {
        replacement = replacement
            .replace(
                PARSER_URL_STRIPPED_PLACEHOLDER,
                &repository.replace("https://", ""),
            )
            .replace(PARSER_URL_PLACEHOLDER, repository);
    } else {
        replacement = replacement
            .replace(
                PARSER_URL_STRIPPED_PLACEHOLDER,
                &format!("github.com/tree-sitter/tree-sitter-{language_name}"),
            )
            .replace(
                PARSER_URL_PLACEHOLDER,
                &format!("https://github.com/tree-sitter/tree-sitter-{language_name}"),
            );
    }

    if let Some(namespace) = generate_opts.namespace {
        replacement = replacement
            .replace(
                PARSER_NS_CLEANED_PLACEHOLDER,
                &namespace.replace(['-', '_'], ""),
            )
            .replace(PARSER_NS_PLACEHOLDER, namespace);
    } else {
        replacement = replacement
            .replace(PARSER_NS_CLEANED_PLACEHOLDER, "io.github.treesitter")
            .replace(PARSER_NS_PLACEHOLDER, "io.github.tree-sitter");
    }

    if let Some(funding_url) = generate_opts.funding {
        match filename {
            "pyproject.toml" | "package.json" => {
                replacement = replacement.replace(FUNDING_URL_PLACEHOLDER, funding_url);
            }
            _ => {}
        }
    } else {
        match filename {
            "package.json" => {
                replacement = replacement.replace("  \"funding\": \"FUNDING_URL\",\n", "");
            }
            "pyproject.toml" => {
                replacement = replacement.replace("Funding = \"FUNDING_URL\"\n", "");
            }
            _ => {}
        }
    }

    if filename == "build.zig.zon" {
        let id = RandomState::new().hash_one(()) as u32 % 0xFFFF_FFFE + 1;
        let package_name = format!("tree_sitter_{language_name}");
        // CRC-32/ISO-HDLC, see https://reveng.sourceforge.io/crc-catalogue/all.htm#crc.cat.crc-32-iso-hdlc
        let checksum = !package_name.bytes().fold(u32::MAX, |checksum, byte| {
            (0..8).fold(checksum ^ u32::from(byte), |remainder, _| {
                (remainder >> 1) ^ (0xEDB8_8320 & (remainder & 1).wrapping_neg())
            })
        });
        replacement = replacement.replace(
            PARSER_FINGERPRINT_PLACEHOLDER,
            &(if cfg!(target_endian = "little") {
                format!("0x{checksum:x}{id:x}")
            } else {
                format!("0x{id:x}{checksum:x}")
            }),
        );
    }

    write_file(path, replacement)?;
    Ok(())
}

fn create_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| format!("Failed to create {:?}", path.to_string_lossy()))
}

#[derive(PartialEq, Eq, Debug)]
enum PathState<P>
where
    P: AsRef<Path>,
{
    Exists(P),
    Missing(P),
}

#[expect(dead_code, reason = "provides complete API for path state handling")]
impl<P> PathState<P>
where
    P: AsRef<Path>,
{
    fn exists(&self, mut action: impl FnMut(&Path) -> Result<()>) -> Result<&Self> {
        if let Self::Exists(path) = self {
            action(path.as_ref())?;
        }
        Ok(self)
    }

    fn missing(&self, mut action: impl FnMut(&Path) -> Result<()>) -> Result<&Self> {
        if let Self::Missing(path) = self {
            action(path.as_ref())?;
        }
        Ok(self)
    }

    fn apply(&self, mut action: impl FnMut(&Path) -> Result<()>) -> Result<&Self> {
        action(self.as_path())?;
        Ok(self)
    }

    fn apply_state(&self, mut action: impl FnMut(&Self) -> Result<()>) -> Result<&Self> {
        action(self)?;
        Ok(self)
    }

    fn as_path(&self) -> &Path {
        match self {
            Self::Exists(path) | Self::Missing(path) => path.as_ref(),
        }
    }
}

fn missing_path<P, F>(path: P, mut action: F) -> Result<PathState<P>>
where
    P: AsRef<Path>,
    F: FnMut(&Path) -> Result<()>,
{
    let path_ref = path.as_ref();
    if !path_ref.exists() {
        action(path_ref)?;
        Ok(PathState::Missing(path))
    } else {
        Ok(PathState::Exists(path))
    }
}

fn missing_path_else<P, T, F>(
    path: P,
    allow_update: bool,
    mut action: T,
    mut else_action: F,
) -> Result<PathState<P>>
where
    P: AsRef<Path>,
    T: FnMut(&Path) -> Result<()>,
    F: FnMut(&Path) -> Result<()>,
{
    let path_ref = path.as_ref();
    if !path_ref.exists() {
        action(path_ref)?;
        Ok(PathState::Missing(path))
    } else {
        if allow_update {
            else_action(path_ref)?;
        }
        Ok(PathState::Exists(path))
    }
}
