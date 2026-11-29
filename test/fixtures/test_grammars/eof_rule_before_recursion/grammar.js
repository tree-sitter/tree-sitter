// `_eol` can match nothing only at the end of input, where `_lines` cannot follow it, so
// it must not reduce to nothing there. The parser used to, and then looped at the end of
// input. `_rest` is inlined, and inlining drops its `eof()` branch wherever another step
// follows, so `_rest` cannot match nothing before `_end` either.
export default grammar({
  name: 'eof_rule_before_recursion',

  extras: _ => [],

  inline: $ => [$._rest],

  rules: {
    source_file: $ => $._lines,

    _lines: $ => choice($.line, seq($._eol, $._rest, $._end)),

    line: _ => seq('a', 'b'),

    _rest: $ => choice($._lines, eof()),

    _eol: _ => choice('c', eof()),

    _end: _ => choice('d', eof()),
  },
});
