//! gzip / zlib / zstd / lz4 byte codecs (ports of `codecs/gzip.ts`,
//! `codecs/zlib.ts`; TS uses numcodecs' wasm builds for zstd and lz4).

// Compression levels are only read when encoding.
#![cfg_attr(not(feature = "encode"), allow(dead_code))]

use super::{BytesToBytesCodec, CodecConfig, config_i64};
use crate::{Error, Result};
use bytes::Bytes;
use std::cell::RefCell;
use std::io::Read;
#[cfg(feature = "encode")]
use std::io::Write;

thread_local! {
    static ZSTD_DCTX: RefCell<zstd::zstd_safe::DCtx<'static>> =
        RefCell::new(zstd::zstd_safe::DCtx::create());
    static ZLIB_DECOMPRESS: RefCell<flate2::Decompress> =
        RefCell::new(flate2::Decompress::new(true));
}

pub(crate) fn zstd_decompress_to_slice(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    ZSTD_DCTX.with(|c| {
        c.borrow_mut()
            .decompress(dst, src)
            .map_err(|code| other(zstd::zstd_safe::get_error_name(code)))
    })
}

pub(crate) fn zlib_decompress_to_slice(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    ZLIB_DECOMPRESS.with(|c| {
        let mut d = c.borrow_mut();
        d.reset(true);
        let status = d
            .decompress(src, dst, flate2::FlushDecompress::Finish)
            .map_err(other)?;
        if status != flate2::Status::StreamEnd {
            return Err(other("zlib: incomplete stream"));
        }
        Ok(d.total_out() as usize)
    })
}

fn other(e: impl std::fmt::Display) -> Error {
    Error::Corrupt(e.to_string())
}

pub struct GzipCodec {
    level: u32,
}
impl GzipCodec {
    pub fn new_decoder() -> Self {
        Self { level: 5 }
    }
    pub fn from_config(c: &CodecConfig) -> Self {
        Self {
            level: config_i64(c, "level").unwrap_or(5).clamp(0, 9) as u32,
        }
    }
}
impl BytesToBytesCodec for GzipCodec {
    #[cfg(feature = "encode")]
    fn encode(&self, b: Bytes) -> Result<Bytes> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(self.level));
        e.write_all(&b).map_err(other)?;
        Ok(e.finish().map_err(other)?.into())
    }
    fn decode(&self, b: Bytes) -> Result<Bytes> {
        // gzip trailer holds the uncompressed size (mod 2^32): use a capped hint to presize.
        let max_hint = b.len().saturating_mul(16).max(64 * 1024);
        let hint = b
            .len()
            .checked_sub(4)
            .map(|i| (u32::from_le_bytes(b[i..].try_into().unwrap()) as usize).min(max_hint));
        let mut out = Vec::with_capacity(hint.unwrap_or_else(|| b.len().saturating_mul(4)));
        flate2::read::MultiGzDecoder::new(&b[..])
            .read_to_end(&mut out)
            .map_err(other)?;
        Ok(out.into())
    }
}

