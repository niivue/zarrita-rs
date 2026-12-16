import { assert, describe, expect, test } from 'vitest'

import * as zarr from '../src/index.js'
import { jsonDecodeObject } from '../src/util.js'

function json_decode(x: Uint8Array | undefined) {
  assert(x)
  return jsonDecodeObject(x)
}

test('create root group', async () => {
  const attributes = { hello: 'world' }
  const grp = await zarr.create(new Map(), { attributes })
  expect(grp.path).toBe('/')
  expect(grp.attrs).toStrictEqual(attributes)
  expect(grp.store.has('/zarr.json')).true
  expect(json_decode(grp.store.get('/zarr.json'))).toMatchInlineSnapshot(`
		{
		  "attributes": {
		    "hello": "world",
		  },
		  "node_type": "group",
		  "zarr_format": 3,
		}
	`)
})

test('create array', async () => {
  const h = zarr.root()
  const attributes = { question: 'life', answer: 42 }
  const a = await zarr.create(h.resolve('/arthur/dent'), {
    shape: [5, 10],
    chunkShape: [2, 5],
    dtype: 'int32',
    attributes,
  })
  expect(a).toBeInstanceOf(zarr.Array)
  expect(a.path).toBe('/arthur/dent')
  expect(a.shape).toStrictEqual([5, 10])
  expect(a.dtype).toBe('int32')
  expect(a.chunks).toStrictEqual([2, 5])
  expect(a.attrs).toStrictEqual(attributes)
  expect(a.fillValue).toBeNull()
  expect(
    json_decode(h.store.get('/arthur/dent/zarr.json')),
  ).toMatchInlineSnapshot(`
		{
		  "attributes": {
		    "answer": 42,
		    "question": "life",
		  },
		  "chunk_grid": {
		    "configuration": {
		      "chunk_shape": [
		        2,
		        5,
		      ],
		    },
		    "name": "regular",
		  },
		  "chunk_key_encoding": {
		    "configuration": {
		      "separator": "/",
		    },
		    "name": "default",
		  },
		  "codecs": [],
		  "data_type": "int32",
		  "fill_value": null,
		  "node_type": "array",
		  "shape": [
		    5,
		    10,
		  ],
		  "zarr_format": 3,
		}
	`)
})

test('create group from another group', async () => {
  const h = zarr.root()
  const grp = await zarr.create(h.resolve('/tricia/mcmillan'))
  await zarr.create(grp.resolve('relative'))
  await zarr.create(grp.resolve('/absolute'))
  expect(new Set(h.store.keys())).toMatchInlineSnapshot(`
		Set {
		  "/tricia/mcmillan/zarr.json",
		  "/tricia/mcmillan/relative/zarr.json",
		  "/absolute/zarr.json",
		}
	`)
})

describe('create array with IEEE 754 special fill values', () => {
  test.each([
    ['NaN', NaN, 'NaN'],
    ['Infinity', Infinity, 'Infinity'],
    ['-Infinity', -Infinity, '-Infinity'],
  ])('%s', async (_label, fill_value, expected_json) => {
    const h = zarr.root()
    const a = await zarr.create(h.resolve('/test'), {
      shape: [2],
      chunkShape: [2],
      dtype: 'float32',
      fillValue: fill_value,
      codecs: [],
    })
    const meta = json_decode(h.store.get('/test/zarr.json'))
    expect(meta.fill_value).toBe(expected_json)
    expect(a.fillValue).toBe(fill_value)
  })
})

test('create array with dimension_names', async () => {
  const h = zarr.root()
  const a = await zarr.create(h.resolve('/temp'), {
    shape: [100, 200],
    chunkShape: [10, 20],
    dtype: 'float32',
    dimensionNames: ['x', 'y'],
  })
  expect(a.dimensionNames).toStrictEqual(['x', 'y'])
  expect(json_decode(h.store.get('/temp/zarr.json'))).toMatchObject({
    dimension_names: ['x', 'y'],
  })
})

