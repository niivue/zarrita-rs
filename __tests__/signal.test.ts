import * as path from 'node:path'
import * as url from 'node:url'
import {
  type AbsolutePath,
  type AsyncReadable,
  FileSystemStore,
  type GetOptions,
  type RangeQuery,
} from '@zarrita/storage'
import { describe, expect, it } from 'vitest'
import * as zarr from '../src/index.js'

const __dirname = path.dirname(url.fileURLToPath(import.meta.url))
const fixturesRoot = path.resolve(__dirname, '../fixtures/v3/data.zarr')

/** Wraps a store so every get/getRange call is observable. */
function recordingStore<S extends AsyncReadable>(inner: S) {
  const calls: Array<GetOptions | undefined> = []
  const wrapped: AsyncReadable = {
    get(key, opts) {
      calls.push(opts)
      return inner.get(key, opts)
    },
  }
  if (inner.getRange) {
    wrapped.getRange = (
      key: AbsolutePath,
      range: RangeQuery,
      opts?: GetOptions,
    ) => {
      calls.push(opts)
      return inner.getRange?.(key, range, opts) ?? Promise.resolve(undefined)
    }
  }
  return { store: wrapped, calls }
}

describe('signal propagation through zarr.get', () => {
  it('passes signal to store.get for a simple array', async () => {
    const fsStore = new FileSystemStore(fixturesRoot)
    const { store, calls } = recordingStore(fsStore)
    const arr = await zarr.open.v3(
      zarr.root(store).resolve('1d.contiguous.raw.i2'),
      {
        kind: 'array',
      },
    )
    const ctl = new AbortController()
    await zarr.get(arr, null, { signal: ctl.signal })
    expect(calls.length).toBeGreaterThan(0)
    const seen = calls.find((c) => c?.signal === ctl.signal)
    expect(seen).toBeDefined()
  })

  it('aborting signal rejects a pending zarr.get', async () => {
    const fsStore = new FileSystemStore(fixturesRoot)
    const arr = await zarr.open.v3(
      zarr.root(fsStore).resolve('1d.contiguous.raw.i2'),
      { kind: 'array' },
    )
    const ctl = new AbortController()
    ctl.abort(new Error('aborted'))
    await expect(zarr.get(arr, null, { signal: ctl.signal })).rejects.toThrow(
      /abort/i,
    )
  })

  it('propagates signal through a sharded chunk getter (#306)', async () => {
    const fsStore = new FileSystemStore(fixturesRoot)
    const { store, calls } = recordingStore(fsStore)
    const arr = await zarr.open.v3(
      zarr.root(store).resolve('1d.chunked.compressed.sharded.i2'),
      { kind: 'array' },
    )
    const ctl = new AbortController()
    await zarr.get(arr, null, { signal: ctl.signal })
    // The shard index + shard chunk reads should both see our signal.
    const rangeCalls = calls.filter((c) => c?.signal === ctl.signal)
    expect(rangeCalls.length).toBeGreaterThan(0)
  })

  it('still accepts the deprecated `opts` shim', async () => {
    const fsStore = new FileSystemStore(fixturesRoot)
    const arr = await zarr.open.v3(
      zarr.root(fsStore).resolve('1d.contiguous.raw.i2'),
      { kind: 'array' },
    )
    const ctl = new AbortController()
    ctl.abort(new Error('aborted'))
    await expect(
      zarr.get(arr, null, { opts: { signal: ctl.signal } }),
    ).rejects.toThrow(/abort/i)
  })

  it('merges `signal` and deprecated `opts.signal` via AbortSignal.any', async () => {
    const fsStore = new FileSystemStore(fixturesRoot)
    const arr = await zarr.open.v3(
      zarr.root(fsStore).resolve('1d.contiguous.raw.i2'),
      { kind: 'array' },
    )
    // Only the deprecated one is aborted; the resolved signal should
    // still be aborted because of AbortSignal.any.
    const live = new AbortController()
    const aborted = new AbortController()
    aborted.abort(new Error('deprecated aborted'))
    await expect(
      zarr.get(arr, null, {
        signal: live.signal,
        opts: { signal: aborted.signal },
      }),
    ).rejects.toThrow(/abort/i)
  })
})

describe('zarr.open.v2 cancels on signal', () => {
  it('rejects for both kinds when the store ignores the signal', async () => {
    const fsStore = new FileSystemStore(
      path.resolve(__dirname, '../fixtures/v2/data.zarr'),
    )
    const root = zarr.root({ get: (key: AbsolutePath) => fsStore.get(key) })
    const array = root.resolve('1d.contiguous.raw.i2')
    const ctl = new AbortController()
    const { signal } = ctl
    const pending = [
      zarr.open.v2(array, { kind: 'array', signal }),
      zarr.open.v2(root, { kind: 'group', signal }),
    ]
    ctl.abort(new Error('aborted'))
    for (const p of await Promise.allSettled(pending)) {
      expect(p.status).toBe('rejected')
    }
  })
})

describe('zarr.set cancels on signal', () => {
  it('aborting signal rejects a pending zarr.set', async () => {
    const store = new Map<string, Uint8Array>()
    const arr = await zarr.create(store, {
      dtype: 'int16',
      shape: [4],
      chunkShape: [2],
    })
    const ctl = new AbortController()
    ctl.abort(new Error('aborted'))
    await expect(
      zarr.set(arr, null, 42, { signal: ctl.signal }),
    ).rejects.toThrow(/abort/i)
  })
})

