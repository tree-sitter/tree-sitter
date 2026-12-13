#include "tree_sitter/api.h"
#include "./tree_cursor.h"
#include "./language.h"
#include "./tree.h"

_Static_assert(
  sizeof(TreeCursor) <= sizeof(TSTreeCursor),
  "TreeCursor must fit within TSTreeCursor"
);

// Entries

bool ts_tree_cursor_is_visible(const TreeCursor *self, uint32_t index) {
  return index == 0 || ts_tree_cursor_entry_is_visible(array_get(&self->stack, index));
}

TSNode ts_tree_cursor_node(const TreeCursor *self, uint32_t index) {
  const TreeCursorEntry *entry = array_get(&self->stack, index);
  TSSymbol alias = index > 0
    ? ts_tree_cursor_entry_alias(entry)
    : ts_subtree_extra(*entry->subtree) ? 0 : self->root_alias_symbol;
  return ts_node_new(self->tree, entry->subtree, entry->position, alias);
}

// The number of visible nodes in the entry's subtree, counting the entry itself.
static inline uint32_t ts_tree_cursor__visible_count(const TreeCursorEntry *entry) {
  return ts_subtree_visible_descendant_count(*entry->subtree) + ts_tree_cursor_entry_is_visible(entry);
}

// Return a position that, when `b` is added to it, yields `a`. This
// can only be computed if `b` has zero rows. Otherwise, this function
// returns `LENGTH_UNDEFINED`, and the caller needs to recompute
// the position some other way.
static inline Length length_backtrack(Length a, Length b) {
  if (length_is_undefined(a) || b.extent.row != 0) {
    return LENGTH_UNDEFINED;
  }

  Length result;
  result.bytes = a.bytes - b.bytes;
  result.extent.row = a.extent.row;
  result.extent.column = a.extent.column - b.extent.column;
  return result;
}

static bool ts_tree_cursor__previous_entry(const TreeCursorEntry *parent, TreeCursorEntry *entry) {
  if (entry->child_index == 0) return false;
  Length position = length_backtrack(entry->position, ts_subtree_padding(*entry->subtree));
  entry->subtree--;
  entry->child_index--;
  Subtree child = *entry->subtree;
  entry->structural_child_index -= !ts_subtree_extra(child);
  position = length_backtrack(position, ts_subtree_size(child));

  // Subtracting a length that spans rows loses its column, so add up the earlier siblings instead.
  if (length_is_undefined(position)) {
    const Subtree *children = ts_subtree_children(*parent->subtree);
    position = parent->position;
    if (entry->child_index > 0) {
      position = length_add(position, ts_subtree_size(children[0]));
      for (uint32_t i = 1; i < entry->child_index; i++) {
        position = length_add(position, ts_subtree_total_size(children[i]));
      }
      position = length_add(position, ts_subtree_padding(*entry->subtree));
    }
  }
  entry->position = position;
  return true;
}

TS_COLD void ts_tree_cursor_grow(TreeCursor *self) {
  array_reserve(&self->stack, self->stack.capacity ? 2 * self->stack.capacity : 8);
}

// The field that `parent`'s production gives `entry`, one of its children, if any.
static TSFieldId ts_tree_cursor__own_field(
  const TSLanguage *language,
  const TreeCursorEntry *parent,
  const TreeCursorEntry *entry
) {
  const TSFieldMapEntry *map, *map_end;
  ts_language_field_map(language, parent->subtree->ptr->production_id, &map, &map_end);
  for (; map < map_end; map++) {
    if (!map->inherited && map->child_index == entry->structural_child_index) return map->field_id;
  }
  return 0;
}

// The field of `entry`, a child of the stack entry at `parent_index`: the innermost field that a
// production gives it or one of its hidden ancestors. A visible ancestor or an extra ends the
// search.
static TSFieldId ts_tree_cursor__resolve_field(
  const TreeCursor *self,
  const TreeCursorEntry *entry,
  uint32_t parent_index
) {
  for (;;) {
    if (ts_subtree_extra(*entry->subtree)) return 0;
    const TreeCursorEntry *parent = array_get(&self->stack, parent_index);
    TSFieldId field_id = ts_tree_cursor__own_field(self->tree->language, parent, entry);
    if (field_id || ts_tree_cursor_is_visible(self, parent_index)) return field_id;
    entry = parent;
    parent_index--;
  }
}

