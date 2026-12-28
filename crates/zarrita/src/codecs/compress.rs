//! gzip / zlib / zstd / lz4 byte codecs (ports of `codecs/gzip.ts`,
//! `codecs/zlib.ts`; TS uses numcodecs' wasm builds for zstd and lz4).

// Compression levels are only read when encoding.
#![cfg_attr(not(feature = "encode"), allow(dead_code))]

use super::{BytesToBytesCodec, CodecConfig, config_i64, grow_buf};
use crate::{Error, Result};
use bytes::Bytes;
use std::cell::RefCell;
#[cfg(feature = "encode")]
use std::io::Write;

type DecompressEx = unsafe extern "C" fn(
    *mut libdeflate_sys::libdeflate_decompressor,
    *const std::ffi::c_void,
    usize,
    *mut std::ffi::c_void,
    usize,
    *mut usize,
    *mut usize,
) -> libdeflate_sys::libdeflate_result;

struct Libdeflate(*mut libdeflate_sys::libdeflate_decompressor);

impl Libdeflate {
    fn new() -> Self {
        let p = unsafe { libdeflate_sys::libdeflate_alloc_decompressor() };
        assert!(!p.is_null(), "libdeflate_alloc_decompressor failed");
        Self(p)
    }

    /// Returns `(bytes read, bytes written)`.
    fn run(
        &mut self,
        decompress: DecompressEx,
        src: &[u8],
        dst: &mut [u8],
    ) -> std::result::Result<(usize, usize), u32> {
        let (mut read, mut written) = (0, 0);
        // SAFETY: both buffers are valid for the lengths passed.
        let rc = unsafe {
            decompress(
                self.0,
                src.as_ptr().cast(),
                src.len(),
                dst.as_mut_ptr().cast(),
                dst.len(),
                &mut read,
                &mut written,
            )
        };
        if rc == libdeflate_sys::libdeflate_result_LIBDEFLATE_SUCCESS {
            Ok((read, written))
        } else {
            Err(rc)
        }
    }
}

impl Drop for Libdeflate {
    fn drop(&mut self) {
        unsafe { libdeflate_sys::libdeflate_free_decompressor(self.0) };
    }
}

thread_local! {
    static ZSTD_DCTX: RefCell<zstd::zstd_safe::DCtx<'static>> =
        RefCell::new(zstd::zstd_safe::DCtx::create());
    static LIBDEFLATE: RefCell<Libdeflate> = RefCell::new(Libdeflate::new());
}

pub(crate) fn zstd_decompress_to_slice(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    ZSTD_DCTX.with(|c| {
        c.borrow_mut()
            .decompress(dst, src)
            .map_err(|code| other(zstd::zstd_safe::get_error_name(code)))
    })
}

pub(crate) fn zlib_decompress_to_slice(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    LIBDEFLATE
        .with_borrow_mut(|d| d.run(libdeflate_sys::libdeflate_zlib_decompress_ex, src, dst))
        .map(|(_, written)| written)
        .map_err(inflate_err)
}

