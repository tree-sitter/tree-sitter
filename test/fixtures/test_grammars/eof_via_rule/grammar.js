// `_eol` and `_inline_eol` end in `eof()` but are rules of their own. At the end of
// input, `variable` and `value` have to reduce before either of them can match there.
// They are separate rules so that their states cannot be merged, which would let a fix
// for one path hide a failure of the other.
export default grammar({
  name: 'eof_via_rule',

  inline: $ => [$._inline_eol],

  rules: {
    source_file: $ => repeat(choice($.arg, $.env)),

    arg: $ => seq('ARG', $.variable, $._eol),

    env: $ => seq('ENV', $.value, $._inline_eol),

    variable: _ => seq(/[a-z]+/, repeat(token.immediate(/[0-9]+/))),

    value: _ => seq(/[a-z]+/, repeat(token.immediate(/[0-9]+/))),

    _eol: _ => choice('\n', eof()),

    _inline_eol: _ => choice('\n', eof()),
  },
});