TSFieldId ts_tree_cursor_field_id(const TreeCursor *self, uint32_t index) {
  if (index == 0) return 0;
  return ts_tree_cursor__resolve_field(self, array_get(&self->stack, index), index - 1);
}

// Searching

typedef enum {
  TreeCursorSkip,
  TreeCursorSkipRest,
  TreeCursorDescend,
  TreeCursorMatch,
} TreeCursorDecision;

// Copies an entry field by field, so that one held in registers is stored without a temporary.
static inline void ts_tree_cursor__store(TreeCursorEntry *slot, const TreeCursorEntry *entry) {
  slot->subtree = entry->subtree;
  slot->alias_sequence = entry->alias_sequence;
  slot->position.extent.row = entry->position.extent.row;
  slot->position.extent.column = entry->position.extent.column;
  slot->position.bytes = entry->position.bytes;
  slot->child_index = entry->child_index;
  slot->sibling_count = entry->sibling_count;
  slot->structural_child_index = entry->structural_child_index;
  slot->descendant_index = entry->descendant_index;
}

// Visits the descendants of the cursor's current node in order, entering the ones that `decide`
// descends into. On a match, leaves the cursor there and returns true. Otherwise, leaves the
// cursor unchanged.
static inline TS_ALWAYS_INLINE bool ts_tree_cursor__find(
  TreeCursor *self,
  TreeCursorDecision (*decide)(const TreeCursor *, TreeCursorEntry *, void *),
  void *payload
) {
  const TSLanguage *language = self->tree->language;
  uint32_t initial_size = self->stack.size;
  TreeCursorEntry entry;
  bool has_entry = ts_tree_cursor_first_entry(language, array_back(&self->stack), &entry);
  for (;;) {
    if (has_entry) {
      switch (decide(self, &entry, payload)) {
        case TreeCursorMatch:
          ts_tree_cursor__store(ts_tree_cursor_push(self), &entry);
          return true;
        case TreeCursorDescend: {
          TreeCursorEntry child;
          has_entry = ts_tree_cursor_first_entry(language, &entry, &child);
          ts_tree_cursor__store(ts_tree_cursor_push(self), &entry);
          entry = child;
          continue;
        }
        case TreeCursorSkip:
          has_entry = ts_tree_cursor_next_entry(&entry);
          continue;
        case TreeCursorSkipRest:
          break;
      }
    }
    if (self->stack.size == initial_size) return false;
    entry = array_pop(&self->stack);
    has_entry = ts_tree_cursor_next_entry(&entry);
  }
}

// TSTreeCursor - lifecycle

TSTreeCursor ts_tree_cursor_new(TSNode node) {
  TreeCursor cursor = {0};
  ts_tree_cursor_init(&cursor, node);
  TSTreeCursor self = {0};
  memcpy(&self, &cursor, sizeof(cursor));
  return self;
}

void ts_tree_cursor_reset(TSTreeCursor *_self, TSNode node) {
  ts_tree_cursor_init((TreeCursor *)_self, node);
}

void ts_tree_cursor_init(TreeCursor *self, TSNode node) {
  self->tree = node.tree;
  self->root_alias_symbol = node.context[3];
  array_clear(&self->stack);
  ts_tree_cursor_entry_for_node(ts_tree_cursor_push(self), node);
}

void ts_tree_cursor_delete(TSTreeCursor *_self) {
  TreeCursor *self = (TreeCursor *)_self;
  array_delete(&self->stack);
}

// TSTreeCursor - walking the tree

TreeCursorStep ts_tree_cursor_goto_first_child_internal(TSTreeCursor *_self) {
  TreeCursor *self = (TreeCursor *)_self;
  uint32_t descendant_index =
    array_back(&self->stack)->descendant_index + ts_tree_cursor_is_visible(self, self->stack.size - 1);
  TreeCursorEntry *entry = ts_tree_cursor_push(self);
  for (
    bool has_entry = ts_tree_cursor_first_entry(self->tree->language, entry - 1, entry);
    has_entry;
    has_entry = ts_tree_cursor_next_entry(entry)
  ) {
    entry->descendant_index = descendant_index;
    if (ts_tree_cursor_entry_is_visible(entry)) return TreeCursorStepVisible;
    if (ts_subtree_visible_child_count(*entry->subtree) > 0) return TreeCursorStepHidden;
    descendant_index += ts_tree_cursor__visible_count(entry);
  }
  self->stack.size--;
  return TreeCursorStepNone;
}

