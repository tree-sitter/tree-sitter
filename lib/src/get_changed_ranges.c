#include "./get_changed_ranges.h"
#include "./subtree.h"
#include "./error_costs.h"
#include "./tree_cursor.h"

// #define DEBUG_GET_CHANGED_RANGES

static void ts_range_array_add(
  TSRangeArray *self,
  Length start,
  Length end
) {
  if (self->size > 0) {
    TSRange *last_range = array_back(self);
    if (start.bytes <= last_range->end_byte) {
      last_range->end_byte = end.bytes;
      last_range->end_point = end.extent;
      return;
    }
  }

  if (start.bytes < end.bytes) {
    TSRange range = { start.extent, end.extent, start.bytes, end.bytes };
    array_push(self, range);
  }
}

bool ts_range_array_intersects(
  const TSRangeArray *self,
  uint32_t start_index,
  uint32_t start_byte,
  uint32_t end_byte
) {
  for (uint32_t i = start_index; i < self->size; i++) {
    TSRange *range = array_get(self, i);
    if (range->end_byte > start_byte) {
      if (range->start_byte >= end_byte) break;
      return true;
    }
  }
  return false;
}

void ts_range_array_get_changed_ranges(
  const TSRange *old_ranges, uint32_t old_range_count,
  const TSRange *new_ranges, uint32_t new_range_count,
  TSRangeArray *differences
) {
  uint32_t new_index = 0;
  uint32_t old_index = 0;
  Length current_position = length_zero();
  bool in_old_range = false;
  bool in_new_range = false;

  while (old_index < old_range_count || new_index < new_range_count) {
    const TSRange *old_range = &old_ranges[old_index];
    const TSRange *new_range = &new_ranges[new_index];

    Length next_old_position;
    if (in_old_range) {
      next_old_position = (Length) {.extent = old_range->end_point, .bytes = old_range->end_byte};
    } else if (old_index < old_range_count) {
      next_old_position = (Length) {.extent = old_range->start_point, .bytes = old_range->start_byte};
    } else {
      next_old_position = LENGTH_MAX;
    }

    Length next_new_position;
    if (in_new_range) {
      next_new_position = (Length) {.extent = new_range->end_point, .bytes = new_range->end_byte};
    } else if (new_index < new_range_count) {
      next_new_position = (Length) {.extent = new_range->start_point, .bytes = new_range->start_byte};
    } else {
      next_new_position = LENGTH_MAX;
    }

    if (next_old_position.bytes < next_new_position.bytes) {
      if (in_old_range != in_new_range) {
        ts_range_array_add(differences, current_position, next_old_position);
      }
      if (in_old_range) old_index++;
      current_position = next_old_position;
      in_old_range = !in_old_range;
    } else if (next_new_position.bytes < next_old_position.bytes) {
      if (in_old_range != in_new_range) {
        ts_range_array_add(differences, current_position, next_new_position);
      }
      if (in_new_range) new_index++;
      current_position = next_new_position;
      in_new_range = !in_new_range;
    } else {
      if (in_old_range != in_new_range) {
        ts_range_array_add(differences, current_position, next_new_position);
      }
      if (in_old_range) old_index++;
      if (in_new_range) new_index++;
      in_old_range = !in_old_range;
      in_new_range = !in_new_range;
      current_position = next_new_position;
    }
  }
}

void ts_range_edit(TSRange *range, const TSInputEdit *edit) {
  if (range->end_byte >= edit->old_end_byte) {
    if (range->end_byte != UINT32_MAX) {
      range->end_byte = edit->new_end_byte + (range->end_byte - edit->old_end_byte);
      range->end_point = point_add(
        edit->new_end_point,
        point_sub(range->end_point, edit->old_end_point)
      );
      if (range->end_byte < edit->new_end_byte) {
        range->end_byte = UINT32_MAX;
        range->end_point = POINT_MAX;
      }
    }
  } else if (range->end_byte > edit->start_byte) {
    range->end_byte = edit->start_byte;
    range->end_point = edit->start_point;
  }

  if (range->start_byte >= edit->old_end_byte) {
    range->start_byte = edit->new_end_byte + (range->start_byte - edit->old_end_byte);
    range->start_point = point_add(
      edit->new_end_point,
      point_sub(range->start_point, edit->old_end_point)
    );
    if (range->start_byte < edit->new_end_byte) {
      range->start_byte = UINT32_MAX;
      range->start_point = POINT_MAX;
    }
  } else if (range->start_byte > edit->start_byte) {
    range->start_byte = edit->start_byte;
    range->start_point = edit->start_point;
  }
}

