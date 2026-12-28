//! CRC-32 (gzip) without carry-less multiply, for wasm: the table loops there
//! take a third of gzip decode time.
//!
//! P(x) divides S(x) = x^300 + x^155 + x^117 + x^89 + 1, hence also
//! S(x)^128 = S(x^128). So a 128-bit block can be cancelled by XORing it into
//! the blocks 145, 183, 211 and 300 further on, leaving 300 blocks to hash.

use zlib_rs::crc32::crc32 as table_crc32;

const W: usize = 2; // u64 words per 128-bit block
const TAIL: usize = 300 * W;
const LAGS: [usize; 3] = [145 * W, 183 * W, 211 * W];
const STEP: usize = LAGS[0]; // words that do not depend on each other
const WINDOW: usize = TAIL + 4 * STEP;

/// `out[i] = input[i] ^ (history at each lag)`, where `out` follows `history`.
fn fold(history: &[u64], input: &[u8], out: &mut [u64]) {
    let n = out.len();
    let h = history.len();
    let [a, b, c] = LAGS.map(|lag| &history[h - lag..][..n]);
    let d = &history[h - TAIL..][..n];
    for (i, (o, v)) in out.iter_mut().zip(input.chunks_exact(8)).enumerate() {
        *o = u64::from_le_bytes(v.try_into().unwrap()) ^ a[i] ^ b[i] ^ c[i] ^ d[i];
    }
}

/// zlib-compatible: `crc` is 0 or the CRC of the preceding bytes.
fn crc32(crc: u32, data: &[u8]) -> u32 {
    const STEP_BYTES: usize = STEP * 8;
    const TAIL_BYTES: usize = TAIL * 8;
    if data.len() < 2 * TAIL_BYTES {
        return table_crc32(crc, data);
    }
    let steps = (data.len() - TAIL_BYTES) / STEP_BYTES;
    let (body, rest) = data.split_at(steps * STEP_BYTES);
    let mut w = [0u64; WINDOW];
    // The running CRC enters as if XORed into the first four bytes.
    let mut first = [0u8; STEP_BYTES];
    first.copy_from_slice(&body[..STEP_BYTES]);
    for (b, c) in first.iter_mut().zip((!crc).to_le_bytes()) {
        *b ^= c;
    }
    let mut pos = TAIL;
    for (i, block) in body.chunks_exact(STEP_BYTES).enumerate() {
        if pos == WINDOW {
            w.copy_within(WINDOW - TAIL.., 0);
            pos = TAIL;
        }
        let (history, out) = w.split_at_mut(pos);
        fold(
            history,
            if i == 0 { &first } else { block },
            &mut out[..STEP],
        );
        pos += STEP;
    }
    // XOR what is still owed into the tail, whose own blocks are not folded.
    let mut owed = [0u64; 2 * TAIL];
    owed[..TAIL].copy_from_slice(&w[pos - TAIL..pos]);
    let mut tail = [0u8; TAIL_BYTES];
    for (i, (t, r)) in tail
        .chunks_exact_mut(8)
        .zip(rest.chunks_exact(8))
        .enumerate()
    {
        let at = |lag: usize| owed[TAIL + i - lag];
        let v = at(LAGS[0]) ^ at(LAGS[1]) ^ at(LAGS[2]) ^ at(TAIL);
        t.copy_from_slice(&(u64::from_le_bytes(r.try_into().unwrap()) ^ v).to_le_bytes());
    }
    // The table version starts from !crc, so passing !0 starts it from zero.
    table_crc32(table_crc32(!0, &tail), &rest[TAIL_BYTES..])
}

/// Defined here, so the linker never pulls libdeflate's table-driven version.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
unsafe extern "C" fn libdeflate_crc32(crc: u32, data: *const u8, len: usize) -> u32 {
    if data.is_null() {
        return 0;
    }
    let data = unsafe { std::slice::from_raw_parts(data, len) };
    crc32(crc, data)
}

#[cfg(test)]
mod tests {
    use super::{crc32, table_crc32};

    #[test]
    fn folded_matches_table() {
        let data: Vec<u8> = (0..60_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 23) as u8)
            .collect();
        // Around the scalar cutoff, one step, and a window refill.
        for len in [9599, 9600, 9601, 11_760, 14_081, 23_207, 60_000] {
            for start in [0, 0x1234_5678] {
                let d = &data[..len];
                assert_eq!(crc32(start, d), table_crc32(start, d), "len {len}");
            }
        }
    }
}
