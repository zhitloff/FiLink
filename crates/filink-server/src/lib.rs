//! HTTP peer server.
//!
//! Serves the browse/download/upload API backed by a [`filink_vfs::Vfs`].
//!
//! This build speaks plain HTTP on the LAN; TLS with a self-signed
//! certificate and fingerprint pinning is the next milestone (see README).

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use filink_protocol::{
    content_type_of, file_name_of, ApiErrorBody, BrowseRequest, BrowseResponse, DeleteRequest,
    DeviceInfo, EntryKind, FileEntry, MkdirRequest, RenameRequest, UploadResult,
};
use filink_vfs::{Vfs, VfsError};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::io::ReaderStream;
use tower_http::trace::TraceLayer;

use filink_protocol::API_PREFIX;

#[derive(Clone)]
struct Service {
    vfs: Arc<dyn Vfs>,
    info: DeviceInfo,
}

/// A running peer server.
pub struct Server {
    pub info: DeviceInfo,
    pub addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    /// Start the server, trying the preferred port and the next few ones if
    /// it is busy.
    pub async fn start(
        vfs: Arc<dyn Vfs>,
        info: DeviceInfo,
        preferred_port: u16,
    ) -> io::Result<Self> {
        Self::start_on(vfs, info, preferred_port, Ipv4Addr::UNSPECIFIED).await
    }

    /// Like [`Server::start`] but with an explicit bind address (used by
    /// tests to stay on loopback and avoid firewall prompts).
    pub async fn start_on(
        vfs: Arc<dyn Vfs>,
        mut info: DeviceInfo,
        preferred_port: u16,
        bind_ip: Ipv4Addr,
    ) -> io::Result<Self> {
        let listener = bind(bind_ip, preferred_port).await?;
        let addr = listener.local_addr()?;
        info.port = addr.port();

        let service = Service {
            vfs,
            info: info.clone(),
        };
        let router = router(service);

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let result = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
            if let Err(err) = result {
                tracing::error!(%err, "peer server stopped with an error");
            }
        });

        tracing::info!(%addr, alias = %info.alias, "peer server listening");
        Ok(Self {
            info,
            addr,
            shutdown: Some(shutdown_tx),
            task,
        })
    }

    /// Stop accepting new connections. In-flight transfers are aborted.
    pub async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
    }
}

async fn bind(ip: Ipv4Addr, preferred_port: u16) -> io::Result<TcpListener> {
    let mut last_error = None;
    for offset in 0..10u16 {
        let port = preferred_port.saturating_add(offset);
        let addr = SocketAddr::from((ip, port));
        match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(err) => {
                tracing::debug!(%addr, %err, "port is busy, trying the next one");
                last_error = Some(err);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no free port")))
}

fn router(service: Service) -> Router {
    Router::new()
        .route("/", get(root))
        .route(&format!("{API_PREFIX}/info"), get(info))
        .route(&format!("{API_PREFIX}/register"), post(register))
        .route(&format!("{API_PREFIX}/browse"), post(browse))
        .route(&format!("{API_PREFIX}/stat"), get(stat))
        .route(&format!("{API_PREFIX}/download"), get(download))
        .route(&format!("{API_PREFIX}/upload"), put(upload))
        .route(&format!("{API_PREFIX}/mkdir"), post(mkdir))
        .route(&format!("{API_PREFIX}/rename"), post(rename))
        .route(&format!("{API_PREFIX}/delete"), post(delete))
        .layer(TraceLayer::new_for_http())
        .with_state(service)
}

async fn root() -> &'static str {
    "FiLink peer endpoint. See /api/nfc/v1/info.\n"
}

async fn info(State(service): State<Service>) -> Json<DeviceInfo> {
    Json(service.info)
}

async fn register(State(service): State<Service>) -> Json<DeviceInfo> {
    Json(service.info)
}

async fn browse(
    State(service): State<Service>,
    Json(request): Json<BrowseRequest>,
) -> Result<Json<BrowseResponse>, ApiError> {
    let response = service
        .vfs
        .browse(&request.path, request.offset, request.limit)
        .await?;
    Ok(Json(response))
}

#[derive(Debug, Deserialize)]
struct PathQuery {
    path: String,
    #[serde(default)]
    offset: u64,
}

async fn stat(
    State(service): State<Service>,
    Query(query): Query<PathQuery>,
) -> Result<Json<FileEntry>, ApiError> {
    Ok(Json(service.vfs.metadata(&query.path).await?))
}

async fn download(
    State(service): State<Service>,
    Query(query): Query<PathQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let entry = service.vfs.metadata(&query.path).await?;
    if entry.kind == EntryKind::Directory {
        return Err(ApiError::bad_request("path is a directory"));
    }

    let size = entry.size;
    let range = parse_range(&headers, size);
    let (start, end, partial) = match range {
        ParsedRange::Bounds(start, end) => (start, end, true),
        ParsedRange::Unsatisfiable => {
            return Err(ApiError::range_not_satisfiable(size));
        }
        ParsedRange::None => (0, size.saturating_sub(1), false),
    };
    let length = if size == 0 { 0 } else { end - start + 1 };

    let mut file = service.vfs.open_read(&query.path).await?;
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await?;
    }
    let stream = ReaderStream::new(file.take(length));
    let body = Body::from_stream(stream);

    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, content_type_of(&entry.name))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length.to_string());

    if partial {
        builder = builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{size}"),
            );
    }

    builder
        .body(body)
        .map_err(|err| ApiError::internal(err.to_string()))
}

