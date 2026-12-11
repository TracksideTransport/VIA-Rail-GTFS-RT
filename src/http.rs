//! The HTTP API: readiness and read-only access to stored generations.
//!
//! Invariant: every response is computed from one `Store::current()` read or from a generation id
//! in the request, and never echoes the request path or any store error text. A request-supplied
//! id only reaches the filesystem through [`Store::read`], which rejects anything that is not
//! `digits-digits`. `/v1/current/*` takes the generation id once and serves that generation's
//! bytes, so `X-Generation-Id` always names the bytes in the body.
//!
//! No CORS headers are sent: the feeds are fetched server-side by consumers, not by browsers.
//! Store errors are mapped to generic statuses; nothing is logged because the crate has no
//! logging dependency yet.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use jiff::Timestamp;

use crate::store::{CurrentInfo, FileKind, GenerationId, Store, StoreError};

/// A source of "now", injectable so tests control time.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// The wall clock.
#[must_use]
pub fn system_clock() -> Clock {
    Arc::new(Timestamp::now)
}

const ATTRIBUTION: &str = "Contains information licensed under the Open Government Licence - Canada v2.0 (VIA Rail Canada)";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

#[derive(Clone)]
struct AppState {
    store: Arc<Store>,
    ready_max_age: Duration,
    now: Clock,
}

/// Builds the router: `GET`/`HEAD` on `/readyz`, `/v1/generations/{id}/{file}` and
/// `/v1/current/{file}`. Other methods get 405 with `Allow: GET, HEAD`; everything else is 404.
///
/// `/readyz` is 200 while the current generation is younger than `ready_max_age`.
pub fn router(store: Arc<Store>, ready_max_age: Duration, now: Clock) -> Router {
    let state = AppState {
        store,
        ready_max_age,
        now,
    };
    Router::new()
        .route("/readyz", get(readyz).fallback(not_allowed))
        .route(
            "/v1/generations/{id}/{file}",
            get(generation_file).fallback(not_allowed),
        )
        .route(
            "/v1/current/{file}",
            get(current_file).fallback(not_allowed),
        )
        .fallback(|| async { not_found() })
        .with_state(state)
}

