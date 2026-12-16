import { describe, expect, it } from 'vitest'
import { BytesCodec } from '../src/codecs/bytes.js'

const meta = (dataType: 'int32') => ({ dataType, shape: [2], codecs: [] })

describe('BytesCodec', () => {
  it('does not mutate the input buffer when byteswapping big-endian', () => {
    const codec = BytesCodec.fromConfig({ endian: 'big' }, meta('int32'))
    const bytes = new Uint8Array([0, 0, 0, 1, 0, 0, 0, 2])
    const original = bytes.slice()

    codec.decode(bytes)

    expect(bytes).toEqual(original)
  })

  it('decodes the same buffer identically on repeated reads', () => {
    const codec = BytesCodec.fromConfig({ endian: 'big' }, meta('int32'))
    // A byte cache hands back the same Uint8Array on every hit. See #431.
    // A Node Buffer, because its `slice()` returns a view, not a copy.
    const bytes = Buffer.from([0, 0, 0, 1, 0, 0, 0, 2])

    const first = Array.from(codec.decode(bytes).data)
    const second = Array.from(codec.decode(bytes).data)
    const third = Array.from(codec.decode(bytes).data)

    expect(first).toEqual([1, 2])
    expect(second).toEqual(first)
    expect(third).toEqual(first)
  })

  it.each(['bool', 'v2:S2'] as const)('never byteswaps %s', (dataType) => {
    const meta = { dataType, shape: [4], codecs: [] }
    const bytes = new Uint8Array([1, 0, 0, 0, 1, 1, 0, 0])
    const codec = new BytesCodec({ endian: 'big' }, meta)
    const chunk = codec.decode(bytes)
    expect(new Uint8Array(chunk.data.buffer)).toEqual(bytes)
    expect(codec.encode(chunk)).toEqual(bytes)
  })

  it('encodes only the viewed part of a larger buffer', () => {
    const codec = BytesCodec.fromConfig({ endian: 'little' }, meta('int32'))
    const data = new Int32Array([7, 1, 2, 7]).subarray(1, 3)
    const bytes = codec.encode({ data, shape: [2], stride: [1] })
    expect(Array.from(bytes)).toEqual([1, 0, 0, 0, 2, 0, 0, 0])
  })

  it('does not mutate the source array buffer when encoding big-endian', () => {
    const codec = BytesCodec.fromConfig({ endian: 'big' }, meta('int32'))
    const data = new Int32Array([1, 2])
    const snapshot = data.slice()

    codec.encode({ data, shape: [2], stride: [1] })

    expect(data).toEqual(snapshot)
  })

  it("decodes a view whose byteOffset isn't a multiple of BYTES_PER_ELEMENT", () => {
    // uint64 (BigUint64Array) needs 8-byte alignment. A store can hand back
    // a Uint8Array view into a larger buffer (e.g. a shard's suffix bytes)
    // whose byteOffset doesn't land on an 8-byte boundary; the TypedArray
    // constructor throws `RangeError: start offset ... should be a multiple
    // of 8` unless we copy into a fresh, aligned buffer first.
    const codec = BytesCodec.fromConfig(
      { endian: 'little' },
      { dataType: 'uint64' as const, shape: [2], codecs: [] },
    )
    const backing = new Uint8Array(17)
    backing.set([1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0], 1)
    const bytes = backing.subarray(1, 17)
    expect(bytes.byteOffset).toBe(1)

    const chunk = codec.decode(bytes)

    expect(Array.from(chunk.data)).toEqual([1n, 2n])
  })
})
