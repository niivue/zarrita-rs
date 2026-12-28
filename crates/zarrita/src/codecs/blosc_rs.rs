//! Pure-Rust Blosc1 decompressor, used where c-blosc can't be built (WebAssembly).
//!
//! Follows c-blosc 1.x `blosc_d`: 16-byte header, per-block offsets, optional
//! per-byte "splits", then byte- or bit-unshuffle. Supports the blosclz, lz4,
//! zlib and zstd compressors (snappy is not supported).

use crate::{Error, Result};
use std::cell::RefCell;

const MAX_SPLITS: usize = 16;
const MIN_BUFFERSIZE: usize = 128;
const DOSHUFFLE: u8 = 0x1;
const MEMCPYED: u8 = 0x2;
const DOBITSHUFFLE: u8 = 0x4;
const DONT_SPLIT: u8 = 0x10;
const HEADER: usize = 16;
const MAX_RETAINED_TMP: usize = 4 * 1024 * 1024;

thread_local! {
    // Reused across blocks/chunks when unshuffling; never allocated for noshuffle.
    static SCRATCH_TMP: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn err(msg: impl Into<String>) -> Error {
    Error::Corrupt(format!("blosc: {}", msg.into()))
}

/// Grow `buf` to `len`. Header sizes are untrusted: a failed allocation must be
/// an error, since aborting would poison the wasm instance for later chunks.
fn grow(buf: &mut Vec<u8>, len: usize) -> Result<()> {
    if buf.len() < len {
        buf.try_reserve(len - buf.len())
            .map_err(|_| err("chunk too large to allocate"))?;
        buf.resize(len, 0);
    }
    Ok(())
}

fn u32le(b: &[u8], at: usize) -> Result<usize> {
    at.checked_add(4)
        .and_then(|end| b.get(at..end))
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()) as usize)
        .ok_or_else(|| err("truncated buffer"))
}

/// Uncompressed size recorded in a Blosc header.
pub fn decompressed_size(src: &[u8]) -> Result<usize> {
    u32le(src, 4)
}

pub fn decompress(src: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let (_, len) = decompress_range_into(src, 0, usize::MAX, 1, &mut out)?;
    out.truncate(len);
    Ok(out)
}

