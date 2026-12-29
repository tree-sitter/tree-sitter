/**
 * @typedef {{ file: string, line: number, column: number }} SourceLocation
 * @typedef {{
 *   root?: SourceLocation,
 *   word?: SourceLocation,
 *   supertypes?: (SourceLocation | undefined)[],
 *   inline?: (SourceLocation | undefined)[],
 *   conflicts?: (SourceLocation | undefined)[][],
 * }} GrammarMeta
 */

const captureSources = globalThis.native === true;
const dslFile = "tree-sitter-dsl.js";
/** @type {WeakMap<object, SourceLocation | null> | undefined} */
const ruleSources = captureSources ? new WeakMap() : undefined;
/** @type {WeakMap<object, GrammarMeta | null> | undefined} */
const grammarMeta = captureSources ? new WeakMap() : undefined;

/** @returns {SourceLocation | undefined} */
function captureSource() {
  if (!captureSources) return undefined;
  const prev = Error.prepareStackTrace;
  Error.prepareStackTrace = (_, sites) => sites;
  try {
    const holder = {};
    Error.captureStackTrace(holder, captureSource);
    for (const site of holder.stack || []) {
      // Skip engine/C frames that have no JS source file.
      if (site.isNative()) continue;
      const file = site.getFileName();
      const line = site.getLineNumber();
      const column = site.getColumnNumber();
      // Skip QuickJS pseudo filenames like "<eval>" or "<input>".
      if (file && file !== dslFile && !file.startsWith("<") && line > 0 && column > 0) {
        return { file, line, column };
      }
    }
  } catch {
    // Omit location if unavailable.
  } finally {
    Error.prepareStackTrace = prev;
  }
  return undefined;
}

/** @template {object} T @param {T} node @param {SourceLocation | null | undefined} [sourceOverride] @returns {T} */
function withSource(node, sourceOverride) {
  if (captureSources && node && typeof node === "object" && !ruleSources.has(node)) {
    const source = sourceOverride !== undefined ? sourceOverride : captureSource();
    ruleSources.set(node, source || null);
  }
  return node;
}

/** @param {Function} fn @returns {SourceLocation | undefined} */
function findFunctionSource(fn) {
  if (!captureSources || typeof fn !== "function") {
    return undefined;
  }
  // QuickJS-NG exposes definition metadata directly on Function.prototype.
  const file = /** @type {any} */ (fn).fileName;
  const line = /** @type {any} */ (fn).lineNumber;
  const column = /** @type {any} */ (fn).columnNumber;
  if (
    typeof file === "string" &&
    file &&
    file !== dslFile &&
    !file.startsWith("<") &&
    line > 0 &&
    column > 0
  ) {
    return { file, line, column };
  }
  return undefined;
}

/**
 * Mirror the finalized grammar object into a parallel source-location tree from the WeakMaps.
 * @param {Record<string, any>} grammarObj
 */
function collectSources(grammarObj) {
  /** @param {any} node */
  const visitRule = (node) => {
    /** @type {Record<string, any>} */
    const out = {};
    if (!node || typeof node !== "object") return out;
    const loc = ruleSources.get(node);
    if (loc) out.loc = loc;
    if (node.content && typeof node.content === "object") {
      out.content = visitRule(node.content);
    }
    if (Array.isArray(node.members)) {
      out.members = node.members.map(visitRule);
    }
    return out;
  };

  const meta = grammarMeta.get(grammarObj);
  /** @type {Record<string, any>} */
  const rules = {};
  for (const [name, rule] of Object.entries(grammarObj.rules || {})) {
    rules[name] = visitRule(rule);
  }
  /** @type {Record<string, any>} */
  const reserved = {};
  for (const [name, list] of Object.entries(grammarObj.reserved || {})) {
    if (Array.isArray(list)) reserved[name] = list.map(visitRule);
  }

  return {
    root: meta?.root ?? null,
    word: meta?.word ?? null,
    supertypes: meta?.supertypes ?? [],
    inline: meta?.inline ?? [],
    conflicts: meta?.conflicts ?? [],
    rules,
    extras: (grammarObj.extras || []).map(visitRule),
    externals: (grammarObj.externals || []).map(visitRule),
    mergeable_externals: (grammarObj.mergeable_externals || []).map(visitRule),
    reserved,
    precedences: (grammarObj.precedences || []).map(list =>
      Array.isArray(list) ? list.map(visitRule) : []
    ),
  };
}

