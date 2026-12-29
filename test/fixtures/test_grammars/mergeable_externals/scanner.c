#include "tree_sitter/parser.h"

enum {
  EXT_A,
  EXT_B,
  ERROR_SENTINEL,
};

void *tree_sitter_mergeable_externals_external_scanner_create() { return NULL; }
void tree_sitter_mergeable_externals_external_scanner_destroy(void *payload) {}
unsigned tree_sitter_mergeable_externals_external_scanner_serialize(void *payload, char *buffer) { return 0; }
void tree_sitter_mergeable_externals_external_scanner_deserialize(void *payload, const char *buffer, unsigned length) {}

bool tree_sitter_mergeable_externals_external_scanner_scan(
  void *payload,
  TSLexer *lexer,
  const bool *valid_symbols
) {
  if (valid_symbols[ERROR_SENTINEL]) {
    return false;
  }

  while (lexer->lookahead == ' ' || lexer->lookahead == '\t' ||
  lexer->lookahead == '\r' || lexer->lookahead == '\n') {
    lexer->advance(lexer, true);
  }

  if (valid_symbols[EXT_A] && lexer->lookahead == '!') {
    lexer->advance(lexer, false);
    lexer->result_symbol = EXT_A;
    return true;
  }

  if (valid_symbols[EXT_B] && lexer->lookahead == '?') {
    lexer->advance(lexer, false);
    lexer->result_symbol = EXT_B;
    return true;
  }

  return false;
}
