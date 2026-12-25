use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use log::{error, info, warn};
use rquickjs::{
    Array, Context, Ctx, Function, Module, Object, Runtime, Type, Value,
    context::EvalOptions,
    function::This,
    loader::{ImportAttributes, Loader, Resolver},
    module::Declared,
};

use super::{
    JSError, JSResult, QuickJSError,
    source::{SourceContext, SourceLocation, SourceStore},
};

const DSL: &[u8] = include_bytes!("dsl.js");
const DSL_FILENAME: &str = "tree-sitter-dsl.js";

type SharedSourceStore = Arc<Mutex<SourceStore>>;

pub struct NativeGrammar {
    pub json: String,
    pub source_context: SourceContext,
}

trait JSResultExt<T> {
    fn or_js_error(self, ctx: &Ctx, sources: &SharedSourceStore) -> JSResult<T>;
}

impl<T> JSResultExt<T> for Result<T, rquickjs::Error> {
    fn or_js_error(self, ctx: &Ctx, sources: &SharedSourceStore) -> JSResult<T> {
        match self {
            Ok(v) => Ok(v),
            Err(rquickjs::Error::Exception) => Err(format_js_exception(ctx.catch(), sources)),
            Err(e) => Err(JSError::from(e)),
        }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "signature required by rquickjs"
)]
fn prepare_stack_trace<'js>(
    ctx: Ctx<'js>,
    err: Value<'js>,
    sites: Array<'js>,
) -> rquickjs::Result<String> {
    let mut lines = Vec::new();
    let mut attached = false;

    for site in sites.iter::<Object<'js>>() {
        let site = site?;
        let is_native: bool = site
            .get::<_, Function<'js>>("isNative")?
            .call((This(site.clone()),))?;
        let file: Option<String> = site
            .get::<_, Function<'js>>("getFileName")?
            .call((This(site.clone()),))?;
        let line: Option<i32> = site
            .get::<_, Function<'js>>("getLineNumber")?
            .call((This(site.clone()),))?;
        let column: Option<i32> = site
            .get::<_, Function<'js>>("getColumnNumber")?
            .call((This(site.clone()),))?;
        let func_name: Option<String> = site
            .get::<_, Function<'js>>("getFunctionName")?
            .call((This(site),))?;

        if !attached
            && !is_native
            && let (Some(f), Some(l), Some(c)) = (&file, line, column)
            && f != DSL_FILENAME
            && !f.starts_with('<')
            && l > 0
            && c > 0
            && let Some(err_obj) = err.as_object()
            && err_obj
                .get::<_, Value<'js>>("__ts_source")
                .is_ok_and(|v| v.is_undefined())
        {
            let loc = Object::new(ctx.clone())?;
            loc.set("file", f.as_str())?;
            loc.set("line", l as u32)?;
            loc.set("column", c as u32)?;
            err_obj.set("__ts_source", loc)?;
            attached = true;
        }

        let name = func_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("<anonymous>");
        match (&file, line, column) {
            (Some(f), Some(l), Some(c)) if l > 0 && c > 0 => {
                lines.push(format!("    at {name} ({f}:{l}:{c})"));
            }
            (Some(f), _, _) => lines.push(format!("    at {name} ({f})")),
            (None, _, _) => lines.push(format!("    at {name} (native)")),
        }
    }

    Ok(lines.join("\n"))
}

fn format_js_exception(v: Value, sources: &SharedSourceStore) -> JSError {
    let Some(exception) = v.as_exception() else {
        return JSError::QuickJS(QuickJSError::Thrown(Console::format_args(&[v]).into()));
    };

    let error_obj = exception.as_object();
    let message = error_obj.get::<_, String>("message").ok().map(Into::into);
    let stack = error_obj.get::<_, String>("stack").ok().map(Into::into);
    let name = error_obj.get::<_, String>("name").ok().map(Into::into);

    let source = error_obj
        .get::<_, Object>("__ts_source")
        .ok()
        .and_then(|obj| {
            Some(SourceLocation {
                file: PathBuf::from(obj.get::<_, String>("file").ok()?),
                line: obj.get("line").ok()?,
                column: obj.get("column").ok()?,
            })
        })
        .map(|loc| sources.lock().unwrap().snippet(&loc));

    let error = if message.is_none() && stack.is_none() && name.is_none() {
        QuickJSError::Thrown(exception.to_string().into())
    } else {
        QuickJSError::Exception {
            name,
            message,
            stack,
            source,
        }
    };

    JSError::QuickJS(error)
}

