// Thin wrapper over the zarrita-rs decode core (crates/zarrita-rs).
// Plain JS (no TypeScript) so the same file runs on the main thread and inside
// workers, from src/ or dist/, in browsers and in Node.

import { defaultWasmSource } from './assets.js'
import { planCopy, runCopy } from './copy.js'

const NODE_FS = 'node:fs/promises'
const textDecoder = new TextDecoder()

const DTYPE_TAG = {
  bool: 0,
  int8: 1,
  int16: 2,
  int32: 3,
  int64: 4,
  uint8: 5,
  uint16: 6,
  uint32: 7,
  uint64: 8,
  float16: 9,
  float32: 10,
  float64: 11,
}

const CODEC_TAG = {
  bytes: 0,
  transpose: 1,
  crc32c: 2,
  'numcodecs.shuffle': 3,
  'numcodecs.delta': 4,
  gzip: 5,
  'numcodecs.gzip': 5,
  zlib: 6,
  'numcodecs.zlib': 6,
  zstd: 7,
  'numcodecs.zstd': 7,
  lz4: 8,
  'numcodecs.lz4': 8,
  blosc: 9,
  'numcodecs.blosc': 9,
}

/** Encode a JSON pipeline spec into the compact binary format read by `zw_pipeline_new`. */
function encodePipelineSpec(spec) {
  const { data_type, chunk_shape, codecs } = JSON.parse(spec)
  const dtype = DTYPE_TAG[data_type]
  if (dtype === undefined)
    throw new WasmDecodeError(`unsupported dtype "${data_type}"`)
  const rank = chunk_shape.length
  if (rank > 255) throw new WasmDecodeError(`unsupported rank ${rank}`)
  if (codecs.length > 255)
    throw new WasmDecodeError(`too many codecs (${codecs.length})`)
  const out = [dtype, rank]
  for (let i = 0; i < rank; i++) {
    const raw = chunk_shape[i]
    if (!Number.isInteger(raw) || raw < 0 || raw > MAX_U32) {
      throw new WasmDecodeError(`invalid chunk dimension "${raw}"`)
    }
    const d = raw >>> 0
    out.push(d & 0xff, (d >>> 8) & 0xff, (d >>> 16) & 0xff, (d >>> 24) & 0xff)
  }
  out.push(codecs.length)
  for (let i = 0; i < codecs.length; i++) {
    const { name, configuration } = codecs[i]
    const tag = CODEC_TAG[name]
    if (tag === undefined)
      throw new WasmDecodeError(`unsupported codec "${name}"`)
    out.push(tag)
    if (tag === 0) {
      const endian = configuration?.endian
      if (endian !== undefined && endian !== 'little' && endian !== 'big') {
        throw new WasmDecodeError(`invalid endian "${endian}"`)
      }
      out.push(endian === 'big' ? 1 : 0)
    } else if (tag === 1) {
      const ord = configuration?.order
      if (ord === undefined || ord === 'C') {
        for (let a = 0; a < rank; a++) out.push(a)
      } else if (ord === 'F') {
        for (let a = rank - 1; a >= 0; a--) out.push(a)
      } else if (Array.isArray(ord) && ord.length === rank) {
        for (let a = 0; a < rank; a++) {
          const axis = ord[a]
          if (!Number.isInteger(axis) || axis < 0 || axis >= rank) {
            throw new WasmDecodeError(`invalid transpose order`)
          }
          out.push(axis)
        }
      } else {
        throw new WasmDecodeError(`invalid transpose order`)
      }
    }
  }
  return new Uint8Array(out)
}

/** @type {Promise<WebAssembly.Module> | undefined} */
let modulePromise
/** True once the module has compiled (it may then be reused for free). */
let moduleReady = false

export function isModuleLoaded() {
  return moduleReady
}
/** @type {string | URL | undefined} */
let wasmUrlOverride

export function setWasmUrl(url) {
  wasmUrlOverride = url
  modulePromise = undefined
  moduleReady = false
}

