//! HTTP client for talking to a peer's [`filink_server`] endpoint.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::try_unfold;
use futures_util::StreamExt;
use filink_protocol::{
    BrowseRequest, BrowseResponse, DeleteRequest, DeviceInfo, FileEntry, MkdirRequest,
    RenameRequest, UploadResult, API_PREFIX,
};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Progress callback: `(done, total)`. Must be cheap and non-blocking.
pub type ProgressFn = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// How long a transfer may go without receiving a single byte before it is
/// considered dead. Without this a silently dropped link leaves the UI stuck
/// on a progress bar forever, with the invoke never resolving.
const STALL_TIMEOUT: Duration = Duration::from_secs(45);

/// Upper bound for a non-streaming request (`/info`, `/browse`, `/stat`,
/// `/mkdir`, `/rename`, `/delete`). Without it a peer that accepts the TCP
/// connection but never answers hangs the calling UI command or transfer
/// forever. Streaming transfers use [`STALL_TIMEOUT`] instead.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);

/// Cooperative cancellation flag for an in-flight transfer. Clones share one
/// token; a default (`Cancel::default()`) value is never cancelled, so
/// callers that do not care about cancellation can ignore it.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Option<tokio_util::sync::CancellationToken>);

impl Cancel {
    /// A fresh, not-yet-cancelled token.
    pub fn new() -> Self {
        Self(Some(tokio_util::sync::CancellationToken::new()))
    }

