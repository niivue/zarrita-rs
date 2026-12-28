#ifndef _STDLIB_H
#define _STDLIB_H 1
#include <stddef.h>

void *rust_zstd_wasm_shim_malloc(size_t size);
void *rust_zstd_wasm_shim_calloc(size_t nmemb, size_t size);
void rust_zstd_wasm_shim_free(void *ptr);
void rust_zstd_wasm_shim_qsort(void *base, size_t nitems, size_t size,
                               int (*compar)(const void *, const void *));

#define malloc rust_zstd_wasm_shim_malloc
#define calloc rust_zstd_wasm_shim_calloc
#define free rust_zstd_wasm_shim_free
#define qsort rust_zstd_wasm_shim_qsort
#endif