async fn upload(
    State(service): State<Service>,
    Query(query): Query<PathQuery>,
    body: Body,
) -> Result<Json<UploadResult>, ApiError> {
    if query.offset > 0 {
        // A resumed upload must append inside the existing staging part, not
        // seek past its end (which would create zero-filled holes).
        let existing = service.vfs.metadata(&query.path).await?;
        if existing.kind == EntryKind::Directory {
            return Err(ApiError::bad_request("path is a directory"));
        }
        if query.offset > existing.size {
            return Err(ApiError::bad_request(
                "upload offset is beyond the end of the existing file",
            ));
        }
    }
    let mut writer = service.vfs.open_write(&query.path, query.offset).await?;
    let mut stream = body.into_data_stream();
    let mut written = 0u64;
    let mut failure: Option<ApiError> = None;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                failure = Some(ApiError::bad_request(err.to_string()));
                break;
            }
        };
        if let Err(err) = writer.write_all(&chunk).await {
            failure = Some(err.into());
            break;
        }
        written += chunk.len() as u64;
    }
    if failure.is_none()
        && let Err(err) = writer.flush().await
    {
        failure = Some(err.into());
    }
    drop(writer);
    if let Some(err) = failure {
        // An interrupted upload (dropped connection, cancelled transfer) must
        // not leave a half-written *final* file on the peer. Hidden `.filink-*`
        // staging files (and legacy `/.filink-parts/` parts) are kept so the
        // next attempt can resume from them, and a resumed upload
        // (`offset > 0`) appends to an existing file on purpose.
        if query.offset == 0 && !is_staging_path(&query.path) {
            let _ = service.vfs.remove(&query.path).await;
        }
        return Err(err);
    }
    Ok(Json(UploadResult { written }))
}

/// Whether `path` is a resumable transfer part rather than a final file.
/// New uploads stage as a hidden `.filink-*` file next to the destination;
/// the root `/.filink-parts/` prefix is still recognized for older peers.
fn is_staging_path(path: &str) -> bool {
    path.starts_with("/.filink-parts/") || file_name_of(path).starts_with(".filink-")
}

