//! Codec registry and pipeline (port of `codecs.ts` and `codecs/*`).
//!
//! Chunks travel through the pipeline as raw bytes plus shape/stride
//! ([`RawChunk`]); typed views are only created at the very end, by `get`.
//!
//! Ported: `bytes`, `transpose`, `gzip`, `zlib`, `zstd`, `lz4`, `crc32c`,
//! `blosc` (c-blosc via `blosc-src`), `shuffle`, `delta`, `numcodecs.pcodec`,
//! and `sharding_indexed` (see `crate::sharding`).
//! TODO: `vlen-utf8`, `json2`, `bitround`, `scale_offset`,
//! `cast_value`.

pub mod blosc_rs;
mod bytes_codec;
mod compress;
#[cfg(any(test, target_arch = "wasm32"))]
mod crc32;
mod crc32c_codec;
mod numcodecs;
#[cfg(feature = "pcodec")]
mod pcodec;
mod transpose;

use crate::dtype::DataType;
use crate::error::Direction;
use crate::metadata::CodecMetadata;
use crate::{Error, Result};
use bytes::Bytes;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

pub use bytes_codec::BytesCodec;
pub use compress::{GzipCodec, Lz4Codec, ZlibCodec, ZstdCodec};
pub use crc32c_codec::Crc32cCodec;
pub use numcodecs::{BloscCodec, DeltaCodec, ShuffleCodec};
#[cfg(feature = "pcodec")]
pub use pcodec::PcodecCodec;
pub use transpose::TransposeCodec;

/// A decoded (or about-to-be-encoded) chunk: raw native-endian element bytes
/// plus shape and element strides (TS `Chunk<D>`).
#[derive(Debug, Clone)]
pub struct RawChunk {
    pub data: Bytes,
    pub shape: Vec<usize>,
    pub stride: Vec<usize>,
}

/// What a codec knows about the chunks it will see (TS `ChunkMetadata`).
#[derive(Debug, Clone)]
pub struct ChunkMeta {
    pub data_type: DataType,
    pub shape: Vec<usize>,
}

pub trait ArrayToArrayCodec: Send + Sync {
    #[cfg(feature = "encode")]
    fn encode(&self, chunk: RawChunk) -> Result<RawChunk>;
    #[cfg(not(feature = "encode"))]
    fn encode(&self, _chunk: RawChunk) -> Result<RawChunk> {
        Err(Error::Unsupported(
            "encoding requires the `encode` feature".into(),
        ))
    }
    fn decode(&self, chunk: RawChunk) -> Result<RawChunk>;
    /// Metadata seen by the next codec (e.g. transpose permutes the shape).
    fn encoded_meta(&self, meta: &ChunkMeta) -> ChunkMeta {
        meta.clone()
    }
    /// If decode only changes strides without mutating data (e.g. transpose),
    /// return the decoded strides for `shape`.
    fn decode_stride(&self, _shape: &[usize]) -> Option<Vec<usize>> {
        None
    }
}

pub trait ArrayToBytesCodec: Send + Sync {
    #[cfg(feature = "encode")]
    fn encode(&self, chunk: RawChunk) -> Result<Bytes>;
    #[cfg(not(feature = "encode"))]
    fn encode(&self, _chunk: RawChunk) -> Result<Bytes> {
        Err(Error::Unsupported(
            "encoding requires the `encode` feature".into(),
        ))
    }
    fn decode(&self, bytes: Bytes) -> Result<RawChunk>;
    /// If decode is an in-place transform on fixed-layout bytes (`BytesCodec`),
    /// return `(elem_size, shape, stride)`.
    fn fixed_layout(&self) -> Option<(usize, &[usize], &[usize])> {
        None
    }
    /// Finish decoding an already-allocated byte slice in place (e.g. endian swap).
    fn decode_inplace(&self, _bytes: &mut [u8]) {}
}