function alias(rule, value) {
  const result = {
    type: "ALIAS",
    content: normalize(rule),
    named: false,
    value: null
  };

  switch (value.constructor) {
    case String:
      result.named = false;
      result.value = value;
      return withSource(result);
    case ReferenceError:
      result.named = true;
      result.value = value.symbol.name;
      return withSource(result);
    case Object:
    case GrammarSymbol:
      if (typeof value.type === 'string' && value.type === 'SYMBOL') {
        result.named = true;
        result.value = value.name;
        return withSource(result);
      }
  }

  throw new Error(`Invalid alias value ${value}`);
}

function blank() {
  return withSource({
    type: "BLANK"
  });
}

function eof() {
  return withSource({
    type: "EOF"
  });
}

function field(name, rule) {
  if (typeof name !== "string" || !/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(name)) {
    throw new Error(`Invalid field name '${name}': field names must start with a letter or underscore, followed by letters, digits, or underscores`);
  }
  return withSource({
    type: "FIELD",
    name,
    content: normalize(rule)
  });
}

function choice(...elements) {
  return withSource({
    type: "CHOICE",
    members: elements.map(e => normalize(e))
  });
}

function optional(value) {
  checkArguments(arguments, arguments.length, optional, 'optional');
  return choice(value, blank());
}

function prec(number, rule) {
  checkPrecedence(number);
  checkArguments(
    arguments,
    arguments.length - 1,
    prec,
    'prec',
    ' and a precedence argument'
  );

  return withSource({
    type: "PREC",
    value: number,
    content: normalize(rule)
  });
}

prec.left = function (number, rule) {
  if (rule == null) {
    rule = number;
    number = 0;
  }

  checkPrecedence(number);
  checkArguments(
    arguments,
    arguments.length - 1,
    prec.left,
    'prec.left',
    ' and an optional precedence argument'
  );

  return withSource({
    type: "PREC_LEFT",
    value: number,
    content: normalize(rule)
  });
}

prec.right = function (number, rule) {
  if (rule == null) {
    rule = number;
    number = 0;
  }

  checkPrecedence(number);
  checkArguments(
    arguments,
    arguments.length - 1,
    prec.right,
    'prec.right',
    ' and an optional precedence argument'
  );

  return withSource({
    type: "PREC_RIGHT",
    value: number,
    content: normalize(rule)
  });
}

prec.dynamic = function (number, rule) {
  checkPrecedence(number);
  checkArguments(
    arguments,
    arguments.length - 1,
    prec.dynamic,
    'prec.dynamic',
    ' and a precedence argument'
  );

  return withSource({
    type: "PREC_DYNAMIC",
    value: number,
    content: normalize(rule)
  });
}

function repeat(rule) {
  checkArguments(arguments, arguments.length, repeat, 'repeat');
  return withSource({
    type: "REPEAT",
    content: normalize(rule)
  });
}

function repeat1(rule) {
  checkArguments(arguments, arguments.length, repeat1, 'repeat1');
  return withSource({
    type: "REPEAT1",
    content: normalize(rule)
  });
}

function seq(...elements) {
  return withSource({
    type: "SEQ",
    members: elements.map(e => normalize(e))
  });
}

class GrammarSymbol {
  constructor(name) {
    this.type = "SYMBOL";
    this.name = name;
  }
}

function reserved(wordset, rule) {
  if (typeof wordset !== 'string') {
    throw new Error('Invalid reserved word set name: ' + wordset)
  }
  return withSource({
    type: "RESERVED",
    content: normalize(rule),
    context_name: wordset,
  });
}

