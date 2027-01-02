export default grammar({
  name: 'mergeable_externals',

  externals: $ => [
    $.ext_a,
    $.ext_b,
    $.error_sentinel,
  ],

  mergeable_externals: $ => [
    $.ext_a,
    $.ext_b,
  ],

  rules: {
    source_file: $ => choice(
      seq('a', repeat1($.item), optional($.ext_a)),
      seq('b', repeat1($.item), optional($.ext_b)),
    ),
    item: _ => seq('x', ';'),
  },
});
