//! WebAssembly decode core for the `zarrita-rs` npm package.
//!
//! A deliberately tiny C-style ABI (no wasm-bindgen, no serde_json): the JS
//! side writes a compact binary pipeline descriptor or compressed chunk into
//! `zw_input_ptr`, calls `zw_pipeline_new` / `zw_decode_range`, and reads the
//! decoded bytes directly out of linear memory. Each Web Worker owns one
//! instance, so no state is shared between threads.
//!
//! All functions return 0 / null on failure; `zw_error_ptr`/`zw_error_len`
//! then describe the error.

use bytes::Bytes;
use std::cell::RefCell;
use std::collections::HashMap;
use zarrita::DataType;
use zarrita::codecs::{
    ArrayToArrayCodec, ArrayToBytesCodec, BloscCodec, BytesCodec, BytesToBytesCodec, ChunkMeta,
    CodecPipeline, Crc32cCodec, DeltaCodec, GzipCodec, Lz4Codec, ShuffleCodec, TransposeCodec,
    ZlibCodec, ZstdCodec,
};
use zarrita::dtype::Endian;

const MAX_RETAINED_SCRATCH: usize = 8 * 1024 * 1024;

struct State {
    pipelines: HashMap<u32, CodecPipeline>,
    next_id: u32,
    error: String,
    input: Vec<u8>,
    result_vec: Vec<u8>,
    result_bytes: Bytes,
    result_ptr: *const u8,
    result_len: usize,
    result_base: usize,
    stride: Vec<u32>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State {
        pipelines: HashMap::new(),
        next_id: 1,
        error: String::new(),
        input: Vec::new(),
        result_vec: Vec::new(),
        result_bytes: Bytes::new(),
        result_ptr: std::ptr::null(),
        result_len: 0,
        result_base: 0,
        stride: Vec::new(),
    });
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// Reusable input buffer for `zw_pipeline_new` and `zw_decode_range`, avoiding
/// per-chunk malloc/free.
#[unsafe(no_mangle)]
pub extern "C" fn zw_input_ptr(len: usize) -> *mut u8 {
    with(|s| {
        let need = len.max(1);
        if s.input.len() < need {
            s.input.resize(need, 0);
        }
        s.input.as_mut_ptr()
    })
}

fn parse_dtype(tag: u8) -> Result<DataType, String> {
    Ok(match tag {
        0 => DataType::Bool,
        1 => DataType::Int8,
        2 => DataType::Int16,
        3 => DataType::Int32,
        4 => DataType::Int64,
        5 => DataType::Uint8,
        6 => DataType::Uint16,
        7 => DataType::Uint32,
        8 => DataType::Uint64,
        9 => DataType::Float16,
        10 => DataType::Float32,
        11 => DataType::Float64,
        _ => return Err(format!("unsupported dtype tag {tag}")),
    })
}

/// Binary descriptor format written into `zw_input_ptr(len)`:
///   `[dtype: u8][rank: u8][shape: rank × u32le][ncodecs: u8]`
///   followed by `ncodecs` entries:
///   - `0` bytes: `[endian: u8]` (`0`=none/little, `1`=big)
///   - `1` transpose: `[order: rank × u8]`
///   - `2` crc32c
///   - `3` numcodecs.shuffle
///   - `4` numcodecs.delta
///   - `5` gzip
///   - `6` zlib
///   - `7` zstd
///   - `8` lz4
///   - `9` blosc
fn parse_pipeline(buf: &[u8]) -> Result<CodecPipeline, String> {
    let mut pos = 0usize;
    let take_u8 = |p: &mut usize| -> Result<u8, String> {
        let b = *buf.get(*p).ok_or("truncated pipeline spec")?;
        *p += 1;
        Ok(b)
    };
    let data_type = parse_dtype(take_u8(&mut pos)?)?;
    let rank = take_u8(&mut pos)? as usize;
    let mut shape = Vec::with_capacity(rank);
    for _ in 0..rank {
        let slice = buf.get(pos..pos + 4).ok_or("truncated pipeline spec")?;
        shape.push(u32::from_le_bytes(slice.try_into().unwrap()) as usize);
        pos += 4;
    }
    let meta = ChunkMeta { data_type, shape };
    let ncodecs = take_u8(&mut pos)? as usize;
    let mut array_to_array: Vec<(String, Box<dyn ArrayToArrayCodec>)> = Vec::new();
    let mut array_to_bytes: Option<(String, Box<dyn ArrayToBytesCodec>)> = None;
    let mut bytes_to_bytes: Vec<(String, Box<dyn BytesToBytesCodec>)> = Vec::new();
    let mut current = meta.clone();

    for _ in 0..ncodecs {
        let tag = take_u8(&mut pos)?;
        match tag {
            0 => {
                let endian = match take_u8(&mut pos)? {
                    0 => Some(Endian::Little),
                    1 => Some(Endian::Big),
                    other => return Err(format!("invalid endian tag {other}")),
                };
                let c = BytesCodec::new(endian, &current).map_err(|e| e.to_string())?;
                array_to_bytes = Some(("bytes".into(), Box::new(c)));
            }
            1 => {
                let mut order = Vec::with_capacity(rank);
                for _ in 0..rank {
                    order.push(take_u8(&mut pos)? as usize);
                }
                let c = TransposeCodec::new(order, &current).map_err(|e| e.to_string())?;
                current = c.encoded_meta(&current);
                array_to_array.push(("transpose".into(), Box::new(c)));
            }
            2 => bytes_to_bytes.push(("crc32c".into(), Box::new(Crc32cCodec))),
            3 => {
                let elem = current.data_type.byte_size().unwrap_or(4);
                bytes_to_bytes.push((
                    "numcodecs.shuffle".into(),
                    Box::new(ShuffleCodec::new(elem)),
                ));
            }
            4 => {
                let c = DeltaCodec::new(&current).map_err(|e| e.to_string())?;
                array_to_array.push(("numcodecs.delta".into(), Box::new(c)));
            }
            5 => bytes_to_bytes.push(("gzip".into(), Box::new(GzipCodec::new_decoder()))),
            6 => bytes_to_bytes.push(("zlib".into(), Box::new(ZlibCodec::new_decoder()))),
            7 => bytes_to_bytes.push(("zstd".into(), Box::new(ZstdCodec::new_decoder()))),
            8 => bytes_to_bytes.push(("lz4".into(), Box::new(Lz4Codec))),
            9 => bytes_to_bytes.push(("blosc".into(), Box::new(BloscCodec::new_decoder()))),
            other => return Err(format!("unsupported codec tag {other}")),
        }
    }
    CodecPipeline::from_parts(&meta, array_to_array, array_to_bytes, bytes_to_bytes)
        .map_err(|e| e.to_string())
}

