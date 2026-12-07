// The external scanner lexes `!` as `mode_1` or `mode_2`, whichever is valid, and stays in that
// mode, where `x` is `x_1` or `x_2`; `reset` (`;`) ends the mode. With `a` as `a_1` or `a_2`, two
// versions reach the same parse state after `head` with different modes, so they can't merge
// there. They merge after `reset`. The `a_2` version has the higher total dynamic precedence (2
// against 1), and the merge must keep it.
export default grammar({
  name: 'dynamic_precedence_across_scanner_states',

  externals: $ => [$.mode_1, $.mode_2, $.x_1, $.x_2, $.reset],

  conflicts: $ => [[$.a_1, $.a_2]],

  rules: {
    source_file: $ => seq($.head, $.tail, $.reset),

    head: $ => choice(
      prec.dynamic(1, seq($.a_1, 'b', $.mode_1)),
      seq($.a_2, 'b', $.mode_2),
    ),

    a_1: $ => $.a,

    a_2: $ => $.a,

    tail: $ => choice($.x_1, prec.dynamic(2, $.x_2)),

    a: _ => 'a',
  },
});