fn plain(status: StatusCode, body: &'static str) -> Response {
    (
        status,
        [(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

fn not_found() -> Response {
    plain(StatusCode::NOT_FOUND, "not found\n")
}

async fn not_allowed() -> Response {
    let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
    r.headers_mut()
        .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
    r
}

fn internal() -> Response {
    plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error\n")
}

fn unavailable() -> Response {
    let mut r = plain(StatusCode::SERVICE_UNAVAILABLE, "unavailable\n");
    r.headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from_static("5"));
    r
}

async fn readyz(State(st): State<AppState>) -> Response {
    let (code, status, generation, age) = match st.store.current() {
        None => (StatusCode::SERVICE_UNAVAILABLE, "starting", None, None),
        Some(cur) => {
            // A `created_at` in the future counts as age 0.
            let age_ns = (st.now)()
                .as_nanosecond()
                .saturating_sub(cur.created_at.as_nanosecond())
                .max(0);
            let limit_ns = i128::try_from(st.ready_max_age.as_nanos()).unwrap_or(i128::MAX);
            let age_s = u64::try_from(age_ns / 1_000_000_000).unwrap_or(u64::MAX);
            if age_ns < limit_ns {
                (StatusCode::OK, "ready", Some(cur.id), Some(age_s))
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "stale",
                    Some(cur.id),
                    Some(age_s),
                )
            }
        }
    };
    let body = serde_json::json!({
        "status": status,
        "generation": generation.map(|g| g.0),
        "age_seconds": age,
    })
    .to_string();
    (
        code,
        [
            (CONTENT_TYPE, HeaderValue::from_static("application/json")),
            (CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

fn parse_kind(name: &str) -> Option<FileKind> {
    FileKind::ALL.into_iter().find(|k| k.file_name() == name)
}

fn content_type(kind: FileKind) -> &'static str {
    match kind {
        FileKind::StaticZip => "application/zip",
        _ => "application/x-protobuf",
    }
}

fn etag(id: &GenerationId, kind: FileKind) -> String {
    format!("\"{}-{}\"", id.0, kind.file_name())
}

/// True when an `If-None-Match` header matches `etag` (exact, weak-compared, or `*`).
fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == etag)
}

/// Builds a 200 (or 304) response with the headers common to both route families.
fn file_response(
    req_headers: &HeaderMap,
    id: &GenerationId,
    kind: FileKind,
    cache_control: &'static str,
    with_generation_header: bool,
    bytes: Vec<u8>,
) -> Response {
    let tag = etag(id, kind);
    // Ids are `digits-digits` and file names are fixed, so these are always valid values.
    let (Ok(tag_v), Ok(id_v)) = (HeaderValue::from_str(&tag), HeaderValue::from_str(&id.0)) else {
        return internal();
    };
    let mut h = HeaderMap::new();
    h.insert(CONTENT_TYPE, HeaderValue::from_static(content_type(kind)));
    h.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    h.insert(
        HeaderName::from_static("x-data-attribution"),
        HeaderValue::from_static(ATTRIBUTION),
    );
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    h.insert(ETAG, tag_v);
    if with_generation_header {
        h.insert(HeaderName::from_static("x-generation-id"), id_v);
    }
    if not_modified(req_headers, &tag) {
        (StatusCode::NOT_MODIFIED, h).into_response()
    } else {
        (StatusCode::OK, h, bytes).into_response()
    }
}

async fn generation_file(
    State(st): State<AppState>,
    params: Result<Path<(String, String)>, PathRejection>,
    headers: HeaderMap,
) -> Response {
    // Undecodable parameters (bad UTF-8 or percent escapes) get the same 404 as unknown ones.
    let Ok(Path((id, file))) = params else {
        return not_found();
    };
    let Some(kind) = parse_kind(&file) else {
        return not_found();
    };
    let id = GenerationId(id);
    let store = st.store;
    let read_id = id.clone();
    match tokio::task::spawn_blocking(move || store.read(&read_id, kind)).await {
        Ok(Ok(bytes)) => file_response(&headers, &id, kind, IMMUTABLE, false, bytes),
        Ok(Err(StoreError::InvalidId(_) | StoreError::NotFound(_))) => not_found(),
        Ok(Err(StoreError::Io { .. })) | Err(_) => internal(),
    }
}

/// Why [`read_current_with`] found nothing to serve.
#[derive(Debug)]
pub enum CurrentError {
    /// No current generation, or it was pruned twice in a row.
    Unavailable,
    /// A store failure other than a pruned generation.
    Store(StoreError),
}

/// Reads the current generation's file: takes the id once, and if that generation was pruned
/// before the read, re-reads the current id once and retries once.
///
/// # Errors
///
/// [`CurrentError::Unavailable`] if there is no current generation or the retry also hit a pruned
/// generation; [`CurrentError::Store`] for any other store error.
pub fn read_current_with<C, R>(current: C, read: R) -> Result<(CurrentInfo, Vec<u8>), CurrentError>
where
    C: Fn() -> Option<CurrentInfo>,
    R: Fn(&GenerationId) -> Result<Vec<u8>, StoreError>,
{
    for _ in 0..2 {
        let info = current().ok_or(CurrentError::Unavailable)?;
        match read(&info.id) {
            Ok(bytes) => return Ok((info, bytes)),
            Err(StoreError::NotFound(_)) => {}
            Err(e) => return Err(CurrentError::Store(e)),
        }
    }
    Err(CurrentError::Unavailable)
}

async fn current_file(
    State(st): State<AppState>,
    params: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
) -> Response {
    let Ok(Path(file)) = params else {
        return not_found();
    };
    let Some(kind) = parse_kind(&file) else {
        return not_found();
    };
    let store = st.store;
    let joined = tokio::task::spawn_blocking(move || {
        read_current_with(|| store.current(), |id| store.read(id, kind))
    })
    .await;
    match joined {
        Ok(Ok((info, bytes))) => file_response(&headers, &info.id, kind, "no-cache", true, bytes),
        Ok(Err(CurrentError::Unavailable)) => unavailable(),
        Ok(Err(CurrentError::Store(_))) | Err(_) => internal(),
    }
}