pub trait BytesToBytesCodec: Send + Sync {
    #[cfg(feature = "encode")]
    fn encode(&self, bytes: Bytes) -> Result<Bytes>;
    #[cfg(not(feature = "encode"))]
    fn encode(&self, _bytes: Bytes) -> Result<Bytes> {
        Err(Error::Unsupported(
            "encoding requires the `encode` feature".into(),
        ))
    }
    fn decode(&self, bytes: Bytes) -> Result<Bytes>;
    /// Optional fast path: decode at least `[byte_start, byte_end)` (with the
    /// returned `win_start` aligned to `align`) into `out[..win_len]`,
    /// returning `Some(Ok((win_start, win_len)))`.
    fn decode_range_into(
        &self,
        _src: &[u8],
        _byte_start: usize,
        _byte_end: usize,
        _align: usize,
        _out: &mut Vec<u8>,
    ) -> Option<Result<(usize, usize)>> {
        None
    }
    /// Like [`Self::decode_range_into`], with an optional known full-chunk byte
    /// size (`expected_len`) so decoders can bound initial scratch allocations.
    fn decode_range_into_hint(
        &self,
        src: &[u8],
        byte_start: usize,
        byte_end: usize,
        align: usize,
        _expected_len: Option<usize>,
        out: &mut Vec<u8>,
    ) -> Option<Result<(usize, usize)>> {
        self.decode_range_into(src, byte_start, byte_end, align, out)
    }
    /// Whether [`Self::decode_range_into`] takes whole chunks too, rather than
    /// leaving them to [`Self::decode`].
    fn decodes_whole_range(&self) -> bool {
        true
    }
    /// Checksum stages (`crc32c`): verify and strip without copying.
    #[allow(clippy::type_complexity)]
    fn strip(&self) -> Option<fn(&[u8]) -> Result<&[u8]>> {
        None
    }
    /// The element size when this stage is a plain byte shuffle.
    fn shuffle_elem(&self) -> Option<usize> {
        None
    }
}

pub enum Codec {
    ArrayToArray(Box<dyn ArrayToArrayCodec>),
    ArrayToBytes(Box<dyn ArrayToBytesCodec>),
    BytesToBytes(Box<dyn BytesToBytesCodec>),
}

pub type CodecConfig = Map<String, Value>;
pub type CodecFactory = fn(&CodecConfig, &ChunkMeta) -> Result<Codec>;

static REGISTRY: LazyLock<RwLock<HashMap<String, CodecFactory>>> = LazyLock::new(|| {
    let mut m: HashMap<String, CodecFactory> = HashMap::new();
    m.insert("bytes".into(), |c, m| {
        Ok(Codec::ArrayToBytes(Box::new(BytesCodec::from_config(
            c, m,
        )?)))
    });
    m.insert("transpose".into(), |c, m| {
        Ok(Codec::ArrayToArray(Box::new(TransposeCodec::from_config(
            c, m,
        )?)))
    });
    for name in ["gzip", "numcodecs.gzip"] {
        m.insert(name.into(), |c, _| {
            Ok(Codec::BytesToBytes(Box::new(GzipCodec::from_config(c))))
        });
    }
    for name in ["zlib", "numcodecs.zlib"] {
        m.insert(name.into(), |c, _| {
            Ok(Codec::BytesToBytes(Box::new(ZlibCodec::from_config(c))))
        });
    }
    for name in ["zstd", "numcodecs.zstd"] {
        m.insert(name.into(), |c, _| {
            Ok(Codec::BytesToBytes(Box::new(ZstdCodec::from_config(c))))
        });
    }
    for name in ["lz4", "numcodecs.lz4"] {
        m.insert(name.into(), |_, _| {
            Ok(Codec::BytesToBytes(Box::new(Lz4Codec)))
        });
    }
    for name in ["blosc", "numcodecs.blosc"] {
        m.insert(name.into(), |c, m| {
            Ok(Codec::BytesToBytes(Box::new(BloscCodec::from_config(
                c, m,
            )?)))
        });
    }
    m.insert("numcodecs.shuffle".into(), |c, m| {
        Ok(Codec::BytesToBytes(Box::new(ShuffleCodec::from_config(
            c, m,
        ))))
    });
    m.insert("numcodecs.delta".into(), |_, m| {
        Ok(Codec::ArrayToArray(Box::new(DeltaCodec::new(m)?)))
    });
    #[cfg(feature = "pcodec")]
    for name in ["pcodec", "numcodecs.pcodec"] {
        m.insert(name.into(), |c, m| {
            Ok(Codec::ArrayToBytes(Box::new(PcodecCodec::from_config(
                c, m,
            )?)))
        });
    }
    m.insert("crc32c".into(), |_, _| {
        Ok(Codec::BytesToBytes(Box::new(Crc32cCodec)))
    });
    RwLock::new(m)
});