async fn mkdir(
    State(service): State<Service>,
    Json(request): Json<MkdirRequest>,
) -> Result<StatusCode, ApiError> {
    service.vfs.create_dir(&request.path).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rename(
    State(service): State<Service>,
    Json(request): Json<RenameRequest>,
) -> Result<StatusCode, ApiError> {
    service.vfs.rename(&request.from, &request.to).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete(
    State(service): State<Service>,
    Json(request): Json<DeleteRequest>,
) -> Result<StatusCode, ApiError> {
    service.vfs.remove(&request.path).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedRange {
    /// No `Range` header, or a malformed/unsupported one that may be ignored.
    None,
    Bounds(u64, u64),
    Unsatisfiable,
}

/// Parse a single `bytes=` range: `start-end`, `start-` or the suffix form
/// `-last_n`. Follows RFC 9110 closely enough to reject impossible ranges and
/// to treat `bytes=-N` as the last N bytes instead of the first N+1.
fn parse_range(headers: &HeaderMap, size: u64) -> ParsedRange {
    let Some(value) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return ParsedRange::None;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return ParsedRange::None;
    };
    let Some((start_text, end_text)) = spec.split_once('-') else {
        return ParsedRange::None;
    };
    let start_text = start_text.trim();
    let end_text = end_text.trim();

    if start_text.is_empty() {
        // Suffix range: the last N bytes of the representation.
        let Ok(suffix) = end_text.parse::<u64>() else {
            return ParsedRange::None;
        };
        if suffix == 0 || size == 0 {
            return ParsedRange::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix);
        return ParsedRange::Bounds(start, size - 1);
    }

    let Ok(start) = start_text.parse::<u64>() else {
        return ParsedRange::None;
    };
    let end = if end_text.is_empty() {
        size.saturating_sub(1)
    } else {
        match end_text.parse::<u64>() {
            Ok(end) => end,
            Err(_) => return ParsedRange::None,
        }
    };
    if size == 0 || start > end || start >= size {
        return ParsedRange::Unsatisfiable;
    }
    ParsedRange::Bounds(start, end.min(size - 1))
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "bad_request",
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal",
            message: message.into(),
        }
    }

    fn range_not_satisfiable(size: u64) -> Self {
        Self {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            code: "range_not_satisfiable",
            message: format!("requested range is not satisfiable (size {size})"),
        }
    }
}

impl From<VfsError> for ApiError {
    fn from(err: VfsError) -> Self {
        let (status, code) = match &err {
            VfsError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            VfsError::PermissionDenied => (StatusCode::FORBIDDEN, "forbidden"),
            VfsError::NotADirectory => (StatusCode::BAD_REQUEST, "not_a_directory"),
            VfsError::AlreadyExists => (StatusCode::CONFLICT, "already_exists"),
            VfsError::InvalidPath(_) => (StatusCode::BAD_REQUEST, "invalid_path"),
            VfsError::Unsupported(_) => (StatusCode::NOT_IMPLEMENTED, "unsupported"),
            VfsError::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "io"),
        };
        Self {
            status,
            code,
            message: err.to_string(),
        }
    }
}

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        ApiError::internal(err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ApiErrorBody {
            code: self.code.to_string(),
            message: self.message,
        };
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_staging_paths() {
        assert!(is_staging_path("/.filink-up-abc.part"));
        assert!(is_staging_path("/Docs/.filink-up-abc.part"));
        assert!(is_staging_path("/.filink-parts/up-abc.part"));
        assert!(!is_staging_path("/Docs/report.pdf"));
    }

    #[test]
    fn parses_ranges() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_range(&headers, 1000), ParsedRange::None);

        headers.insert(header::RANGE, "bytes=0-99".parse().unwrap());
        assert_eq!(parse_range(&headers, 1000), ParsedRange::Bounds(0, 99));
        assert_eq!(parse_range(&headers, 0), ParsedRange::Unsatisfiable);

        headers.insert(header::RANGE, "bytes=500-".parse().unwrap());
        assert_eq!(parse_range(&headers, 1000), ParsedRange::Bounds(500, 999));

        // Suffix range: the last N bytes.
        headers.insert(header::RANGE, "bytes=-100".parse().unwrap());
        assert_eq!(parse_range(&headers, 1000), ParsedRange::Bounds(900, 999));
        headers.insert(header::RANGE, "bytes=-5000".parse().unwrap());
        assert_eq!(parse_range(&headers, 1000), ParsedRange::Bounds(0, 999));

        // Impossible ranges are answered with 416 by the handler.
        headers.insert(header::RANGE, "bytes=2000-".parse().unwrap());
        assert_eq!(parse_range(&headers, 1000), ParsedRange::Unsatisfiable);
        headers.insert(header::RANGE, "bytes=500-100".parse().unwrap());
        assert_eq!(parse_range(&headers, 1000), ParsedRange::Unsatisfiable);

        headers.insert(header::RANGE, "garbage".parse().unwrap());
        assert_eq!(parse_range(&headers, 1000), ParsedRange::None);
    }
}
