#include <stdbool.h>
#include <string.h>
#include "./point.h"
#include "./subtree.h"
#include "./tree.h"
#include "./tree_cursor.h"
#include "./language.h"

// TSNode - constructors

TSNode ts_node_new(
  const TSTree *tree,
  const Subtree *subtree,
  Length position,
  TSSymbol alias
) {
  return (TSNode) {
    {position.bytes, position.extent.row, position.extent.column, alias},
    subtree,
    tree,
  };
}

static inline TSNode ts_node__null(void) {
  return ts_node_new(NULL, NULL, length_zero(), 0);
}

static inline TSNode ts_node__from_entry(const TSTree *tree, const TreeCursorEntry *entry) {
  return ts_node_new(tree, entry->subtree, entry->position, ts_tree_cursor_entry_alias(entry));
}

// TSNode - accessors

uint32_t ts_node_start_byte(TSNode self) {
  return self.context[0];
}

TSPoint ts_node_start_point(TSNode self) {
  return (TSPoint) {self.context[1], self.context[2]};
}

static inline uint32_t ts_node__alias(const TSNode *self) {
  return self->context[3];
}

static inline Subtree ts_node__subtree(TSNode self) {
  return *(const Subtree *)self.id;
}

static inline bool ts_node__is_named(const TSLanguage *language, Subtree tree, TSSymbol alias) {
  return alias ? ts_language_symbol_metadata(language, alias).named : ts_subtree_named(tree);
}

static inline bool ts_node__is_relevant(
  const TSLanguage *language,
  Subtree tree,
  TSSymbol alias,
  bool include_anonymous
) {
  return alias
    ? include_anonymous || ts_language_symbol_metadata(language, alias).named
    : ts_subtree_visible(tree) && (include_anonymous || ts_subtree_named(tree));
}

// TSNode - searches with a local cursor

typedef struct {
  uint32_t goal;
  bool include_anonymous;
} ByteSearch;

static TreeCursorDecision ts_tree_cursor__decide_child_for_byte(
  const TreeCursor *self,
  TreeCursorEntry *entry,
  void *payload
) {
  ByteSearch *search = payload;
  Subtree tree = *entry->subtree;
  if (entry->position.bytes + ts_subtree_size(tree).bytes <= search->goal) return TreeCursorSkip;
  if (ts_tree_cursor_entry_is_visible(entry)) {
    if (search->include_anonymous) return TreeCursorMatch;
    TSSymbol alias = ts_tree_cursor_entry_alias(entry);
    return ts_node__is_named(self->tree->language, tree, alias) ? TreeCursorMatch : TreeCursorSkip;
  }
  if (ts_tree_cursor_entry_relevant_child_count(entry, search->include_anonymous)) {
    return TreeCursorDescend;
  }
  return TreeCursorSkip;
}

typedef struct {
  TSFieldId field_id;
  // The field that the children of the entry at this slot inherit. Kept from one decision to the
  // next, so that each child of a deep chain of hidden nodes does not resolve it again.
  const Subtree *parent;
  TSFieldId inherited_field_id;
} FieldSearch;

static TreeCursorDecision ts_tree_cursor__decide_child_with_field(
  const TreeCursor *self,
  TreeCursorEntry *entry,
  void *payload
) {
  FieldSearch *search = payload;
  uint32_t parent_index = self->stack.size - 1;
  const TreeCursorEntry *parent = array_back(&self->stack);
  if (parent->subtree != search->parent) {
    search->parent = parent->subtree;
    search->inherited_field_id = ts_tree_cursor_is_visible(self, parent_index)
      ? 0
      : ts_tree_cursor_resolve_field(self, parent, parent_index - 1);
  }
  TSFieldId entry_field_id = 0;
  if (!ts_subtree_extra(*entry->subtree)) {
    entry_field_id = ts_tree_cursor_entry_field(self->tree->language, *parent->subtree, entry);
    if (!entry_field_id) entry_field_id = search->inherited_field_id;
  }

  if (ts_tree_cursor_entry_is_visible(entry)) {
    return entry_field_id == search->field_id ? TreeCursorMatch : TreeCursorSkip;
  }
  if (!ts_subtree_visible_child_count(*entry->subtree)) return TreeCursorSkip;
  if (
    entry_field_id == search->field_id ||
    ts_tree_cursor_may_have_field(self->tree->language, *entry->subtree, search->field_id)
  ) {
    // The entry is hidden, so its children inherit its field.
    search->parent = entry->subtree;
    search->inherited_field_id = entry_field_id;
    return TreeCursorDescend;
  }
  return TreeCursorSkip;
}