fn read_source(path: &Path, sources: &SharedSourceStore) -> rquickjs::Result<Arc<str>> {
    let cached = sources.lock().unwrap().get(path);
    if let Some(cached) = cached {
        return Ok(cached);
    }

    let content: Arc<str> = std::fs::read_to_string(path)
        .map_err(|e| {
            rquickjs::Error::new_from_js_message("IOError", "FileReadError", e.to_string())
        })?
        .into();
    sources
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), Arc::clone(&content));
    Ok(content)
}

struct SourceResolver;

impl Resolver for SourceResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let path = Path::new(name);
        if path.is_absolute() && path.is_file() {
            let canonical = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            return Ok(canonical.to_string_lossy().to_string());
        }
        let base_dir = parent_dir(Path::new(base))?;
        let resolved = resolve_module_path(base_dir, name)?;
        Ok(resolved.to_string_lossy().to_string())
    }
}

struct SourceLoader {
    sources: SharedSourceStore,
}

impl Loader for SourceLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let contents = read_source(Path::new(name), &self.sources)?;
        Module::declare(ctx.clone(), name, contents.as_bytes())
    }
}

#[rquickjs::class]
#[derive(rquickjs::class::Trace, rquickjs::JsLifetime, Default)]
pub struct Console {}

impl Console {
    fn format_args(args: &[Value<'_>]) -> String {
        args.iter()
            .map(|v| match v.type_of() {
                Type::Bool => v.as_bool().unwrap().to_string(),
                Type::Int => v.as_int().unwrap().to_string(),
                Type::Float => v.as_float().unwrap().to_string(),
                Type::String => v.as_string().unwrap().to_string().unwrap_or_default(),
                Type::Null => "null".to_string(),
                Type::Undefined => "undefined".to_string(),
                Type::Uninitialized => "uninitialized".to_string(),
                Type::Module => "module".to_string(),
                Type::BigInt => v.get::<String>().unwrap_or_else(|_| "BigInt".to_string()),
                Type::Unknown => "unknown".to_string(),
                Type::Array => {
                    let js_vals = v
                        .as_array()
                        .unwrap()
                        .iter::<Value<'_>>()
                        .filter_map(std::result::Result::ok)
                        .map(|x| {
                            if x.is_string() {
                                format!("'{}'", Self::format_args(&[x]))
                            } else {
                                Self::format_args(&[x])
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");

                    format!("[ {js_vals} ]")
                }
                #[rustfmt::skip]
                Type::Symbol | Type::Object | Type::Proxy
                | Type::Function | Type::Constructor | Type::Promise
                | Type::Exception => "[object Object]".to_string(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[rquickjs::methods]
impl Console {
    #[must_use]
    #[qjs(constructor)]
    pub const fn new() -> Self {
        Console {}
    }

    #[expect(
        clippy::needless_pass_by_value,
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "signature required by rquickjs"
    )]
    pub fn log(&self, args: rquickjs::function::Rest<Value<'_>>) -> rquickjs::Result<()> {
        info!("{}", Self::format_args(&args));
        Ok(())
    }

    #[expect(
        clippy::needless_pass_by_value,
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "signature required by rquickjs"
    )]
    pub fn warn(&self, args: rquickjs::function::Rest<Value<'_>>) -> rquickjs::Result<()> {
        warn!("{}", Self::format_args(&args));
        Ok(())
    }

    #[expect(
        clippy::needless_pass_by_value,
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "signature required by rquickjs"
    )]
    pub fn error(&self, args: rquickjs::function::Rest<Value<'_>>) -> rquickjs::Result<()> {
        error!("Error: {}", Self::format_args(&args));
        Ok(())
    }
}

fn resolve_module_path(base_path: &Path, module_path: &str) -> rquickjs::Result<PathBuf> {
    let candidates = if module_path.starts_with("./") || module_path.starts_with("../") {
        let target = base_path.join(module_path);
        vec![
            target.with_extension("js"),
            target.with_extension("json"),
            target.clone(),
        ]
    } else {
        let local_target = base_path.join(module_path);
        let node_modules_target = Path::new("node_modules").join(module_path);

        vec![
            local_target.with_extension("js"),
            local_target.with_extension("json"),
            local_target.clone(),
            node_modules_target.with_extension("js"),
            node_modules_target.with_extension("json"),
            node_modules_target,
        ]
    };

    for candidate in candidates {
        if let Ok(resolved) = try_resolve_path(&candidate) {
            return Ok(resolved);
        }
    }

    Err(rquickjs::Error::new_from_js_message(
        "Error",
        "ModuleNotFound",
        format!("Module not found: {module_path}"),
    ))
}

fn try_resolve_path(path: &Path) -> rquickjs::Result<PathBuf> {
    let metadata = std::fs::metadata(path).map_err(|_| {
        rquickjs::Error::new_from_js_message(
            "Error",
            "FileNotFound",
            format!("Path not found: {}", path.display()),
        )
    })?;

    if metadata.is_file() {
        return Ok(dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
    }

    if metadata.is_dir() {
        let index_path = path.join("index.js");
        if index_path.exists() {
            return Ok(dunce::canonicalize(&index_path).unwrap_or(index_path));
        }
    }

    Err(rquickjs::Error::new_from_js_message(
        "Error",
        "ResolutionFailed",
        format!("Cannot resolve: {}", path.display()),
    ))
}

fn parent_dir(path: &Path) -> rquickjs::Result<&Path> {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            rquickjs::Error::new_from_js_message(
                "Error",
                "ResolutionFailed",
                format!("Path has no parent directory: {}", path.display()),
            )
        })
}

fn require_from_module<'js>(
    ctx: &Ctx<'js>,
    module_path: &str,
    from_dir: &Path,
    sources: &SharedSourceStore,
) -> rquickjs::Result<Value<'js>> {
    let resolved_path = resolve_module_path(from_dir, module_path)?;
    let contents = read_source(&resolved_path, sources)?;
    load_module_from_content(ctx, &resolved_path, &contents, sources)
}

