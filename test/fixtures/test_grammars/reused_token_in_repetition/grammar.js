// After `--opt`, a `$` starts the option's value. Inserting words before it turns that `$` into an
// element of `fragment`, where the reparse reuses it.
export default grammar({
  name: 'reused_token_in_repetition',

  rules: {
    source_file: $ => seq('run', optional(seq('--opt', $.value)), $.fragment),

    value: $ => choice(seq('$', $.word), $.word),

    fragment: $ => repeat1(choice('$', $.word)),

    word: _ => /[a-z]+/,
  },
});