    /// Ask the transfer to stop at its next cancellation point (or wake it
    /// out of a blocking read / connect immediately).
    pub fn cancel(&self) {
        if let Some(token) = &self.0 {
            token.cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    }

    /// Resolves once [`Cancel::cancel`] is called; pending forever for a
    /// default token, which can never be cancelled.
    pub async fn cancelled(&self) {
        match &self.0 {
            Some(token) => token.cancelled().await,
            None => std::future::pending().await,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("peer stopped sending data")]
    Stalled,
    #[error("transfer cancelled")]
    Cancelled,
    /// The peer did not honour a `Range` request (answered 200 instead of 206,
    /// or with a different start offset): the caller must restart from byte 0.
    #[error("peer does not support resuming at this offset")]
    RangeNotSupported,
    #[error("peer returned {status}: {message}")]
    Api {
        status: StatusCode,
        message: String,
    },
}

/// A client bound to one peer address.
#[derive(Clone)]
pub struct PeerClient {
    base: String,
    http: reqwest::Client,
}

impl PeerClient {
    pub fn new(addr: IpAddr, port: u16) -> Self {
        let base = format!("http://{}", SocketAddr::new(addr, port));
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            // Peers are addressed directly on the LAN; a corporate HTTP proxy
            // from the environment must never intercept these requests.
            .no_proxy()
            .user_agent(concat!("filink/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { base, http }
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    fn url(&self, route: &str) -> String {
        format!("{}{}{}", self.base, API_PREFIX, route)
    }

    pub async fn info(&self) -> Result<DeviceInfo, ClientError> {
        let response = self
            .http
            .get(self.url("/info"))
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await?;
        into_json(response).await
    }

    /// Announce ourselves to the peer; it answers with its own info.
    pub async fn register(&self, me: &DeviceInfo) -> Result<DeviceInfo, ClientError> {
        let response = self
            .http
            .post(self.url("/register"))
            .json(me)
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await?;
        into_json(response).await
    }

    pub async fn browse(
        &self,
        path: &str,
        offset: u64,
        limit: u32,
    ) -> Result<BrowseResponse, ClientError> {
        let request = BrowseRequest {
            path: path.to_string(),
            offset,
            limit,
        };
        let response = self
            .http
            .post(self.url("/browse"))
            .json(&request)
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await?;
        into_json(response).await
    }

    pub async fn metadata(&self, path: &str) -> Result<FileEntry, ClientError> {
        let response = self
            .http
            .get(self.url("/stat"))
            .query(&[("path", path)])
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await?;
        into_json(response).await
    }

    pub async fn create_dir(&self, path: &str) -> Result<(), ClientError> {
        let response = self
            .http
            .post(self.url("/mkdir"))
            .json(&MkdirRequest {
                path: path.to_string(),
            })
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await?;
        ensure_ok(response).await?;
        Ok(())
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<(), ClientError> {
        let response = self
            .http
            .post(self.url("/rename"))
            .json(&RenameRequest {
                from: from.to_string(),
                to: to.to_string(),
            })
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await?;
        ensure_ok(response).await?;
        Ok(())
    }

    pub async fn delete(&self, path: &str) -> Result<(), ClientError> {
        let response = self
            .http
            .post(self.url("/delete"))
            .json(&DeleteRequest {
                path: path.to_string(),
            })
            .timeout(CONTROL_TIMEOUT)
            .send()
            .await?;
        ensure_ok(response).await?;
        Ok(())
    }

    /// Stream a remote file into `dest`.
    pub async fn download(
        &self,
        remote_path: &str,
        dest: &Path,
        progress: Option<ProgressFn>,
    ) -> Result<u64, ClientError> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::fs::File::create(dest).await?;
        self.download_to(remote_path, file, progress).await
    }

    /// Stream a remote file into any async writer. The core uses this to copy
    /// into a [`filink_vfs::Vfs`] instead of a raw path.
    pub async fn download_to<W>(
        &self,
        remote_path: &str,
        writer: W,
        progress: Option<ProgressFn>,
    ) -> Result<u64, ClientError>
    where
        W: tokio::io::AsyncWrite + Send + Unpin,
    {
        self.download_to_cancellable(remote_path, writer, progress, &Cancel::default())
            .await
    }

    /// [`PeerClient::download_to`] with cooperative cancellation. Cancelling
    /// the token while waiting for the peer or the next chunk wakes the
    /// transfer immediately with [`ClientError::Cancelled`].
    pub async fn download_to_cancellable<W>(
        &self,
        remote_path: &str,
        writer: W,
        progress: Option<ProgressFn>,
        cancel: &Cancel,
    ) -> Result<u64, ClientError>
    where
        W: tokio::io::AsyncWrite + Send + Unpin,
    {
        self.download_to_range(remote_path, writer, 0, None, progress, cancel)
            .await
    }

    /// Download into `writer`, starting at byte `start` of the remote file.
    ///
    /// With `start > 0` the request carries `Range: bytes=start-` and the
    /// peer must answer `206 Partial Content` for the same offset; if it
    /// ignores the range (200) or answers a different range, nothing is
    /// written and [`ClientError::RangeNotSupported`] is returned so the
    /// caller can truncate and restart from zero. `total` is the full file
    /// size when known (used for progress when the peer omits the total in
    /// `Content-Range`).
    ///
    /// Returns the number of bytes written by this call.
    pub async fn download_to_range<W>(
        &self,
        remote_path: &str,
        mut writer: W,
        start: u64,
        total: Option<u64>,
        progress: Option<ProgressFn>,
        cancel: &Cancel,
    ) -> Result<u64, ClientError>
    where
        W: tokio::io::AsyncWrite + Send + Unpin,
    {
        if cancel.is_cancelled() {
            return Err(ClientError::Cancelled);
        }
        let mut request = self.http.get(self.url("/download")).query(&[("path", remote_path)]);
        if start > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={start}-"));
        }
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ClientError::Cancelled),
            response = request.send() => response?,
        };
        // A peer that cannot satisfy the range answers 416; restart from zero.
        if start > 0 && response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            return Err(ClientError::RangeNotSupported);
        }
        let response = ensure_ok(response).await?;

        let mut total = total;
        if start > 0 {
            if response.status() != StatusCode::PARTIAL_CONTENT {
                return Err(ClientError::RangeNotSupported);
            }
            let header = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range);
            match header {
                Some((first, Some(full))) if first == start => total = Some(full),
                Some((first, None)) if first == start => {}
                _ => return Err(ClientError::RangeNotSupported),
            }
            if total.is_none() {
                total = response.content_length().map(|len| start + len);
            }
        } else if total.is_none() {
            total = response.content_length();
        }
        let total = total.unwrap_or(0);

        let mut stream = response.bytes_stream();
        let mut done = start;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ClientError::Cancelled),
                next = tokio::time::timeout(STALL_TIMEOUT, stream.next()) => match next {
                    Ok(next) => next,
                    Err(_) => return Err(ClientError::Stalled),
                },
            };
            let Some(chunk) = next else { break };
            let chunk = chunk?;
            writer.write_all(&chunk).await?;
            done += chunk.len() as u64;
            if let Some(cb) = &progress {
                cb(done, total);
            }
        }
        writer.flush().await?;
        Ok(done - start)
    }

    /// Stream a local file to `remote_path`. Returns the number of bytes sent.
    pub async fn upload(
        &self,
        local: &Path,
        remote_path: &str,
        progress: Option<ProgressFn>,
    ) -> Result<u64, ClientError> {
        let file = tokio::fs::File::open(local).await?;
        let total = file.metadata().await?.len();
        self.upload_reader(file, total, remote_path, progress).await
    }

    /// Stream any async reader to `remote_path`. This is what the core uses so
    /// the source can be any [`filink_vfs::Vfs`] backend, not just a local path.
    pub async fn upload_reader<R>(
        &self,
        reader: R,
        size: u64,
        remote_path: &str,
        progress: Option<ProgressFn>,
    ) -> Result<u64, ClientError>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        self.upload_reader_cancellable(reader, size, remote_path, progress, &Cancel::default())
            .await
    }

    /// [`PeerClient::upload_reader`] with cooperative cancellation: the body
    /// stream stops at a chunk boundary and the in-flight request is dropped.
    pub async fn upload_reader_cancellable<R>(
        &self,
        reader: R,
        size: u64,
        remote_path: &str,
        progress: Option<ProgressFn>,
        cancel: &Cancel,
    ) -> Result<u64, ClientError>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        self.upload_reader_cancellable_from(reader, size, remote_path, 0, progress, cancel)
            .await
    }

    /// [`PeerClient::upload_reader_cancellable`] that resumes an interrupted
    /// upload: the reader must already be positioned at byte `offset`, the
    /// request carries `?offset=<offset>` and the peer appends from there
    /// into the existing remote file. `size` is the full file size (progress
    /// is reported as `offset + bytes sent` out of `size`).
    pub async fn upload_reader_cancellable_from<R>(
        &self,
        reader: R,
        size: u64,
        remote_path: &str,
        offset: u64,
        progress: Option<ProgressFn>,
        cancel: &Cancel,
    ) -> Result<u64, ClientError>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        if cancel.is_cancelled() {
            return Err(ClientError::Cancelled);
        }
        let total = size;

        let stream_cancel = cancel.clone();
        let stream = try_unfold((reader, offset), move |(mut reader, sent)| {
            let progress = progress.clone();
            let cancel = stream_cancel.clone();
            async move {
                if cancel.is_cancelled() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "transfer cancelled",
                    ));
                }
                let mut buffer = vec![0u8; 64 * 1024];
                let read = reader.read(&mut buffer).await?;
                if read == 0 {
                    return Ok::<_, std::io::Error>(None);
                }
                buffer.truncate(read);
                let sent = sent + read as u64;
                if let Some(cb) = &progress {
                    cb(sent, total);
                }
                Ok(Some((Bytes::from(buffer), (reader, sent))))
            }
        });

        let mut request = self.http.put(self.url("/upload")).query(&[("path", remote_path)]);
        if offset > 0 {
            request = request.query(&[("offset", offset)]);
        }
        let request = request.body(reqwest::Body::wrap_stream(stream)).send();
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ClientError::Cancelled),
            response = request => response?,
        };
        let result: UploadResult = into_json(response).await?;
        Ok(result.written)
    }
}

/// `Content-Range: bytes <first>-<last>/<total|*>` → `(first, total)`.
fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let spec = value.trim().strip_prefix("bytes ")?;
    let (range, total) = spec.split_once('/')?;
    let (first, _last) = range.split_once('-')?;
    let first: u64 = first.trim().parse().ok()?;
    let total = match total.trim() {
        "*" => None,
        number => Some(number.parse().ok()?),
    };
    Some((first, total))
}

async fn ensure_ok(response: reqwest::Response) -> Result<reqwest::Response, ClientError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let message = response.text().await.unwrap_or_default();
    Err(ClientError::Api { status, message })
}

async fn into_json<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, ClientError> {
    let response = ensure_ok(response).await?;
    Ok(response.json::<T>().await?)
}
