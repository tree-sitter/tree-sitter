// A comment can end a `command`, or be the last item of its `fragment`. A line continuation is an
// extra, so it lands inside the repetition.
export default grammar({
  name: 'ambiguous_repetition_end',

  extras: $ => [/\s/, $.line_continuation],

  conflicts: $ => [[$.fragment]],

  rules: {
    source_file: $ => repeat($.command),

    command: $ => seq('run', $.fragment, $._eol),

    fragment: $ => repeat1(choice($.word, $.comment)),

    _eol: $ => choice('\n', $.comment),

    comment: _ => token(prec(1, /#[^\n]*\n/)),

    line_continuation: _ => token(prec(1, '\\\n')),

    word: _ => /[a-z]+/,
  },
});
