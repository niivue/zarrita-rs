import type { AbsolutePath, RangeQuery } from '@zarrita/storage'
import BaseFetchStore, { type FetchStoreOptions } from '@zarrita/storage/fetch'

function sliceSuffix(
  bytes: Uint8Array | undefined,
  suffixLength: number,
): Uint8Array | undefined {
  if (bytes && bytes.byteLength > suffixLength) {
    // Copy, so a cached shard index does not pin the whole response body.
    return bytes.slice(bytes.byteLength - suffixLength)
  }
  return bytes
}

/** The server does not answer `Range: bytes=-N` with the last N bytes. */
class SuffixRangeError extends Error {}

/**
 * Rejects a suffix request the server refuses (400/416/501), and a 206 to
 * `Range: bytes=-N` that carries more than N bytes: some servers (Vite's sirv)
 * read it as `bytes=0-N` and send the first N+1 bytes.
 */
function checkSuffix(
  fetchFn: (request: Request) => Promise<Response> = (r) => fetch(r),
) {
  return async (request: Request): Promise<Response> => {
    const response = await fetchFn(request)
    const suffix = /^bytes=-(\d+)$/.exec(request.headers.get('Range') ?? '')
    if (!suffix) return response
    if ([400, 416, 501].includes(response.status)) {
      throw new SuffixRangeError(
        `Suffix range request rejected: ${response.status}`,
      )
    }
    if (response.status !== 206) return response
    const body = await response.arrayBuffer()
    if (body.byteLength > Number(suffix[1])) {
      throw new SuffixRangeError(
        'Server does not support suffix range requests',
      )
    }
    return new Response(body, { status: 206, headers: response.headers })
  }
}

interface FallbackState {
  opts?: FetchStoreOptions
  store?: BaseFetchStore
}

// Kept off the class: a private member would make a plain `@zarrita/storage`
// FetchStore no longer assignable to this package's `FetchStore` type.
const fallbacks = new WeakMap<BaseFetchStore, FallbackState>()

/**
 * FetchStore wrapper that defaults `useSuffixRequest` to `true` (saving a
 * `HEAD` round trip per Zarr v3 shard on Cloudflare R2, S3, GCS, and Hugging
 * Face) and falls back to `HEAD` + `GET` if a server rejects suffix ranges.
 * In a browser, a cross-origin `bytes=-N` is not a CORS-safelisted range, so
 * it costs a preflight per shard url, about the `HEAD` it saves.
 */
export class FetchStore extends BaseFetchStore {
  constructor(url: string | URL, options: FetchStoreOptions = {}) {
    const autoSuffix = options.useSuffixRequest === undefined
    super(
      url,
      options.useSuffixRequest === false
        ? options
        : {
            ...options,
            useSuffixRequest: true,
            fetch: checkSuffix(options.fetch),
          },
    )
    fallbacks.set(this, {
      opts: autoSuffix ? { ...options, useSuffixRequest: false } : undefined,
    })
  }

  override async getRange(
    key: AbsolutePath,
    range: RangeQuery,
    options?: RequestInit,
  ): Promise<Uint8Array | undefined> {
    if ('suffixLength' in range) {
      // Copied: `url` is public and may be replaced, or mutated if it is a URL,
      // while the request is pending.
      const url = String(this.url)
      const state = fallbacks.get(this) ?? {}
      if (state.store?.url === url) {
        return sliceSuffix(
          await state.store.getRange(key, range, options),
          range.suffixLength,
        )
      }
      try {
        return sliceSuffix(
          await super.getRange(key, range, options),
          range.suffixLength,
        )
      } catch (err) {
        // A TypeError is a network failure, such as a refused CORS preflight:
        // only a fallback that then succeeds pins it on the suffix request.
        if (
          state.opts &&
          !options?.signal?.aborted &&
          (err instanceof SuffixRangeError || err instanceof TypeError)
        ) {
          const fallback = new BaseFetchStore(url, state.opts)
          const bytes = await fallback.getRange(key, range, options)
          state.store = fallback
          return sliceSuffix(bytes, range.suffixLength)
        }
        throw err
      }
    }
    return super.getRange(key, range, options)
  }
}

export type { FetchStoreOptions }