/// Create a decode pipeline from the binary descriptor written into `zw_input_ptr(len)`.
/// Returns a handle or 0. Populates `zw_stride_ptr`/`zw_stride_len` when strides are fixed.
#[unsafe(no_mangle)]
pub extern "C" fn zw_pipeline_new(len: usize) -> u32 {
    with(|s| {
        let result = parse_pipeline(&s.input[..len]);
        match result {
            Ok(p) => {
                s.stride.clear();
                if let Some(st) = p.fixed_stride() {
                    s.stride.extend(st.iter().map(|&x| x as u32));
                }
                let id = s.next_id;
                s.next_id += 1;
                s.pipelines.insert(id, p);
                id
            }
            Err(e) => {
                s.error = e;
                0
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zw_pipeline_free(handle: u32) {
    with(|s| s.pipelines.remove(&handle));
}

/// Decode one chunk from `zw_input_ptr(len)`, optionally decoding only the
/// bytes overlapping `[byte_start, byte_end)` (for random-access codecs like
/// Blosc). Returns 1 on success; decoded bytes are at `zw_result_ptr` /
/// `zw_result_len`, starting at full-chunk byte offset `zw_result_base`.
#[unsafe(no_mangle)]
pub extern "C" fn zw_decode_range(
    handle: u32,
    len: usize,
    byte_start: usize,
    byte_end: usize,
) -> u32 {
    with(|s| {
        let State {
            pipelines,
            error,
            input,
            result_vec,
            result_bytes,
            result_ptr,
            result_len,
            result_base,
            stride,
            ..
        } = s;
        *result_bytes = Bytes::new();
        *result_ptr = std::ptr::null();
        *result_len = 0;
        *result_base = 0;
        let Some(p) = pipelines.get(&handle) else {
            *error = format!("unknown pipeline handle {handle}");
            shrink_oversized(input, result_vec);
            return 0;
        };
        let src = &input[..len];
        match p.decode_range_into(src, byte_start, byte_end, result_vec, None) {
            Ok(Some((base, out_len))) => {
                *result_ptr = result_vec.as_ptr();
                *result_len = out_len;
                *result_base = base;
                1
            }
            Ok(None) => match p.decode(Bytes::copy_from_slice(src), None) {
                Ok(chunk) => {
                    stride.clear();
                    stride.extend(chunk.stride.iter().map(|&x| x as u32));
                    *result_ptr = chunk.data.as_ptr();
                    *result_len = chunk.data.len();
                    *result_base = 0;
                    *result_bytes = chunk.data;
                    1
                }
                Err(e) => {
                    *error = error_chain(&e);
                    shrink_oversized(input, result_vec);
                    0
                }
            },
            Err(e) => {
                *error = error_chain(&e);
                shrink_oversized(input, result_vec);
                0
            }
        }
    })
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    msg
}

#[unsafe(no_mangle)]
pub extern "C" fn zw_result_ptr() -> *const u8 {
    with(|s| s.result_ptr)
}
#[unsafe(no_mangle)]
pub extern "C" fn zw_result_len() -> usize {
    with(|s| s.result_len)
}
#[unsafe(no_mangle)]
pub extern "C" fn zw_result_base() -> usize {
    with(|s| s.result_base)
}
#[unsafe(no_mangle)]
pub extern "C" fn zw_stride_ptr() -> *const u32 {
    with(|s| s.stride.as_ptr())
}
#[unsafe(no_mangle)]
pub extern "C" fn zw_stride_len() -> usize {
    with(|s| s.stride.len())
}
fn shrink_oversized(input: &mut Vec<u8>, result_vec: &mut Vec<u8>) {
    if result_vec.capacity() > MAX_RETAINED_SCRATCH {
        *result_vec = Vec::new();
    }
    if input.capacity() > MAX_RETAINED_SCRATCH {
        *input = Vec::new();
    }
}

/// Release large buffers after a decode; keeps moderate scratch warm to avoid
/// per-chunk allocation churn.
#[unsafe(no_mangle)]
pub extern "C" fn zw_result_clear() {
    with(|s| {
        s.result_bytes = Bytes::new();
        s.result_ptr = std::ptr::null();
        s.result_len = 0;
        s.result_base = 0;
        shrink_oversized(&mut s.input, &mut s.result_vec);
    });
}
#[unsafe(no_mangle)]
pub extern "C" fn zw_error_ptr() -> *const u8 {
    with(|s| s.error.as_ptr())
}
#[unsafe(no_mangle)]
pub extern "C" fn zw_error_len() -> usize {
    with(|s| s.error.len())
}
