#include "tree_sitter/parser.h"

enum { SLASH };

void *tree_sitter_mergeable_internal_external_conflict_external_scanner_create () { return NULL; }
void tree_sitter_mergeable_internal_external_conflict_external_scanner_destroy (void *payload) {}
unsigned tree_sitter_mergeable_internal_external_conflict_external_scanner_serialize(void *payload, char *buffer) { return 0; }
void tree_sitter_mergeable_internal_external_conflict_external_scanner_deserialize(void *payload, const char *buffer, unsigned length) {}

bool tree_sitter_mergeable_internal_external_conflict_external_scanner_scan(
  void *payload,
  TSLexer *lexer,
  const bool *valid_symbols
) {
  while (lexer->lookahead == ' ' || lexer->lookahead == '\t' ||
  lexer->lookahead == '\r' || lexer->lookahead == '\n') {
    lexer->advance(lexer, true);
  }

  if (valid_symbols[SLASH] && lexer->lookahead == '/') {
    lexer->advance(lexer, false);
    lexer->result_symbol = SLASH;
    return true;
  }

  return false;
}