function sym(name) {
  return withSource(new GrammarSymbol(name));
}

function token(value) {
  checkArguments(arguments, arguments.length, token, 'token', '', 'literal');
  return withSource({
    type: "TOKEN",
    content: normalize(value)
  });
}

token.immediate = function (value) {
  checkArguments(arguments, arguments.length, token.immediate, 'token.immediate', '', 'literal');
  return withSource({
    type: "IMMEDIATE_TOKEN",
    content: normalize(value)
  });
}

/**
  * @param {any} value
  * @param {SourceLocation | null | undefined} [fallbackSource]
  */
function normalize(value, fallbackSource) {
  if (typeof value == "undefined")
    throw new Error("Undefined symbol");

  switch (value.constructor) {
    case String:
      return withSource({
        type: 'STRING',
        value
      }, fallbackSource);
    case RegExp:
      return withSource(value.flags ? {
        type: 'PATTERN',
        value: value.source,
        flags: value.flags
      } : {
        type: 'PATTERN',
        value: value.source
      }, fallbackSource);
    case RustRegex:
      return withSource({
        type: 'PATTERN',
        value: value.value
      }, (captureSources && ruleSources.get(value)) || fallbackSource);
    case ReferenceError:
      throw value
    default:
      if (typeof value.type === 'string') {
        return value;
      } else {
        throw new TypeError(`Invalid rule: ${value}`);
      }
  }
}

function RuleBuilder(ruleMap) {
  return new Proxy({}, {
    get(_, propertyName) {
      const symbol = sym(propertyName);

      if (!ruleMap || Object.prototype.hasOwnProperty.call(ruleMap, propertyName)) {
        return symbol;
      } else {
        const error = new ReferenceError(`Undefined symbol '${propertyName}'`);
        error.symbol = symbol;
        return error;
      }
    }
  })
}