/** Compile the wasm module once (it is then shared with every worker). */
export function loadModule() {
  if (!modulePromise) {
    modulePromise = (async () => {
      const src = wasmUrlOverride ?? (await defaultWasmSource())
      if (ArrayBuffer.isView(src) || src instanceof ArrayBuffer) {
        return WebAssembly.compile(src)
      }
      // Relative strings resolve against the page, like fetch() would.
      const u =
        typeof src === 'string' ? new URL(src, globalThis.location?.href) : src
      if (u.protocol === 'file:') {
        const fs = await import(/* @vite-ignore */ NODE_FS)
        return WebAssembly.compile(await fs.readFile(u))
      }
      const res = await fetch(u)
      if (!res.ok)
        throw new Error(`zarrita-rs: failed to fetch ${u} (${res.status})`)
      if (
        WebAssembly.compileStreaming &&
        res.headers.get('content-type')?.includes('application/wasm')
      ) {
        return WebAssembly.compileStreaming(res)
      }
      const buf = await res.arrayBuffer()
      const magic = new Uint8Array(buf, 0, Math.min(4, buf.byteLength))
      if (magic.join() !== '0,97,115,109') {
        throw new Error(
          `zarrita-rs: ${u} did not return a WebAssembly module ` +
            `(got ${res.headers.get('content-type') ?? 'unknown content'}). ` +
            "If you use Vite's dev server, add " +
            '`optimizeDeps: { exclude: ["@niivue/zarrita-rs"] }` to vite.config, ' +
            'or pass `configureWasm({ wasmUrl })`.',
        )
      }
      return WebAssembly.compile(buf)
    })()
    modulePromise.then(
      () => {
        moduleReady = true
      },
      () => {}, // the caller sees the error
    )
    modulePromise.catch(() => {
      modulePromise = undefined
    })
  }
  return modulePromise
}

export class WasmDecodeError extends Error {
  constructor(message) {
    super(message)
    this.name = 'WasmDecodeError'
  }
}

const MAX_U32 = 0xffffffff

/** Byte range `[start, end)` in linear chunk memory touched by `plan`. */
function sourceByteSpan(plan, elemSize) {
  let maxElem = plan.soff
  for (let i = 0; i < plan.lens.length; i++) {
    maxElem += (plan.lens[i] - 1) * plan.ssteps[i]
  }
  return [plan.soff * elemSize, (maxElem + 1) * elemSize]
}

/** One wasm instance plus its cache of codec pipelines. Not thread-safe; one per thread. */
export class Decoder {
  /** @param {WebAssembly.Instance} instance */
  constructor(instance) {
    this.x = instance.exports
    /** @type {Map<string, { h: number, stride: number[] | null }>} */
    this.handles = new Map()
  }

  static async create(module) {
    return new Decoder(
      await WebAssembly.instantiate(module ?? (await loadModule()), {}),
    )
  }

