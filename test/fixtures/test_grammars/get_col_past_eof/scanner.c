#include "tree_sitter/parser.h"

void *tree_sitter_get_col_past_eof_external_scanner_create(void) { return NULL; }

void tree_sitter_get_col_past_eof_external_scanner_destroy(void *payload) {}

unsigned tree_sitter_get_col_past_eof_external_scanner_serialize(
  void *payload,
  char *buffer
) {
  return 0;
}

void tree_sitter_get_col_past_eof_external_scanner_deserialize(
  void *payload,
  const char *buffer,
  unsigned length
) {}

bool tree_sitter_get_col_past_eof_external_scanner_scan(
  void *payload,
  TSLexer *lexer,
  const bool *valid_symbols
) {
  for (int i = 0; i < 100000; i++) {
    lexer->advance(lexer, false);
    lexer->get_column(lexer);
  }
  return false;
}