function grammar(baseGrammar, options) {
  const grammarCallSource = captureSources ? captureSource() : undefined;
  let inherits = undefined;

  if (!options) {
    options = baseGrammar;
    baseGrammar = {
      name: null,
      rules: {},
      extras: [normalize(/\s/, null)],
      conflicts: [],
      externals: [],
      mergeable_externals: [],
      inline: [],
      supertypes: [],
      precedences: [],
      reserved: {},
    };
  } else {
    baseGrammar = baseGrammar.grammar;
    inherits = baseGrammar.name;
  }
  const baseMeta = captureSources ? grammarMeta.get(baseGrammar) : undefined;

  let externals = baseGrammar.externals;
  if (options.externals) {
    if (typeof options.externals !== "function") {
      throw new Error("Grammar's 'externals' property must be a function.");
    }

    const externalsRuleBuilder = RuleBuilder(null)
    const externalRules = options.externals.call(externalsRuleBuilder, externalsRuleBuilder, baseGrammar.externals);

    if (!Array.isArray(externalRules)) {
      throw new Error("Grammar's 'externals' property must return an array of rules.");
    }

    const fallback = findFunctionSource(options.externals);
    externals = externalRules.map(rule => normalize(rule, fallback));
  }

  const ruleMap = {};
  for (const key of Object.keys(options.rules)) {
    ruleMap[key] = true;
  }
  for (const key of Object.keys(baseGrammar.rules)) {
    ruleMap[key] = true;
  }
  for (const external of externals) {
    if (typeof external.name === 'string') {
      ruleMap[external.name] = true;
    }
  }

  const ruleBuilder = RuleBuilder(ruleMap);

  let mergeable_externals = baseGrammar.mergeable_externals || [];
  if (options.mergeable_externals) {
    if (typeof options.mergeable_externals !== "function") {
      throw new Error("Grammar's 'mergeable_externals' property must be a function.");
    }

    const mergeableExternalRules = options.mergeable_externals.call(
      ruleBuilder,
      ruleBuilder,
      mergeable_externals
    );

    if (!Array.isArray(mergeableExternalRules)) {
      throw new Error(
        "Grammar's 'mergeable_externals' property must return an array of rules."
      );
    }

    const fallback = findFunctionSource(options.mergeable_externals);
    mergeable_externals = mergeableExternalRules.map(rule => normalize(rule, fallback));
  }

  const name = options.name;
  if (typeof name !== "string") {
    throw new Error("Grammar's 'name' property must be a string.");
  }

  if (!/^[a-zA-Z_]\w*$/.test(name)) {
    throw new Error("Grammar's 'name' property must not start with a digit and cannot contain non-word characters.");
  }

  if (inherits && typeof inherits !== "string") {
    throw new Error("Base grammar's 'name' property must be a string.");
  }

  if (inherits && !/^[a-zA-Z_]\w*$/.test(name)) {
    throw new Error("Base grammar's 'name' property must not start with a digit and cannot contain non-word characters.");
  }

  const rules = Object.assign({}, baseGrammar.rules);
  if (options.rules) {
    if (typeof options.rules !== "object") {
      throw new Error("Grammar's 'rules' property must be an object.");
    }

    for (const ruleName of Object.keys(options.rules)) {
      const ruleFn = options.rules[ruleName];
      if (typeof ruleFn !== "function") {
        throw new Error(`Grammar rules must all be functions. '${ruleName}' rule is not.`);
      }
      const rule = ruleFn.call(ruleBuilder, ruleBuilder, baseGrammar.rules[ruleName]);
      if (rule === undefined) {
        throw new Error(`Rule '${ruleName}' returned undefined.`);
      }
      rules[ruleName] = normalize(rule, findFunctionSource(ruleFn));
    }
  }

  let reserved = { ...baseGrammar.reserved };
  if (options.reserved) {
    if (typeof options.reserved !== "object") {
      throw new Error("Grammar's 'reserved' property must be an object.");
    }

    for (const reservedWordSetName of Object.keys(options.reserved)) {
      const reservedWordSetFn = options.reserved[reservedWordSetName]
      if (typeof reservedWordSetFn !== "function") {
        throw new Error(`Grammar reserved word sets must all be functions. '${reservedWordSetName}' is not.`);
      }

      const reservedTokens = reservedWordSetFn.call(ruleBuilder, ruleBuilder, baseGrammar.reserved[reservedWordSetName]);

      if (!Array.isArray(reservedTokens)) {
        throw new Error(`Grammar's reserved word set functions must all return arrays of rules. '${reservedWordSetName}' does not.`);
      }

      const fallback = findFunctionSource(reservedWordSetFn);
      reserved[reservedWordSetName] = reservedTokens.map(token => normalize(token, fallback));
    }
  }

  let extras = baseGrammar.extras.slice();
  if (options.extras) {
    if (typeof options.extras !== "function") {
      throw new Error("Grammar's 'extras' property must be a function.");
    }

    extras = options.extras
      .call(ruleBuilder, ruleBuilder, baseGrammar.extras)

    if (!Array.isArray(extras)) {
      throw new Error("Grammar's 'extras' function must return an array.")
    }

    const fallback = findFunctionSource(options.extras);
    extras = extras.map(extra => normalize(extra, fallback));
  }

  let word = baseGrammar.word;
  let wordSource = baseMeta?.word;
  if (options.word) {
    const wordRule = options.word.call(ruleBuilder, ruleBuilder);
    if (wordRule?.name === 'ReferenceError') {
      throw new Error("Grammar's 'word' property must be a valid named rule.");
    }

    if (wordRule?.type !== 'SYMBOL' || typeof wordRule.name !== 'string') {
      throw new Error("Grammar's 'word' property must be a named rule.");
    }

    word = wordRule.name;
    if (captureSources) {
      wordSource = ruleSources.get(wordRule) || findFunctionSource(options.word);
    }
  }

  let conflicts = baseGrammar.conflicts;
  let conflictSources = baseMeta?.conflicts;
  if (options.conflicts) {
    if (typeof options.conflicts !== "function") {
      throw new Error("Grammar's 'conflicts' property must be a function.");
    }

    const baseConflictRules = baseGrammar.conflicts.map(conflict => conflict.map(sym));
    const conflictRules = options.conflicts.call(ruleBuilder, ruleBuilder, baseConflictRules);

    if (!Array.isArray(conflictRules)) {
      throw new Error("Grammar's conflicts must be an array of arrays of rules.");
    }

    const fallback = findFunctionSource(options.conflicts);
    conflictSources = captureSources ? [] : undefined;
    conflicts = conflictRules.map(conflictSet => {
      if (!Array.isArray(conflictSet)) {
        throw new Error("Grammar's conflicts must be an array of arrays of rules.");
      }

      const setSources = captureSources ? [] : undefined;
      const result = conflictSet.map(symbol => {
        const rule = normalize(symbol, fallback);
        if (rule.type !== 'SYMBOL') {
          throw new Error("Grammar's conflicts must contain only named rules.");
        }
        if (captureSources) setSources.push(ruleSources.get(rule) || fallback);
        return rule.name;
      });
      if (captureSources) conflictSources.push(setSources);
      return result;
    });
  }

  let inline = baseGrammar.inline;
  let inlineSources = baseMeta?.inline;
  if (options.inline) {
    if (typeof options.inline !== "function") {
      throw new Error("Grammar's 'inline' property must be a function.");
    }

    const baseInlineRules = baseGrammar.inline.map(sym);
    const inlineRules = options.inline.call(ruleBuilder, ruleBuilder, baseInlineRules);

    if (!Array.isArray(inlineRules)) {
      throw new Error("Grammar's inline must be an array of rules.");
    }

    const fallback = findFunctionSource(options.inline);
    const filteredInline = inlineRules.filter((symbol, index, self) => {
      if (symbol?.name === 'ReferenceError') {
        console.log(`Warning: inline rule '${symbol.symbol.name}' is not defined.`);
        return false;
      }
      if (symbol?.type !== 'SYMBOL' || typeof symbol.name !== 'string') {
        throw new Error("Grammar's inline property must contain only named rules.");
      }
      if (self.findIndex(s => s?.name === symbol.name) !== index) {
        console.log(`Warning: duplicate inline rule '${symbol.name}'`);
        return false;
      }
      return true;
    });
    inline = filteredInline.map(symbol => symbol.name);
    if (captureSources) {
      inlineSources = filteredInline.map(symbol => ruleSources.get(symbol) || fallback);
    }
  }

  let supertypes = baseGrammar.supertypes;
  let supertypeSources = baseMeta?.supertypes;
  if (options.supertypes) {
    if (typeof options.supertypes !== "function") {
      throw new Error("Grammar's 'supertypes' property must be a function.");
    }

    const baseSupertypeRules = baseGrammar.supertypes.map(sym);
    const supertypeRules = options.supertypes.call(ruleBuilder, ruleBuilder, baseSupertypeRules);

    if (!Array.isArray(supertypeRules)) {
      throw new Error("Grammar's supertypes must be an array of rules.");
    }

    const fallback = findFunctionSource(options.supertypes);
    supertypeSources = captureSources ? [] : undefined;
    supertypes = supertypeRules.map(symbol => {
      if (symbol?.name === 'ReferenceError') {
        throw new Error(`Supertype rule \`${symbol.symbol.name}\` is not defined.`);
      }
      if (symbol?.type !== 'SYMBOL' || typeof symbol.name !== 'string') {
        throw new Error("Grammar's supertypes property must contain only named rules.");
      }
      if (captureSources) supertypeSources.push(ruleSources.get(symbol) || fallback);
      return symbol.name;
    });
  }

  let precedences = baseGrammar.precedences;
  if (options.precedences) {
    if (typeof options.precedences !== "function") {
      throw new Error("Grammar's 'precedences' property must be a function");
    }
    precedences = options.precedences.call(ruleBuilder, ruleBuilder, baseGrammar.precedences);
    if (!Array.isArray(precedences)) {
      throw new Error("Grammar's precedences must be an array of arrays of rules.");
    }
    const fallback = findFunctionSource(options.precedences);
    precedences = precedences.map(list => {
      if (!Array.isArray(list)) {
        throw new Error("Grammar's precedences must be an array of arrays of rules.");
      }
      return list.map(entry => {
        const rule = normalize(entry, fallback);
        if (rule.type !== 'STRING' && rule.type !== 'SYMBOL') {
          throw new Error(
            "Grammar's precedences must contain only precedence names or named rules."
          );
        }
        return rule;
      });
    });
  }

  if (Object.keys(rules).length === 0) {
    throw new Error("Grammar must have at least one rule.");
  }

  const grammarResult = {
    name,
    inherits,
    word,
    rules,
    extras,
    conflicts,
    precedences,
    externals,
    mergeable_externals,
    inline,
    supertypes,
    reserved,
  };
  if (captureSources) {
    grammarMeta.set(grammarResult, {
      root: grammarCallSource,
      word: wordSource,
      inline: inlineSources,
      supertypes: supertypeSources,
      conflicts: conflictSources,
    });
  }
  return { grammar: grammarResult };
}

