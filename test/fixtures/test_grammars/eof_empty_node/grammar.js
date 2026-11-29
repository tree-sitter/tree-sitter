// `_eol` matches nothing at the end of input, so a `command` there ends with an empty node.
export default grammar({
  name: 'eof_empty_node',

  rules: {
    source_file: $ => repeat($.command),

    command: $ => seq('CMD', optional($.argument), $._eol),

    argument: _ => /[a-z]+/,

    _eol: _ => choice('\n', eof()),
  },
});