fn load_module_from_content<'js>(
    ctx: &Ctx<'js>,
    path: &Path,
    contents: &str,
    sources: &SharedSourceStore,
) -> rquickjs::Result<Value<'js>> {
    if path.extension().is_some_and(|ext| ext == "json") {
        return ctx.eval::<Value<'js>, _>(format!("JSON.parse({contents:?})"));
    }

    let filename = path.to_string_lossy().to_string();
    let cache: Object<'js> = ctx.globals().get("__ts_module_cache")?;
    if let Ok(cached) = cache.get::<_, Value<'js>>(&filename)
        && !cached.is_undefined()
    {
        return Ok(cached);
    }

    let exports = Object::new(ctx.clone())?;
    let module_obj = Object::new(ctx.clone())?;
    module_obj.set("exports", exports.clone())?;

    let parent = parent_dir(path)?;
    let dirname = parent.to_string_lossy().to_string();

    // Require function specific to *this* module
    let module_dir = parent.to_path_buf();
    let sources_clone = Arc::clone(sources);
    let require = Function::new(
        ctx.clone(),
        move |ctx_inner: Ctx<'js>, target_path: String| -> rquickjs::Result<Value<'js>> {
            require_from_module(&ctx_inner, &target_path, &module_dir, &sources_clone)
        },
    )?;

    // Leading newline keeps line 1 columns exact. `SourceStore` subtracts 1 from reported lines.
    sources.lock().unwrap().mark_wrapped(path.to_path_buf());
    let wrapper =
        format!("(function(exports, require, module, __filename, __dirname) {{\n{contents}\n}})");
    let mut opts = EvalOptions::default();
    opts.filename = Some(filename.clone());

    let module_func = ctx.eval_with_options::<Function<'js>, _>(wrapper, opts)?;
    module_func.call::<_, Value<'js>>((
        exports,
        require,
        module_obj.clone(),
        filename.clone(),
        dirname,
    ))?;

    let result: Value<'js> = module_obj.get("exports")?;
    cache.set(filename, result.clone())?;
    Ok(result)
}

