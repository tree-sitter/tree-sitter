#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// Always-moving, poisoning allocator so any stale-pointer read after realloc
// fails deterministically even without ASan, while still exercising ASan/UBSan.
// Avoid `max_align_t`, which MSVC's C11 `<stddef.h>` omits.
typedef union {
  size_t size;
  long long align_ll;
  double align_d;
  long double align_ld;
  void *align_p;
} AllocHeader;

static size_t live_allocations = 0;

static void *test_malloc(size_t size) {
  AllocHeader *header = (AllocHeader *)malloc(sizeof(AllocHeader) + size);
  if (!header) {
    fprintf(stderr, "test_malloc(%zu) failed\n", size);
    abort();
  }
  header->size = size;
  live_allocations++;
  return header + 1;
}

static void test_free(void *ptr) {
  if (!ptr) return;
  AllocHeader *header = ((AllocHeader *)ptr) - 1;
  memset(ptr, 0xDD, header->size);
  free(header);
  if (live_allocations == 0) {
    fprintf(stderr, "test_free: double free detected\n");
    abort();
  }
  live_allocations--;
}

static void *test_realloc(void *ptr, size_t new_size) {
  if (!ptr) return test_malloc(new_size);
  AllocHeader *old_header = ((AllocHeader *)ptr) - 1;
  size_t old_size = old_header->size;
  void *new_ptr = test_malloc(new_size);
  size_t copy_size = old_size < new_size ? old_size : new_size;
  if (copy_size > 0) {
    memcpy(new_ptr, ptr, copy_size);
  }
  test_free(ptr);
  return new_ptr;
}

#define ts_malloc test_malloc
#define ts_realloc test_realloc
#define ts_free test_free

#include "array.h"