pub struct ZlibCodec {
    level: u32,
}
impl ZlibCodec {
    pub fn new_decoder() -> Self {
        Self { level: 1 }
    }
    pub fn from_config(c: &CodecConfig) -> Self {
        Self {
            level: config_i64(c, "level").unwrap_or(1).clamp(0, 9) as u32,
        }
    }
}
impl BytesToBytesCodec for ZlibCodec {
    #[cfg(feature = "encode")]
    fn encode(&self, b: Bytes) -> Result<Bytes> {
        let mut e =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(self.level));
        e.write_all(&b).map_err(other)?;
        Ok(e.finish().map_err(other)?.into())
    }
    fn decode(&self, b: Bytes) -> Result<Bytes> {
        let mut out = Vec::with_capacity(b.len().saturating_mul(4));
        ZLIB_DECOMPRESS.with(|c| {
            let mut d = c.borrow_mut();
            d.reset(true);
            let mut in_pos = 0;
            loop {
                if out.len() == out.capacity() {
                    out.reserve(out.capacity().max(4096));
                }
                let before_in = d.total_in() as usize;
                let before_out = out.len();
                let status = d
                    .decompress_vec(&b[in_pos..], &mut out, flate2::FlushDecompress::None)
                    .map_err(other)?;
                in_pos = d.total_in() as usize;
                match status {
                    flate2::Status::StreamEnd => break,
                    flate2::Status::Ok => {}
                    flate2::Status::BufError => {
                        if in_pos == before_in && out.len() == before_out {
                            return Err(other("zlib: truncated stream"));
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(out.into())
    }
}

/// Cap single-shot Zstd preallocation so a corrupt content-size header falls
/// back to streaming decompression instead of OOMing.
const MAX_ZSTD_PREALLOC: usize = 64 * 1024 * 1024;

/// Return the decoded size if `src` is a single Zstd frame with a reasonable
/// declared content size; multi-frame or oversized inputs return `None`.
fn zstd_single_frame_size(src: &[u8]) -> Option<usize> {
    let Ok(Some(n)) = zstd::zstd_safe::get_frame_content_size(src) else {
        return None;
    };
    let cap = usize::try_from(n).ok()?;
    if cap > MAX_ZSTD_PREALLOC {
        return None;
    }
    if zstd::zstd_safe::find_frame_compressed_size(src) != Ok(src.len()) {
        return None;
    }
    Some(cap)
}

pub struct ZstdCodec {
    level: i32,
}
impl ZstdCodec {
    pub fn new_decoder() -> Self {
        Self { level: 0 }
    }
    pub fn from_config(c: &CodecConfig) -> Self {
        Self {
            level: config_i64(c, "level").unwrap_or(0) as i32,
        }
    }
}
impl BytesToBytesCodec for ZstdCodec {
    #[cfg(feature = "encode")]
    fn encode(&self, b: Bytes) -> Result<Bytes> {
        Ok(zstd::bulk::compress(&b, self.level).map_err(other)?.into())
    }
    fn decode(&self, b: Bytes) -> Result<Bytes> {
        if let Some(cap) = zstd_single_frame_size(&b) {
            let mut out = Vec::with_capacity(cap);
            let written = ZSTD_DCTX.with(|c| {
                c.borrow_mut()
                    .decompress(&mut out, &b)
                    .map_err(|code| other(zstd::zstd_safe::get_error_name(code)))
            })?;
            if written != cap {
                return Err(other("zstd: decoded size mismatch"));
            }
            return Ok(out.into());
        }
        Ok(zstd::stream::decode_all(&b[..]).map_err(other)?.into())
    }

    fn decode_range_into(
        &self,
        src: &[u8],
        _byte_start: usize,
        _byte_end: usize,
        _align: usize,
        out: &mut Vec<u8>,
    ) -> Option<Result<(usize, usize)>> {
        let cap = zstd_single_frame_size(src)?;
        if out.len() < cap {
            if out.try_reserve(cap - out.len()).is_err() {
                return Some(Err(other("zstd: chunk too large to allocate")));
            }
            out.resize(cap, 0);
        }
        Some(
            zstd_decompress_to_slice(src, &mut out[..cap]).and_then(|written| {
                if written != cap {
                    Err(other("zstd: decoded size mismatch"))
                } else {
                    Ok((0, written))
                }
            }),
        )
    }
}

fn lz4_decompress_into(src: &[u8], out: &mut Vec<u8>) -> Result<usize> {
    let (head, block) = src
        .split_first_chunk::<4>()
        .ok_or_else(|| other("lz4: missing size header"))?;
    let n = u32::from_le_bytes(*head) as usize;
    // LZ4 expands at most ~255x, so a larger header is damage; checking it
    // stops a corrupt chunk from forcing a multi-GB allocation.
    if n > block.len().saturating_mul(255) {
        return Err(other("lz4: size header exceeds block"));
    }
    if out.len() < n {
        // Fallible: an aborting allocation would trap the wasm instance for later chunks.
        out.try_reserve(n - out.len())
            .map_err(|_| other("lz4: chunk too large to allocate"))?;
        out.resize(n, 0);
    }
    let written = lz4_flex::block::decompress_into(block, &mut out[..n]).map_err(other)?;
    if written != n {
        return Err(other("lz4: decoded size mismatch"));
    }
    Ok(written)
}

/// numcodecs `lz4`: a little-endian u32 decoded size, then one LZ4 block.
pub struct Lz4Codec;
impl BytesToBytesCodec for Lz4Codec {
    #[cfg(feature = "encode")]
    fn encode(&self, b: Bytes) -> Result<Bytes> {
        Ok(lz4_flex::block::compress_prepend_size(&b).into())
    }
    fn decode(&self, b: Bytes) -> Result<Bytes> {
        let mut out = Vec::new();
        let n = lz4_decompress_into(&b, &mut out)?;
        out.truncate(n);
        Ok(out.into())
    }

    fn decode_range_into(
        &self,
        src: &[u8],
        _byte_start: usize,
        _byte_end: usize,
        _align: usize,
        out: &mut Vec<u8>,
    ) -> Option<Result<(usize, usize)>> {
        Some(lz4_decompress_into(src, out).map(|n| (0, n)))
    }
}

#[cfg(all(test, feature = "encode"))]
mod tests {
    use super::*;

    /// Damaged data must be reported as corrupt, never as an unsupported feature
    /// (the JS layer falls back to other decoders only for the latter).
    #[test]
    fn corrupt_data_is_corrupt_not_unsupported() {
        let raw = Bytes::from(
            (0..10_000u32)
                .flat_map(|i| (i / 3).to_le_bytes())
                .collect::<Vec<u8>>(),
        );
        let cfg = CodecConfig::new();
        let codecs: Vec<Box<dyn BytesToBytesCodec>> = vec![
            Box::new(GzipCodec::from_config(&cfg)),
            Box::new(ZlibCodec::from_config(&cfg)),
            Box::new(ZstdCodec::from_config(&cfg)),
            Box::new(Lz4Codec),
        ];
        for c in codecs {
            let mut enc = c.encode(raw.clone()).unwrap().to_vec();
            assert_eq!(c.decode(enc.clone().into()).unwrap(), raw);
            let n = enc.len();
            enc.truncate(n / 2);
            let e = c.decode(enc.into()).unwrap_err();
            assert!(matches!(e, Error::Corrupt(_)), "got {e:?}");
        }
    }

    #[test]
    fn zstd_decodes_concatenated_frames() {
        let codec = ZstdCodec::new_decoder();
        let a = Bytes::from_static(b"first frame payload");
        let b = Bytes::from_static(b"second frame payload");
        let mut combined = codec.encode(a.clone()).unwrap().to_vec();
        combined.extend_from_slice(&codec.encode(b.clone()).unwrap());
        let expected = [a.as_ref(), b.as_ref()].concat();
        assert_eq!(
            codec.decode(Bytes::from(combined.clone())).unwrap(),
            expected
        );
        // decode_range_into must decline multi-frame inputs so the pipeline falls back to decode().
        let mut scratch = Vec::new();
        assert!(
            codec
                .decode_range_into(&combined, 0, usize::MAX, 1, &mut scratch)
                .is_none()
        );
    }
}
