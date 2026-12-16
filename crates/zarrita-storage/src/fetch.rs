use crate::{AbsolutePath, Bytes, RangeQuery, Readable, Result, StoreError};
use reqwest::{Client, StatusCode, header};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use url::Url;

/// Read-only HTTP store. Port of `@zarrita/storage/fetch`.
///
/// 404 maps to `Ok(None)`, 200/206 to bytes, anything else to an error.
/// Uses `Range: bytes=-N` for suffix reads by default, falling back to
/// `HEAD` + `GET` if the server rejects suffix ranges (400/416/501).
#[derive(Debug, Clone)]
pub struct FetchStore {
    base: Url,
    client: Client,
    use_suffix_request: Arc<AtomicBool>,
    auto_fallback: bool,
}

impl FetchStore {
    pub fn new(url: &str) -> Result<Self> {
        Self::with_client(url, Client::new())
    }

    pub fn with_client(url: &str, client: Client) -> Result<Self> {
        let mut base =
            Url::parse(&crate::resolve_uri(url)).map_err(|e| StoreError::Other(e.to_string()))?;
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        Ok(Self {
            base,
            client,
            use_suffix_request: Arc::new(AtomicBool::new(true)),
            auto_fallback: true,
        })
    }

    /// Send `Range: bytes=-N` for suffix requests instead of a HEAD + range request.
    pub fn use_suffix_request(mut self, yes: bool) -> Self {
        self.use_suffix_request = Arc::new(AtomicBool::new(yes));
        self.auto_fallback = false;
        self
    }

    fn resolve(&self, key: &AbsolutePath) -> Result<Url> {
        let mut u = self
            .base
            .join(key.strip_prefix())
            .map_err(|e| StoreError::Other(e.to_string()))?;
        u.set_query(self.base.query());
        Ok(u)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Option<Bytes>> {
        Ok(self.send_status(req).await?.1)
    }

    async fn send_status(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<(StatusCode, Option<Bytes>)> {
        let resp = req
            .send()
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok((StatusCode::NOT_FOUND, None)),
            s @ (StatusCode::OK | StatusCode::PARTIAL_CONTENT) => Ok((
                s,
                Some(
                    resp.bytes()
                        .await
                        .map_err(|e| StoreError::Other(e.to_string()))?,
                ),
            )),
            s => Err(StoreError::HttpStatus(s.as_u16())),
        }
    }
}

/// Slice trailing `suffix_length` bytes when a server responds with 200 OK
/// (full object) to a suffix range request.
fn slice_suffix(bytes: Option<Bytes>, suffix_length: u64) -> Option<Bytes> {
    bytes.map(|b| {
        let keep = usize::try_from(suffix_length).unwrap_or(usize::MAX);
        if b.len() > keep {
            // Copy, so a cached shard index does not pin the whole response body.
            Bytes::copy_from_slice(&b[b.len() - keep..])
        } else {
            b
        }
    })
}

impl Readable for FetchStore {
    async fn get(&self, key: &AbsolutePath) -> Result<Option<Bytes>> {
        self.send(self.client.get(self.resolve(key)?)).await
    }

    async fn get_range(&self, key: &AbsolutePath, range: RangeQuery) -> Result<Option<Bytes>> {
        let url = self.resolve(key)?;
        match range {
            RangeQuery::Range { offset, length } => {
                if length == 0 {
                    return self.head_empty(&url).await;
                }
                let end = offset
                    .checked_add(length - 1)
                    .ok_or_else(|| StoreError::Other("range overflow".into()))?;
                self.send(
                    self.client
                        .get(url)
                        .header(header::RANGE, format!("bytes={offset}-{end}")),
                )
                .await
            }
            RangeQuery::Suffix { suffix_length } => {
                if suffix_length == 0 {
                    return self.head_empty(&url).await;
                }
                if self.use_suffix_request.load(Ordering::Relaxed) {
                    let res = self
                        .send_status(
                            self.client
                                .get(url.clone())
                                .header(header::RANGE, format!("bytes=-{suffix_length}")),
                        )
                        .await
                        .and_then(|(status, bytes)| {
                            // A 206 longer than N is not a suffix: Vite's sirv reads
                            // `bytes=-N` as `bytes=0-N` and sends the first N+1 bytes.
                            let oversized = bytes
                                .as_ref()
                                .is_some_and(|b| b.len() as u64 > suffix_length);
                            if status == StatusCode::PARTIAL_CONTENT && oversized {
                                Err(StoreError::HttpStatus(416))
                            } else {
                                Ok(bytes)
                            }
                        });
                    match res {
                        Ok(bytes) => Ok(slice_suffix(bytes, suffix_length)),
                        Err(StoreError::HttpStatus(400 | 416 | 501)) if self.auto_fallback => {
                            let bytes = self.head_suffix_get(&url, suffix_length).await?;
                            self.use_suffix_request.store(false, Ordering::Relaxed);
                            Ok(bytes)
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    self.head_suffix_get(&url, suffix_length).await
                }
            }
        }
    }
}

impl FetchStore {
    /// Zero-length read: still report a missing key as `None`.
    async fn head_empty(&self, url: &Url) -> Result<Option<Bytes>> {
        let head = self
            .client
            .head(url.clone())
            .send()
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        match head.status() {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => Ok(Some(Bytes::new())),
            s => Err(StoreError::HttpStatus(s.as_u16())),
        }
    }

    async fn head_suffix_get(&self, url: &Url, suffix_length: u64) -> Result<Option<Bytes>> {
        let head = self
            .client
            .head(url.clone())
            .send()
            .await
            .map_err(|e| StoreError::Other(e.to_string()))?;
        if head.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !head.status().is_success() {
            return Err(StoreError::HttpStatus(head.status().as_u16()));
        }
        let len = head
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .ok_or_else(|| StoreError::Other("missing Content-Length".into()))?;
        if len == 0 {
            return Ok(Some(Bytes::new()));
        }
        let start = len.saturating_sub(suffix_length);
        let bytes = self
            .send(
                self.client
                    .get(url.clone())
                    .header(header::RANGE, format!("bytes={}-{}", start, len - 1)),
            )
            .await?;
        Ok(slice_suffix(bytes, suffix_length))
    }
}