typedef struct {
  const void *id;
  uint32_t start_byte;
  uint32_t end_byte;
} NodeSearch;

static TreeCursorDecision ts_tree_cursor__decide_node(
  const TreeCursor *self,
  TreeCursorEntry *entry,
  void *payload
) {
  (void)self;
  const NodeSearch *search = payload;
  if (entry->subtree == search->id) return TreeCursorMatch;
  if (entry->position.bytes > search->start_byte) return TreeCursorSkipRest;
  Subtree tree = *entry->subtree;
  if (
    ts_subtree_child_count(tree) == 0 ||
    entry->position.bytes + ts_subtree_size(tree).bytes < search->end_byte
  ) return TreeCursorSkip;
  return TreeCursorDescend;
}

// Drops the stack entries before the last visible one at or before `index`, which becomes the
// cursor's root.
static void ts_tree_cursor__drop_ancestors(TreeCursor *self, uint32_t index) {
  while (index > 0 && !ts_tree_cursor_entry_is_visible(&self->stack.contents[index])) index--;
  if (index == 0) return;
  self->root_alias_symbol = ts_tree_cursor_entry_alias(&self->stack.contents[index]);
  self->stack.size -= index;
  memmove(
    self->stack.contents,
    self->stack.contents + index,
    self->stack.size * sizeof(TreeCursorEntry)
  );
}

// Moves a cursor on the tree's root to `node`. Siblings do not overlap, so one child per level
// holds a nonempty node and the search never comes back up: the entries before the last visible
// one can go, when the local stack fills and at the end. A zero-width node can tie with its
// neighbors, so it keeps its whole path.
static bool ts_tree_cursor_goto_node(TreeCursor *self, TSNode node) {
  uint32_t start_byte = ts_node_start_byte(node), end_byte = ts_node_end_byte(node);
  TreeCursorEntry entry;
  if (start_byte == end_byte) {
    NodeSearch search = {node.id, start_byte, end_byte};
    if (!ts_tree_cursor_find(
      self, array_back(&self->stack), ts_tree_cursor__decide_node, &search, &entry
    )) return false;
    ts_tree_cursor_store(ts_tree_cursor_push(self), &entry);
    return true;
  }
  const TSLanguage *language = self->tree->language;
  bool has_entry = ts_tree_cursor_first_entry(language, array_back(&self->stack), &entry);
  Subtree tree = has_entry ? *entry.subtree : NULL_SUBTREE;
  while (has_entry) {
    if (entry.subtree != node.id) {
      if (entry.position.bytes > start_byte) return false;
      if (
        ts_subtree_child_count(tree) == 0 ||
        entry.position.bytes + ts_subtree_size(tree).bytes < end_byte
      ) {
        has_entry = ts_tree_cursor_next_entry_carry(&entry, &tree);
        continue;
      }
    }
    if (self->stack.size == TREE_CURSOR_LOCAL_CAPACITY) {
      ts_tree_cursor__drop_ancestors(self, self->stack.size - 1);
    }
    ts_tree_cursor_store(ts_tree_cursor_push(self), &entry);
    if (entry.subtree == node.id) {
      // Leave room for the steps that follow.
      ts_tree_cursor__drop_ancestors(self, self->stack.size - 2);
      return true;
    }
    TreeCursorEntry child;
    has_entry = ts_tree_cursor_first_entry(language, &entry, &child);
    if (has_entry) {
      entry = child;
      tree = *entry.subtree;
    }
  }
  return false;
}

// TSNode - navigation