/// Register (or replace) a codec factory, like `zarr.registry.set(...)` in TS.
pub fn register_codec(name: impl Into<String>, factory: CodecFactory) {
    REGISTRY.write().unwrap().insert(name.into(), factory);
}

type Named<T> = (String, T);

/// The ordered chain of codecs for one array (TS `createCodecPipeline`).
pub struct CodecPipeline {
    array_to_array: Vec<Named<Box<dyn ArrayToArrayCodec>>>,
    array_to_bytes: Named<Box<dyn ArrayToBytesCodec>>,
    bytes_to_bytes: Vec<Named<Box<dyn BytesToBytesCodec>>>,
    /// Known decoded element strides, element byte size, and full-chunk byte
    /// size when every array-to-array stage is stride-only (e.g. `bytes` + optional `transpose`).
    fixed_stride: Option<(usize, usize, Vec<usize>)>,
}

fn step_err(
    direction: Direction,
    codec: &str,
    chunk_path: Option<&str>,
) -> impl FnOnce(Error) -> Error {
    let codec = codec.to_string();
    let chunk_path = chunk_path.map(String::from);
    move |e| Error::CodecPipeline {
        direction,
        codec: Some(codec),
        chunk_path,
        source: Box::new(e),
    }
}

impl CodecPipeline {
    /// Build a pipeline directly from pre-instantiated codecs without touching
    /// the JSON registry (used by the wasm decode core to drop `serde_json`).
    pub fn from_parts(
        meta: &ChunkMeta,
        array_to_array: Vec<(String, Box<dyn ArrayToArrayCodec>)>,
        array_to_bytes: Option<(String, Box<dyn ArrayToBytesCodec>)>,
        bytes_to_bytes: Vec<(String, Box<dyn BytesToBytesCodec>)>,
    ) -> Result<Self> {
        let mut current = meta.clone();
        for (_, c) in &array_to_array {
            current = c.encoded_meta(&current);
        }
        let array_to_bytes = match array_to_bytes {
            Some(c) => c,
            None => {
                if current.data_type.byte_size().is_none() {
                    return Err(Error::invalid_metadata(format!(
                        "Cannot encode {} to bytes without a codec",
                        current.data_type
                    )));
                }
                let c: Box<dyn ArrayToBytesCodec> = Box::new(BytesCodec::new(None, &current)?);
                ("bytes".to_string(), c)
            }
        };
        let fixed_stride = array_to_bytes
            .1
            .fixed_layout()
            .and_then(|(es, shape, stride)| {
                let mut cur = stride.to_vec();
                for (_, c) in array_to_array.iter().rev() {
                    cur = c.decode_stride(shape)?;
                }
                let total_bytes = shape.iter().try_fold(es, |acc, &d| acc.checked_mul(d))?;
                Some((es, total_bytes, cur))
            });
        Ok(Self {
            array_to_array,
            array_to_bytes,
            bytes_to_bytes,
            fixed_stride,
        })
    }

    pub fn new(meta: &ChunkMeta, codecs: &[CodecMetadata]) -> Result<Self> {
        let registry = REGISTRY.read().unwrap();
        let empty = Map::new();
        let mut array_to_array = Vec::new();
        let mut array_to_bytes = None;
        let mut bytes_to_bytes = Vec::new();
        let mut current = meta.clone();
        for cm in codecs {
            let factory = registry
                .get(&cm.name)
                .ok_or_else(|| Error::UnknownCodec(cm.name.clone()))?;
            match factory(cm.configuration.as_ref().unwrap_or(&empty), &current)? {
                Codec::ArrayToArray(c) => {
                    current = c.encoded_meta(&current);
                    array_to_array.push((cm.name.clone(), c));
                }
                Codec::ArrayToBytes(c) => array_to_bytes = Some((cm.name.clone(), c)),
                Codec::BytesToBytes(c) => bytes_to_bytes.push((cm.name.clone(), c)),
            }
        }
        Self::from_parts(meta, array_to_array, array_to_bytes, bytes_to_bytes)
    }

    /// Decoded element strides when known statically (no data-mutating array-to-array stages).
    pub fn fixed_stride(&self) -> Option<&[usize]> {
        self.fixed_stride.as_ref().map(|(_, _, s)| s.as_slice())
    }