pub fn execute_native_runtime(grammar_path: &Path) -> JSResult<NativeGrammar> {
    let runtime = Runtime::new()?;

    runtime.set_memory_limit(64 * 1024 * 1024); // 64MB
    runtime.set_max_stack_size(256 * 1024); // 256KB

    let canonical_grammar =
        dunce::canonicalize(grammar_path).unwrap_or_else(|_| grammar_path.to_path_buf());
    let grammar_dir = parent_dir(&canonical_grammar)?.to_path_buf();
    let grammar_path_string = canonical_grammar.to_string_lossy().to_string();
    let grammar_dir_string = grammar_dir.to_string_lossy().to_string();

    let context = Context::full(&runtime)?;
    let sources: SharedSourceStore = Arc::new(Mutex::new(SourceStore::new(grammar_dir.clone())));

    runtime.set_loader(
        SourceResolver,
        SourceLoader {
            sources: Arc::clone(&sources),
        },
    );

    let (json, sources_json) = context.with(|ctx| -> JSResult<(String, String)> {
        let globals = ctx.globals();

        let error_ctor: Object = globals.get("Error").or_js_error(&ctx, &sources)?;
        let prepare =
            Function::new(ctx.clone(), prepare_stack_trace).or_js_error(&ctx, &sources)?;
        error_ctor
            .set("prepareStackTrace", prepare)
            .or_js_error(&ctx, &sources)?;

        globals.set("native", true).or_js_error(&ctx, &sources)?;
        globals
            .set("__ts_grammar_path", grammar_path_string.clone())
            .or_js_error(&ctx, &sources)?;
        globals
            .set(
                "__ts_module_cache",
                Object::new(ctx.clone()).or_js_error(&ctx, &sources)?,
            )
            .or_js_error(&ctx, &sources)?;
        globals
            .set("__filename", grammar_path_string)
            .or_js_error(&ctx, &sources)?;
        globals
            .set("__dirname", grammar_dir_string)
            .or_js_error(&ctx, &sources)?;

        let console =
            rquickjs::Class::instance(ctx.clone(), Console::new()).or_js_error(&ctx, &sources)?;
        globals
            .set("console", console)
            .or_js_error(&ctx, &sources)?;

        let process = Object::new(ctx.clone()).or_js_error(&ctx, &sources)?;
        let env = Object::new(ctx.clone()).or_js_error(&ctx, &sources)?;
        for (key, value) in std::env::vars() {
            env.set(key, value).or_js_error(&ctx, &sources)?;
        }
        process.set("env", env).or_js_error(&ctx, &sources)?;
        globals
            .set("process", process)
            .or_js_error(&ctx, &sources)?;

        let module = Object::new(ctx.clone()).or_js_error(&ctx, &sources)?;
        module
            .set(
                "exports",
                Object::new(ctx.clone()).or_js_error(&ctx, &sources)?,
            )
            .or_js_error(&ctx, &sources)?;
        globals.set("module", module).or_js_error(&ctx, &sources)?;

        let sources_clone = Arc::clone(&sources);
        let main_require = Function::new(
            ctx.clone(),
            move |ctx_inner, target_path: String| -> rquickjs::Result<Value> {
                require_from_module(&ctx_inner, &target_path, &grammar_dir, &sources_clone)
            },
        )?;
        globals
            .set("require", main_require)
            .or_js_error(&ctx, &sources)?;

        let promise =
            Module::evaluate(ctx.clone(), DSL_FILENAME, DSL).or_js_error(&ctx, &sources)?;
        promise.finish::<()>().or_js_error(&ctx, &sources)?;

        let grammar_json = ctx
            .eval::<rquickjs::String, _>("globalThis.output")
            .map(|s| s.to_string())
            .or_js_error(&ctx, &sources)?
            .or_js_error(&ctx, &sources)?;

        let sources_json = ctx
            .eval::<rquickjs::String, _>("globalThis.__ts_sources || '{}'")
            .map(|s| s.to_string())
            .or_js_error(&ctx, &sources)?
            .or_js_error(&ctx, &sources)?;

        let parsed = serde_json::from_str::<serde_json::Value>(&grammar_json)?;
        Ok((serde_json::to_string_pretty(&parsed)?, sources_json))
    })?;

    drop(context);
    drop(runtime);

    let store = Arc::try_unwrap(sources).map_or_else(
        |arc| std::mem::take(&mut *arc.lock().unwrap()),
        |m| m.into_inner().unwrap(),
    );

    Ok(NativeGrammar {
        json,
        source_context: SourceContext::new(sources_json, store),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn test_basic_grammar_execution() {
        let temp_dir = TempDir::new().unwrap();
        let grammar_path = temp_dir.path().join("grammar.js");
        fs::write(
            &grammar_path,
            r"
            module.exports = grammar({
              name: 'test',
              word: $ => $.identifier,
              rules: {
                source_file: $ => $.identifier,
                identifier: $ => 'hello'
              }
            });
        ",
        )
        .unwrap();

        let json = execute_native_runtime(&grammar_path)
            .expect("Failed to execute grammar")
            .json;
        assert!(json.contains("\"name\": \"test\""));
        assert!(json.contains("\"word\": \"identifier\""));
        assert!(json.contains("\"hello\""));
    }

    #[test]
    fn test_module_imports() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("common.js"),
            r"
            module.exports = { identifier: $ => /[a-zA-Z_][a-zA-Z0-9_]*/ };
        ",
        )
        .unwrap();

        fs::write(
            temp_dir.path().join("grammar.js"),
            r"
            const common = require('./common');
            module.exports = grammar({
              name: 'test_import',
              rules: { source_file: common.identifier }
            });
        ",
        )
        .unwrap();

        let json = execute_native_runtime(&temp_dir.path().join("grammar.js"))
            .expect("Failed to execute grammar with imports")
            .json;
        assert!(json.contains("\"name\": \"test_import\""));
    }

    #[test]
    fn test_json_module_loading() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("package.json"),
            r#"{"version": "1.0.0"}"#,
        )
        .unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            r"
            const pkg = require('./package.json');
            module.exports = grammar({
              name: 'json_test',
              rules: { 
                source_file: $ => 'version_' + pkg.version.replace(/\./g, '_') 
              }
            });
        ",
        )
        .unwrap();

        let json = execute_native_runtime(&temp_dir.path().join("grammar.js"))
            .expect("Failed to execute grammar with JSON import")
            .json;
        assert!(json.contains("version_1_0_0"));
    }

    #[test]
    fn test_resource_limits() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            r"
            const huge = new Array(10000000).fill('x'.repeat(1000));
            module.exports = grammar({
              name: 'resource_test',
              rules: { source_file: $ => 'test' }
            });
        ",
        )
        .unwrap();

        let result = execute_native_runtime(&temp_dir.path().join("grammar.js"));
        assert!(matches!(result, Err(JSError::QuickJS(_))));
    }

    fn generate_native(
        dir: &Path,
        diagnostics: &mut Vec<crate::Diagnostic>,
    ) -> crate::GenerateResult<()> {
        crate::generate_parser_in_directory(
            dir,
            None::<PathBuf>,
            Some(dir.join("grammar.js")),
            crate::ABI_VERSION_MAX,
            None,
            Some("native"),
            false,
            crate::OptLevel::default(),
            diagnostics,
        )
    }

    fn generate_native_error(grammar_js: &str) -> crate::GenerateError {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("grammar.js"), grammar_js).unwrap();
        generate_native(temp_dir.path(), &mut Vec::new()).unwrap_err()
    }

    #[test]
    fn test_native_error_locations() {
        // 1. Undefined symbol via sym(), with non-ASCII prefix before column,
        // plus JSON roundtrip and clean grammar.json check.
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            "module.exports = grammar({
  name: 'undef_test',
  rules: {
    source_file: $ => /* éé */ seq('a', sym('missing')),
  },
});\n",
        )
        .unwrap();
        let err = generate_native(temp_dir.path(), &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "grammar.js:4:41
      source_file: $ => /* éé */ seq('a', sym('missing')),
                                          ^
Undefined symbol `missing` in rule `source_file`"
        );
        let json = serde_json::to_string(&err).unwrap();
        let roundtrip: crate::GenerateError = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, err);
        let written_grammar = fs::read_to_string(temp_dir.path().join("src/grammar.json")).unwrap();
        assert!(!written_grammar.contains("\"source\""));

        // 2. Invalid rule inside multiline token() call.
        let err = generate_native_error(
            "module.exports = grammar({
  name: 'tok_test',
  rules: {
    source_file: $ => token(
      $.ident
    ),
    ident: $ => /[a-z]+/,
  },
});\n",
        );
        assert_eq!(
            err.to_string(),
            "grammar.js:5:7
        $.ident
        ^
Grammar Error: Unexpected rule `ident` in `token()` call in rule `source_file`"
        );

        // 3. Undeclared precedence nested inside seq().
        let err = generate_native_error(
            "module.exports = grammar({
  name: 'prec_test',
  rules: {
    source_file: $ => seq(
      'a',
      prec('nope', 'b')
    ),
  },
});\n",
        );
        assert_eq!(
            err.to_string(),
            "grammar.js:6:7
        prec('nope', 'b')
        ^
Undeclared precedence 'nope' in rule 'source_file'"
        );
    }

    #[test]
    fn test_native_imports_and_inheritance() {
        let temp_dir = TempDir::new().unwrap();

        fs::write(
            temp_dir.path().join("base.js"),
            "module.exports = grammar({
  name: 'base',
  rules: {
    source_file: $ => $.bad,
    bad: $ => token(/(?=a)/),
  },
});\n",
        )
        .unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            "const base = require('./base');
