import type { AbsolutePath, RangeQuery } from '@zarrita/storage'
import { describe, expect, it, vi } from 'vitest'
import { type CacheKeyFor, withByteCaching } from '../src/extension/caching.js'

function fakeStore() {
  return {
    get: vi.fn((_key: AbsolutePath) =>
      Promise.resolve<Uint8Array | undefined>(new Uint8Array([1, 2, 3])),
    ),
    getRange: vi.fn(
      (
        _key: AbsolutePath,
        range: RangeQuery,
      ): Promise<Uint8Array | undefined> => {
        if ('suffixLength' in range) {
          return Promise.resolve(new Uint8Array(range.suffixLength))
        }
        return Promise.resolve(new Uint8Array(range.length))
      },
    ),
  }
}

describe('withByteCaching', () => {
  describe('default policy', () => {
    it('caches get() calls', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const store = withByteCaching(inner, { cache })

      await store.get('/a')
      await store.get('/a')

      expect(inner.get).toHaveBeenCalledOnce()
    })

    it('caches getRange() calls with identical ranges', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const store = withByteCaching(inner, { cache })

      await store.getRange('/a', { offset: 0, length: 10 })
      await store.getRange('/a', { offset: 0, length: 10 })

      expect(inner.getRange).toHaveBeenCalledOnce()
    })

    it('uses disjoint keys for gets and getRange on the same path', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const store = withByteCaching(inner, { cache })

      await store.get('/a')
      await store.getRange('/a', { offset: 0, length: 10 })

      // The get cache entry must not shadow the getRange lookup.
      expect(inner.get).toHaveBeenCalledOnce()
      expect(inner.getRange).toHaveBeenCalledOnce()
    })

    it('misses on a different range of the same path', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const store = withByteCaching(inner, { cache })

      await store.getRange('/a', { offset: 0, length: 10 })
      await store.getRange('/a', { offset: 5, length: 10 })

      expect(inner.getRange).toHaveBeenCalledTimes(2)
    })

    it('caches suffix-length range reads under their own keys', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const store = withByteCaching(inner, { cache })

      await store.getRange('/a', { suffixLength: 1024 })
      await store.getRange('/a', { suffixLength: 1024 })

      expect(inner.getRange).toHaveBeenCalledOnce()
    })

    it('caches undefined (confirmed not-found) results', async () => {
      const inner = fakeStore()
      inner.get.mockResolvedValue(undefined)
      const cache = new Map<string, Uint8Array | undefined>()
      const store = withByteCaching(inner, { cache })

      await store.get('/missing')
      await store.get('/missing')

      expect(inner.get).toHaveBeenCalledOnce()
    })
  })

  describe('default cache (internal Map)', () => {
    it('works with no options at all — allocates its own', async () => {
      const inner = fakeStore()
      const store = withByteCaching(inner)

      await store.get('/a')
      await store.get('/a')

      expect(inner.get).toHaveBeenCalledOnce()
    })
  })

  describe('custom key policy', () => {
    it('respects undefined as skip-caching', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const skipEverything: CacheKeyFor = () => undefined
      const store = withByteCaching(inner, { cache, keyFor: skipEverything })

      await store.get('/a')
      await store.get('/a')

      expect(inner.get).toHaveBeenCalledTimes(2)
    })

    it('caches only paths matching a predicate', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const metaOnly: CacheKeyFor = (path, range) => {
        if (range !== undefined) return undefined
        return path.endsWith('.json') ? path : undefined
      }
      const store = withByteCaching(inner, { cache, keyFor: metaOnly })

      await store.get('/meta.json')
      await store.get('/meta.json')
      await store.get('/data.bin')
      await store.get('/data.bin')

      // 1 cached hit + 2 uncached calls = 3 inner invocations.
      expect(inner.get).toHaveBeenCalledTimes(3)
    })

    it('narrows to gets-only when the policy skips ranges', async () => {
      const inner = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()
      const getsOnly: CacheKeyFor = (path, range) =>
        range === undefined ? path : undefined
      const store = withByteCaching(inner, { cache, keyFor: getsOnly })

      await store.getRange('/a', { offset: 0, length: 10 })
      await store.getRange('/a', { offset: 0, length: 10 })

      expect(inner.getRange).toHaveBeenCalledTimes(2)
    })
  })

  describe('shared cache', () => {
    it('two withByteCaching instances share one cache by reference', async () => {
      const inner1 = fakeStore()
      const inner2 = fakeStore()
      const cache = new Map<string, Uint8Array | undefined>()

      const store1 = withByteCaching(inner1, { cache })
      const store2 = withByteCaching(inner2, { cache })

      await store1.get('/shared')
      await store2.get('/shared')

      expect(inner1.get).toHaveBeenCalledOnce()
      expect(inner2.get).not.toHaveBeenCalled()
    })

    it('a write bypasses the shared cache for its path and leaves the handle alone', async () => {
      const data = new Map<string, Uint8Array>([['/a', new Uint8Array([0])]])
      const { promise: gate, resolve: release } = Promise.withResolvers<void>()
      // A query builder runs once per `then`: only the caller's await may call it.
      const handle = {
        // biome-ignore lint/suspicious/noThenProperty: a thenable write handle
        then: vi.fn((resolve: () => void) => resolve()),
      }
      const inner = {
        async get(key: AbsolutePath) {
          const value = data.get(key)
          await gate
          return value
        },
        set(key: AbsolutePath, value: Uint8Array) {
          data.set(key, value)
          return handle
        },
      }
      const cache = new Map<string, Uint8Array | undefined>()
      const reader = withByteCaching(inner, { cache })
      const writer = withByteCaching(inner, { cache })

      const stale = reader.get('/a')
      const result = writer.set('/a', new Uint8Array([1]))
      expect(result).toBe(handle)
      await result
      expect(handle.then).toHaveBeenCalledOnce()
      release()
      await stale
      expect(cache.has('/a')).toBe(false)
      expect(await reader.get('/a')).toEqual(new Uint8Array([1]))
    })
  })

  describe('in-flight deduplication', () => {
    it('deduplicates concurrent misses and isolates per-caller aborts', async () => {
      let release!: (v: Uint8Array) => void
      const inner = {
        get: vi.fn((_key: AbsolutePath) => {
          return new Promise<Uint8Array | undefined>((resolve) => {
            release = resolve
          })
        }),
      }
      const store = withByteCaching(inner)
      const a = new AbortController()
      const b = new AbortController()
      const p1 = store.get('/k', { signal: a.signal })
      const p2 = store.get('/k', { signal: b.signal })
      expect(inner.get).toHaveBeenCalledOnce()

      a.abort(new Error('cancel a'))
      await expect(p1).rejects.toThrow('cancel a')

      const payload = new Uint8Array([9, 8, 7])
      release(payload)
      expect(await p2).toBe(payload)
    })

    it('aborts the inner fetch with its last waiter, and an immediate retry starts fresh', async () => {
      const signals: Array<AbortSignal | undefined> = []
      const payload = new Uint8Array([4, 5, 6])
      const inner = {
        get: vi.fn((_key: AbsolutePath, opts?: { signal?: AbortSignal }) => {
          signals.push(opts?.signal)
          if (signals.length === 1)
            return new Promise<Uint8Array | undefined>(() => {})
          return Promise.resolve<Uint8Array | undefined>(payload)
        }),
      }
      const store = withByteCaching(inner)
      const a = new AbortController()
      const b = new AbortController()
      const p1 = store.get('/k', { signal: a.signal })
      const p2 = store.get('/k', { signal: b.signal })
      a.abort(new Error('cancel a'))
      expect(signals[0]?.aborted).toBe(false)
      b.abort(new Error('cancel b'))
      expect(signals[0]?.aborted).toBe(true)
      // Synchronous re-request before any microtask runs must not attach to the aborted entry.
      const p3 = store.get('/k')
      await expect(p1).rejects.toThrow('cancel a')
      await expect(p2).rejects.toThrow('cancel b')
      expect(await p3).toBe(payload)
      expect(inner.get).toHaveBeenCalledTimes(2)
    })
  })
})