describe('signal propagation through extendStore pipeline', () => {
  it('reaches the inner store through multiple extensions', async () => {
    const fsStore = new FileSystemStore(fixturesRoot)
    const { store: recorder, calls } = recordingStore(fsStore)
    const composed = await zarr.extendStore(recorder, (s) =>
      zarr.withRangeCoalescing(s),
    )
    const arr = await zarr.open.v3(
      zarr.root(composed).resolve('1d.chunked.compressed.sharded.i2'),
      { kind: 'array' },
    )
    const ctl = new AbortController()
    await zarr.get(arr, null, { signal: ctl.signal })
    // At least one of the inner-store calls carried our signal through
    // the coalescing extension.
    const seen = calls.some((c) => c?.signal === ctl.signal)
    expect(seen).toBe(true)
  })
})

describe('FetchStore suffix range default and fallback', () => {
  it('falls back to HEAD+GET per url, even if `url` changes mid-request', async () => {
    const calls: string[] = []
    const base = new URL('https://no-suffix.test/s.zarr/')
    const store = new zarr.FetchStore(base, {
      async fetch(req) {
        const { host } = new URL(req.url)
        const range = req.headers.get('range')
        calls.push(`${host} ${range ?? req.method}`)
        if (host === 'no-head.test') {
          return new Response(null, {
            status: req.method === 'HEAD' ? 405 : 206,
          })
        }
        if (range === 'bytes=-3') {
          base.host = 'no-head.test' // `store.url` mutated in place mid-request
          throw new TypeError('Failed to fetch') // as for a CORS preflight
        }
        return new Response(null, { headers: { 'Content-Length': '6' } })
      },
    })
    await store.getRange('/c/0', { suffixLength: 3 })
    await store.getRange('/c/0', { suffixLength: 3 })
    base.host = 'no-suffix.test'
    await store.getRange('/c/0', { suffixLength: 3 })
    expect(calls).toEqual([
      'no-suffix.test bytes=-3',
      'no-suffix.test HEAD',
      'no-suffix.test bytes=3-5',
      'no-head.test bytes=-3',
      // Back on the first url: the failed suffix probe is not repeated.
      'no-suffix.test HEAD',
      'no-suffix.test bytes=3-5',
    ])
  })

  it('falls back to HEAD+GET when a 206 suffix answer is the file head', async () => {
    const file = new Uint8Array([10, 20, 30, 40, 50, 60])
    const store = new zarr.FetchStore('https://sirv.test/s.zarr', {
      async fetch(req) {
        if (req.method === 'HEAD') {
          return new Response(null, { headers: { 'Content-Length': '6' } })
        }
        const range = req.headers.get('range')
        // Vite's sirv parses `bytes=-2` as `bytes=0-2`.
        if (range === 'bytes=-2')
          return new Response(file.slice(0, 3), { status: 206 })
        return new Response(file.slice(4), { status: 206 })
      },
    })
    const res = await store.getRange('/c/0', { suffixLength: 2 })
    expect(Array.from(res ?? [])).toEqual([50, 60])
  })

  it('keeps suffix requests after a transient server error', async () => {
    const calls: string[] = []
    let failures = 1
    const store = new zarr.FetchStore('https://flaky.test/s.zarr', {
      async fetch(req) {
        calls.push(req.headers.get('range') ?? req.method)
        if (failures-- > 0) return new Response(null, { status: 503 })
        return new Response(new Uint8Array([50, 60]), { status: 206 })
      },
    })
    await expect(store.getRange('/c/0', { suffixLength: 2 })).rejects.toThrow()
    const res = await store.getRange('/c/0', { suffixLength: 2 })
    expect(Array.from(res ?? [])).toEqual([50, 60])
    expect(calls).toEqual(['bytes=-2', 'bytes=-2'])
  })

  it('falls back to HEAD+GET when the server rejects a suffix range', async () => {
    const calls: string[] = []
    const store = new zarr.FetchStore('https://no-suffix.test/s.zarr', {
      async fetch(req) {
        const range = req.headers.get('range')
        calls.push(range ?? req.method)
        if (range === 'bytes=-2') return new Response(null, { status: 416 })
        if (req.method === 'HEAD') {
          return new Response(null, { headers: { 'Content-Length': '6' } })
        }
        return new Response(new Uint8Array([50, 60]), { status: 206 })
      },
    })
    await store.getRange('/c/0', { suffixLength: 2 })
    await store.getRange('/c/0', { suffixLength: 2 })
    expect(calls).toEqual([
      'bytes=-2',
      'HEAD',
      'bytes=4-5',
      'HEAD',
      'bytes=4-5',
    ])
  })

  it('slices trailing bytes when server responds 200 OK to a suffix range', async () => {
    const payload = new Uint8Array([10, 20, 30, 40, 50, 60])
    const store = new zarr.FetchStore('https://example.test/s.zarr', {
      async fetch() {
        return new Response(payload, { status: 200 })
      },
    })
    const res = await store.getRange('/c/0', { suffixLength: 2 })
    expect(Array.from(res ?? [])).toEqual([50, 60])
    expect(res?.buffer.byteLength).toBe(2) // must not pin the full body
  })
})