// Walks a tree for comparison, stopping at each visible node and, separately, at the padding before
// it. Entries hold where their node's content starts, so in a node's padding the iterator spans
// from the end of the previous node to that point.
typedef struct {
  TreeCursor cursor;
  const TSLanguage *language;
  uint32_t visible_depth;
  bool in_padding;
  Subtree prev_external_subtree;
} Iterator;

static Iterator iterator_new(
  TreeCursor *cursor,
  const Subtree *tree,
  const TSLanguage *language
) {
  array_clear(&cursor->stack);
  *ts_tree_cursor_push(cursor) = (TreeCursorEntry) {
    .subtree = tree,
    .position = ts_subtree_padding(*tree),
  };
  return (Iterator) {
    .cursor = *cursor,
    .language = language,
    .visible_depth = 1,
    .in_padding = false,
    .prev_external_subtree = NULL_SUBTREE,
  };
}

static bool iterator_done(Iterator *self) {
  return self->cursor.stack.size == 0;
}

static Length iterator_end_position(Iterator *self) {
  const TreeCursorEntry *entry = array_back(&self->cursor.stack);
  if (self->in_padding) return entry->position;
  return length_add(entry->position, ts_subtree_size(*entry->subtree));
}

static uint32_t iterator_start_byte(const Iterator *self) {
  const TreeCursorEntry *entry = array_back(&self->cursor.stack);
  uint32_t result = entry->position.bytes;
  if (self->in_padding) result -= ts_subtree_padding(*entry->subtree).bytes;
  return result;
}

static uint32_t iterator_end_byte(const Iterator *self) {
  const TreeCursorEntry *entry = array_back(&self->cursor.stack);
  uint32_t result = entry->position.bytes;
  if (!self->in_padding) result += ts_subtree_size(*entry->subtree).bytes;
  return result;
}

static bool iterator_tree_is_visible(const Iterator *self) {
  return ts_tree_cursor_entry_is_visible(array_back(&self->cursor.stack));
}

// The innermost visible entry that holds the iterator's span.
static const TreeCursorEntry *iterator_visible_entry(const Iterator *self) {
  uint32_t i = self->cursor.stack.size - 1;
  if (self->in_padding) i--;
  while (!ts_tree_cursor_entry_is_visible(array_get(&self->cursor.stack, i))) i--;
  return array_get(&self->cursor.stack, i);
}

static void iterator_ascend(Iterator *self) {
  if (iterator_done(self)) return;
  if (iterator_tree_is_visible(self) && !self->in_padding) self->visible_depth--;
  if (array_back(&self->cursor.stack)->child_index > 0) self->in_padding = false;
  self->cursor.stack.size--;
}

static bool iterator_descend(Iterator *self, uint32_t goal_position) {
  if (self->in_padding) return false;
  for (;;) {
    TreeCursorEntry *entry = ts_tree_cursor_push(&self->cursor);
    bool has_entry = ts_tree_cursor_first_entry(self->language, entry - 1, entry);
    for (; has_entry; has_entry = ts_tree_cursor_next_entry(entry)) {
      if (entry->position.bytes + ts_subtree_size(*entry->subtree).bytes > goal_position) break;
      if (ts_subtree_has_external_tokens(*entry->subtree)) {
        self->prev_external_subtree = *entry->subtree;
      }
    }
    if (!has_entry) {
      self->cursor.stack.size--;
      return false;
    }

    if (iterator_tree_is_visible(self)) {
      if (entry->position.bytes > goal_position) {
        self->in_padding = true;
      } else {
        self->visible_depth++;
      }
      return true;
    }
  }
}

static void iterator_advance(Iterator *self) {
  if (self->in_padding) {
    self->in_padding = false;
    if (iterator_tree_is_visible(self)) {
      self->visible_depth++;
    } else {
      iterator_descend(self, 0);
    }
    return;
  }

  for (;;) {
    if (iterator_tree_is_visible(self)) self->visible_depth--;
    if (self->cursor.stack.size == 1) {
      self->cursor.stack.size = 0;
      return;
    }

    TreeCursorEntry *entry = array_back(&self->cursor.stack);
    if (ts_subtree_has_external_tokens(*entry->subtree)) {
      self->prev_external_subtree = *entry->subtree;
    }
    if (ts_tree_cursor_next_entry(entry)) {
      if (iterator_tree_is_visible(self)) {
        if (ts_subtree_padding(*entry->subtree).bytes > 0) {
          self->in_padding = true;
        } else {
          self->visible_depth++;
        }
      } else {
        iterator_descend(self, 0);
      }
      break;
    }
    self->cursor.stack.size--;
  }
}

