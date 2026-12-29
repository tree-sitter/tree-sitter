export default grammar({
  name: 'mergeable_internal_external_conflict',

  externals: _ => ['/'],

  mergeable_externals: _ => ['/'],

  rules: {
    source_file: $ => choice(
      seq('a', $.item, '/'),
      seq('b', $.item, $.regex),
    ),
    item: _ => 'x',
    regex: _ => /\/[^/\n]+\//,
  },
});