  #bytes() {
    return new Uint8Array(this.x.memory.buffer)
  }

  #error() {
    const p = this.x.zw_error_ptr() >>> 0
    const n = this.x.zw_error_len() >>> 0
    return textDecoder.decode(this.#bytes().slice(p, p + n))
  }

  #copyInput(src) {
    const ptr = this.x.zw_input_ptr(src.length) >>> 0
    this.#bytes().set(src, ptr)
  }

  #readStride() {
    const sp = this.x.zw_stride_ptr() >>> 0
    const sn = this.x.zw_stride_len() >>> 0
    return sn > 0
      ? Array.from(new Uint32Array(this.x.memory.buffer, sp, sn))
      : []
  }

  /** @param {string} spec JSON `{data_type, chunk_shape, codecs}` */
  #pipeline(spec) {
    let entry = this.handles.get(spec)
    if (entry === undefined) {
      const bin = encodePipelineSpec(spec)
      this.#copyInput(bin)
      const h = this.x.zw_pipeline_new(bin.length) >>> 0
      if (h === 0) throw new WasmDecodeError(this.#error())
      const st = this.#readStride()
      // Rank 0 (bin[1]) is always the empty stride; elsewhere [] means "unknown".
      entry = { h, stride: st.length > 0 || bin[1] === 0 ? st : null }
      this.handles.set(spec, entry)
    }
    return entry
  }

  /**
   * Decode one chunk. Returns a fresh ArrayBuffer (safe to transfer) and the
   * chunk's element strides.
   * @param {string} spec
   * @param {Uint8Array} bytes
   * @returns {{ buffer: ArrayBuffer, stride: number[] }}
   */
  decode(spec, bytes) {
    const p = this.#pipeline(spec)
    this.#copyInput(bytes)
    if (this.x.zw_decode_range(p.h, bytes.length, 0, MAX_U32) !== 1) {
      throw new WasmDecodeError(this.#error())
    }
    const rp = this.x.zw_result_ptr() >>> 0
    const rn = this.x.zw_result_len() >>> 0
    const mem = this.x.memory.buffer
    const buffer = mem.slice(rp, rp + rn)
    const stride = p.stride ? p.stride.slice() : this.#readStride()
    this.x.zw_result_clear()
    return { buffer, stride }
  }

  /**
   * Decode one chunk and copy the projected region straight from wasm memory
   * into `target.buffer`, skipping the intermediate ArrayBuffer and (for
   * random-access codecs such as Blosc) skipping untouched compressed blocks.
   * @param {string} spec
   * @param {Uint8Array} bytes
   * @param {{ buffer: ArrayBufferLike, byteOffset: number, elemSize: number, stride: number[], mapping: Array<{from: unknown, to: unknown}> }} target
   */
  decodeInto(spec, bytes, target) {
    const p = this.#pipeline(spec)
    let plan = null
    let b0 = 0
    let b1 = MAX_U32
    if (p.stride !== null) {
      plan = planCopy(target.stride, p.stride, target.mapping)
      if (plan === null) throw new WasmDecodeError('unsupported projection')
      if (plan.empty) return
      ;[b0, b1] = sourceByteSpan(plan, target.elemSize)
    }
    this.#copyInput(bytes)
    if (this.x.zw_decode_range(p.h, bytes.length, b0, b1) !== 1) {
      throw new WasmDecodeError(this.#error())
    }
    try {
      if (plan === null) {
        plan = planCopy(target.stride, this.#readStride(), target.mapping)
        if (plan === null) throw new WasmDecodeError('unsupported projection')
        if (plan.empty) return
      }
      const base = this.x.zw_result_base() >>> 0
      if (base > 0) {
        if (base % target.elemSize !== 0) {
          throw new WasmDecodeError('unaligned partial decode base')
        }
        plan.soff -= base / target.elemSize
      }
      runCopy(
        target.buffer,
        target.byteOffset,
        this.x.memory.buffer,
        this.x.zw_result_ptr() >>> 0,
        this.x.zw_result_len() >>> 0,
        target.elemSize,
        plan,
      )
    } finally {
      this.x.zw_result_clear()
    }
  }

  /**
   * Decode one chunk and pack only its projected region contiguously into a
   * tight ArrayBuffer (used by workers without SharedArrayBuffer so partial
   * chunks such as slices or halos don't transfer discarded bytes).
   * @param {string} spec
   * @param {Uint8Array} bytes
   * @param {number} elemSize
   * @param {Array<{from: unknown, to: unknown}>} mapping
   * @returns {{ buffer: ArrayBuffer, stride: number[] }}
   */
  decodeProjected(spec, bytes, elemSize, mapping) {
    const shape = []
    const packedMapping = []
    let totalElems = 1
    for (let i = 0; i < mapping.length; i++) {
      const m = mapping[i]
      if (m.to === null) {
        packedMapping.push(m)
        continue
      }
      const [from, to, step] = m.to
      const len = from < to ? Math.floor((to - from - 1) / step) + 1 : 0
      shape.push(len)
      totalElems *= len
      packedMapping.push({ from: m.from, to: [0, len, 1] })
    }
    const stride = new Array(shape.length)
    for (let i = shape.length - 1, s = 1; i >= 0; i--) {
      stride[i] = s
      s *= shape[i]
    }
    const buffer = new ArrayBuffer(totalElems * elemSize)
    if (totalElems === 0) return { buffer, stride }
    this.decodeInto(spec, bytes, {
      buffer,
      byteOffset: 0,
      elemSize,
      stride,
      mapping: packedMapping,
    })
    return { buffer, stride }
  }
}