bool ts_tree_cursor_goto_first_child(TSTreeCursor *self) {
  for (;;) {
    switch (ts_tree_cursor_goto_first_child_internal(self)) {
      case TreeCursorStepHidden:
        continue;
      case TreeCursorStepVisible:
        return true;
      default:
        return false;
    }
  }
}

static TreeCursorStep ts_tree_cursor__goto_last_child(TreeCursor *self) {
  const TreeCursorEntry *parent = array_back(&self->stack);
  uint32_t descendant_index = parent->descendant_index + ts_tree_cursor_is_visible(self, self->stack.size - 1);
  TreeCursorEntry entry, last_entry = {0};
  TreeCursorStep last_step = TreeCursorStepNone;
  for (
    bool has_entry = ts_tree_cursor_first_entry(self->tree->language, parent, &entry);
    has_entry;
    has_entry = ts_tree_cursor_next_entry(&entry)
  ) {
    entry.descendant_index = descendant_index;
    if (ts_tree_cursor_entry_is_visible(&entry)) {
      last_entry = entry;
      last_step = TreeCursorStepVisible;
    } else if (ts_subtree_visible_child_count(*entry.subtree) > 0) {
      last_entry = entry;
      last_step = TreeCursorStepHidden;
    }
    descendant_index += ts_tree_cursor__visible_count(&entry);
  }
  if (last_step != TreeCursorStepNone) *ts_tree_cursor_push(self) = last_entry;
  return last_step;
}

bool ts_tree_cursor_goto_last_child(TSTreeCursor *_self) {
  TreeCursor *self = (TreeCursor *)_self;
  for (;;) {
    switch (ts_tree_cursor__goto_last_child(self)) {
      case TreeCursorStepHidden:
        continue;
      case TreeCursorStepVisible:
        return true;
      default:
        return false;
    }
  }
}

typedef struct {
  uint32_t goal_byte;
  TSPoint goal_point;
  uint32_t visible_child_index;
  uint32_t descendant_index;
} ByteAndPointSearch;

static TreeCursorDecision ts_tree_cursor__decide_child_for_byte_and_point(
  const TreeCursor *self,
  TreeCursorEntry *entry,
  void *payload
) {
  (void)self;
  ByteAndPointSearch *search = payload;
  Length end = length_add(entry->position, ts_subtree_size(*entry->subtree));
  bool is_visible = ts_tree_cursor_entry_is_visible(entry);
  uint32_t visible_child_count = ts_subtree_visible_child_count(*entry->subtree);
  entry->descendant_index = search->descendant_index;
  if (end.bytes > search->goal_byte && point_gt(end.extent, search->goal_point)) {
    if (is_visible) return TreeCursorMatch;
    if (visible_child_count > 0) return TreeCursorDescend;
  } else {
    search->visible_child_index += is_visible ? 1 : visible_child_count;
  }
  search->descendant_index += ts_tree_cursor__visible_count(entry);
  return TreeCursorSkip;
}

static inline int64_t ts_tree_cursor_goto_first_child_for_byte_and_point(
  TSTreeCursor *_self,
  uint32_t goal_byte,
  TSPoint goal_point
) {
  TreeCursor *self = (TreeCursor *)_self;
  ByteAndPointSearch search = {
    .goal_byte = goal_byte,
    .goal_point = goal_point,
    .descendant_index =
      array_back(&self->stack)->descendant_index + ts_tree_cursor_is_visible(self, self->stack.size - 1),
  };
  bool found = ts_tree_cursor__find(self, ts_tree_cursor__decide_child_for_byte_and_point, &search);
  return found ? (int64_t)search.visible_child_index : -1;
}

int64_t ts_tree_cursor_goto_first_child_for_byte(TSTreeCursor *self, uint32_t goal_byte) {
  return ts_tree_cursor_goto_first_child_for_byte_and_point(self, goal_byte, POINT_ZERO);
}

int64_t ts_tree_cursor_goto_first_child_for_point(TSTreeCursor *self, TSPoint goal_point) {
  return ts_tree_cursor_goto_first_child_for_byte_and_point(self, 0, goal_point);
}

