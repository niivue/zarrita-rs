// Strided chunk -> output copy shared by the main thread (indexing/ops.ts) and
// the decode workers. Plain JS so workers can load it unbundled.
//
// Works on raw bytes through integer views (never Float64Array), so NaN
// payloads and -0 are copied bit for bit.

/** Number of indices in [start, stop) with the given positive step. */
function indicesLen(start, stop, step) {
  return start < stop ? Math.floor((stop - start - 1) / step) + 1 : 0
}

/**
 * Turn zarrita projections into a flat copy plan in element units.
 * Returns null when a projection broadcasts a scalar (the `set` path).
 * Dimensions contiguous in both arrays are merged so the inner run is as long
 * as possible.
 *
 * @param {number[]} destStride
 * @param {number[]} srcStride
 * @param {Array<{from: number | number[] | null, to: number | number[] | null}>} projections
 */
export function planCopy(destStride, srcStride, projections) {
  const lens = []
  const dsteps = []
  const ssteps = []
  let doff = 0
  let soff = 0
  let k = 0
  for (let i = 0; i < projections.length; i++) {
    const p = projections[i]
    if (p.from === null) return null
    if (p.to === null) {
      soff += srcStride[i] * p.from
      continue
    }
    const [from, to, step] = p.to
    const [sfrom, , sstep] = p.from
    const len = indicesLen(from, to, step)
    if (len === 0) return { empty: true }
    doff += destStride[k] * from
    soff += srcStride[i] * sfrom
    if (len > 1) {
      lens.push(len)
      dsteps.push(destStride[k] * step)
      ssteps.push(srcStride[i] * sstep)
    }
    k++
  }
  for (let i = lens.length - 2; i >= 0; i--) {
    const j = i + 1
    if (
      dsteps[i] === lens[j] * dsteps[j] &&
      ssteps[i] === lens[j] * ssteps[j]
    ) {
      lens[i] *= lens[j]
      dsteps[i] = dsteps[j]
      ssteps[i] = ssteps[j]
      lens.splice(j, 1)
      dsteps.splice(j, 1)
      ssteps.splice(j, 1)
    }
  }
  return { empty: false, doff, soff, lens, dsteps, ssteps }
}

const VIEWS = { 1: Uint8Array, 2: Uint16Array, 4: Uint32Array }
// Below this contiguous row size (bytes), a 4x-unrolled Uint32Array loop beats
// TypedArray.subarray() + TypedArray.set() on both V8 and JSC by 1.5-3.2x.
const MAX_U32_ROW_BYTES = 1024

function copyU32Row(d32, dp, s32, sp, n32) {
  const end4 = n32 & ~3
  let k = 0
  for (; k < end4; k += 4) {
    d32[dp + k] = s32[sp + k]
    d32[dp + k + 1] = s32[sp + k + 1]
    d32[dp + k + 2] = s32[sp + k + 2]
    d32[dp + k + 3] = s32[sp + k + 3]
  }
  for (; k < n32; k++) d32[dp + k] = s32[sp + k]
}

/**
 * Execute a copy plan between two byte regions.
 *
 * @param {ArrayBufferLike} destBuf  @param {number} destByteOffset
 * @param {ArrayBufferLike} srcBuf   @param {number} srcByteOffset
 * @param {number} srcByteLength
 * @param {number} elemSize bytes per element
 * @param {ReturnType<typeof planCopy>} plan
 */
