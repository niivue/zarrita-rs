import { runInNewContext } from 'node:vm'
import { describe, expect, it } from 'vitest'

import * as zarr from '../../src/index.js'
import { planCopy, runCopy } from '../../src/wasm/copy.js'
import { chunk, filled } from '../helpers.js'

/**
 * Slicing the outermost dimension while taking the rest whole selects one
 * unbroken run of memory per chunk, which is copied with a single `set`.
 * These pin the cases where that shortcut must *not* be taken, since taking
 * it wrongly returns the wrong values rather than throwing.
 */

describe('contiguous copy', () => {
  it('takes trailing dimensions whole, across a chunk boundary', async () => {
    // two rows either side of the boundary, every column of each
    const arr = await filled([4, 3, 2], [2, 3, 2])
    const res = await zarr.get(arr, [zarr.slice(1, 3), null, null])
    expect(res.shape).toStrictEqual([2, 3, 2])
    expect(res.data).toStrictEqual(
      new Int32Array([6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17]),
    )
  })

  it('is not contiguous when an inner dimension is split across chunks', async () => {
    const arr = await filled([4, 4], [4, 2])
    const res = await zarr.get(arr, [zarr.slice(1, 3), null])
    expect(res.data).toStrictEqual(new Int32Array([4, 5, 6, 7, 8, 9, 10, 11]))
  })

  it('is not contiguous when an inner dimension is taken in part', async () => {
    const arr = await filled([4, 4], [4, 4])
    const res = await zarr.get(arr, [zarr.slice(1, 3), zarr.slice(1, 3)])
    expect(res.data).toStrictEqual(new Int32Array([5, 6, 9, 10]))
  })

  it('is not contiguous when the step is not 1', async () => {
    const arr = await filled([8], [8])
    const res = await zarr.get(arr, [zarr.slice(0, 8, 2)])
    expect(res.data).toStrictEqual(new Int32Array([0, 2, 4, 6]))
  })

  it('is not contiguous when the step is not 1 in an inner dimension', async () => {
    const arr = await filled([2, 4], [2, 4])
    const res = await zarr.get(arr, [null, zarr.slice(0, 4, 2)])
    expect(res.data).toStrictEqual(new Int32Array([0, 2, 4, 6]))
  })

  it('is not contiguous when an integer index drops the outer dimension', async () => {
    const arr = await filled([4, 3], [2, 3])
    const res = await zarr.get(arr, [1, null])
    expect(res.shape).toStrictEqual([3])
    expect(res.data).toStrictEqual(new Int32Array([3, 4, 5]))
  })

  it('is not contiguous when an integer index drops an inner dimension', async () => {
    const arr = await filled([4, 3], [2, 3])
    const res = await zarr.get(arr, [null, 1])
    expect(res.shape).toStrictEqual([4])
    expect(res.data).toStrictEqual(new Int32Array([1, 4, 7, 10]))
  })

  it('is not contiguous when a dropped dimension leaves a unit-length trail', async () => {
    // the trailing run is one element, so the strides alone cannot tell the
    // dropped dimension apart from a whole one
    const arr = await filled([4, 1], [4, 1])
    const res = await zarr.get(arr, [1, null])
    expect(res.shape).toStrictEqual([1])
    expect(res.data).toStrictEqual(new Int32Array([1]))
  })

  it("takes the array's own order into account, not the selection's shape", async () => {
    // laid out with the first axis fastest, so a row is *not* a run of
    // memory even though the trailing dimension is taken whole
    const arr = await filled([4, 3], [4, 3], [1, 0])
    const res = await zarr.get(arr, [zarr.slice(1, 3), null])
    expect(res.stride).toStrictEqual([1, 2])
    // stride [1, 2] means row 1 is at [0], [2], [4]
    expect(res.data).toStrictEqual(new Int32Array([3, 6, 4, 7, 5, 8]))
  })
})

/**
 * The same code copies in both directions. A write swaps the two sides of each
 * projection. The shortcut also occurs on a write, with the chunk as the
 * destination. Read tests alone do not find an error in that direction.
 */
