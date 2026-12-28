//! Strided chunk -> output copy with axis sorting and dimension merging
//! (mirrors `src/wasm/copy.js`).

use super::Projection;

fn indices_len(start: i64, stop: i64, step: i64) -> usize {
    if start < stop {
        ((stop - start - 1) / step + 1) as usize
    } else {
        0
    }
}

pub(crate) struct CopyPlan {
    doff: usize,
    soff: usize,
    /// `(len, dest step, source step)` in elements, never empty.
    dims: Vec<(usize, usize, usize)>,
}

impl CopyPlan {
    /// `None` when the projection selects nothing.
    pub fn new(dstride: &[usize], sstride: &[usize], projs: &[Projection]) -> Option<Self> {
        let mut dims = Vec::with_capacity(projs.len());
        let (mut doff, mut soff, mut k) = (0, 0, 0);
        for (&proj, &ss) in projs.iter().zip(sstride) {
            match proj {
                Projection::Int { from } => soff += ss * from,
                Projection::Slice { from, to } => {
                    let len = indices_len(to.0, to.1, to.2);
                    if len == 0 {
                        return None;
                    }
                    doff += dstride[k] * to.0 as usize;
                    soff += ss * from.0 as usize;
                    if len > 1 {
                        dims.push((len, dstride[k] * to.2 as usize, ss * from.2 as usize));
                    }
                    k += 1;
                }
            }
        }
        // Largest stride first, so F-order and transposed arrays put stride 1 innermost.
        dims.sort_by_key(|&(_, d, s)| std::cmp::Reverse((d, s)));
        // Merge neighbours that are contiguous in both arrays.
        dims.dedup_by(|inner, outer| {
            let merge = outer.1 == inner.0 * inner.1 && outer.2 == inner.0 * inner.2;
            if merge {
                *outer = (outer.0 * inner.0, inner.1, inner.2);
            }
            merge
        });
        if dims.is_empty() {
            dims.push((1, 1, 1));
        }
        Some(Self { doff, soff, dims })
    }

    /// Byte range `[start, end)` in linear chunk memory touched by this plan.
    pub fn source_byte_span(&self, es: usize) -> (usize, usize) {
        let span: usize = self.dims.iter().map(|&(len, _, s)| (len - 1) * s).sum();
        (self.soff * es, (self.soff + span + 1) * es)
    }

    /// Copy from `src`, which starts at chunk byte `src_base`. Takes a raw
    /// destination so parallel workers never hold overlapping `&mut` slices.
    ///
    /// # Safety
    /// `dest..dest + dest_len` must be writable, and no other thread may access
    /// the bytes this plan writes.
    pub unsafe fn execute_raw(
        &self,
        dest: *mut u8,
        dest_len: usize,
        src: &[u8],
        src_base: usize,
        es: usize,
    ) {
        let copy_span = |d: usize, s: usize, len: usize| {
            assert!(d + len <= dest_len);
            let src = &src[s..s + len];
            // SAFETY: in bounds as asserted; the caller rules out other writers.
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dest.add(d), len) };
        };
        let (&(inner, di, si), outer) = self.dims.split_last().unwrap();
        let (di, si) = (di * es, si * es);
        let contiguous = di == es && si == es;
        let rows: usize = outer.iter().map(|d| d.0).product();
        let mut idx = vec![0usize; outer.len()];
        let mut dpos = self.doff * es;
        let mut spos = self.soff * es - src_base;
        for _ in 0..rows {
            if contiguous {
                copy_span(dpos, spos, inner * es);
            } else {
                for i in 0..inner {
                    copy_span(dpos + i * di, spos + i * si, es);
                }
            }
            for (i, &(len, d, s)) in idx.iter_mut().zip(outer).rev() {
                dpos += d * es;
                spos += s * es;
                *i += 1;
                if *i < len {
                    break;
                }
                dpos -= d * es * len;
                spos -= s * es * len;
                *i = 0;
            }
        }
    }
}
