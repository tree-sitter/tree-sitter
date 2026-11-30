// In a string, content can start with whitespace, so the lexer keeps the whitespace before a
// comment there as part of the comment. Deleting the quote that opens the string brings the
// comment back to the top level, where the whitespace before it is skipped.
export default grammar({
  name: 'separators_lexed_as_content',

  extras: $ => [/\s/, $.comment],

  rules: {
    source_file: $ => repeat(choice($.word, $.string)),

    string: $ => seq("'", repeat($.string_content), "'"),

    string_content: _ => /[^'#\n]+/,

    comment: _ => token(prec(1, /#[^\n]*/)),

    word: _ => /[a-z]+/,
  },
});