fn inflate_err(rc: u32) -> Error {
    other(format!("inflate: libdeflate error {rc}"))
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

/// Deflate expands at most 1032x.
fn max_inflated(src: &[u8]) -> usize {
    src.len().saturating_mul(1032)
}

/// First output size to try. Bounded by what `src` can hold, so that a damaged
/// chunk cannot grow wasm memory, which never shrinks.
fn inflate_hint(src: &[u8], expected_len: Option<usize>) -> usize {
    expected_len
        .unwrap_or(src.len().saturating_mul(4).max(4096))
        .min(max_inflated(src))
        .min(MAX_PREALLOC)
}

fn gzip_decompress_into(
    src: &[u8],
    out: &mut Vec<u8>,
    expected_len: Option<usize>,
) -> Result<usize> {
    // The trailer holds the size of the last member, mod 2^32.
    let hint = src.last_chunk::<4>().map_or(0, |size| {
        let size = u32::from_le_bytes(*size) as usize;
        let cap = expected_len.unwrap_or(src.len().saturating_mul(16).max(64 * 1024));
        size.min(inflate_hint(src, Some(cap)))
    });
    let (mut read, mut written) = (0, 0);
    // Gzip allows concatenated members.
    loop {
        let (r, w) = inflate(
            libdeflate_sys::libdeflate_gzip_decompress_ex,
            &src[read..],
            out,
            written,
            hint,
            expected_len,
        )?;
        read += r;
        written += w;
        if read == src.len() {
            return Ok(written);
        }
    }
}

fn zlib_decompress_into(
    src: &[u8],
    out: &mut Vec<u8>,
    expected_len: Option<usize>,
) -> Result<usize> {
    let hint = inflate_hint(src, expected_len);
    let decompress = libdeflate_sys::libdeflate_zlib_decompress_ex;
    inflate(decompress, src, out, 0, hint, expected_len).map(|(_, written)| written)
}

/// Inflate one stream into `out[at..]`, retrying with more room when `hint`
/// was too small: first the rest of `expected_len`, then growing. Returns `(bytes read, bytes written)`.
fn inflate(
    decompress: DecompressEx,
    src: &[u8],
    out: &mut Vec<u8>,
    at: usize,
    hint: usize,
    expected_len: Option<usize>,
) -> Result<(usize, usize)> {
    let max = max_inflated(src);
    let expected = expected_len.unwrap_or(0).saturating_sub(at).min(max);
    let mut room = hint.saturating_sub(at);
    loop {
        grow_buf(out, at.saturating_add(room))?;
        match LIBDEFLATE.with_borrow_mut(|d| d.run(decompress, src, &mut out[at..at + room])) {
            Err(libdeflate_sys::libdeflate_result_LIBDEFLATE_INSUFFICIENT_SPACE) if room < max => {
                if room < expected {
                    room = expected;
                    // The final size: do not let the Vec double instead.
                    out.try_reserve_exact((at + room).saturating_sub(out.len()))
                        .map_err(other)?;
                } else {
                    room = room.saturating_mul(4).clamp(4096, max.max(4096));
                }
            }
            res => return res.map_err(inflate_err),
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
        let mut out = Vec::new();
        let n = gzip_decompress_into(&b, &mut out, None)?;
        out.truncate(n);
        Ok(out.into())
    }
    fn decode_range_into_hint(
        &self,
        src: &[u8],
        _byte_start: usize,
        _byte_end: usize,
        _align: usize,
        expected_len: Option<usize>,
        out: &mut Vec<u8>,
    ) -> Option<Result<(usize, usize)>> {
        Some(gzip_decompress_into(src, out, expected_len).map(|n| (0, n)))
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
        let mut out = Vec::new();
        let n = zlib_decompress_into(&b, &mut out, None)?;
        out.truncate(n);
        Ok(out.into())
    }
    fn decode_range_into_hint(
        &self,
        src: &[u8],
        _byte_start: usize,
        _byte_end: usize,
        _align: usize,
        expected_len: Option<usize>,
        out: &mut Vec<u8>,
    ) -> Option<Result<(usize, usize)>> {
        Some(zlib_decompress_into(src, out, expected_len).map(|n| (0, n)))
    }
}

/// Cap single-shot preallocation so a corrupt content-size header falls
/// back to streaming decompression instead of OOMing.
const MAX_PREALLOC: usize = 64 * 1024 * 1024;

/// Return the decoded size if `src` is a single Zstd frame with a reasonable
/// declared content size; multi-frame or oversized inputs return `None`.
fn zstd_single_frame_size(src: &[u8]) -> Option<usize> {
    let Ok(Some(n)) = zstd::zstd_safe::get_frame_content_size(src) else {
        return None;
    };
    let cap = usize::try_from(n).ok()?;
    if cap > MAX_PREALLOC {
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
        if let Some(cap) = zstd_single_frame_size(src) {
            if let Err(e) = grow_buf(out, cap) {
                return Some(Err(e));
            }
            return Some(
                zstd_decompress_to_slice(src, &mut out[..cap]).and_then(|written| {
                    if written != cap {
                        Err(other("zstd: decoded size mismatch"))
                    } else {
                        Ok((0, written))
                    }
                }),
            );
        }
        out.clear();
        Some(
            zstd::stream::copy_decode(src, &mut *out)
                .map_err(other)
                .map(|()| (0, out.len())),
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
    grow_buf(out, n)?;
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
        // decode_range_into streams multi-frame inputs directly into scratch.
        let mut scratch = Vec::new();
        let (base, len) = codec
            .decode_range_into(&combined, 0, usize::MAX, 1, &mut scratch)
            .unwrap()
            .unwrap();
        assert_eq!(base, 0);
        assert_eq!(&scratch[..len], expected.as_slice());
    }

    #[test]
    fn gzip_zlib_fallbacks_and_multistage_decode() {
        use crate::codecs::{ChunkMeta, CodecPipeline};
        use crate::dtype::DataType;
        use serde_json::json;

        // Concatenated gzip members must decode via the streaming fallback.
        let gz = GzipCodec::from_config(&CodecConfig::new());
        let a = Bytes::from_static(b"member-one-payload");
        let b = Bytes::from_static(b"member-two-payload");
        let mut multi = gz.encode(a.clone()).unwrap().to_vec();
        multi.extend_from_slice(&gz.encode(b.clone()).unwrap());
        assert_eq!(
            gz.decode(multi.into()).unwrap(),
            [a.as_ref(), b.as_ref()].concat()
        );

        // More output than the first guess: zlib retries with a larger buffer.
        let zl = ZlibCodec::from_config(&CodecConfig::new());
        let zeros = Bytes::from(vec![0u8; 300_000]);
        assert_eq!(zl.decode(zl.encode(zeros.clone()).unwrap()).unwrap(), zeros);

        // A known size bounds the retry: no more is allocated than the chunk needs.
        let enc = zl.encode(zeros.clone()).unwrap();
        let mut out = Vec::new();
        let zlib = libdeflate_sys::libdeflate_zlib_decompress_ex;
        let (_, n) = inflate(zlib, &enc, &mut out, 0, 200_000, Some(300_000)).unwrap();
        assert_eq!((n, out.capacity()), (300_000, 300_000));

        // Multi-stage pipeline: [bytes, numcodecs.shuffle, gzip, crc32c].
        let meta = ChunkMeta {
            data_type: DataType::Uint16,
            shape: vec![16, 16],
        };
        let codecs: Vec<crate::metadata::CodecMetadata> = serde_json::from_value(json!([
            { "name": "bytes", "configuration": { "endian": "little" } },
            { "name": "numcodecs.shuffle", "configuration": { "elementsize": 2 } },
            { "name": "gzip", "configuration": { "level": 5 } },
            { "name": "crc32c" }
        ]))
        .unwrap();
        let pipe = CodecPipeline::new(&meta, &codecs).unwrap();
        let raw: Vec<u8> = (0u16..256).flat_map(u16::to_le_bytes).collect();
        let encoded = pipe
            .encode(
                crate::codecs::RawChunk {
                    data: Bytes::from(raw.clone()),
                    shape: vec![16, 16],
                    stride: vec![16, 1],
                },
                None,
            )
            .unwrap();
        let mut scratch = Vec::new();
        let (w0, wlen) = pipe
            .decode_range_into(&encoded, 0, raw.len(), &mut scratch, None)
            .unwrap()
            .unwrap();
        assert_eq!((w0, wlen), (0, raw.len()));
        assert_eq!(&scratch[..wlen], raw.as_slice());
    }

    /// c-blosc takes whole chunks in `decode`, which verifies the checksum, so
    /// the range path must decline them before looking at it.
    #[cfg(feature = "native-blosc")]
    #[test]
    fn whole_blosc_declines_before_crc() {
        use crate::codecs::{ChunkMeta, CodecPipeline, RawChunk};
        use serde_json::json;
        let meta = ChunkMeta {
            data_type: crate::dtype::DataType::Uint16,
            shape: vec![1024],
        };
        let codecs: Vec<crate::metadata::CodecMetadata> =
            serde_json::from_value(json!([{ "name": "bytes", "configuration": { "endian": "little" } }, { "name": "blosc" }, { "name": "crc32c" }])).unwrap();
        let pipe = CodecPipeline::new(&meta, &codecs).unwrap();
        let chunk = RawChunk {
            data: (0u16..1024).flat_map(u16::to_ne_bytes).collect(),
            shape: vec![1024],
            stride: vec![1],
        };
        let mut enc = pipe.encode(chunk, None).unwrap().to_vec();
        *enc.last_mut().unwrap() ^= 1;
        let mut out = Vec::new();
        let mut range = |end| pipe.decode_range_into(&enc, 0, end, &mut out, None);
        assert_eq!(range(2048).unwrap(), None);
        assert!(range(2).is_err());
    }
}
