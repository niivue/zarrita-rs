import type { AbsolutePath, GetOptions, Readable } from '@zarrita/storage'
import { createCodecPipeline } from '../codecs.js'
import { UnsupportedError } from '../errors.js'
import type { Location } from '../hierarchy.js'
import type { Chunk } from '../metadata.js'
import {
  dedupeInflight,
  type InflightEntry,
  type ShardingCodecMetadata,
} from '../util.js'

const MAX_BIG_UINT = 18446744073709551615n

export function createShardedChunkGetter(
  location: Location<Readable>,
  shardShape: number[],
  encodeShardKey: (coord: number[]) => string,
  shardingConfig: ShardingCodecMetadata['configuration'],
) {
  if (!location.store.getRange) {
    throw new UnsupportedError('sharding requires a store with getRange')
  }
  const getRange = location.store.getRange.bind(location.store)
  // Normalized once, so chunk reads hit the same keys as writes and metadata.
  const basePath = location.resolve('.').path
  const indexShape = shardShape.map((d, i) => d / shardingConfig.chunk_shape[i])
  const indexAtStart = shardingConfig.index_location === 'start'
  const indexCodec = createCodecPipeline({
    dataType: 'uint64',
    shape: [...indexShape, 2],
    codecs: shardingConfig.index_codecs,
    fillValue: null,
  })

  // The shard index is a uint64 array with shape [...indexShape, 2]
  // (offset, length) per inner chunk. Its on-disk size depends on the
  // index_codecs pipeline — e.g. crc32c appends 4 bytes — so we ask the
  // pipeline once and reuse the size across shards.
  const rawIndexSize = 16 * indexShape.reduce((a, b) => a * b, 1)
  let indexSizePromise: Promise<number> | undefined
  const getIndexSize = () => {
    if (!indexSizePromise) {
      indexSizePromise = indexCodec.computeEncodedSize(rawIndexSize)
      indexSizePromise.catch(() => {
        indexSizePromise = undefined
      })
    }
    return indexSizePromise
  }

  const resolved = new Map<string, Chunk<'uint64'> | null>()
  const inflight = new Map<string, InflightEntry<Chunk<'uint64'> | null>>()
  const rank = indexShape.length

  return async (chunkCoord: number[], options?: GetOptions) => {
    options?.signal?.throwIfAborted()
    const shardCoord = new Array<number>(rank)
    for (let i = 0; i < rank; i++) {
      shardCoord[i] = Math.floor(chunkCoord[i] / indexShape[i])
    }
    const shardPath = `${basePath}${encodeShardKey(shardCoord)}` as AbsolutePath

    const index = resolved.has(shardPath)
      ? (resolved.get(shardPath) ?? null)
      : await dedupeInflight(
          inflight,
          shardPath,
          options?.signal,
          async (signal) => {
            const indexSize = await getIndexSize()
            const range = indexAtStart
              ? { offset: 0, length: indexSize }
              : { suffixLength: indexSize }
            const bytes = await getRange(shardPath, range, {
              ...options,
              signal,
            })
            return bytes ? await indexCodec.decode(bytes) : null
          },
          (decoded) => resolved.set(shardPath, decoded),
        )

    if (index === null) {
      return undefined
    }

    const { data, shape, stride } = index
    let linearOffset = 0
    for (let i = 0; i < rank; i++) {
      linearOffset += (chunkCoord[i] % shape[i]) * stride[i]
    }

    const offset = data[linearOffset]
    const length = data[linearOffset + 1]
    // write null chunk when 2^64-1 indicates fill value
    if (offset === MAX_BIG_UINT && length === MAX_BIG_UINT) {
      return undefined
    }
    return getRange(
      shardPath,
      {
        offset: Number(offset),
        length: Number(length),
      },
      options,
    )
  }
}
