// `a3` is one `unquoted_string` or two. A `$` without a variable before it leaves errors that both
// versions share. The version with one piece finishes first, and the other one reduces the last
// command after that. With errors, the parser keeps the tree that finishes last.
export default grammar({
  name: 'ambiguity_after_error',

  extras: _ => [/[ \t]+/],

  conflicts: $ => [[$.unquoted_string], [$.string]],

  rules: {
    source_file: $ => repeat(choice($.command, '\n')),

    command: $ => seq('RUN', repeat1($.string), '\n'),

    string: $ => seq(
      choice($.unquoted_string, $.double_quoted_string),
      repeat(alias($._immediate_unquoted_string, $.unquoted_string)),
    ),

    unquoted_string: $ => seq($._piece, repeat($._immediate_piece)),

    _immediate_unquoted_string: $ => repeat1($._immediate_piece),

    _piece: _ => choice(/[a-z]+/, /[0-9]+/),

    _immediate_piece: _ => choice(token.immediate(/[a-z]+/), token.immediate(/[0-9]+/)),

    double_quoted_string: $ => seq(
      '"',
      repeat(choice(token.immediate(prec(1, /[^"\\$]+/)), $.expansion)),
      '"',
    ),

    expansion: $ => seq(token.immediate('$'), $.variable),

    variable: _ => token.immediate(/[a-z]+/),
  },
});
