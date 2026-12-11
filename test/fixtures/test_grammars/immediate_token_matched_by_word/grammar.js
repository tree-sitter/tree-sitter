// The word token matches the immediate `x`, but `x` is not a keyword. A keyword is lexed as the
// word token, and the word token skips the separators that `x` must not follow. So `! x` is a
// `negation`.
export default grammar({
  name: 'immediate_token_matched_by_word',

  word: $ => $.identifier,

  rules: {
    source_file: $ => repeat(choice($.flag, $.negation)),

    flag: _ => seq('!', token.immediate('x')),

    negation: $ => seq('!', $.identifier),

    identifier: _ => /[a-z]+/,
  },
});
