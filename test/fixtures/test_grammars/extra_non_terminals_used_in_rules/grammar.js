// This grammar has a non-terminal extra rule, `comment`, that is also used as a symbol in another
// rule.

export default grammar({
  name: "extra_non_terminals_used_in_rules",

  extras: $ => [/\s/, $.comment],

  rules: {
    module: $ => repeat(choice($.word, $.comment)),

    word: _ => /[a-z]+/,

    comment: $ => seq('(*', optional($.comment_text), '*)'),

    comment_text: _ => /[a-z ]+/,
  }
})
