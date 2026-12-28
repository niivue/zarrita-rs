//! `crc32c` checksum codec (port of `codecs/crc32c.ts`).

use super::BytesToBytesCodec;
use crate::{Error, Result};
use bytes::Bytes;

pub struct Crc32cCodec;

impl BytesToBytesCodec for Crc32cCodec {
    #[cfg(feature = "encode")]
    fn encode(&self, b: Bytes) -> Result<Bytes> {
        let mut v = Vec::with_capacity(b.len() + 4);
        v.extend_from_slice(&b);
        v.extend_from_slice(&crc32c::crc32c(&b).to_le_bytes());
        Ok(v.into())
    }
    fn decode(&self, b: Bytes) -> Result<Bytes> {
        let n = check(&b)?.len();
        Ok(b.slice(..n))
    }
    fn strip(&self) -> Option<fn(&[u8]) -> Result<&[u8]>> {
        Some(check)
    }
}

/// `src` without its trailing checksum, which must match.
fn check(src: &[u8]) -> Result<&[u8]> {
    let (data, sum) = src
        .split_last_chunk::<4>()
        .ok_or_else(|| Error::Corrupt("crc32c: chunk too short".into()))?;
    if crc32c::crc32c(data) != u32::from_le_bytes(*sum) {
        return Err(Error::Corrupt("crc32c checksum mismatch".into()));
    }
    Ok(data)
}