// Descends through the hidden child that holds the child at `child_index`, by child counts. When
// `field_id` is given, sets it to the child's field: its own, or else the innermost one that a
// production gives the hidden nodes it was found through. An extra has none and passes none on.
static inline TS_ALWAYS_INLINE TSNode ts_node__child(
  TSNode self,
  uint32_t child_index,
  bool include_anonymous,
  TSFieldId *field_id
) {
  const TSLanguage *language = self.tree->language;
  TreeCursorEntry start, entry;
  ts_tree_cursor_entry_for_node(&start, self);
  TSFieldId inherited_field_id = 0;
  for (;;) {
    Subtree parent = *start.subtree;
    if (!ts_tree_cursor_first_entry(language, &start, &entry)) return ts_node__null();
    // Production zero assigns no fields here. A hidden extra can still assign fields below it.
    bool check_field = field_id && (inherited_field_id || parent.ptr->production_id);

    for (;;) {
      if (ts_tree_cursor_entry_is_visible(&entry)) {
        if (
          include_anonymous ||
          ts_node__is_named(language, *entry.subtree, ts_tree_cursor_entry_alias(&entry))
        ) {
          if (child_index == 0) {
            if (check_field && !ts_subtree_extra(*entry.subtree)) {
              TSFieldId own_field_id = ts_tree_cursor_entry_field(language, parent, &entry);
              *field_id = own_field_id ? own_field_id : inherited_field_id;
            }
            return ts_node__from_entry(self.tree, &entry);
          }
          child_index--;
        }
      } else {
        uint32_t count = ts_tree_cursor_entry_relevant_child_count(&entry, include_anonymous);
        if (child_index < count) {
          if (check_field) {
            if (ts_subtree_extra(*entry.subtree)) {
              inherited_field_id = 0;
            } else {
              TSFieldId own_field_id = ts_tree_cursor_entry_field(language, parent, &entry);
              if (own_field_id) inherited_field_id = own_field_id;
            }
          }
          start = entry;
          break;
        }
        child_index -= count;
      }
      if (!ts_tree_cursor_next_entry(&entry)) return ts_node__null();
    }
  }
}

static inline TSNode ts_node__sibling(TSNode self, bool include_anonymous, bool forward) {
  TREE_CURSOR_LOCAL(cursor);
  ts_tree_cursor_init(&cursor, ts_tree_root_node(self.tree));
  TSNode result = ts_node__null();
  if (ts_tree_cursor_goto_node(&cursor, self)) {
    while (ts_tree_cursor_goto_sibling(&cursor, forward)) {
      const TreeCursorEntry *entry = array_back(&cursor.stack);
      TSSymbol alias = ts_tree_cursor_entry_alias(entry);
      if (ts_node__is_relevant(self.tree->language, *entry->subtree, alias, include_anonymous)) {
        result = ts_node_new(self.tree, entry->subtree, entry->position, alias);
        break;
      }
    }
  }
  ts_tree_cursor_release(&cursor);
  return result;
}

static inline TSNode ts_node__first_child_for_byte(
  TSNode self,
  uint32_t goal,
  bool include_anonymous
) {
  TREE_CURSOR_LOCAL(cursor);
  cursor.tree = self.tree;
  TreeCursorEntry start, match;
  ts_tree_cursor_entry_for_node(&start, self);
  ByteSearch search = {goal, include_anonymous};
  TSNode result = ts_tree_cursor_find(
    &cursor, &start, ts_tree_cursor__decide_child_for_byte, &search, &match
  ) ? ts_node__from_entry(self.tree, &match) : ts_node__null();
  ts_tree_cursor_release(&cursor);
  return result;
}

static inline TSNode ts_node__descendant_for_byte_range(
  TSNode self,
  uint32_t range_start,
  uint32_t range_end,
  bool include_anonymous
) {
  if (range_start > range_end) {
    return ts_node__null();
  }
  const TSLanguage *language = self.tree->language;
  TreeCursorEntry node;
  ts_tree_cursor_entry_for_node(&node, self);
  TSNode last_visible_node = self;

  TreeCursorEntry child;
  bool has_child = ts_tree_cursor_first_entry(language, &node, &child);
  Subtree tree = has_child ? *child.subtree : NULL_SUBTREE;
  while (has_child) {
    uint32_t node_end = child.position.bytes + ts_subtree_size(tree).bytes;

    // Only an empty node can cover a range starting at its end.
    if (node_end < range_end || (node_end == range_start && child.position.bytes != node_end)) {
      has_child = ts_tree_cursor_next_entry_carry(&child, &tree);
      continue;
    }

    if (range_start < child.position.bytes) break;

    TSSymbol alias = ts_tree_cursor_entry_alias(&child);
    if (ts_node__is_relevant(language, tree, alias, include_anonymous)) {
      last_visible_node = ts_node_new(self.tree, child.subtree, child.position, alias);
    }
    node = child;
    has_child = ts_tree_cursor_first_entry(language, &node, &child);
    if (has_child) tree = *child.subtree;
  }

  return last_visible_node;
}

