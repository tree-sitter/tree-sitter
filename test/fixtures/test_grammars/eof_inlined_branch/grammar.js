// `_end` is inlined, and its `eof()` branch ends in `c`. That branch can only match at
// the end of input, so only the end of input can follow `c` there, and `c` can take an
// `s` instead of ending before one.
export default grammar({
  name: 'eof_inlined_branch',

  extras: _ => [],

  inline: $ => [$._end],

  rules: {
    source_file: $ => repeat($.statement),

    statement: $ => seq('s', $._end),

    _end: $ => choice(';', seq($.c, eof())),

    c: _ => seq('c', optional('s')),
  },
});
