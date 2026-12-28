// Force-included ahead of every C file. libdeflate and zstd size their bit
// buffers by size_t, which is 32-bit on wasm32 although i64 is native there:
// include the headers that define those types with a 64-bit size_t.
// Decoders only: zstd's encoders also build this way, but are never linked.
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#if __has_include("common_defs.h") // libdeflate
#include <stdbool.h>
#define LIBDEFLATE_EXPORT_SYM __attribute__((visibility("default")))
#include "libdeflate.h"
#define size_t uint64_t
#include "common_defs.h"
#undef size_t
#undef LIBDEFLATE_H // lib_common.h insists on coming first
#elif __has_include("bitstream.h") // zstd
#include "compiler.h"
#include "debug.h"
#include "error_private.h"
#include "zstd_deps.h"
#define size_t uint64_t
#include "mem.h"
#include "bitstream.h"
#undef size_t
#endif