class RustRegex {
  constructor(value) {
    this.value = value;
    withSource(this);
  }
}

function checkArguments(args, ruleCount, caller, callerName, suffix = '', argType = 'rule') {
  // Allow for .map() usage where additional arguments are index and the entire array.
  const isMapCall = ruleCount === 3 && typeof args[1] === 'number' && Array.isArray(args[2]);
  if (isMapCall) {
    ruleCount = typeof args[2] === 'number' ? 1 : args[2].length;
  }
  if (ruleCount > 1 && !isMapCall) {
    const error = new Error([
      `The \`${callerName}\` function only takes one ${argType} argument${suffix}.`,
      `You passed in multiple ${argType}s. Did you mean to call \`seq\`?\n`
    ].join('\n'));
    Error.captureStackTrace(error, caller);
    throw error
  }
}

function checkPrecedence(value) {
  if (value == null) {
    throw new Error('Missing precedence value');
  }
}

function getEnv(name) {
  if (globalThis.native) return globalThis.__ts_grammar_path;
  if (globalThis.process) return process.env[name]; // Node/Bun
  if (globalThis.Deno) return Deno.env.get(name); // Deno
  if (globalThis.std) return std.getenv(name); // QuickJS
  throw Error("Unsupported JS runtime");
}

globalThis.alias = alias;
globalThis.blank = blank;
globalThis.eof = eof;
globalThis.choice = choice;
globalThis.optional = optional;
globalThis.prec = prec;
globalThis.repeat = repeat;
globalThis.repeat1 = repeat1;
globalThis.reserved = reserved;
globalThis.seq = seq;
globalThis.sym = sym;
globalThis.token = token;
globalThis.grammar = grammar;
globalThis.field = field;
globalThis.RustRegex = RustRegex;

if (globalThis.std) globalThis.module = { exports: {} }; // QuickJS
const grammarPath = getEnv("TREE_SITTER_GRAMMAR_PATH");
let result = await import(grammarPath);
let grammarObj = result.default?.grammar ?? result.grammar;

if ((globalThis.native || globalThis.std) && !grammarObj) {
  grammarObj = module.exports.grammar;
}

const object = {
  "$schema": "https://tree-sitter.github.io/tree-sitter/assets/schemas/grammar.schema.json",
  ...grammarObj,
};
const output = JSON.stringify(object);

if (globalThis.native) {
  globalThis.output = output;
  globalThis.__ts_sources = JSON.stringify(collectSources(grammarObj));
} else if (globalThis.process) { // Node/Bun
  process.stdout.write(output);
} else if (globalThis.Deno) { // Deno
  Deno.stdout.writeSync(new TextEncoder().encode(output));
} else if (globalThis.std) { // QuickJS
  std.out.puts(output);
} else {
  throw Error("Unsupported JS runtime");
}