static TreeCursorStep ts_tree_cursor__goto_sibling_step(TreeCursor *self, bool forward) {
  uint32_t initial_size = self->stack.size;
  while (self->stack.size > 1) {
    TreeCursorEntry entry = array_pop(&self->stack);
    if (self->stack.size + 1 < initial_size && ts_tree_cursor_entry_is_visible(&entry)) break;
    const TreeCursorEntry *parent = array_back(&self->stack);
    for (;;) {
      uint32_t descendant_index = entry.descendant_index;
      if (forward) {
        descendant_index += ts_tree_cursor__visible_count(&entry);
        if (!ts_tree_cursor_next_entry(&entry)) break;
      } else {
        if (!ts_tree_cursor__previous_entry(parent, &entry)) break;
        descendant_index -= ts_tree_cursor__visible_count(&entry);
      }
      entry.descendant_index = descendant_index;
      if (ts_tree_cursor_entry_is_visible(&entry)) {
        *ts_tree_cursor_push(self) = entry;
        return TreeCursorStepVisible;
      }
      if (ts_subtree_visible_child_count(*entry.subtree)) {
        *ts_tree_cursor_push(self) = entry;
        return TreeCursorStepHidden;
      }
    }
  }
  self->stack.size = initial_size;
  return TreeCursorStepNone;
}

TreeCursorStep ts_tree_cursor_goto_next_sibling_internal(TSTreeCursor *_self) {
  return ts_tree_cursor__goto_sibling_step((TreeCursor *)_self, true);
}

bool ts_tree_cursor_goto_sibling(TreeCursor *self, bool forward) {
  switch (ts_tree_cursor__goto_sibling_step(self, forward)) {
    case TreeCursorStepHidden:
      for (;;) {
        TreeCursorStep step = forward
          ? ts_tree_cursor_goto_first_child_internal((TSTreeCursor *)self)
          : ts_tree_cursor__goto_last_child(self);
        if (step != TreeCursorStepHidden) break;
      }
      return true;
    case TreeCursorStepVisible:
      return true;
    default:
      return false;
  }
}

bool ts_tree_cursor_goto_next_sibling(TSTreeCursor *self) {
  return ts_tree_cursor_goto_sibling((TreeCursor *)self, true);
}

bool ts_tree_cursor_goto_previous_sibling(TSTreeCursor *self) {
  return ts_tree_cursor_goto_sibling((TreeCursor *)self, false);
}

bool ts_tree_cursor_goto_parent(TSTreeCursor *_self) {
  TreeCursor *self = (TreeCursor *)_self;
  for (int64_t i = (int64_t)self->stack.size - 2; i >= 0; i--) {
    if (ts_tree_cursor_is_visible(self, i)) {
      self->stack.size = i + 1;
      return true;
    }
  }
  return false;
}

void ts_tree_cursor_goto_descendant(
  TSTreeCursor *_self,
  uint32_t goal_descendant_index
) {
  TreeCursor *self = (TreeCursor *)_self;

  // Ascend to the lowest ancestor that contains the goal node.
  for (;;) {
    const TreeCursorEntry *entry = array_back(&self->stack);
    uint32_t next_descendant_index =
      entry->descendant_index +
      ts_tree_cursor_is_visible(self, self->stack.size - 1) +
      ts_subtree_visible_descendant_count(*entry->subtree);
    if (
      entry->descendant_index <= goal_descendant_index &&
      next_descendant_index > goal_descendant_index
    ) break;
    if (self->stack.size <= 1) return;
    self->stack.size--;
  }

  // Descend to the goal node.
  for (;;) {
    uint32_t descendant_index =
      array_back(&self->stack)->descendant_index + ts_tree_cursor_is_visible(self, self->stack.size - 1);
    if (descendant_index > goal_descendant_index) return;
    TreeCursorEntry *entry = ts_tree_cursor_push(self);
    bool has_entry = ts_tree_cursor_first_entry(self->tree->language, entry - 1, entry);
    for (; has_entry; has_entry = ts_tree_cursor_next_entry(entry)) {
      entry->descendant_index = descendant_index;
      descendant_index += ts_tree_cursor__visible_count(entry);
      if (descendant_index > goal_descendant_index) break;
    }
    if (!has_entry) {
      self->stack.size--;
      return;
    }
    if (ts_tree_cursor_entry_is_visible(entry) && entry->descendant_index == goal_descendant_index) return;
  }
}

