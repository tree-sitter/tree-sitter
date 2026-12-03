// `t` can match the empty string. After `@`, `t` and `u` are valid, and neither can follow
// separators. After `"`, `t` and the closing `"` are valid, and `"` can. If both sets shared a lex
// state, `t` would complete before the lexer read anything, and with separators in the state, the
// lexer would prefer it over `u`: `@y` would give an empty `t`, then an error.
export default grammar({
  name: 'nullable_token_merged_with_separators',

  rules: {
    source_file: $ => repeat(choice($.quoted, $.both)),

    quoted: $ => seq('"', optional($.t), '"'),

    both: $ => seq('@', choice($.t, $.u)),

    t: _ => token.immediate(/x*/),

    u: _ => token.immediate('y'),
  },
});
