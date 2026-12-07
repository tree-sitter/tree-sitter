#include "tree_sitter/parser.h"

enum TokenType {
    MODE_1,
    MODE_2,
    X_1,
    X_2,
    RESET,
};

void *tree_sitter_dynamic_precedence_across_scanner_states_external_scanner_create(void) {
    return calloc(1, sizeof(uint8_t));
}

void tree_sitter_dynamic_precedence_across_scanner_states_external_scanner_destroy(void *payload) {
    free(payload);
}

unsigned tree_sitter_dynamic_precedence_across_scanner_states_external_scanner_serialize(
    void *payload,
    char *buffer
) {
    buffer[0] = (char)*(uint8_t *)payload;
    return 1;
}

void tree_sitter_dynamic_precedence_across_scanner_states_external_scanner_deserialize(
    void *payload,
    const char *buffer,
    unsigned length
) {
    *(uint8_t *)payload = length > 0 ? (uint8_t)buffer[0] : 0;
}

// `!` sets the mode to 1 or 2, as `mode_1` or `mode_2`, whichever is valid. In mode 1, `x` is
// `x_1`, and in mode 2, `x_2`. `;` is `reset`, which sets the mode back to 0.
bool tree_sitter_dynamic_precedence_across_scanner_states_external_scanner_scan(
    void *payload,
    TSLexer *lexer,
    const bool *valid_symbols
) {
    uint8_t *mode = payload;
    while (lexer->lookahead == ' ' || lexer->lookahead == '\n') {
        lexer->advance(lexer, true);
    }
    if (lexer->lookahead == '!' && (valid_symbols[MODE_1] || valid_symbols[MODE_2])) {
        lexer->advance(lexer, false);
        *mode = valid_symbols[MODE_1] ? 1 : 2;
        lexer->result_symbol = *mode == 1 ? MODE_1 : MODE_2;
        return true;
    }
    if (lexer->lookahead == 'x' && *mode != 0) {
        enum TokenType symbol = *mode == 1 ? X_1 : X_2;
        if (!valid_symbols[symbol]) return false;
        lexer->advance(lexer, false);
        lexer->result_symbol = symbol;
        return true;
    }
    if (lexer->lookahead == ';' && valid_symbols[RESET]) {
        lexer->advance(lexer, false);
        *mode = 0;
        lexer->result_symbol = RESET;
        return true;
    }
    return false;
}