    /// Fast decode path directly into a reusable output buffer, supporting
    /// partial-block decompression (e.g. Blosc) for `[byte_start, byte_end)`
    /// as well as multi-stage chains with outer `crc32c` and/or inner `shuffle`.
    /// Returns `Ok(None)` when the pipeline needs the full multi-stage `decode`
    /// (or when raw `bytes` can pass through zero-copy).
    pub fn decode_range_into(
        &self,
        src: &[u8],
        byte_start: usize,
        byte_end: usize,
        out: &mut Vec<u8>,
        chunk_path: Option<&str>,
    ) -> Result<Option<(usize, usize)>> {
        let Some((elem_size, expected_len, _)) = &self.fixed_stride else {
            return Ok(None);
        };
        let stages = &self.bytes_to_bytes;
        let n = stages
            .iter()
            .rposition(|(_, c)| c.strip().is_none())
            .map_or(0, |i| i + 1);
        let (shuffle, (name, codec)) = match &stages[..n] {
            [c] => (None, c),
            [s, c] if s.1.shuffle_elem().is_some() => (s.1.shuffle_elem(), c),
            // Raw and checksum-only chunks pass through `decode` without a copy.
            _ => return Ok(None),
        };
        // Decline before the checksums, which `decode` would verify again.
        let whole = shuffle.is_some() || (byte_start == 0 && byte_end >= *expected_len);
        if whole && !codec.decodes_whole_range() {
            return Ok(None);
        }
        let mut src = src;
        for (name, codec) in stages[n..].iter().rev() {
            if let Some(strip) = codec.strip() {
                src = strip(src).map_err(step_err(Direction::Decode, name, chunk_path))?;
            }
        }
        let decode = |start, end, align, out: &mut Vec<u8>| {
            codec
                .decode_range_into_hint(src, start, end, align, Some(*expected_len), out)
                .transpose()
                .map_err(step_err(Direction::Decode, name, chunk_path))
        };
        let window = if let Some(elem) = shuffle {
            thread_local! {
                static STAGE: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
            }
            const MAX_RETAINED_STAGE: usize = 8 * 1024 * 1024;
            let mut stage = STAGE.take();
            let Some((_, len)) = decode(0, usize::MAX, 1, &mut stage)? else {
                return Ok(None);
            };
            grow_buf(out, len)?;
            blosc_rs::unshuffle(elem, &stage[..len], &mut out[..len]);
            if stage.capacity() <= MAX_RETAINED_STAGE {
                STAGE.set(stage);
            }
            (0, len)
        } else {
            let Some(window) = decode(byte_start, byte_end, *elem_size, out)? else {
                return Ok(None);
            };
            window
        };
        self.array_to_bytes.1.decode_inplace(&mut out[..window.1]);
        Ok(Some(window))
    }

    pub fn decode(&self, mut bytes: Bytes, chunk_path: Option<&str>) -> Result<RawChunk> {
        for (name, c) in self.bytes_to_bytes.iter().rev() {
            bytes = c
                .decode(bytes)
                .map_err(step_err(Direction::Decode, name, chunk_path))?;
        }
        let (name, c) = &self.array_to_bytes;
        let mut chunk = c
            .decode(bytes)
            .map_err(step_err(Direction::Decode, name, chunk_path))?;
        for (name, c) in self.array_to_array.iter().rev() {
            chunk = c
                .decode(chunk)
                .map_err(step_err(Direction::Decode, name, chunk_path))?;
        }
        Ok(chunk)
    }

    pub fn encode(&self, mut chunk: RawChunk, chunk_path: Option<&str>) -> Result<Bytes> {
        for (name, c) in &self.array_to_array {
            chunk = c
                .encode(chunk)
                .map_err(step_err(Direction::Encode, name, chunk_path))?;
        }
        let (name, c) = &self.array_to_bytes;
        let mut bytes = c
            .encode(chunk)
            .map_err(step_err(Direction::Encode, name, chunk_path))?;
        for (name, c) in &self.bytes_to_bytes {
            bytes = c
                .encode(bytes)
                .map_err(step_err(Direction::Encode, name, chunk_path))?;
        }
        Ok(bytes)
    }
}

pub(crate) fn grow_buf(buf: &mut Vec<u8>, len: usize) -> Result<()> {
    if buf.len() < len {
        buf.try_reserve(len - buf.len())
            .map_err(|_| Error::Corrupt("chunk too large to allocate".into()))?;
        buf.resize(len, 0);
    }
    Ok(())
}

pub(crate) fn config_i64(c: &CodecConfig, key: &str) -> Option<i64> {
    c.get(key).and_then(Value::as_i64)
}