static inline uint64_t ts_node__point_key(TSPoint point) {
  return (uint64_t)point.row << 32 | point.column;
}

static inline TSNode ts_node__descendant_for_point_range(
  TSNode self,
  TSPoint range_start,
  TSPoint range_end,
  bool include_anonymous
) {
  uint64_t start = ts_node__point_key(range_start);
  uint64_t end = ts_node__point_key(range_end);
  if (start > end) {
    return ts_node__null();
  }
  const TSLanguage *language = self.tree->language;
  TreeCursorEntry node;
  ts_tree_cursor_entry_for_node(&node, self);
  TSNode last_visible_node = self;

  bool did_descend = true;
  while (did_descend) {
    did_descend = false;

    TreeCursorEntry child;
    for (
      bool has_child = ts_tree_cursor_first_entry(language, &node, &child);
      has_child;
      has_child = ts_tree_cursor_next_entry(&child)
    ) {
      TSPoint node_end = point_add(child.position.extent, ts_subtree_size(*child.subtree).extent);
      uint64_t end_key = ts_node__point_key(node_end);
      if (end_key < end) continue;
      if (end_key == start && !point_eq(child.position.extent, node_end)) continue;
      if (ts_node__point_key(child.position.extent) > start) break;

      node = child;
      TSSymbol alias = ts_tree_cursor_entry_alias(&node);
      Subtree tree = *node.subtree;
      if (ts_node__is_relevant(language, tree, alias, include_anonymous)) {
        last_visible_node = ts_node_new(self.tree, node.subtree, node.position, alias);
      }
      did_descend = true;
      break;
    }
  }

  return last_visible_node;
}

static inline TS_ALWAYS_INLINE const char *ts_node__field_name_for_child(
  TSNode self,
  uint32_t child_index,
  bool include_anonymous
) {
  TSFieldId field_id = 0;
  ts_node__child(self, child_index, include_anonymous, &field_id);
  return field_id ? self.tree->language->field_names[field_id] : NULL;
}

// TSNode - public

uint32_t ts_node_end_byte(TSNode self) {
  return ts_node_start_byte(self) + ts_subtree_size(ts_node__subtree(self)).bytes;
}

TSPoint ts_node_end_point(TSNode self) {
  return point_add(ts_node_start_point(self), ts_subtree_size(ts_node__subtree(self)).extent);
}

TSSymbol ts_node_symbol(TSNode self) {
  TSSymbol symbol = ts_node__alias(&self);
  if (!symbol) symbol = ts_subtree_symbol(ts_node__subtree(self));
  return ts_language_public_symbol(self.tree->language, symbol);
}

const char *ts_node_type(TSNode self) {
  TSSymbol symbol = ts_node__alias(&self);
  if (!symbol) symbol = ts_subtree_symbol(ts_node__subtree(self));
  return ts_language_symbol_name(self.tree->language, symbol);
}

const TSLanguage *ts_node_language(TSNode self) {
  return ts_tree_language(self.tree);
}

TSSymbol ts_node_grammar_symbol(TSNode self) {
  return ts_subtree_symbol(ts_node__subtree(self));
}

const char *ts_node_grammar_type(TSNode self) {
  TSSymbol symbol = ts_subtree_symbol(ts_node__subtree(self));
  return ts_language_symbol_name(self.tree->language, symbol);
}

char *ts_node_string(TSNode self, bool include_ranges) {
  TSSymbol alias_symbol = ts_node__alias(&self);
  return ts_subtree_string(
    ts_node__subtree(self),
    alias_symbol,
    ts_language_symbol_metadata(self.tree->language, alias_symbol).visible,
    self.tree->language,
    false,
    include_ranges,
    (Length) {ts_node_start_byte(self), ts_node_start_point(self)}
  );
}

bool ts_node_eq(TSNode self, TSNode other) {
  return self.tree == other.tree && self.id == other.id;
}

bool ts_node_is_null(TSNode self) {
  return self.id == 0;
}

bool ts_node_is_extra(TSNode self) {
  return ts_subtree_extra(ts_node__subtree(self));
}