export function runCopy(
  destBuf,
  destByteOffset,
  srcBuf,
  srcByteOffset,
  srcByteLength,
  elemSize,
  plan,
) {
  if (!plan || plan.empty) return
  const { doff, soff, lens, dsteps, ssteps } = plan
  const n = lens.length
  let minElem = soff
  let maxElem = soff
  for (let i = 0; i < n; i++) {
    const span = (lens[i] - 1) * ssteps[i]
    if (span < 0) minElem += span
    else maxElem += span
  }
  if (minElem < 0 || (maxElem + 1) * elemSize > srcByteLength) {
    throw new RangeError(
      `chunk decode truncated: need ${(maxElem + 1) * elemSize} bytes, got ${srcByteLength}`,
    )
  }
  if (n === 0) {
    const d8 = new Uint8Array(
      destBuf,
      destByteOffset + doff * elemSize,
      elemSize,
    )
    const s8 = new Uint8Array(srcBuf, srcByteOffset + soff * elemSize, elemSize)
    for (let w = 0; w < elemSize; w++) d8[w] = s8[w]
    return
  }

  const inner = lens[n - 1]
  const innerContiguous = dsteps[n - 1] === 1 && ssteps[n - 1] === 1
  const rowBytes = inner * elemSize

  // Fast path: contiguous inner rows of >= 16 bytes aligned to 4-byte words
  // (e.g. 64^3/128^3 u8/u16 chunks) copy as 4x-unrolled Uint32Array without
  // allocating a subarray per row.
  if (
    innerContiguous &&
    rowBytes >= 16 &&
    rowBytes < MAX_U32_ROW_BYTES &&
    destByteOffset % 4 === 0 &&
    srcByteOffset % 4 === 0 &&
    (doff * elemSize) % 4 === 0 &&
    (soff * elemSize) % 4 === 0 &&
    rowBytes % 4 === 0
  ) {
    let stepsAligned = true
    for (let i = 0; i < n - 1; i++) {
      if (
        (dsteps[i] * elemSize) % 4 !== 0 ||
        (ssteps[i] * elemSize) % 4 !== 0
      ) {
        stepsAligned = false
        break
      }
    }
    if (stepsAligned) {
      const d32 = new Uint32Array(
        destBuf,
        destByteOffset,
        Math.floor((destBuf.byteLength - destByteOffset) / 4),
      )
      const s32 = new Uint32Array(
        srcBuf,
        srcByteOffset,
        Math.floor(srcByteLength / 4),
      )
      const rowU32 = rowBytes / 4
      const dpBase = (doff * elemSize) / 4
      const spBase = (soff * elemSize) / 4
      if (n === 1) {
        copyU32Row(d32, dpBase, s32, spBase, rowU32)
        return
      }
      if (n === 2) {
        const n0 = lens[0]
        const ds0 = (dsteps[0] * elemSize) / 4
        const ss0 = (ssteps[0] * elemSize) / 4
        for (
          let i = 0, dp = dpBase, sp = spBase;
          i < n0;
          i++, dp += ds0, sp += ss0
        ) {
          copyU32Row(d32, dp, s32, sp, rowU32)
        }
        return
      }
      if (n === 3) {
        const n0 = lens[0]
        const n1 = lens[1]
        const ds0 = (dsteps[0] * elemSize) / 4
        const ds1 = (dsteps[1] * elemSize) / 4
        const ss0 = (ssteps[0] * elemSize) / 4
        const ss1 = (ssteps[1] * elemSize) / 4
        for (
          let i = 0, dp0 = dpBase, sp0 = spBase;
          i < n0;
          i++, dp0 += ds0, sp0 += ss0
        ) {
          for (
            let j = 0, dp1 = dp0, sp1 = sp0;
            j < n1;
            j++, dp1 += ds1, sp1 += ss1
          ) {
            copyU32Row(d32, dp1, s32, sp1, rowU32)
          }
        }
        return
      }
      let outer = 1
      for (let i = 0; i < n - 1; i++) outer *= lens[i]
      const idx = new Array(n - 1).fill(0)
      let dp = dpBase
      let sp = spBase
      for (let r = 0; r < outer; r++) {
        copyU32Row(d32, dp, s32, sp, rowU32)
        for (let dim = n - 2; dim >= 0; dim--) {
          const ds = (dsteps[dim] * elemSize) / 4
          const ss = (ssteps[dim] * elemSize) / 4
          dp += ds
          sp += ss
          if (++idx[dim] < lens[dim]) break
          dp -= ds * lens[dim]
          sp -= ss * lens[dim]
          idx[dim] = 0
        }
      }
      return
    }
  }

  // Pick the widest integer word that divides the element and both offsets.
  let word = Math.min(elemSize, 4)
  while (
    word > 1 &&
    (elemSize % word || destByteOffset % word || srcByteOffset % word)
  )
    word >>= 1
  const f = elemSize / word // words per element
  const View = VIEWS[word]
  const d = new View(
    destBuf,
    destByteOffset,
    Math.floor((destBuf.byteLength - destByteOffset) / word),
  )
  const s = new View(srcBuf, srcByteOffset, Math.floor(srcByteLength / word))
  const di = dsteps[n - 1] * f
  const si = ssteps[n - 1] * f
  const contiguous = di === f && si === f
  const runWords = inner * f
  // Rows the u32 loop can't take (unaligned): set() wins from about 50 words,
  // or 80-130 when the output is a SharedArrayBuffer.
  const minSetWords = destBuf instanceof ArrayBuffer ? 64 : 128
  const useSet = contiguous && runWords >= minSetWords
  let outer = 1
  for (let i = 0; i < n - 1; i++) outer *= lens[i]
  const idx = n > 1 ? new Array(n - 1).fill(0) : []
  let dpos = doff * f
  let spos = soff * f
  for (let r = 0; r < outer; r++) {
    if (useSet) {
      d.set(s.subarray(spos, spos + runWords), dpos)
    } else if (contiguous) {
      for (let t = 0; t < runWords; t++) d[dpos + t] = s[spos + t]
    } else if (f === 1) {
      for (let t = 0, dp = dpos, sp = spos; t < inner; t++, dp += di, sp += si)
        d[dp] = s[sp]
    } else {
      for (
        let t = 0, dp = dpos, sp = spos;
        t < inner;
        t++, dp += di, sp += si
      ) {
        for (let w = 0; w < f; w++) d[dp + w] = s[sp + w]
      }
    }
    for (let dim = n - 2; dim >= 0; dim--) {
      dpos += dsteps[dim] * f
      spos += ssteps[dim] * f
      if (++idx[dim] < lens[dim]) break
      dpos -= dsteps[dim] * lens[dim] * f
      spos -= ssteps[dim] * lens[dim] * f
      idx[dim] = 0
    }
  }
}
