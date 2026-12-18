#ifndef TREE_SITTER_TREE_CURSOR_H_
#define TREE_SITTER_TREE_CURSOR_H_

#include "./attributes.h"
#include "./subtree.h"
#include "./language.h"
#include "./tree.h"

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
  bool stack_is_borrowed;
} TreeCursor;

typedef enum {
  TreeCursorStepNone,
  TreeCursorStepHidden,
  TreeCursorStepVisible,
} TreeCursorStep;

// The number of entries a cursor declared with `TREE_CURSOR_LOCAL` holds before it moves its
// stack to the heap. The node functions keep only the hidden levels below a visible node.
#define TREE_CURSOR_LOCAL_CAPACITY 24

// Declares a cursor whose stack starts in a buffer on the C stack.
#define TREE_CURSOR_LOCAL(name)                                               \
  TreeCursorEntry name##_buffer[TREE_CURSOR_LOCAL_CAPACITY] TS_UNINITIALIZED; \
  TreeCursor name = {                                                         \
    .stack = {name##_buffer, 0, TREE_CURSOR_LOCAL_CAPACITY},                  \
    .stack_is_borrowed = true,                                                \
  }

void ts_tree_cursor_init(TreeCursor *self, TSNode node);
void ts_tree_cursor_grow(TreeCursor *self);
void ts_tree_cursor_release(TreeCursor *self);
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

// The field that `parent`'s production gives `entry`, one of its children, if any.
static inline TSFieldId ts_tree_cursor_entry_field(
  const TSLanguage *language,
  Subtree parent,
  const TreeCursorEntry *entry
) {
  const TSFieldMapEntry *map, *map_end;
  ts_language_field_map(language, parent.ptr->production_id, &map, &map_end);
  for (; map < map_end; map++) {
    if (!map->inherited && map->child_index == entry->structural_child_index) return map->field_id;
  }
  return 0;
}

// A node's relevant children are the ones the node functions count: its visible children, or only
// the named ones when `include_anonymous` is false. A hidden entry's relevant children count as
// its parent's, and this returns how many it has.
static inline uint32_t ts_tree_cursor_entry_relevant_child_count(
  const TreeCursorEntry *entry,
  bool include_anonymous
) {
  Subtree tree = *entry->subtree;
  if (ts_subtree_child_count(tree) == 0) return 0;
  return include_anonymous ? tree.ptr->visible_child_count : tree.ptr->named_child_count;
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

// Moves `entry` to its next sibling. Returns false if it is the last child. `child` holds the
// subtree of the entry's child and is set to the next one's, so that a scan reading each child's
// subtree loads it once.
static inline TS_ALWAYS_INLINE bool ts_tree_cursor_next_entry_carry(
  TreeCursorEntry *entry,
  Subtree *child
) {
  if (entry->child_index + 1 == entry->sibling_count) return false;
  Subtree next = entry->subtree[1];
  entry->position = length_add(
    length_add(entry->position, ts_subtree_size(*child)),
    ts_subtree_padding(next)
  );
  entry->structural_child_index += !ts_subtree_extra(*child);
  entry->child_index++;
  entry->subtree++;
  *child = next;
  return true;
}

// Moves `entry` to its next sibling. Returns false if it is the last child.
static inline TS_ALWAYS_INLINE bool ts_tree_cursor_next_entry(TreeCursorEntry *entry) {
  Subtree child = *entry->subtree;
  return ts_tree_cursor_next_entry_carry(entry, &child);
}

// Adds an entry to the stack and returns it, for the caller to fill.
static inline TreeCursorEntry *ts_tree_cursor_push(TreeCursor *self) {
  if (self->stack.size == self->stack.capacity) ts_tree_cursor_grow(self);
  return &self->stack.contents[self->stack.size++];
}

typedef enum {
  TreeCursorSkip,
  TreeCursorSkipRest,
  TreeCursorDescend,
  TreeCursorMatch,
} TreeCursorDecision;

// Copies an entry field by field, so that one held in registers is stored without a temporary.
static inline void ts_tree_cursor_store(TreeCursorEntry *slot, const TreeCursorEntry *entry) {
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

// Visits the descendants of `start` in order, entering the ones that `decide` descends into. On a
// match, sets `match` and returns true, with the entries it descended into on the stack. Otherwise,
// leaves the stack unchanged and returns false.
static inline TS_ALWAYS_INLINE bool ts_tree_cursor_find(
  TreeCursor *self,
  const TreeCursorEntry *start,
  TreeCursorDecision (*decide)(const TreeCursor *, TreeCursorEntry *, void *),
  void *payload,
  TreeCursorEntry *match
) {
  const TSLanguage *language = self->tree->language;
  uint32_t initial_size = self->stack.size;
  TreeCursorEntry entry;
  bool has_entry = ts_tree_cursor_first_entry(language, start, &entry);
  for (;;) {
    if (has_entry) {
      switch (decide(self, &entry, payload)) {
        case TreeCursorMatch:
          ts_tree_cursor_store(match, &entry);
          return true;
        case TreeCursorDescend: {
          TreeCursorEntry child;
          has_entry = ts_tree_cursor_first_entry(language, &entry, &child);
          ts_tree_cursor_store(ts_tree_cursor_push(self), &entry);
          if(has_entry) entry = child;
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

// Sets `entry` to a node, as the root of a walk.
static inline void ts_tree_cursor_entry_for_node(TreeCursorEntry *entry, TSNode node) {
  *entry = (TreeCursorEntry) {
    .subtree = (const Subtree *)node.id,
    .position = {.extent = {node.context[1], node.context[2]}, .bytes = node.context[0]},
  };
}

// Whether a child of `tree`, or a node inside its hidden children, can have the field. The field
// maps list the fields of hidden children as inherited entries.
static inline bool ts_tree_cursor_may_have_field(
  const TSLanguage *language,
  Subtree tree,
  TSFieldId field_id
) {
  if (ts_subtree_child_count(tree) == 0) return false;
  const TSFieldMapEntry *map, *map_end;
  ts_language_field_map(language, tree.ptr->production_id, &map, &map_end);
  for (; map < map_end; map++) {
    if (map->field_id == field_id) return true;
  }
  return false;
}

bool ts_tree_cursor_goto_sibling(TreeCursor *self, bool forward);

// Facts about the entry at `index` on the cursor's stack.
bool ts_tree_cursor_is_visible(const TreeCursor *self, uint32_t index);
TSNode ts_tree_cursor_node(const TreeCursor *self, uint32_t index);
TSFieldId ts_tree_cursor_field_id(const TreeCursor *self, uint32_t index);
TSFieldId ts_tree_cursor_resolve_field(
  const TreeCursor *self,
  const TreeCursorEntry *entry,
  uint32_t parent_index
);

static inline Subtree ts_tree_cursor_current_subtree(const TSTreeCursor *_self) {
  const TreeCursor *self = (const TreeCursor *)_self;
  TreeCursorEntry *last_entry = array_back(&self->stack);
  return *last_entry->subtree;
}

TSNode ts_tree_cursor_parent_node(const TSTreeCursor *_self);

#endif  // TREE_SITTER_TREE_CURSOR_H_