bool ts_node_is_named(TSNode self) {
  return ts_node__is_named(self.tree->language, ts_node__subtree(self), ts_node__alias(&self));
}

bool ts_node_is_missing(TSNode self) {
  return ts_subtree_missing(ts_node__subtree(self));
}

bool ts_node_has_changes(TSNode self) {
  return ts_subtree_has_changes(ts_node__subtree(self));
}

bool ts_node_has_error(TSNode self) {
  return ts_node_is_error(self) ||
    ts_subtree_error_cost(ts_node__subtree(self)) > 0;
}

bool ts_node_is_error(TSNode self) {
  TSSymbol symbol = ts_node_symbol(self);
  return symbol == ts_builtin_sym_error;
}

uint32_t ts_node_descendant_count(TSNode self) {
  return ts_subtree_visible_descendant_count(ts_node__subtree(self)) + 1;
}

TSStateId ts_node_parse_state(TSNode self) {
  return ts_subtree_parse_state(ts_node__subtree(self));
}

TSStateId ts_node_next_parse_state(TSNode self) {
  const TSLanguage *language = self.tree->language;
  uint16_t state = ts_node_parse_state(self);
  if (state == TS_TREE_STATE_NONE) {
    return TS_TREE_STATE_NONE;
  }
  uint16_t symbol = ts_node_grammar_symbol(self);
  return ts_language_next_state(language, state, symbol);
}

TSNode ts_node_parent(TSNode self) {
  TSNode root = ts_tree_root_node(self.tree);
  if (root.id == self.id) return ts_node__null();

  TREE_CURSOR_LOCAL(cursor);
  ts_tree_cursor_init(&cursor, root);
  TSNode result = ts_node__null();
  if (ts_tree_cursor_goto_node(&cursor, self)) {
    for (uint32_t i = cursor.stack.size - 1; i > 0; i--) {
      if (ts_tree_cursor_is_visible(&cursor, i - 1)) {
        result = ts_tree_cursor_node(&cursor, i - 1);
        break;
      }
    }
  }
  ts_tree_cursor_release(&cursor);
  return result;
}

TSNode ts_node_child_with_descendant(TSNode self, TSNode descendant) {
  if (ts_node_eq(self, descendant)) {
    return ts_node__null();
  }
  const TSLanguage *language = self.tree->language;
  TreeCursorEntry start, entry;
  ts_tree_cursor_entry_for_node(&start, self);
  uint32_t start_byte = ts_node_start_byte(descendant), end_byte = ts_node_end_byte(descendant);
  // Only one node per level can hold a nonempty range, but an ancestor can share this node's own
  // range, so that range needs the search by slot.
  bool own_range = start_byte == ts_node_start_byte(self) && end_byte == ts_node_end_byte(self);
  if (start_byte < end_byte && !own_range) {
    bool has_entry = ts_tree_cursor_first_entry(language, &start, &entry);
    Subtree tree = has_entry ? *entry.subtree : NULL_SUBTREE;
    while (has_entry) {
      if (entry.subtree == descendant.id) return ts_node__from_entry(self.tree, &entry);
      if (entry.position.bytes > start_byte) break;
      if (
        ts_subtree_child_count(tree) == 0 ||
        entry.position.bytes + ts_subtree_size(tree).bytes < end_byte
      ) {
        has_entry = ts_tree_cursor_next_entry_carry(&entry, &tree);
        continue;
      }
      if (ts_tree_cursor_entry_is_visible(&entry)) return ts_node__from_entry(self.tree, &entry);
      TreeCursorEntry child;
      has_entry = ts_tree_cursor_first_entry(language, &entry, &child);
      if (has_entry) {
        entry = child;
        tree = *entry.subtree;
      }
    }
    return ts_node__null();
  }

  TREE_CURSOR_LOCAL(cursor);
  cursor.tree = self.tree;
  NodeSearch search = {descendant.id, start_byte, end_byte};
  TSNode result = ts_node__null();
  if (ts_tree_cursor_find(&cursor, &start, ts_tree_cursor__decide_node, &search, &entry)) {
    // A search by slot keeps its path: the first visible node on it holds the descendant.
    const TreeCursorEntry *child = &entry;
    for (uint32_t i = 0; i < cursor.stack.size; i++) {
      if (ts_tree_cursor_entry_is_visible(&cursor.stack.contents[i])) {
        child = &cursor.stack.contents[i];
        break;
      }
    }
    result = ts_node__from_entry(self.tree, child);
  }
  ts_tree_cursor_release(&cursor);
  return result;
}