/// Decompress only the Blosc blocks overlapping `[byte_start, byte_end)` into
/// `out[..win_len]`. Returns `(win_start, win_len)` where `win_start` is a
/// multiple of `align` (falling back to 0 if `blocksize` is not aligned).
/// Reuses `out`'s existing initialized bytes without re-zeroing.
pub fn decompress_range_into(
    src: &[u8],
    byte_start: usize,
    byte_end: usize,
    align: usize,
    out: &mut Vec<u8>,
) -> Result<(usize, usize)> {
    if src.len() < HEADER {
        return Err(err("buffer shorter than header"));
    }
    let flags = src[2];
    let typesize = src[3] as usize;
    let nbytes = u32le(src, 4)?;
    let blocksize = u32le(src, 8)?;
    let cbytes = u32le(src, 12)?;
    if cbytes > src.len() {
        return Err(err("cbytes larger than buffer"));
    }
    let src = &src[..cbytes];
    if byte_end != usize::MAX && byte_end > nbytes {
        return Err(err("truncated chunk"));
    }
    let req_end = byte_end.min(nbytes);
    if byte_start >= req_end {
        return Ok((0, 0));
    }
    if flags & MEMCPYED != 0 {
        let body_end = HEADER
            .checked_add(nbytes)
            .ok_or_else(|| err("header overflow"))?;
        let body = src
            .get(HEADER..body_end)
            .ok_or_else(|| err("truncated memcpyed buffer"))?;
        let win_start = if align > 1 {
            (byte_start / align) * align
        } else {
            byte_start
        };
        let win_len = req_end - win_start;
        grow(out, win_len)?;
        out[..win_len].copy_from_slice(&body[win_start..req_end]);
        return Ok((win_start, win_len));
    }
    if blocksize == 0 || blocksize > nbytes || typesize == 0 {
        return Err(err("invalid header"));
    }
    let compformat = (flags & 0xe0) >> 5;
    let leftover = nbytes % blocksize;
    let nblocks = nbytes / blocksize + usize::from(leftover > 0);
    let doshuffle = flags & DOSHUFFLE != 0 && typesize > 1;
    let may_bitshuffle = flags & DOBITSHUFFLE != 0;

    let (first_block, last_block) = if align > 1 && !blocksize.is_multiple_of(align) {
        (0, nblocks - 1)
    } else {
        (byte_start / blocksize, (req_end - 1) / blocksize)
    };
    let win_start = first_block * blocksize;
    let win_end = last_block
        .checked_add(1)
        .and_then(|b| b.checked_mul(blocksize))
        .unwrap_or(nbytes)
        .min(nbytes);
    let win_len = win_end - win_start;
    // Walk the block and split headers first: a corrupt header must fail
    // before it grows `out`, since wasm linear memory never shrinks.
    for j in first_block..=last_block {
        let is_leftover = j == nblocks - 1 && leftover > 0;
        let bsize = if is_leftover { leftover } else { blocksize };
        let mut off = block_start(src, j)?;
        for _ in 0..nsplits(bsize, flags, typesize, is_leftover) {
            off = split(src, off)?.1;
        }
    }
    grow(out, win_len)?;

    SCRATCH_TMP.with(|cell| {
        let mut tmp = cell.borrow_mut();
        if doshuffle || may_bitshuffle {
            grow(&mut tmp, blocksize)?;
        }
        let res: Result<()> = (first_block..=last_block).try_for_each(|j| {
            let is_leftover = j == nblocks - 1 && leftover > 0;
            let bsize = if is_leftover { leftover } else { blocksize };
            let dobitshuffle = may_bitshuffle && bsize >= typesize;
            let start = block_start(src, j)?;
            let rel = (j - first_block) * blocksize;
            let dest = &mut out[rel..rel + bsize];
            let staged = if doshuffle || dobitshuffle {
                &mut tmp[..bsize]
            } else {
                &mut *dest
            };
            decompress_block(src, start, staged, flags, typesize, compformat, is_leftover)?;
            if doshuffle {
                unshuffle(typesize, &tmp[..bsize], dest);
            } else if dobitshuffle {
                bitunshuffle(typesize, &tmp[..bsize], dest);
            }
            Ok(())
        });
        if tmp.capacity() > MAX_RETAINED_TMP {
            *tmp = Vec::new();
        }
        res
    })?;
    Ok((win_start, win_len))
}

fn block_start(src: &[u8], block: usize) -> Result<usize> {
    let hdr_off = block
        .checked_mul(4)
        .and_then(|x| HEADER.checked_add(x))
        .ok_or_else(|| err("header overflow"))?;
    u32le(src, hdr_off)
}

fn nsplits(bsize: usize, flags: u8, typesize: usize, is_leftover: bool) -> usize {
    let split = flags & DONT_SPLIT == 0
        && typesize <= MAX_SPLITS
        && bsize.is_multiple_of(typesize)
        && bsize / typesize >= MIN_BUFFERSIZE
        && !is_leftover;
    if split { typesize } else { 1 }
}

/// The split at `off` and the offset after it.
fn split(src: &[u8], off: usize) -> Result<(&[u8], usize)> {
    let len = u32le(src, off)?;
    let start = off + 4; // u32le checked off + 4 <= src.len()
    let end = start
        .checked_add(len)
        .filter(|&end| end <= src.len())
        .ok_or_else(|| err("split exceeds buffer"))?;
    Ok((&src[start..end], end))
}

