#ifndef TREE_SITTER_TREE_CURSOR_H_
#define TREE_SITTER_TREE_CURSOR_H_

#include "./attributes.h"
#include "./subtree.h"
#include "./language.h"

// A node on a cursor's path: a slot in its parent's child array.
typedef struct {
  const Subtree *subtree;
  // The aliases of the parent's production, by structural child index. Null for the cursor's root.
  const TSSymbol *alias_sequence;
  Length position;
  uint32_t child_index;
  uint32_t sibling_count;
  uint32_t structural_child_index;
  uint32_t descendant_index;
} TreeCursorEntry;

typedef struct {
  const TSTree *tree;
  Array(TreeCursorEntry) stack;
  TSSymbol root_alias_symbol;
} TreeCursor;

typedef enum {
  TreeCursorStepNone,
  TreeCursorStepHidden,
  TreeCursorStepVisible,
} TreeCursorStep;

void ts_tree_cursor_init(TreeCursor *self, TSNode node);
void ts_tree_cursor_grow(TreeCursor *self);
void ts_tree_cursor_current_status(
  const TSTreeCursor *_self,
  TSFieldId *field_id,
  bool *has_later_siblings,
  bool *has_later_named_siblings,
  bool *can_have_later_siblings_with_this_field,
  TSSymbol *supertypes,
  uint32_t *supertype_count
);

TreeCursorStep ts_tree_cursor_goto_first_child_internal(TSTreeCursor *_self);
TreeCursorStep ts_tree_cursor_goto_next_sibling_internal(TSTreeCursor *_self);

static inline TSSymbol ts_tree_cursor_entry_alias(const TreeCursorEntry *entry) {
  if (!entry->alias_sequence || ts_subtree_extra(*entry->subtree)) return 0;
  return entry->alias_sequence[entry->structural_child_index];
}

static inline bool ts_tree_cursor_entry_is_visible(const TreeCursorEntry *entry) {
  return ts_subtree_visible(*entry->subtree) || ts_tree_cursor_entry_alias(entry);
}

// Sets `entry` to the first child of `parent`'s subtree. Returns false if it has none.
static inline TS_ALWAYS_INLINE bool ts_tree_cursor_first_entry(
  const TSLanguage *language,
  const TreeCursorEntry *parent,
  TreeCursorEntry *entry
) {
  Subtree tree = *parent->subtree;
  if (ts_subtree_child_count(tree) == 0) return false;
  *entry = (TreeCursorEntry) {
    .subtree = ts_subtree_children(tree),
    .alias_sequence = ts_language_alias_sequence(language, tree.ptr->production_id),
    .position = parent->position,
    .sibling_count = tree.ptr->child_count,
  };
  return true;
}

// Moves `entry` to its next sibling. Returns false if it is the last child.
static inline TS_ALWAYS_INLINE bool ts_tree_cursor_next_entry(TreeCursorEntry *entry) {
  if (entry->child_index + 1 == entry->sibling_count) return false;
  Subtree child = *entry->subtree;
  entry->position = length_add(
    length_add(entry->position, ts_subtree_size(child)),
    ts_subtree_padding(entry->subtree[1])
  );
  entry->structural_child_index += !ts_subtree_extra(child);
  entry->child_index++;
  entry->subtree++;
  return true;
}

// Adds an entry to the stack and returns it, for the caller to fill.
static inline TreeCursorEntry *ts_tree_cursor_push(TreeCursor *self) {
  if (self->stack.size == self->stack.capacity) ts_tree_cursor_grow(self);
  return &self->stack.contents[self->stack.size++];
}

// Sets `entry` to a node, as the root of a walk.
static inline void ts_tree_cursor_entry_for_node(TreeCursorEntry *entry, TSNode node) {
  *entry = (TreeCursorEntry) {
    .subtree = (const Subtree *)node.id,
    .position = {.extent = {node.context[1], node.context[2]}, .bytes = node.context[0]},
  };
}

bool ts_tree_cursor_goto_sibling(TreeCursor *self, bool forward);

// Facts about the entry at `index` on the cursor's stack.
bool ts_tree_cursor_is_visible(const TreeCursor *self, uint32_t index);
TSNode ts_tree_cursor_node(const TreeCursor *self, uint32_t index);
TSFieldId ts_tree_cursor_field_id(const TreeCursor *self, uint32_t index);

static inline Subtree ts_tree_cursor_current_subtree(const TSTreeCursor *_self) {
  const TreeCursor *self = (const TreeCursor *)_self;
  TreeCursorEntry *last_entry = array_back(&self->stack);
  return *last_entry->subtree;
}

TSNode ts_tree_cursor_parent_node(const TSTreeCursor *_self);

#endif  // TREE_SITTER_TREE_CURSOR_H_
