export default grammar({
  name: 'get_col_past_eof',

  externals: $ => [
    $.test,
  ],

  rules: {
    source_file: $ => seq(
      $.test
    ),
  },
});
