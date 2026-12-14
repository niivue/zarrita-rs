//! Strided chunk -> output copy: handles whole-contiguous transfers without
//! allocation, merges adjacent contiguous dimensions on the stack (rank <= 8),
//! and hoists layout dispatch outside the outer loop.

use super::Projection;

const STACK_RANK: usize = 8;

fn indices_len(start: i64, stop: i64, step: i64) -> usize {
    if start < stop {
        ((stop - start - 1) / step + 1) as usize
    } else {
        0
    }
}

/// If the projection is one contiguous run in both `dest` and `src`, return
/// `(total_elems, dest_elem_offset, src_elem_offset)` with zero allocations.
fn contiguous_span(
    doff: usize,
    dstride: &[usize],
    soff: usize,
    sstride: &[usize],
    projs: &[Projection],
) -> Option<(usize, usize, usize)> {
    let mut total = 1usize;
    let mut d = doff;
    let mut s = soff;
    let mut k = 0usize;
    let mut active = 0usize;
    let mut prev_dstep = 0usize;
    let mut prev_sstep = 0usize;
    for (i, &proj) in projs.iter().enumerate() {
        match proj {
            Projection::Int { from } => {
                s += sstride[i] * from;
            }
            Projection::Slice { from, to } => {
                let len = indices_len(to.0, to.1, to.2);
                if len == 0 {
                    return Some((0, 0, 0));
                }
                d += dstride[k] * to.0 as usize;
                s += sstride[i] * from.0 as usize;
                if len > 1 {
                    let ds = dstride[k] * to.2 as usize;
                    let ss = sstride[i] * from.2 as usize;
                    if active > 0 && (prev_dstep != len * ds || prev_sstep != len * ss) {
                        return None;
                    }
                    prev_dstep = ds;
                    prev_sstep = ss;
                    total *= len;
                    active += 1;
                }
                k += 1;
            }
        }
    }
    if active == 0 || (prev_dstep == 1 && prev_sstep == 1) {
        Some((total, d, s))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_strided_fixed<const N: usize>(
    dest: &mut [u8],
    src: &[u8],
    mut dpos: usize,
    mut spos: usize,
    inner: usize,
    di: usize,
    si: usize,
    outer: usize,
    lens: &[usize],
    dsteps: &[usize],
    ssteps: &[usize],
    idx: &mut [usize],
) {
    for _ in 0..outer {
        let (mut dp, mut sp) = (dpos, spos);
        for _ in 0..inner {
            dest[dp..dp + N].copy_from_slice(&src[sp..sp + N]);
            dp += di;
            sp += si;
        }
        advance(lens, dsteps, ssteps, idx, &mut dpos, &mut spos);
    }
}

#[inline]
fn advance(
    lens: &[usize],
    dsteps: &[usize],
    ssteps: &[usize],
    idx: &mut [usize],
    dpos: &mut usize,
    spos: &mut usize,
) {
    for dim in (0..idx.len()).rev() {
        *dpos += dsteps[dim];
        *spos += ssteps[dim];
        idx[dim] += 1;
        if idx[dim] < lens[dim] {
            break;
        }
        *dpos -= dsteps[dim] * lens[dim];
        *spos -= ssteps[dim] * lens[dim];
        idx[dim] = 0;
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_plan(
    dest: &mut [u8],
    mut dpos: usize,
    src: &[u8],
    mut spos: usize,
    es: usize,
    lens: &[usize],
    dsteps: &[usize],
    ssteps: &[usize],
    idx: &mut [usize],
) {
    let n = lens.len();
    if n == 0 {
        dest[dpos..dpos + es].copy_from_slice(&src[spos..spos + es]);
        return;
    }
    let inner = lens[n - 1];
    let di = dsteps[n - 1];
    let si = ssteps[n - 1];
    let outer: usize = lens[..n - 1].iter().product();
    let idx = &mut idx[..n - 1];
    if di == es && si == es {
        let run_bytes = inner * es;
        for _ in 0..outer {
            dest[dpos..dpos + run_bytes].copy_from_slice(&src[spos..spos + run_bytes]);
            advance(lens, dsteps, ssteps, idx, &mut dpos, &mut spos);
        }
        return;
    }
    match es {
        1 => copy_strided_fixed::<1>(
            dest, src, dpos, spos, inner, di, si, outer, lens, dsteps, ssteps, idx,
        ),
        2 => copy_strided_fixed::<2>(
            dest, src, dpos, spos, inner, di, si, outer, lens, dsteps, ssteps, idx,
        ),
        4 => copy_strided_fixed::<4>(
            dest, src, dpos, spos, inner, di, si, outer, lens, dsteps, ssteps, idx,
        ),
        8 => copy_strided_fixed::<8>(
            dest, src, dpos, spos, inner, di, si, outer, lens, dsteps, ssteps, idx,
        ),
        _ => {
            for _ in 0..outer {
                let (mut dp, mut sp) = (dpos, spos);
                for _ in 0..inner {
                    dest[dp..dp + es].copy_from_slice(&src[sp..sp + es]);
                    dp += di;
                    sp += si;
                }
                advance(lens, dsteps, ssteps, idx, &mut dpos, &mut spos);
            }
        }
    }
}

/// Merge adjacent dimensions that are contiguous in both `dest` and `src`.
fn merge_dims(
    lens: &mut [usize],
    dsteps: &mut [usize],
    ssteps: &mut [usize],
    mut n: usize,
) -> usize {
    let mut i = n.saturating_sub(1);
    while i > 0 {
        let prev = i - 1;
        if dsteps[prev] == lens[i] * dsteps[i] && ssteps[prev] == lens[i] * ssteps[i] {
            lens[prev] *= lens[i];
            dsteps[prev] = dsteps[i];
            ssteps[prev] = ssteps[i];
            lens.copy_within(i + 1..n, i);
            dsteps.copy_within(i + 1..n, i);
            ssteps.copy_within(i + 1..n, i);
            n -= 1;
        }
        i -= 1;
    }
    n
}

/// Copy the projected part of `src` (offset `soff`, strides `sstride`) into
/// `dest` (offset `doff`, strides `dstride`). Offsets and strides are in elements.
#[allow(clippy::too_many_arguments)]
pub fn set_from_chunk(
    dest: &mut [u8],
    mut doff: usize,
    dstride: &[usize],
    src: &[u8],
    mut soff: usize,
    sstride: &[usize],
    es: usize,
    projs: &[Projection],
) {
    if let Some((total, d, s)) = contiguous_span(doff, dstride, soff, sstride, projs) {
        if total > 0 {
            let nbytes = total * es;
            dest[d * es..d * es + nbytes].copy_from_slice(&src[s * es..s * es + nbytes]);
        }
        return;
    }

    let rank = projs.len();
    let mut stack = [[0usize; STACK_RANK]; 4];
    let mut heap;
    let [lens, dsteps, ssteps, idx] = if rank <= STACK_RANK {
        stack.each_mut().map(|a| &mut a[..])
    } else {
        heap = [(); 4].map(|_| vec![0usize; rank]);
        heap.each_mut().map(|v| &mut v[..])
    };
    let mut n = 0usize;
    let mut k = 0usize;
    for (i, &proj) in projs.iter().enumerate() {
        match proj {
            Projection::Int { from } => soff += sstride[i] * from,
            Projection::Slice { from, to } => {
                let len = indices_len(to.0, to.1, to.2);
                if len == 0 {
                    return;
                }
                doff += dstride[k] * to.0 as usize;
                soff += sstride[i] * from.0 as usize;
                if len > 1 {
                    lens[n] = len;
                    dsteps[n] = dstride[k] * to.2 as usize * es;
                    ssteps[n] = sstride[i] * from.2 as usize * es;
                    n += 1;
                }
                k += 1;
            }
        }
    }
    n = merge_dims(lens, dsteps, ssteps, n);
    exec_plan(
        dest,
        doff * es,
        src,
        soff * es,
        es,
        &lens[..n],
        &dsteps[..n],
        &ssteps[..n],
        idx,
    );
}