module.exports = grammar(base, {
  name: 'derived',
  rules: {},
});\n",
        )
        .unwrap();
        let err = generate_native(temp_dir.path(), &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "base.js:5:15
      bad: $ => token(/(?=a)/),
                ^
Error processing rule bad: regex parse error:
    (?=a)
    ^^^
error: look-around, including look-ahead and look-behind, is not supported\n"
        );

        // Imported rule function on line 1 of helper.js (tests CJS wrapper line-1 offset).
        fs::write(
            temp_dir.path().join("helper.js"),
            "module.exports = { bad: $ => token(/(?=a)/) };\n",
        )
        .unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            "const helper = require('./helper');
module.exports = grammar({
  name: 'helper_test',
  rules: {
    source_file: helper.bad,
  },
});\n",
        )
        .unwrap();
        let err = generate_native(temp_dir.path(), &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "helper.js:1:30
  module.exports = { bad: $ => token(/(?=a)/) };
                               ^
Error processing rule source_file_token1: regex parse error:
    (?=a)
    ^^^
error: look-around, including look-ahead and look-behind, is not supported\n"
        );
    }

    #[test]
    fn test_native_raw_literal_imports_and_inheritance() {
        let temp_dir = TempDir::new().unwrap();

        fs::write(
            temp_dir.path().join("base.js"),
            "module.exports = grammar({
  name: 'base',
  rules: {
    source_file: $ => $.bad,
    bad: $ => /(?=a)/,
  },
});\n",
        )
        .unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            "const base = require('./base');