uint32_t ts_tree_cursor_current_descendant_index(const TSTreeCursor *_self) {
  const TreeCursor *self = (const TreeCursor *)_self;
  TreeCursorEntry *last_entry = array_back(&self->stack);
  return last_entry->descendant_index;
}

TSNode ts_tree_cursor_current_node(const TSTreeCursor *_self) {
  const TreeCursor *self = (const TreeCursor *)_self;
  return ts_tree_cursor_node(self, self->stack.size - 1);
}

// Private - Get various facts about the current node that are needed
// when executing tree queries. `can_have_later_siblings_with_this_field`
// is never false when a later sibling has the current node's field, but
// can be true when none does.
void ts_tree_cursor_current_status(
  const TSTreeCursor *_self,
  TSFieldId *field_id,
  bool *has_later_siblings,
  bool *has_later_named_siblings,
  bool *can_have_later_siblings_with_this_field,
  TSSymbol *supertypes,
  uint32_t *supertype_count
) {
  const TreeCursor *self = (const TreeCursor *)_self;
  uint32_t max_supertypes = *supertype_count;
  *field_id = 0;
  *supertype_count = 0;
  *has_later_siblings = false;
  *has_later_named_siblings = false;
  *can_have_later_siblings_with_this_field = false;
  // A later sibling with no field of its own may inherit one further up.
  bool later_sibling_without_field = false;

  // Walk up the tree, visiting the current node and its invisible ancestors,
  // because fields can refer to nodes through invisible *wrapper* nodes,
  for (uint32_t i = self->stack.size - 1; i > 0; i--) {
    TreeCursorEntry *entry = array_get(&self->stack, i);
    TreeCursorEntry *parent_entry = array_get(&self->stack, i - 1);

    // Stop walking up when a visible ancestor is found.
    TSSymbol entry_alias = ts_tree_cursor_entry_alias(entry);
    TSSymbol entry_symbol = entry_alias ? entry_alias : ts_subtree_symbol(*entry->subtree);
    TSSymbolMetadata entry_metadata = ts_language_symbol_metadata(
      self->tree->language,
      entry_symbol
    );
    if (i != self->stack.size - 1 && entry_metadata.visible) break;

    // Record any supertypes
    if (entry_metadata.supertype && *supertype_count < max_supertypes) {
      supertypes[*supertype_count] = entry_symbol;
      (*supertype_count)++;
    }

    const TSFieldMapEntry *field_map, *field_map_end;
    ts_language_field_map(
      self->tree->language,
      parent_entry->subtree->ptr->production_id,
      &field_map, &field_map_end
    );

    bool find_later_sibling_without_field = false;
    if (!ts_subtree_extra(*entry->subtree)) {
      // Look for a field name associated with this entry.
      TSFieldId entry_field_id = 0;
      for (const TSFieldMapEntry *map = field_map; map < field_map_end; map++) {
        if (!map->inherited && map->child_index == entry->structural_child_index) {
          entry_field_id = map->field_id;
          break;
        }
      }

      if (entry_field_id) {
        if (!*field_id) {
          *field_id = entry_field_id;
          // A field found on this entry may also belong to any later sibling
          // found below. Those were scanned before the field was known, so assume
          // they do.
          if (*has_later_siblings) {
            *can_have_later_siblings_with_this_field = true;
          }
        } else if (later_sibling_without_field && entry_field_id == *field_id) {
          *can_have_later_siblings_with_this_field = true;
        }
        later_sibling_without_field = false;
      }

      // Determine if the current node can have later siblings with the same field name.
      if (*field_id) {
        for (const TSFieldMapEntry *map = field_map; map < field_map_end; map++) {
          if (
            map->field_id == *field_id &&
            map->child_index > entry->structural_child_index
          ) {
            *can_have_later_siblings_with_this_field = true;
            break;
          }
        }
      }
      // A fieldless later sibling may inherit a field from its hidden parent.
      find_later_sibling_without_field =
        *field_id &&
        !*can_have_later_siblings_with_this_field &&
        !later_sibling_without_field &&
        !ts_tree_cursor_is_visible(self, i - 1);
    }

    // Determine if the current node has later siblings. A later *anonymous*
    // sibling settles `has_later_siblings` but says nothing about later *named*
    // siblings. When needed, also look for one with no field of its own.
    if (!*has_later_named_siblings || find_later_sibling_without_field) {
      TreeCursorEntry sibling = *entry;
      while (ts_tree_cursor_next_entry(&sibling)) {
        TSSymbol sibling_alias = ts_tree_cursor_entry_alias(&sibling);
        TSSymbolMetadata sibling_metadata = ts_language_symbol_metadata(
          self->tree->language,
          sibling_alias ? sibling_alias : ts_subtree_symbol(*sibling.subtree)
        );
        bool is_visible = sibling_metadata.visible;
        bool is_named = sibling_metadata.named;
        if (!is_visible && ts_subtree_visible_child_count(*sibling.subtree) > 0) {
          is_visible = true;
          is_named = sibling.subtree->ptr->named_child_count > 0;
        }
        if (is_visible) {
          *has_later_siblings = true;
          if (is_named) *has_later_named_siblings = true;
          if (find_later_sibling_without_field) {
            bool has_field = false;
            if (!ts_subtree_extra(*sibling.subtree)) {
              for (const TSFieldMapEntry *map = field_map; map < field_map_end; map++) {
                if (!map->inherited && map->child_index == sibling.structural_child_index) {
                  has_field = true;
                  break;
                }
              }
            }
            if (!has_field) {
              later_sibling_without_field = true;
              find_later_sibling_without_field = false;
            }
          }
        }
        if (*has_later_named_siblings && !find_later_sibling_without_field) break;
      }
    }
  }
}

