#include "tree_sitter/parser.h"

enum TokenType {
  A,
  B,
  ZW_A,
  ZW_B,
  A_MARKER,
  B_MARKER,
};

void *tree_sitter_ambiguous_stack_merge_external_scanner_create(void) { return NULL; }

void tree_sitter_ambiguous_stack_merge_external_scanner_destroy(void *payload) {}

unsigned tree_sitter_ambiguous_stack_merge_external_scanner_serialize(void *payload, char *buffer) {
  return 0;
}

void tree_sitter_ambiguous_stack_merge_external_scanner_deserialize(
  void *payload,
  const char *buffer,
  unsigned length
) {}

// `x` is `_a` where `_a_marker` is valid or `_b` isn't, and `_b` where `_b_marker` is valid or
// `_a` isn't. Before `z`, `_zw_a`/`_zw_b` emit a zero-width token by the same rule.
bool tree_sitter_ambiguous_stack_merge_external_scanner_scan(
  void *payload,
  TSLexer *lexer,
  const bool *valid_symbols
) {
  bool a = valid_symbols[A_MARKER] || (valid_symbols[A] && !valid_symbols[B]) ||
           (valid_symbols[ZW_A] && !valid_symbols[ZW_B]);
  bool b = valid_symbols[B_MARKER] || (valid_symbols[B] && !valid_symbols[A]) ||
           (valid_symbols[ZW_B] && !valid_symbols[ZW_A]);
  if (a == b) return false;
  while (lexer->lookahead == ' ' || lexer->lookahead == '\n') {
    lexer->advance(lexer, true);
  }
  if (lexer->lookahead == 'x' && (valid_symbols[A] || valid_symbols[B])) {
    lexer->advance(lexer, false);
    lexer->result_symbol = a ? A : B;
    return true;
  }
  if (lexer->lookahead == 'z' && (valid_symbols[ZW_A] || valid_symbols[ZW_B])) {
    lexer->result_symbol = a ? ZW_A : ZW_B;
    return true;
  }
  return false;
}
