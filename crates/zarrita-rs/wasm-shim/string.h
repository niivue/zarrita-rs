#ifndef _STRING_H
#define _STRING_H 1
#include <stddef.h>

int rust_zstd_wasm_shim_memcmp(const void *a, const void *b, size_t n);

static inline void *memcpy(void *restrict dst, const void *restrict src, size_t n) {
    return __builtin_memcpy(dst, src, n);
}
static inline void *memmove(void *dst, const void *src, size_t n) {
    return __builtin_memmove(dst, src, n);
}
static inline void *memset(void *dst, int c, size_t n) {
    return __builtin_memset(dst, c, n);
}
static inline int memcmp(const void *a, const void *b, size_t n) {
    return rust_zstd_wasm_shim_memcmp(a, b, n);
}
#endif
