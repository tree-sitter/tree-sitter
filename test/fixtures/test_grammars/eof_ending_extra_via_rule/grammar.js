// `_eol` ends a line or the input. A statement can end with it, but the extra `comment` cannot,
// because the parser ends an extra without looking at the next token.
export default grammar({
  name: 'eof_ending_extra_via_rule',

  extras: $ => [' ', $.comment],

  rules: {
    source_file: $ => repeat($.statement),

    statement: $ => seq(/[a-z]+/, $._eol),

    comment: $ => seq(/#[^\n]*/, $._eol),

    _eol: _ => choice('\n', eof()),
  },
});
