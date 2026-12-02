// `/.?/` can match the empty string, so the lexer can return it with zero width, and the parser
// could keep matching the `repeat` at the same position without consuming any input.
export default grammar({
  name: 'nullable_token_in_repeat',

  rules: {
    source_file: _ => seq(repeat(/.?/), 'x', 'y'),
  },
});
