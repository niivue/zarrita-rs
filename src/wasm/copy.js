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
  // Order axes from largest stride to smallest so F-order and transposed arrays
  // put their stride-1 axis innermost (enabling dimension merging and memcpy).
  for (let i = 1; i < lens.length; i++) {
    const l = lens[i]
    const ds = dsteps[i]
    const ss = ssteps[i]
    let j = i - 1
    while (j >= 0 && (dsteps[j] < ds || (dsteps[j] === ds && ssteps[j] < ss))) {
      lens[j + 1] = lens[j]
      dsteps[j + 1] = dsteps[j]
      ssteps[j + 1] = ssteps[j]
      j--
    }
    lens[j + 1] = l
    dsteps[j + 1] = ds
    ssteps[j + 1] = ss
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
  // Loop over the longer of the two inner axes: three channels of an image as an
  // inner run would pay the outer loop's cost per pixel. Contiguous runs stay:
  // they copy as words. Not in the Rust mirror (copy.rs).
  const n = lens.length
  const contiguous = dsteps[n - 1] === 1 && ssteps[n - 1] === 1
  if (n > 1 && !contiguous && lens[n - 1] < 8 && lens[n - 2] > lens[n - 1]) {
    for (const a of [lens, dsteps, ssteps]) a.push(...a.splice(n - 2, 1))
  }
  return { empty: false, doff, soff, lens, dsteps, ssteps }
}

const VIEWS = { 1: Uint8Array, 2: Uint16Array, 4: Uint32Array }
// From this many words (any size), subarray() + set() beats a loop per row.
const MIN_SET_WORDS = 64

// Short contiguous rows as 32-bit words. A function of its own, only ever called
// with Uint32Arrays: sharing the loop with other views makes its element
// accesses polymorphic, which costs V8 a fifth of the throughput.
function copyU32Rows(d, dpos, s, spos, count, lens, dw, sw) {
  const last = lens.length - 2 // innermost of the outer dimensions
  const rows = last < 0 ? 1 : lens[last]
  const drow = last < 0 ? 0 : dw[last]
  const srow = last < 0 ? 0 : sw[last]
  const end8 = count & ~7
  let outer = 1
  for (let i = 0; i < last; i++) outer *= lens[i]
  const idx = new Array(lens.length).fill(0)
  for (let o = 0; o < outer; o++) {
    for (
      let r = 0, dp = dpos, sp = spos;
      r < rows;
      r++, dp += drow, sp += srow
    ) {
      let k = 0
      for (; k < end8; k += 8) {
        d[dp + k] = s[sp + k]
        d[dp + k + 1] = s[sp + k + 1]
        d[dp + k + 2] = s[sp + k + 2]
        d[dp + k + 3] = s[sp + k + 3]
        d[dp + k + 4] = s[sp + k + 4]
        d[dp + k + 5] = s[sp + k + 5]
        d[dp + k + 6] = s[sp + k + 6]
        d[dp + k + 7] = s[sp + k + 7]
      }
      for (; k < count; k++) d[dp + k] = s[sp + k]
    }
    for (let dim = last - 1; dim >= 0; dim--) {
      dpos += dw[dim]
      spos += sw[dim]
      if (++idx[dim] < lens[dim]) break
      dpos -= dw[dim] * lens[dim]
      spos -= sw[dim] * lens[dim]
      idx[dim] = 0
    }
  }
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
  const contiguous = dsteps[n - 1] === 1 && ssteps[n - 1] === 1
  const rowBytes = inner * elemSize

  if (contiguous && rowBytes >= 16 && rowBytes < 256) {
    const toWords = (elems) => (elems * elemSize) / 4
    // Low bits of every offset, step and run: 0 when all are whole words.
    let bits = destByteOffset | srcByteOffset | rowBytes
    bits |= (doff * elemSize) | (soff * elemSize)
    for (let i = 0; i < n - 1; i++) {
      bits |= (dsteps[i] * elemSize) | (ssteps[i] * elemSize)
    }
    if ((bits & 3) === 0) {
      copyU32Rows(
        new Uint32Array(
          destBuf,
          destByteOffset,
          Math.floor((destBuf.byteLength - destByteOffset) / 4),
        ),
        toWords(doff),
        new Uint32Array(srcBuf, srcByteOffset, Math.floor(srcByteLength / 4)),
        toWords(soff),
        rowBytes / 4,
        lens,
        dsteps.map(toWords),
        ssteps.map(toWords),
      )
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
  const runWords = inner * f
  const useSet = contiguous && runWords >= MIN_SET_WORDS
  let outer = 1
  for (let i = 0; i < n - 1; i++) outer *= lens[i]
  const idx = new Array(n).fill(0)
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
