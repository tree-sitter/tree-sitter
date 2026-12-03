// `word` can match the empty string. If the state that expects `word` shared a lex state with the
// one that expects the end of input, an empty input would give the end of input instead of an empty
// `word`, and trailing whitespace would give an empty `word` instead of being skipped.
export default grammar({
  name: 'nullable_token_at_end_of_input',

  rules: {
    source_file: $ => $.word,

    word: _ => /a*/,
  },
});
