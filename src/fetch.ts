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

/**
 * Rejects a 206 to `Range: bytes=-N` that carries more than N bytes: some
 * servers (Vite's sirv) read it as `bytes=0-N` and send the first N+1 bytes.
 */
function checkSuffix(
  fetchFn: (request: Request) => Promise<Response> = (r) => fetch(r),
) {
  return async (request: Request): Promise<Response> => {
    const response = await fetchFn(request)
    const suffix = /^bytes=-(\d+)$/.exec(request.headers.get('Range') ?? '')
    if (!suffix || response.status !== 206) return response
    const body = await response.arrayBuffer()
    if (body.byteLength > Number(suffix[1])) {
      throw new Error('Server does not support suffix range requests')
    }
    return new Response(body, { status: 206, headers: response.headers })
  }
}

function isAbortError(err: unknown, signal?: AbortSignal | null): boolean {
  return (
    Boolean(signal?.aborted) ||
    (err instanceof Error && err.name === 'AbortError')
  )
}

/**
 * FetchStore wrapper that defaults `useSuffixRequest` to `true` (saving a
 * `HEAD` round trip per Zarr v3 shard on Cloudflare R2, S3, GCS, and Hugging
 * Face) and falls back to `HEAD` + `GET` if a server rejects suffix ranges.
 */
export class FetchStore extends BaseFetchStore {
  #fallbackOpts?: FetchStoreOptions
  #fallback?: BaseFetchStore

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
    if (autoSuffix) this.#fallbackOpts = { ...options, useSuffixRequest: false }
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
      if (this.#fallback?.url === url) {
        return sliceSuffix(
          await this.#fallback.getRange(key, range, options),
          range.suffixLength,
        )
      }
      try {
        return sliceSuffix(
          await super.getRange(key, range, options),
          range.suffixLength,
        )
      } catch (err) {
        if (this.#fallbackOpts && !isAbortError(err, options?.signal)) {
          const fallback = new BaseFetchStore(url, this.#fallbackOpts)
          const bytes = await fallback.getRange(key, range, options)
          this.#fallback = fallback
          return sliceSuffix(bytes, range.suffixLength)
        }
        throw err
      }
    }
    return super.getRange(key, range, options)
  }
}

export type { FetchStoreOptions }