// Ascends both iterators through each parent that both trees share at the same position.
static void iterator_ascend_shared(Iterator *old_iter, Iterator *new_iter) {
  if (old_iter->in_padding || new_iter->in_padding) return;
  for (;;) {
    uint32_t old_size = old_iter->cursor.stack.size, new_size = new_iter->cursor.stack.size;
    if (old_size < 2 || new_size < 2) return;
    // A stack runs from the root to the iterator's node, so the parent is second from the top.
    const TreeCursorEntry *old_parent = array_get(&old_iter->cursor.stack, old_size - 2);
    const TreeCursorEntry *new_parent = array_get(&new_iter->cursor.stack, new_size - 2);
    // Parents are never inline, so equal pointers mean the same node.
    if (
      old_parent->subtree->ptr != new_parent->subtree->ptr ||
      old_parent->position.bytes != new_parent->position.bytes
    ) return;
    iterator_ascend(old_iter);
    iterator_ascend(new_iter);
  }
}

static Subtree iterator_prev_external_token(Iterator *self) {
  if (self->prev_external_subtree.ptr && self->prev_external_subtree.ptr->child_count > 0) {
    self->prev_external_subtree = ts_subtree_last_external_token(self->prev_external_subtree);
  }
  return self->prev_external_subtree;
}

typedef enum {
  IteratorDiffers,
  IteratorMayDiffer,
  IteratorMatches,
} IteratorComparison;

static IteratorComparison iterator_compare(
  Iterator *old_iter,
  Iterator *new_iter
) {
  const TreeCursorEntry *old_entry = iterator_visible_entry(old_iter);
  const TreeCursorEntry *new_entry = iterator_visible_entry(new_iter);
  Subtree old_tree = *old_entry->subtree;
  Subtree new_tree = *new_entry->subtree;
  TSSymbol old_symbol = ts_subtree_symbol(old_tree);
  TSSymbol new_symbol = ts_subtree_symbol(new_tree);

  if (
    ts_tree_cursor_entry_alias(old_entry) != ts_tree_cursor_entry_alias(new_entry) ||
    old_symbol != new_symbol
  ) return IteratorDiffers;

  uint32_t old_start = old_entry->position.bytes - ts_subtree_padding(old_tree).bytes;
  uint32_t new_start = new_entry->position.bytes - ts_subtree_padding(new_tree).bytes;
  uint32_t old_size = ts_subtree_size(old_tree).bytes;
  uint32_t new_size = ts_subtree_size(new_tree).bytes;
  TSStateId old_state = ts_subtree_parse_state(old_tree);
  TSStateId new_state = ts_subtree_parse_state(new_tree);
  bool old_has_external_tokens = ts_subtree_has_external_tokens(old_tree);
  bool new_has_external_tokens = ts_subtree_has_external_tokens(new_tree);
  uint32_t old_error_cost = ts_subtree_error_cost(old_tree);
  uint32_t new_error_cost = ts_subtree_error_cost(new_tree);

  if (
    old_start != new_start ||
    old_symbol == ts_builtin_sym_error ||
    old_size != new_size ||
    old_state == TS_TREE_STATE_NONE ||
    new_state == TS_TREE_STATE_NONE ||
    ((old_state == ERROR_STATE) != (new_state == ERROR_STATE)) ||
    old_error_cost != new_error_cost ||
    // Error recovery isn't local, so a rebuilt subtree containing an error can differ inside even
    // when its summary matches.
    (old_error_cost > 0 && old_tree.ptr != new_tree.ptr) ||
    old_has_external_tokens != new_has_external_tokens ||
    ts_subtree_has_changes(old_tree) ||
    (
      old_has_external_tokens &&
      old_iter->prev_external_subtree.ptr != new_iter->prev_external_subtree.ptr &&
      !ts_subtree_external_scanner_state_eq(
        iterator_prev_external_token(old_iter),
        iterator_prev_external_token(new_iter)
      )
    )
  ) {
    return IteratorMayDiffer;
  }

  return IteratorMatches;
}

#ifdef DEBUG_GET_CHANGED_RANGES
static inline void iterator_print_state(Iterator *self) {
  TreeCursorEntry entry = *array_back(&self->cursor.stack);
  const char *name = ts_language_symbol_name(self->language, ts_subtree_symbol(*entry.subtree));
  printf(
    "(%-25s %s\t depth:%u [%u - %u])",
    name, self->in_padding ? "(p)" : "   ",
    self->visible_depth,
    iterator_start_byte(self),
    iterator_end_byte(self)
  );
}
#endif

