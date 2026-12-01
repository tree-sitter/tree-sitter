// A line continuation that can end at the end of input. The parser ends an extra without looking
// at the next token, so the `eof()` branch could never match.
export default grammar({
  name: 'eof_ending_extra',

  extras: $ => [/\s/, $.line_continuation],

  rules: {
    source_file: $ => repeat($.word),

    word: _ => /[a-z]+/,

    line_continuation: _ => choice(token(seq('\\', '\n')), seq('\\', eof())),
  },
});
