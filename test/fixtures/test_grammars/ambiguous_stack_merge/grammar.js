// The scanner lexes `x` as `_a` in context `a` and as `_b` in context `b`, so after `p ;` or
// `p :` two stack versions read the same items with different tokens. Their heads stay in
// different states, but below them each step ends in the same state in both:
// - With `;`, each `item` has two parses kept as two parallel links between the same nodes.
// - With `:`, each diamond step branches through two distinct states (`branch_1` vs `branch_2`)
//   before reconverging, creating two distinct intermediate stack nodes per step.
// - With `,`, a run of zero-width tokens pushes nodes at the same byte position so merging them
//   hands off from the fast path after `STACK_MERGE_MAX_ZERO_WIDTH_STEPS`.
// Both versions shift `z` into the same state and merge, which must merge each pair of nodes
// below once, not once per path.
export default grammar({
  name: 'ambiguous_stack_merge',

  externals: $ => [$._a, $._b, $._zw_a, $._zw_b, $._a_marker, $._b_marker],

  extras: _ => [/\s/],

  conflicts: $ => [
    [$.context_a, $.context_b],
    [$.item, $._pair_a],
    [$.item, $._pair_b],
    [$._step_1a, $._step_2a],
    [$._step_1b, $._step_2b],
  ],

  rules: {
    // The markers never appear in the text. They tell the scanner which context a state is in
    // where both `_a` and `_b` are valid.
    source_file: $ => choice(
      seq($.context_a, ';', optional($._a_marker), $._items),
      seq($.context_b, ';', optional($._b_marker), $._items),
      seq($.context_a, ':', optional($._a_marker), $._diamonds),
      seq($.context_b, ':', optional($._b_marker), $._diamonds),
      seq($.context_a, ',', optional($._a_marker), $._zero_width),
      seq($.context_b, ',', optional($._b_marker), $._zero_width),
    ),

    context_a: _ => 'p',

    context_b: _ => 'p',

    _items: $ => choice(seq($.item, $._items), 'z'),

    item: $ => choice(
      seq($._a, $._a, $._a, optional($._a_marker)),
      seq($._a, $._pair_a, optional($._a_marker)),
      seq($._b, $._b, $._b, optional($._b_marker)),
      seq($._b, $._pair_b, optional($._b_marker)),
    ),

    _pair_a: $ => seq($._a, $._a),

    _pair_b: $ => seq($._b, $._b),

    _diamonds: $ => choice(
      seq($.branch_1, $.tail_1, $._diamonds),
      seq($.branch_2, $.tail_2, $._diamonds),
      'z',
    ),

    branch_1: $ => choice(
      seq($._step_1a, $._a, optional($._a_marker)),
      seq($._step_1b, $._b, optional($._b_marker)),
    ),

    branch_2: $ => choice(
      seq($._step_2a, $._a, optional($._a_marker)),
      seq($._step_2b, $._b, optional($._b_marker)),
    ),

    _step_1a: $ => $._a,

    _step_2a: $ => $._a,

    _step_1b: $ => $._b,

    _step_2b: $ => $._b,

    tail_1: $ => choice(
      seq($._a, optional($._a_marker)),
      seq($._b, optional($._b_marker)),
    ),

    tail_2: $ => choice(
      seq($._a, optional($._a_marker)),
      seq($._b, optional($._b_marker)),
    ),

    _zero_width: $ => seq($.zw, $.zw, $.zw, $.zw, $.zw, $.zw_end, 'z'),

    zw: $ => choice(
      seq($._zw_a, optional($._a_marker)),
      seq($._zw_b, optional($._b_marker)),
    ),

    zw_end: $ => choice(
      seq($._zw_a, optional($._a_marker)),
      seq($._zw_b, optional($._b_marker)),
    ),
  },
});