uint32_t ts_tree_cursor_current_depth(const TSTreeCursor *_self) {
  const TreeCursor *self = (const TreeCursor *)_self;
  uint32_t depth = 0;
  for (uint32_t i = 1; i < self->stack.size; i++) {
    if (ts_tree_cursor_is_visible(self, i)) {
      depth++;
    }
  }
  return depth;
}

TSNode ts_tree_cursor_parent_node(const TSTreeCursor *_self) {
  const TreeCursor *self = (const TreeCursor *)_self;
  for (int64_t i = (int64_t)self->stack.size - 2; i >= 0; i--) {
    TreeCursorEntry *entry = array_get(&self->stack, i);
    bool is_visible = true;
    TSSymbol alias_symbol = 0;
    if (i > 0) {
      TreeCursorEntry *parent_entry = array_get(&self->stack, i - 1);
      alias_symbol = ts_language_alias_at(
        self->tree->language,
        parent_entry->subtree->ptr->production_id,
        entry->structural_child_index
      );
      is_visible = (alias_symbol != 0) || ts_subtree_visible(*entry->subtree);
    }
    if (is_visible) {
      return ts_node_new(
        self->tree,
        entry->subtree,
        entry->position,
        alias_symbol
      );
    }
  }
  return ts_node_new(NULL, NULL, length_zero(), 0);
}

TSFieldId ts_tree_cursor_current_field_id(const TSTreeCursor *_self) {
  const TreeCursor *self = (const TreeCursor *)_self;
  return ts_tree_cursor_field_id(self, self->stack.size - 1);
}

const char *ts_tree_cursor_current_field_name(const TSTreeCursor *_self) {
  TSFieldId id = ts_tree_cursor_current_field_id(_self);
  if (id) {
    const TreeCursor *self = (const TreeCursor *)_self;
    return self->tree->language->field_names[id];
  } else {
    return NULL;
  }
}

TSTreeCursor ts_tree_cursor_copy(const TSTreeCursor *_cursor) {
  const TreeCursor *cursor = (const TreeCursor *)_cursor;
  TreeCursor copy = {0};
  copy.tree = cursor->tree;
  copy.root_alias_symbol = cursor->root_alias_symbol;
  array_init(&copy.stack);
  array_push_all(&copy.stack, &cursor->stack);
  TSTreeCursor res = {0};
  memcpy(&res, &copy, sizeof(copy));
  return res;
}

void ts_tree_cursor_reset_to(TSTreeCursor *_dst, const TSTreeCursor *_src) {
  const TreeCursor *cursor = (const TreeCursor *)_src;
  TreeCursor *copy = (TreeCursor *)_dst;
  copy->tree = cursor->tree;
  copy->root_alias_symbol = cursor->root_alias_symbol;
  array_clear(&copy->stack);
  array_push_all(&copy->stack, &cursor->stack);
}