test('create array with fill_value', async () => {
  const h = zarr.root()
  const a = await zarr.create(h.resolve('/temp'), {
    shape: [10],
    chunkShape: [5],
    dtype: 'float32',
    fillValue: -9999,
  })
  expect(a.fillValue).toBe(-9999)
})

test('create array without dimension_names', async () => {
  const h = zarr.root()
  const a = await zarr.create(h.resolve('/temp'), {
    shape: [10],
    chunkShape: [5],
    dtype: 'int32',
  })
  expect(a.dimensionNames).toBeUndefined()
})

test('get scalar array returns fill value before set', async () => {
  const h = zarr.root()
  const arr = await zarr.create(h.resolve('/scalar'), {
    shape: [],
    chunkShape: [],
    dtype: 'float64',
    fillValue: -9999,
  })
  const value = await zarr.get(arr)
  expect(value).toBe(-9999)
})

test('set and get scalar array (shape=[])', async () => {
  const h = zarr.root()
  const arr = await zarr.create(h.resolve('/scalar'), {
    shape: [],
    chunkShape: [],
    dtype: 'float64',
    fillValue: 0,
  })
  expect(arr.shape).toStrictEqual([])
  expect(arr.chunks).toStrictEqual([])

  await zarr.set(arr, null, 42)
  const value = await zarr.get(arr)
  expect(value).toBe(42)
})

test('create nodes via groups', async () => {
  const h = zarr.root()
  const marvin = await zarr.create(h.resolve('/marvin'))
  const paranoid = await zarr.create(marvin.resolve('paranoid'))
  const android = await zarr.create(marvin.resolve('android'), {
    shape: [42, 42],
    dtype: 'uint8',
    chunkShape: [2, 2],
  })
  expect(marvin).toBeInstanceOf(zarr.Group)
  expect(marvin.path).toBe('/marvin')
  expect(paranoid).toBeInstanceOf(zarr.Group)
  expect(paranoid.path).toBe('/marvin/paranoid')
  expect(android).toBeInstanceOf(zarr.Array)
  expect(android.path).toBe('/marvin/android')
})

test('partial writes through an unnormalized Location keep existing data', async () => {
  const loc = new zarr.Location(new Map<string, Uint8Array>(), '/a/../b')
  const arr = await zarr.create(loc, {
    dtype: 'uint8',
    shape: [4],
    chunkShape: [4],
  })
  await zarr.set(arr, null, 1)
  await zarr.set(arr, [0], 9)
  expect([...(await zarr.get(arr)).data]).toEqual([9, 1, 1, 1])
})

test('partial writes through a byte cache persist; a failed one stores nothing', async () => {
  const store = new Map<string, Uint8Array>()
  const cached = zarr.withByteCaching({
    get: async (key: zarr.AbsolutePath) => store.get(key),
    set: async (key: zarr.AbsolutePath, value: Uint8Array) => {
      store.set(key, value)
    },
  })
  const arr = await zarr.create(cached, {
    dtype: 'uint8',
    shape: [4],
    chunkShape: [4],
  })
  const stored = async () => [
    ...(await zarr.get(await zarr.open(store, { kind: 'array' }))).data,
  ]
  await zarr.set(arr, [0], 1)
  await zarr.set(arr, [1], 2)
  expect(await stored()).toEqual([1, 2, 0, 0])
  store.set = () => {
    throw new Error('write failed')
  }
  await expect(zarr.set(arr, [2], 9)).rejects.toThrow('write failed')
  expect(await stored()).toEqual([1, 2, 0, 0])
})

test('rejects separators that could escape the store, before writing metadata', async () => {
  const store = new Map<string, Uint8Array>()
  await expect(
    zarr.create(store, {
      dtype: 'uint8',
      shape: [1],
      chunkShape: [1],
      chunkSeparator: '/../../' as '/',
    }),
  ).rejects.toThrow('separator')
  expect(store.size).toBe(0) // an existing array there must survive
})