#define CHECK(cond)                                                              \
  do {                                                                           \
    if (!(cond)) {                                                               \
      fprintf(stderr, "CHECK failed at %s:%d: %s\n", __FILE__, __LINE__, #cond); \
      abort();                                                                   \
    }                                                                            \
  } while (0)

typedef Array(uint32_t) U32Array;

typedef struct {
  uint32_t a;
  uint64_t b;
  uint8_t c;
} Record;

typedef Array(Record) RecordArray;

static void check_u32_eq(const U32Array *arr, const uint32_t *expected, uint32_t len) {
  CHECK(arr->size == len);
  for (uint32_t i = 0; i < len; i++) {
    CHECK(arr->contents[i] == expected[i]);
  }
}

static U32Array make_u32(const uint32_t *vals, uint32_t len, uint32_t extra_capacity) {
  U32Array arr = array_new();
  if (len + extra_capacity > 0) {
    array_reserve(&arr, len + extra_capacity);
  }
  if (len > 0) {
    array_extend(&arr, len, vals);
  }
  return arr;
}

static void test_assign_aliasing(void) {
  // Empty self-assign and empty-to-empty assign (must not pass NULL to memcpy).
  U32Array empty1 = array_new();
  U32Array empty2 = array_new();
  array_assign(&empty1, &empty1);
  CHECK(empty1.size == 0 && empty1.contents == NULL);
  array_assign(&empty1, &empty2);
  CHECK(empty1.size == 0 && empty1.contents == NULL);

  // Non-empty exact self-assign.
  const uint32_t vals[] = {10, 20, 30, 40, 50};
  U32Array a = make_u32(vals, 5, 0);
  uint32_t *orig_ptr = a.contents;
  uint32_t orig_cap = a.capacity;
  array_assign(&a, &a);
  check_u32_eq(&a, vals, 5);
  CHECK(a.contents == orig_ptr);
  CHECK(a.capacity == orig_cap);

  // Distinct struct sharing the exact same storage (WASM unmarshaled cursor analog).
  U32Array alias = a;
  array_assign(&a, &alias);
  check_u32_eq(&a, vals, 5);
  CHECK(a.contents == orig_ptr);

  // Distinct struct aliasing a subrange inside `a.contents`.
  U32Array subrange_view = {a.contents + 2, 3, 3};
  array_assign(&a, &subrange_view);
  const uint32_t expected_sub[] = {30, 40, 50};
  check_u32_eq(&a, expected_sub, 3);

  // Assigning an empty array clears size without freeing capacity.
  array_assign(&a, &empty1);
  CHECK(a.size == 0);
  CHECK(a.capacity == orig_cap);

  array_delete(&a);
  CHECK(live_allocations == 0);
}

static void test_push_all_and_extend_aliasing(void) {
  // Self-append on empty array.
  U32Array empty = array_new();
  array_push_all(&empty, &empty);
  CHECK(empty.size == 0 && empty.contents == NULL);

  // Self-append forcing reallocation (capacity == size).
  const uint32_t init[] = {1, 2, 3, 4};
  U32Array a = make_u32(init, 4, 0);
  array_push_all(&a, &a);
  const uint32_t doubled[] = {1, 2, 3, 4, 1, 2, 3, 4};
  check_u32_eq(&a, doubled, 8);

  // Self-append again (forces a second reallocation).
  array_push_all(&a, &a);
  const uint32_t quadrupled[] = {1, 2, 3, 4, 1, 2, 3, 4, 1, 2, 3, 4, 1, 2, 3, 4};
  check_u32_eq(&a, quadrupled, 16);
  array_delete(&a);

  // Self-append without reallocation (pre-reserved capacity).
  U32Array b = make_u32(init, 4, 8);
  array_push_all(&b, &b);
  check_u32_eq(&b, doubled, 8);

  // Subrange extend (middle slice), both without and with reallocation.
  array_extend(&b, 3, b.contents + 2);
  const uint32_t after_mid[] = {1, 2, 3, 4, 1, 2, 3, 4, 3, 4, 1};
  check_u32_eq(&b, after_mid, 11);

  array_extend(&b, 5, b.contents + 6);
  const uint32_t after_realloc[] = {1, 2, 3, 4, 1, 2, 3, 4, 3, 4, 1, 3, 4, 3, 4, 1};
  check_u32_eq(&b, after_realloc, 16);

  // Zero-count self-extend is a no-op.
  array_extend(&b, 0, b.contents);
  check_u32_eq(&b, after_realloc, 16);

  array_delete(&b);
  CHECK(live_allocations == 0);
}

static void test_insert_push_swap_aliasing(void) {
  const uint32_t init[] = {10, 20, 30, 40};

  // `array_insert(&a, i, a.contents[j])` for j < i, j == i, j > i with forced realloc.
  for (uint32_t extra = 0; extra <= 2; extra += 2) {
    for (uint32_t idx = 0; idx <= 4; idx++) {
      for (uint32_t src = 0; src < 4; src++) {
        U32Array a = make_u32(init, 4, extra);
        array_insert(&a, idx, a.contents[src]);
        uint32_t expected[5];
        uint32_t pos = 0;
        for (uint32_t k = 0; k < idx; k++) expected[pos++] = init[k];
        expected[pos++] = init[src];
        for (uint32_t k = idx; k < 4; k++) expected[pos++] = init[k];
        check_u32_eq(&a, expected, 5);
        array_delete(&a);
      }
    }
  }

  // `array_push(&a, a.contents[i])` across forced reallocation.
  U32Array p = make_u32(init, 4, 0);
  array_push(&p, p.contents[2]);
  const uint32_t expected_push[] = {10, 20, 30, 40, 30};
  check_u32_eq(&p, expected_push, 5);

  // Self-swap on non-empty and empty arrays.
  array_swap(&p, &p);
  check_u32_eq(&p, expected_push, 5);
  array_delete(&p);

  U32Array empty = array_new();
  array_swap(&empty, &empty);
  CHECK(empty.size == 0 && empty.contents == NULL);

  CHECK(live_allocations == 0);
}

static void test_splice_zero_fill_and_delete(void) {
  const uint32_t init[] = {1, 2, 3, 4, 5};
  U32Array a = make_u32(init, 5, 0);

  // Zero-fill replacement (elements == NULL), growing with realloc.
  array_splice(&a, 2, 1, 3, NULL);
  const uint32_t after_zero[] = {1, 2, 0, 0, 0, 4, 5};
  check_u32_eq(&a, after_zero, 7);

  // Pure deletion (new_count == 0) with aliased pointer ignored.
  array_splice(&a, 1, 4, 0, a.contents);
  const uint32_t after_del[] = {1, 4, 5};
  check_u32_eq(&a, after_del, 3);

  // Empty no-op splice on empty array.
  U32Array empty = array_new();
  array_splice(&empty, 0, 0, 0, NULL);
  CHECK(empty.size == 0 && empty.contents == NULL);

  array_delete(&a);
  CHECK(live_allocations == 0);
}

static void test_splice_aliasing_exhaustive(void) {
  // Exhaustively verify every `(old_size, index, old_count, src_start, new_count)`
  // combination up to size 6, both with exact capacity (forcing realloc on every
  // growth) and with spare capacity (in-place growth).
  for (uint32_t old_size = 0; old_size <= 6; old_size++) {
    uint32_t orig[6];
    for (uint32_t i = 0; i < old_size; i++) {
      orig[i] = 100 + i;
    }

    for (uint32_t extra = 0; extra <= 6; extra += 6) {
      for (uint32_t idx = 0; idx <= old_size; idx++) {
        for (uint32_t old_count = 0; old_count <= old_size - idx; old_count++) {
          for (uint32_t src_start = 0; src_start < old_size; src_start++) {
            for (uint32_t new_count = 0; new_count <= old_size - src_start; new_count++) {
              U32Array a = make_u32(orig, old_size, extra);
              array_splice(&a, idx, old_count, new_count, a.contents + src_start);

              uint32_t expected[12];
              uint32_t pos = 0;
              for (uint32_t k = 0; k < idx; k++) {
                expected[pos++] = orig[k];
              }
              for (uint32_t k = 0; k < new_count; k++) {
                expected[pos++] = orig[src_start + k];
              }
              for (uint32_t k = idx + old_count; k < old_size; k++) {
                expected[pos++] = orig[k];
              }

              check_u32_eq(&a, expected, pos);
              array_delete(&a);
            }
          }
        }
      }
    }
  }

  CHECK(live_allocations == 0);
}

static void test_struct_elements(void) {
  RecordArray arr = array_new();
  for (uint32_t i = 0; i < 5; i++) {
    Record r = {i + 1, (uint64_t)(i + 1) * 1000, (uint8_t)(i + 7)};
    array_push(&arr, r);
  }

  // Replace [1..3) with all 5 original records (straddles prefix, removed, and tail).
  array_splice(&arr, 1, 2, 5, arr.contents);
  CHECK(arr.size == 8);
  const uint32_t expected_a[] = {1, 1, 2, 3, 4, 5, 4, 5};
  for (uint32_t i = 0; i < 8; i++) {
    CHECK(arr.contents[i].a == expected_a[i]);
    CHECK(arr.contents[i].b == (uint64_t)expected_a[i] * 1000);
    CHECK(arr.contents[i].c == (uint8_t)(expected_a[i] + 6));
  }

  array_assign(&arr, &arr);
  CHECK(arr.size == 8);
  for (uint32_t i = 0; i < 8; i++) {
    CHECK(arr.contents[i].a == expected_a[i]);
  }

  array_delete(&arr);
  CHECK(live_allocations == 0);
}

int main(void) {
  test_assign_aliasing();
  test_push_all_and_extend_aliasing();
  test_insert_push_swap_aliasing();
  test_splice_zero_fill_and_delete();
  test_splice_aliasing_exhaustive();
  test_struct_elements();
  return 0;
}