#[inline(never)]
fn decompress_block(
    src: &[u8],
    mut off: usize,
    out: &mut [u8],
    flags: u8,
    typesize: usize,
    compformat: u8,
    is_leftover: bool,
) -> Result<()> {
    let bsize = out.len();
    let nsplits = nsplits(bsize, flags, typesize, is_leftover);
    let neblock = bsize / nsplits;
    for s in 0..nsplits {
        let (input, end) = split(src, off)?;
        let dst = &mut out[s * neblock..(s + 1) * neblock];
        if input.len() == neblock {
            dst.copy_from_slice(input);
        } else {
            let n = match compformat {
                0 => blosclz_decompress(input, dst)?,
                1 => {
                    lz4_flex::block::decompress_into(input, dst).map_err(|e| err(e.to_string()))?
                }
                3 => super::compress::zlib_decompress_to_slice(input, dst)?,
                4 => super::compress::zstd_decompress_to_slice(input, dst)?,
                2 => return Err(Error::Unsupported("blosc: snappy compressor".into())),
                other => {
                    return Err(Error::Unsupported(format!(
                        "blosc: compressor code {other}"
                    )));
                }
            };
            if n != neblock {
                return Err(err(format!(
                    "split decompressed to {n} bytes, expected {neblock}"
                )));
            }
        }
        off = end;
    }
    Ok(())
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn interleave_u8(
    a: core::arch::wasm32::v128,
    b: core::arch::wasm32::v128,
) -> (core::arch::wasm32::v128, core::arch::wasm32::v128) {
    use core::arch::wasm32::i8x16_shuffle;
    (
        i8x16_shuffle::<0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23>(a, b),
        i8x16_shuffle::<8, 24, 9, 25, 10, 26, 11, 27, 12, 28, 13, 29, 14, 30, 15, 31>(a, b),
    )
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn interleave_u16(
    a: core::arch::wasm32::v128,
    b: core::arch::wasm32::v128,
) -> (core::arch::wasm32::v128, core::arch::wasm32::v128) {
    use core::arch::wasm32::i8x16_shuffle;
    (
        i8x16_shuffle::<0, 1, 16, 17, 2, 3, 18, 19, 4, 5, 20, 21, 6, 7, 22, 23>(a, b),
        i8x16_shuffle::<8, 9, 24, 25, 10, 11, 26, 27, 12, 13, 28, 29, 14, 15, 30, 31>(a, b),
    )
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn interleave_u32(
    a: core::arch::wasm32::v128,
    b: core::arch::wasm32::v128,
) -> (core::arch::wasm32::v128, core::arch::wasm32::v128) {
    use core::arch::wasm32::i8x16_shuffle;
    (
        i8x16_shuffle::<0, 1, 2, 3, 16, 17, 18, 19, 4, 5, 6, 7, 20, 21, 22, 23>(a, b),
        i8x16_shuffle::<8, 9, 10, 11, 24, 25, 26, 27, 12, 13, 14, 15, 28, 29, 30, 31>(a, b),
    )
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
unsafe fn transpose_8x16(planes: [&[u8]; 8], offset: usize) -> [core::arch::wasm32::v128; 8] {
    use core::arch::wasm32::{v128, v128_load};
    let [v0, v1, v2, v3, v4, v5, v6, v7] =
        planes.map(|p| unsafe { v128_load(p.as_ptr().add(offset) as *const v128) });
    let (a0, a1) = interleave_u8(v0, v1);
    let (a2, a3) = interleave_u8(v2, v3);
    let (a4, a5) = interleave_u8(v4, v5);
    let (a6, a7) = interleave_u8(v6, v7);
    let (b0, b1) = interleave_u16(a0, a2);
    let (b2, b3) = interleave_u16(a1, a3);
    let (b4, b5) = interleave_u16(a4, a6);
    let (b6, b7) = interleave_u16(a5, a7);
    let (o0, o1) = interleave_u32(b0, b4);
    let (o2, o3) = interleave_u32(b1, b5);
    let (o4, o5) = interleave_u32(b2, b6);
    let (o6, o7) = interleave_u32(b3, b7);
    [o0, o1, o2, o3, o4, o5, o6, o7]
}

/// Byte unshuffle (c-blosc `unshuffle_generic`), with WASM SIMD128 paths for
/// 2-, 4-, and 8-byte elements.
pub(crate) fn unshuffle(typesize: usize, src: &[u8], dst: &mut [u8]) {
    assert!(typesize > 0);
    assert!(dst.len() >= src.len());
    let dst = &mut dst[..src.len()];
    let n = src.len() / typesize;
    let body = n * typesize;
    match typesize {
        2 => {
            let (a, b) = src[..body].split_at(n);
            #[allow(unused_mut)]
            let mut i = 0;
            #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
            unsafe {
                use core::arch::wasm32::{v128, v128_load, v128_store};
                while i + 16 <= n {
                    let va = v128_load(a.as_ptr().add(i) as *const v128);
                    let vb = v128_load(b.as_ptr().add(i) as *const v128);
                    let (lo, hi) = interleave_u8(va, vb);
                    v128_store(dst.as_mut_ptr().add(i * 2) as *mut v128, lo);
                    v128_store(dst.as_mut_ptr().add(i * 2 + 16) as *mut v128, hi);
                    i += 16;
                }
            }
            for (d, (&x, &y)) in dst[i * 2..body]
                .chunks_exact_mut(2)
                .zip(a[i..].iter().zip(&b[i..]))
            {
                d[0] = x;
                d[1] = y;
            }
        }
        4 => {
            let (p, q) = (&src[..n], &src[n..2 * n]);
            let (r, s) = (&src[2 * n..3 * n], &src[3 * n..4 * n]);
            #[allow(unused_mut)]
            let mut i = 0;
            #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
            unsafe {
                use core::arch::wasm32::{v128, v128_load, v128_store};
                while i + 16 <= n {
                    let v0 = v128_load(p.as_ptr().add(i) as *const v128);
                    let v1 = v128_load(q.as_ptr().add(i) as *const v128);
                    let v2 = v128_load(r.as_ptr().add(i) as *const v128);
                    let v3 = v128_load(s.as_ptr().add(i) as *const v128);
                    let (t0, t1) = interleave_u8(v0, v1);
                    let (t2, t3) = interleave_u8(v2, v3);
                    let (o0, o1) = interleave_u16(t0, t2);
                    let (o2, o3) = interleave_u16(t1, t3);
                    let base = dst.as_mut_ptr().add(i * 4);
                    v128_store(base as *mut v128, o0);
                    v128_store(base.add(16) as *mut v128, o1);
                    v128_store(base.add(32) as *mut v128, o2);
                    v128_store(base.add(48) as *mut v128, o3);
                    i += 16;
                }
            }
            for (k, d) in dst[i * 4..body].chunks_exact_mut(4).enumerate() {
                let idx = i + k;
                d[0] = p[idx];
                d[1] = q[idx];
                d[2] = r[idx];
                d[3] = s[idx];
            }
        }
        8 => {
            let planes: [&[u8]; 8] = std::array::from_fn(|k| &src[k * n..(k + 1) * n]);
            #[allow(unused_mut)]
            let mut i = 0;
            #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
            unsafe {
                use core::arch::wasm32::{v128, v128_store};
                while i + 16 <= n {
                    let out = transpose_8x16(planes, i);
                    let base = dst.as_mut_ptr().add(i * 8);
                    for (k, &v) in out.iter().enumerate() {
                        v128_store(base.add(k * 16) as *mut v128, v);
                    }
                    i += 16;
                }
            }
            for (k, d) in dst[i * 8..body].chunks_exact_mut(8).enumerate() {
                let idx = i + k;
                d[0] = planes[0][idx];
                d[1] = planes[1][idx];
                d[2] = planes[2][idx];
                d[3] = planes[3][idx];
                d[4] = planes[4][idx];
                d[5] = planes[5][idx];
                d[6] = planes[6][idx];
                d[7] = planes[7][idx];
            }
        }
        _ => {
            for byte in 0..typesize {
                let plane = &src[byte * n..(byte + 1) * n];
                for (i, &v) in plane.iter().enumerate() {
                    dst[i * typesize + byte] = v;
                }
            }
        }
    }
    dst[body..].copy_from_slice(&src[body..]);
}

fn bitunshuffle_fixed<const TS: usize>(src: &[u8], dst: &mut [u8], nrow: usize) {
    let p: [[&[u8]; 8]; TS] = std::array::from_fn(|j| {
        std::array::from_fn(|k| &src[(j * 8 + k) * nrow..(j * 8 + k + 1) * nrow])
    });
    #[allow(unused_mut)]
    let mut b = 0usize;
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    unsafe {
        use core::arch::wasm32::{i8x16_bitmask, i8x16_shl};
        // Process 16 bytes per bit-plane (128 elements) with contiguous SIMD loads.
        while b + 16 <= nrow {
            let mut lanes = [[0u8; 128]; TS];
            for j in 0..TS {
                // Each v128 holds 8 plane bytes for col 2*g in lanes 0..8
                // and for col 2*g+1 in lanes 8..16.
                let vecs = transpose_8x16(p[j], b);
                for (g, mut v) in vecs.into_iter().enumerate() {
                    for bit in (0..8).rev() {
                        let m = i8x16_bitmask(v);
                        lanes[j][g * 16 + bit] = m as u8;
                        lanes[j][g * 16 + 8 + bit] = (m >> 8) as u8;
                        v = i8x16_shl(v, 1);
                    }
                }
            }
            let out = &mut dst[b * 8 * TS..(b + 16) * 8 * TS];
            if TS == 1 {
                out.copy_from_slice(&lanes[0]);
            } else {
                for elem in 0..128 {
                    for j in 0..TS {
                        out[elem * TS + j] = lanes[j][elem];
                    }
                }
            }
            b += 16;
        }
    }
    for (idx, out) in dst[b * 8 * TS..nrow * 8 * TS]
        .chunks_exact_mut(8 * TS)
        .enumerate()
    {
        let col = b + idx;
        let y: [[u8; 8]; TS] = std::array::from_fn(|j| {
            transpose8(u64::from_le_bytes(std::array::from_fn(|k| p[j][k][col]))).to_le_bytes()
        });
        for bit in 0..8 {
            for j in 0..TS {
                out[bit * TS + j] = y[j][bit];
            }
        }
    }
}

/// Bit unshuffle (bitshuffle's `untrans_bit_elem`). Only whole groups of 8
/// elements are bit-shuffled; trailing bytes are stored as is.
#[inline(never)]
fn bitunshuffle(typesize: usize, src: &[u8], dst: &mut [u8]) {
    let size = src.len() / typesize;
    if !size.is_multiple_of(8) {
        dst.copy_from_slice(src);
        return;
    }
    let nrow = size / 8; // bytes per bit plane
    match typesize {
        1 => bitunshuffle_fixed::<1>(src, dst, nrow),
        2 => bitunshuffle_fixed::<2>(src, dst, nrow),
        4 => bitunshuffle_fixed::<4>(src, dst, nrow),
        8 => bitunshuffle_fixed::<8>(src, dst, nrow),
        _ => {
            for j in 0..typesize {
                let planes: [&[u8]; 8] =
                    std::array::from_fn(|k| &src[(j * 8 + k) * nrow..(j * 8 + k + 1) * nrow]);
                #[allow(clippy::needless_range_loop)]
                for b in 0..nrow {
                    let x = u64::from_le_bytes([
                        planes[0][b],
                        planes[1][b],
                        planes[2][b],
                        planes[3][b],
                        planes[4][b],
                        planes[5][b],
                        planes[6][b],
                        planes[7][b],
                    ]);
                    let y = transpose8(x).to_le_bytes();
                    let base = b * 8 * typesize + j;
                    for (bit, &v) in y.iter().enumerate() {
                        dst[base + bit * typesize] = v;
                    }
                }
            }
        }
    }
    let off = size * typesize;
    dst[off..].copy_from_slice(&src[off..]);
}

/// Transpose an 8x8 bit matrix stored as bit `8 * row + col` (Hacker's Delight 7-3).
#[inline]
fn transpose8(mut x: u64) -> u64 {
    let mut t = (x ^ (x >> 7)) & 0x00AA_00AA_00AA_00AA;
    x ^= t ^ (t << 7);
    t = (x ^ (x >> 14)) & 0x0000_CCCC_0000_CCCC;
    x ^= t ^ (t << 14);
    t = (x ^ (x >> 28)) & 0x0000_0000_F0F0_F0F0;
    x ^ t ^ (t << 28)
}

/// BloscLZ decompressor (port of `blosclz_decompress`).
fn blosclz_decompress(input: &[u8], out: &mut [u8]) -> Result<usize> {
    const MAX_DISTANCE: usize = 8191;
    let bad = || err("corrupt blosclz stream");
    if input.is_empty() {
        return Ok(0);
    }
    let (mut ip, mut op) = (1usize, 0usize);
    let mut ctrl = (input[0] & 31) as usize;
    loop {
        if ctrl >= 32 {
            let mut len = (ctrl >> 5) - 1;
            let mut ofs = (ctrl & 31) << 8;
            if len == 6 {
                loop {
                    let code = *input.get(ip).ok_or_else(bad)?;
                    ip += 1;
                    len = len.checked_add(code as usize).ok_or_else(bad)?;
                    if code != 255 {
                        break;
                    }
                }
            }
            let code = *input.get(ip).ok_or_else(bad)? as usize;
            ip += 1;
            len = len.checked_add(3).ok_or_else(bad)?;
            // `ref = op - ofs - code`, then `ref--` below.
            let mut back = ofs + code;
            if code == 255 && ofs == 31 << 8 {
                ofs = ((*input.get(ip).ok_or_else(bad)? as usize) << 8)
                    + *input.get(ip + 1).ok_or_else(bad)? as usize;
                ip += 2;
                back = ofs + MAX_DISTANCE;
            }
            back += 1;
            if op.checked_add(len).is_none_or(|e| e > out.len()) || back > op {
                return Err(bad());
            }
            let r = op - back;
            if back == 1 {
                let v = out[r];
                out[op..op + len].fill(v);
            } else {
                // Each pass can double the copy: what it wrote is a source too.
                let mut done = 0;
                while done < len {
                    let step = (back + done).min(len - done);
                    out.copy_within(r..r + step, op + done);
                    done += step;
                }
            }
            op += len;
            if ip >= input.len() {
                break;
            }
            ctrl = input[ip] as usize;
            ip += 1;
        } else {
            let n = ctrl + 1;
            if op.checked_add(n).is_none_or(|e| e > out.len())
                || ip.checked_add(n).is_none_or(|e| e > input.len())
            {
                return Err(bad());
            }
            out[op..op + n].copy_from_slice(&input[ip..ip + n]);
            op += n;
            ip += n;
            if ip >= input.len() {
                break;
            }
            ctrl = input[ip] as usize;
            ip += 1;
        }
    }
    Ok(op)
}

#[cfg(all(test, feature = "native-blosc"))]
mod tests {
    use std::ffi::{CString, c_void};

    fn c_compress(
        data: &[u8],
        typesize: usize,
        cname: &str,
        shuffle: i32,
        clevel: i32,
        blocksize: usize,
    ) -> Vec<u8> {
        let mut out = vec![0u8; data.len() + blosc_src::BLOSC_MAX_OVERHEAD as usize];
        let cname = CString::new(cname).unwrap();
        let n = unsafe {
            blosc_src::blosc_compress_ctx(
                clevel,
                shuffle,
                typesize,
                data.len(),
                data.as_ptr() as *const c_void,
                out.as_mut_ptr() as *mut c_void,
                out.len(),
                cname.as_ptr(),
                blocksize,
                1,
            )
        };
        assert!(n > 0, "c-blosc compress failed");
        out.truncate(n as usize);
        out
    }

    /// Compress with c-blosc, decompress with the Rust port, across compressors,
    /// shuffles, type sizes, odd lengths and forced small blocks.
    #[test]
    fn matches_c_blosc() {
        let mut seed = 7u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as u32
        };
        let mut cases = 0;
        for &len in &[0usize, 1, 7, 100, 1000, 4096, 65_537, 300_001] {
            // Smooth-ish data with noise so every compressor emits real matches.
            let data: Vec<u8> = (0..len)
                .map(|i| ((i / 7) as u32 ^ (next() % 4)) as u8)
                .collect();
            for &typesize in &[1usize, 2, 4, 8, 3, 16] {
                for &shuffle in &[0, 1, 2] {
                    for cname in ["blosclz", "lz4", "lz4hc", "zlib", "zstd"] {
                        for &blocksize in &[0usize, 256] {
                            for &clevel in &[0, 1, 5, 9] {
                                let c =
                                    c_compress(&data, typesize, cname, shuffle, clevel, blocksize);
                                let d = super::decompress(&c).unwrap_or_else(|e| {
                                    panic!("{cname} ts={typesize} sh={shuffle} len={len} bs={blocksize} cl={clevel}: {e}")
                                });
                                assert!(
                                    d == data,
                                    "{cname} ts={typesize} sh={shuffle} len={len} bs={blocksize} cl={clevel}: mismatch"
                                );
                                cases += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(cases > 1000);
    }

    #[test]
    fn partial_range_matches_full_decompress() {
        let data: Vec<u8> = (0..2500u32)
            .flat_map(|i| ((i * 37) ^ (i >> 3)).to_le_bytes())
            .collect();
        let mut out = Vec::new();
        // clevel 0 is stored uncompressed (MEMCPYED).
        for clevel in [0, 5] {
            let c = c_compress(&data, 4, "lz4", 1, clevel, 2048);
            // Across a block boundary, then inside the short final block.
            for (start, end) in [(2040, 2068), (data.len() - 28, data.len())] {
                let (base, len) =
                    super::decompress_range_into(&c, start, end, 4, &mut out).unwrap();
                assert!(base <= start && base + len >= end);
                assert_eq!(&out[start - base..end - base], &data[start..end]);
            }
        }
        // Unaligned align falls back to base 0; out-of-bounds byte_end errors.
        let c = c_compress(&data, 4, "lz4", 1, 5, 2048);
        let (base, len) = super::decompress_range_into(&c, 2100, 2112, 3, &mut out).unwrap();
        assert_eq!(base, 0);
        assert_eq!(&out[2100..2112], &data[2100..2112]);
        assert!(len >= 2112);
        assert!(super::decompress_range_into(&c, 0, data.len() + 4, 4, &mut out).is_err());
    }
}

#[cfg(test)]
mod bit_tests {
    fn naive(typesize: usize, src: &[u8], dst: &mut [u8]) {
        let size = src.len() / typesize;
        let nrow = size / 8;
        dst[..size * typesize].fill(0);
        for j in 0..typesize {
            for k in 0..8 {
                let plane = &src[(j * 8 + k) * nrow..(j * 8 + k + 1) * nrow];
                for (b, &byte) in plane.iter().enumerate() {
                    for bit in 0..8 {
                        if byte >> bit & 1 == 1 {
                            dst[(b * 8 + bit) * typesize + j] |= 1 << k;
                        }
                    }
                }
            }
        }
        let off = size * typesize;
        dst[off..].copy_from_slice(&src[off..]);
    }

    #[test]
    fn bitunshuffle_matches_reference() {
        let mut seed = 3u64;
        for &ts in &[1usize, 2, 3, 4, 8] {
            for &n in &[8usize, 64, 1000] {
                let src: Vec<u8> = (0..n * ts + 3)
                    .map(|_| {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                        (seed >> 40) as u8
                    })
                    .collect();
                let src = &src[..n * ts];
                let (mut a, mut b) = (vec![0u8; src.len()], vec![0u8; src.len()]);
                super::bitunshuffle(ts, src, &mut a);
                naive(ts, src, &mut b);
                assert_eq!(a, b, "ts={ts} n={n}");
            }
        }
    }

    #[test]
    fn corrupt_split_header_fails_before_allocating() {
        // 80 bytes declaring one 16 MiB shuffled block in 4 splits; the
        // second split's length runs past the buffer.
        let nbytes = 16u32 << 20;
        let mut c = vec![2u8, 1, 0x01, 4];
        for v in [nbytes, nbytes, 80, 20, 4] {
            c.extend(v.to_le_bytes());
        }
        c.extend([0u8; 4]);
        c.extend(1000u32.to_le_bytes());
        c.resize(80, 0);
        let mut out = Vec::new();
        assert!(super::decompress_range_into(&c, 0, usize::MAX, 1, &mut out).is_err());
        assert_eq!(out.capacity(), 0);
    }
}