TSNode ts_node_child(TSNode self, uint32_t child_index) {
  return ts_node__child(self, child_index, true, NULL);
}

TSNode ts_node_named_child(TSNode self, uint32_t child_index) {
  return ts_node__child(self, child_index, false, NULL);
}

// Not inlined, so that the query cursor's frame does not carry the local cursor.
TS_NOINLINE TSNode ts_node_child_by_field_id(TSNode self, TSFieldId field_id) {
  if (!ts_tree_cursor_may_have_field(self.tree->language, ts_node__subtree(self), field_id)) {
    return ts_node__null();
  }
  TREE_CURSOR_LOCAL(cursor);
  ts_tree_cursor_init(&cursor, self);
  FieldSearch search = {.field_id = field_id};
  TreeCursorEntry match;
  TSNode result = ts_tree_cursor_find(
    &cursor, array_back(&cursor.stack), ts_tree_cursor__decide_child_with_field, &search, &match
  ) ? ts_node__from_entry(self.tree, &match) : ts_node__null();
  ts_tree_cursor_release(&cursor);
  return result;
}

const char *ts_node_field_name_for_child(TSNode self, uint32_t child_index) {
  return ts_node__field_name_for_child(self, child_index, true);
}

const char *ts_node_field_name_for_named_child(TSNode self, uint32_t named_child_index) {
  return ts_node__field_name_for_child(self, named_child_index, false);
}

TSNode ts_node_child_by_field_name(
  TSNode self,
  const char *name,
  uint32_t name_length
) {
  TSFieldId field_id = ts_language_field_id_for_name(
    self.tree->language,
    name,
    name_length
  );
  return ts_node_child_by_field_id(self, field_id);
}

uint32_t ts_node_child_count(TSNode self) {
  Subtree tree = ts_node__subtree(self);
  if (ts_subtree_child_count(tree) > 0) {
    return tree.ptr->visible_child_count;
  } else {
    return 0;
  }
}

uint32_t ts_node_named_child_count(TSNode self) {
  Subtree tree = ts_node__subtree(self);
  if (ts_subtree_child_count(tree) > 0) {
    return tree.ptr->named_child_count;
  } else {
    return 0;
  }
}

TSNode ts_node_next_sibling(TSNode self) {
  return ts_node__sibling(self, true, true);
}

TSNode ts_node_next_named_sibling(TSNode self) {
  return ts_node__sibling(self, false, true);
}

TSNode ts_node_prev_sibling(TSNode self) {
  return ts_node__sibling(self, true, false);
}

TSNode ts_node_prev_named_sibling(TSNode self) {
  return ts_node__sibling(self, false, false);
}

TSNode ts_node_first_child_for_byte(TSNode self, uint32_t byte) {
  return ts_node__first_child_for_byte(self, byte, true);
}

TSNode ts_node_first_named_child_for_byte(TSNode self, uint32_t byte) {
  return ts_node__first_child_for_byte(self, byte, false);
}

TSNode ts_node_descendant_for_byte_range(
  TSNode self,
  uint32_t start,
  uint32_t end
) {
  return ts_node__descendant_for_byte_range(self, start, end, true);
}

TSNode ts_node_named_descendant_for_byte_range(
  TSNode self,
  uint32_t start,
  uint32_t end
) {
  return ts_node__descendant_for_byte_range(self, start, end, false);
}

TSNode ts_node_descendant_for_point_range(
  TSNode self,
  TSPoint start,
  TSPoint end
) {
  return ts_node__descendant_for_point_range(self, start, end, true);
}

TSNode ts_node_named_descendant_for_point_range(
  TSNode self,
  TSPoint start,
  TSPoint end
) {
  return ts_node__descendant_for_point_range(self, start, end, false);
}

void ts_node_edit(TSNode *self, const TSInputEdit *edit) {
  uint32_t start_byte = ts_node_start_byte(*self);
  TSPoint start_point = ts_node_start_point(*self);

  ts_point_edit(&start_point, &start_byte, edit);

  self->context[0] = start_byte;
  self->context[1] = start_point.row;
  self->context[2] = start_point.column;
}