describe('contiguous copy, writing', () => {
  it('takes trailing dimensions whole, across a chunk boundary', async () => {
    const arr = await filled([4, 3, 2], [2, 3, 2])
    await zarr.set(arr, [zarr.slice(1, 3), null, null], chunk([2, 3, 2], 100))
    const res = await zarr.get(arr, null)
    expect(res.data).toStrictEqual(
      new Int32Array([
        0, 1, 2, 3, 4, 5, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110,
        111, 18, 19, 20, 21, 22, 23,
      ]),
    )
  })

  it('is not contiguous when an inner dimension is taken in part', async () => {
    const arr = await filled([4, 4], [4, 4])
    await zarr.set(
      arr,
      [zarr.slice(1, 3), zarr.slice(1, 3)],
      chunk([2, 2], 100),
    )
    const res = await zarr.get(arr, null)
    expect(res.data).toStrictEqual(
      new Int32Array([
        0, 1, 2, 3, 4, 100, 101, 7, 8, 102, 103, 11, 12, 13, 14, 15,
      ]),
    )
  })

  it('is not contiguous when an inner dimension is split across chunks', async () => {
    const arr = await filled([4, 4], [4, 2])
    await zarr.set(arr, [zarr.slice(1, 3), null], chunk([2, 4], 100))
    const res = await zarr.get(arr, null)
    expect(res.data).toStrictEqual(
      new Int32Array([
        0, 1, 2, 3, 100, 101, 102, 103, 104, 105, 106, 107, 12, 13, 14, 15,
      ]),
    )
  })

  it('is not contiguous when the step is not 1', async () => {
    const arr = await filled([8], [8])
    await zarr.set(arr, [zarr.slice(0, 8, 2)], chunk([4], 100))
    const res = await zarr.get(arr, null)
    expect(res.data).toStrictEqual(
      new Int32Array([100, 1, 101, 3, 102, 5, 103, 7]),
    )
  })

  it('is not contiguous when an integer index drops the outer dimension', async () => {
    const arr = await filled([4, 3], [2, 3])
    await zarr.set(arr, [1, null], chunk([3], 100))
    const res = await zarr.get(arr, null)
    expect(res.data).toStrictEqual(
      new Int32Array([0, 1, 2, 100, 101, 102, 6, 7, 8, 9, 10, 11]),
    )
  })
})

// An uncompressed chunk from a Map store is a view of the stored bytes.
describe('writing a view of the stored chunk', () => {
  it('across two chunks', async () => {
    const arr = await filled([8], [4])
    const { data } = await arr.getChunk([0])
    await zarr.set(arr, [zarr.slice(2, 6)], { data, shape: [4], stride: [1] })
    const res = await zarr.get(arr, null)
    expect(res.data).toStrictEqual(new Int32Array([0, 1, 0, 1, 2, 3, 6, 7]))
  })

  it('strided, through another wrapper of shared memory', async () => {
    // As when an iframe's buffer arrives by postMessage: neither `===` nor
    // `instanceof SharedArrayBuffer` can tell that the two overlap.
    const buffer = runInNewContext('new SharedArrayBuffer(28)')
    const arr = await filled([7], [7])
    const shared = new Int32Array(buffer)
    shared.set([0, 1, 2, 3, 4, 5, 6])
    await arr.store.set('/a/c/0', new Uint8Array(shared.buffer))
    const data = new Int32Array(structuredClone(shared.buffer), 0, 3)
    await zarr.set(arr, [zarr.slice(2, 7, 2)], {
      data,
      shape: [3],
      stride: [1],
    })
    const res = await zarr.get(arr, null)
    expect(res.data).toStrictEqual(new Int32Array([0, 1, 0, 3, 1, 5, 2]))
  })
})

describe('runCopy bounds validation', () => {
  it('rejects truncated source buffers on point and slice copies', () => {
    const dest = new ArrayBuffer(16)
    const src = new ArrayBuffer(64)
    const pointPlan = planCopy(
      [],
      [4, 1],
      [
        { from: 2, to: null },
        { from: 1, to: null },
      ],
    )
    // Element 9 of 4-byte dtype needs 40 bytes, not 16.
    expect(() => runCopy(dest, 0, src, 0, 16, 4, pointPlan)).toThrow(RangeError)

    const slicePlan = planCopy([1], [1], [{ from: [0, 4, 1], to: [0, 4, 1] }])
    expect(() => runCopy(dest, 0, src, 0, 12, 4, slicePlan)).toThrow(RangeError)
  })
})

describe('unaligned rows', () => {
  it('copies uint16 rows that start off a 4-byte boundary', async () => {
    const arr = await zarr.create(new Map(), {
      shape: [6, 6, 6],
      chunkShape: [4, 4, 4],
      dtype: 'uint16',
    })
    const full = new Uint16Array(216)
    for (let i = 0; i < full.length; i++) full[i] = i + 1
    await zarr.set(arr, null, {
      data: full,
      shape: [6, 6, 6],
      stride: [36, 6, 1],
    })
    const res = await zarr.get(arr, [
      zarr.slice(1, 5),
      zarr.slice(1, 5),
      zarr.slice(1, 6),
    ])
    expect(res.shape).toStrictEqual([4, 4, 5])
    for (let z = 0; z < 4; z++) {
      for (let y = 0; y < 4; y++) {
        for (let x = 0; x < 5; x++) {
          expect(res.data[(z * 4 + y) * 5 + x]).toBe(
            (z + 1) * 36 + (y + 1) * 6 + (x + 1) + 1,
          )
        }
      }
    }
  })
})
