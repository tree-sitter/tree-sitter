// `_eol` ends in `eof()`, but between two items another item has to follow it, so it
// cannot match nothing there. Only the end of input after the last item can end the file.
export default grammar({
  name: 'eof_unreachable_via_rule',

  extras: _ => [' '],

  rules: {
    source_file: $ => seq($.item, repeat(seq($._eol, $.item))),

    item: _ => /[a-z]+/,

    _eol: _ => choice('\n', eof()),
  },
});