uint32_t ts_subtree_get_changed_ranges(
  const Subtree *old_tree, const Subtree *new_tree,
  TreeCursor *cursor1, TreeCursor *cursor2,
  const TSLanguage *language,
  const TSRangeArray *included_range_differences,
  TSRange **ranges
) {
  TSRangeArray results = array_new();

  Iterator old_iter = iterator_new(cursor1, old_tree, language);
  Iterator new_iter = iterator_new(cursor2, new_tree, language);

  uint32_t included_range_difference_index = 0;

  Length position = ts_subtree_padding(*old_tree);
  Length next_position = ts_subtree_padding(*new_tree);
  if (position.bytes < next_position.bytes) {
    ts_range_array_add(&results, position, next_position);
    position = next_position;
  } else if (position.bytes > next_position.bytes) {
    ts_range_array_add(&results, next_position, position);
    next_position = position;
  }

  do {
    #ifdef DEBUG_GET_CHANGED_RANGES
    printf("At [%-2u, %-2u] Compare ", position.extent.row, position.extent.column);
    iterator_print_state(&old_iter);
    printf("\tvs\t");
    iterator_print_state(&new_iter);
    puts("");
    #endif

    // Compare the old and new subtrees.
    IteratorComparison comparison = iterator_compare(&old_iter, &new_iter);

    // Even if the two subtrees appear to be identical, they could differ
    // internally if they contain a range of text that was previously
    // excluded from the parse, and is now included, or vice-versa.
    if (comparison == IteratorMatches && ts_range_array_intersects(
      included_range_differences,
      included_range_difference_index,
      position.bytes,
      iterator_end_byte(&old_iter)
    )) {
      comparison = IteratorMayDiffer;
    }

    // A match only shows that a whole subtree is unchanged. Partway through one, after ascending
    // past a change inside it, its remaining children can still differ.
    if (
      comparison == IteratorMatches &&
      (
        (!old_iter.in_padding && iterator_start_byte(&old_iter) < position.bytes) ||
        (!new_iter.in_padding && iterator_start_byte(&new_iter) < position.bytes)
      )
    ) {
      comparison = IteratorMayDiffer;
    }

    bool is_changed = false;
    switch (comparison) {
      // If the subtrees are definitely identical, move to the end
      // of both subtrees, or of the shared subtrees around them.
      case IteratorMatches:
        iterator_ascend_shared(&old_iter, &new_iter);
        next_position = iterator_end_position(&old_iter);
        break;

      // If the subtrees might differ internally, descend into both
      // subtrees, finding the first child that spans the current position.
      case IteratorMayDiffer:
        if (iterator_descend(&old_iter, position.bytes)) {
          if (!iterator_descend(&new_iter, position.bytes)) {
            is_changed = true;
            next_position = iterator_end_position(&old_iter);
          }
        } else if (iterator_descend(&new_iter, position.bytes)) {
          is_changed = true;
          next_position = iterator_end_position(&new_iter);
        } else {
          next_position = length_min(
            iterator_end_position(&old_iter),
            iterator_end_position(&new_iter)
          );
        }
        break;

      // If the subtrees are different, record a change and then move
      // to the end of both subtrees.
      case IteratorDiffers:
        is_changed = true;
        next_position = length_min(
          iterator_end_position(&old_iter),
          iterator_end_position(&new_iter)
        );
        break;
    }

    // Ensure that both iterators are caught up to the current position.
    while (
      !iterator_done(&old_iter) &&
      iterator_end_byte(&old_iter) <= next_position.bytes
    ) iterator_advance(&old_iter);
    while (
      !iterator_done(&new_iter) &&
      iterator_end_byte(&new_iter) <= next_position.bytes
    ) iterator_advance(&new_iter);

    // Ensure that both iterators are at the same depth in the tree.
    while (old_iter.visible_depth > new_iter.visible_depth) {
      iterator_ascend(&old_iter);
    }
    while (new_iter.visible_depth > old_iter.visible_depth) {
      iterator_ascend(&new_iter);
    }

    if (is_changed) {
      #ifdef DEBUG_GET_CHANGED_RANGES
      printf(
        "  change: [[%u, %u] - [%u, %u]]\n",
        position.extent.row + 1, position.extent.column,
        next_position.extent.row + 1, next_position.extent.column
      );
      #endif

      ts_range_array_add(&results, position, next_position);
    }

    position = next_position;

    // Keep track of the current position in the included range differences
    // array in order to avoid scanning the entire array on each iteration.
    while (included_range_difference_index < included_range_differences->size) {
      const TSRange *range = array_get(included_range_differences,
        included_range_difference_index
      );
      if (range->end_byte <= position.bytes) {
        included_range_difference_index++;
      } else {
        break;
      }
    }
  } while (!iterator_done(&old_iter) && !iterator_done(&new_iter));

  Length old_size = ts_subtree_total_size(*old_tree);
  Length new_size = ts_subtree_total_size(*new_tree);
  if (old_size.bytes < new_size.bytes) {
    ts_range_array_add(&results, old_size, new_size);
  } else if (new_size.bytes < old_size.bytes) {
    ts_range_array_add(&results, new_size, old_size);
  }

  *cursor1 = old_iter.cursor;
  *cursor2 = new_iter.cursor;
  *ranges = results.contents;
  return results.size;
}