module.exports = grammar(base, {
  name: 'derived',
  rules: {},
});\n",
        )
        .unwrap();
        let err = generate_native(temp_dir.path(), &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "base.js:5:10
      bad: $ => /(?=a)/,
           ^
Error processing rule bad: regex parse error:
    (?=a)
    ^^^
error: look-around, including look-ahead and look-behind, is not supported\n"
        );

        fs::write(
            temp_dir.path().join("helper.js"),
            "module.exports = { bad: $ => /(?=a)/ };\n",
        )
        .unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            "const helper = require('./helper');
module.exports = grammar({
  name: 'helper_test',
  rules: {
    source_file: helper.bad,
  },
});\n",
        )
        .unwrap();
        let err = generate_native(temp_dir.path(), &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "helper.js:1:25
  module.exports = { bad: $ => /(?=a)/ };
                          ^
Error processing rule source_file_token1: regex parse error:
    (?=a)
    ^^^
error: look-around, including look-ahead and look-behind, is not supported\n"
        );
    }

    #[test]
    fn test_native_diagnostics() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("grammar.js"),
            "module.exports = grammar({
  name: 'diag_test',
  rules: {
    source_file: $ => seq($.tok),
    tok: $ => seq(/[a-z]+/g),
  },
});\n",
        )
        .unwrap();
        let mut diags = Vec::new();
        generate_native(temp_dir.path(), &mut diags).unwrap();
        let rendered: Vec<String> = diags.iter().map(ToString::to_string).collect();
        assert_eq!(
            rendered,
            [
                "grammar.js:5:15
      tok: $ => seq(/[a-z]+/g),
                ^
unsupported regex flag `g` in pattern `[a-z]+` in rule `tok`",
                "grammar.js:5:15
      tok: $ => seq(/[a-z]+/g),
                ^
rule tok contains a `seq` rule with a single element. this is unnecessary.",
            ]
        );
    }

    #[test]
    fn test_native_js_exceptions() {
        // Runtime exception ($.missing ReferenceError).
        let err = generate_native_error(
            "module.exports = grammar({
  name: 'js_exc_test',
  rules: {
    source_file: $ => seq($.missing, 'x'),
  },
});\n",
        );
        let crate::GenerateError::LoadGrammarFile(crate::LoadGrammarError::LoadJSGrammarFile(
            JSError::QuickJS(QuickJSError::Exception {
                name,
                message,
                source,
                ..
            }),
        )) = err
        else {
            panic!("expected QuickJS exception, got {err:?}");
        };
        assert_eq!(name.as_deref(), Some("ReferenceError"));
        assert_eq!(message.as_deref(), Some("Undefined symbol 'missing'"));
        assert_eq!(
            source,
            Some(crate::SourceSnippet {
                location: SourceLocation {
                    file: PathBuf::from("grammar.js"),
                    line: 4,
                    column: 27,
                },
                source_line: Some("    source_file: $ => seq($.missing, 'x'),".into()),
                caret_column: Some(27),
            })
        );

        // Syntax error.
        let err = generate_native_error(
            "module.exports = grammar({
  name: 'syntax_err',
  rules: { @@@ },
});\n",
        );
        let crate::GenerateError::LoadGrammarFile(crate::LoadGrammarError::LoadJSGrammarFile(
            JSError::QuickJS(QuickJSError::Exception {
                name,
                message,
                source,
                ..
            }),
        )) = err
        else {
            panic!("expected QuickJS syntax exception, got {err:?}");
        };
        assert_eq!(name.as_deref(), Some("SyntaxError"));
        assert_eq!(message.as_deref(), Some("invalid property name"));
        assert_eq!(
            source,
            Some(crate::SourceSnippet {
                location: SourceLocation {
                    file: PathBuf::from("grammar.js"),
                    line: 3,
                    column: 12,
                },
                source_line: Some("  rules: { @@@ },".into()),
                caret_column: Some(12),
            })
        );
    }
}
