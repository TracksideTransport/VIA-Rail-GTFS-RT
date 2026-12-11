//! HTTP fetches of the two VIA Rail endpoints.
//!
//! Invariant: a fetch either returns a complete 2xx body no larger than its cap, a "not
//! modified" answer to a conditional request, or a [`FetchError`]; it never buffers more than
//! the cap plus one chunk. Redirects are followed at most [`MAX_REDIRECTS`] times and only within
//! the origin (scheme, host and port) of the request. Errors carry fixed reasons and a status
//! code at most, never a URL, header or body.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{ETAG, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use reqwest::{Client, Response, StatusCode, redirect};
use url::Url;

/// Largest tracker response accepted, in bytes.
pub const TRACKER_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// Largest static GTFS zip accepted, in bytes.
pub const STATIC_BODY_LIMIT: usize = 32 * 1024 * 1024;
/// Most redirects followed for one request.
pub const MAX_REDIRECTS: usize = 3;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer validators are not kept: they are opaque, and a sane server sends short ones.
const MAX_VALIDATOR_LEN: usize = 256;

/// Why a fetch failed. The reasons are fixed strings: no URL, header or body is ever included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The HTTP client could not be built (TLS setup).
    Client,
    /// Connecting or the whole request took too long.
    Timeout,
    /// The connection could not be established.
    Connect,
    /// A redirect could not be followed.
    Redirect,
    /// The response status is not 2xx (a refused redirect shows up as its 3xx status).
    Status(u16),
    /// The body is larger than the cap.
    TooLarge {
        /// The cap in bytes.
        limit: usize,
    },
    /// The body could not be read to the end.
    Body,
    /// Any other request failure.
    Request,
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client => f.write_str("cannot build the HTTP client"),
            Self::Timeout => f.write_str("request timed out"),
            Self::Connect => f.write_str("cannot connect"),
            Self::Redirect => f.write_str("redirect not followed"),
            Self::Status(code) => write!(f, "HTTP status {code}"),
            Self::TooLarge { limit } => write!(f, "response body is larger than {limit} bytes"),
            Self::Body => f.write_str("cannot read the response body"),
            Self::Request => f.write_str("request failed"),
        }
    }
}

impl std::error::Error for FetchError {}

/// Maps a client error to a fixed reason; the client's own text can name the URL.
fn classify(e: &reqwest::Error) -> FetchError {
    if e.is_timeout() {
        FetchError::Timeout
    } else if e.is_connect() {
        FetchError::Connect
    } else if e.is_redirect() {
        FetchError::Redirect
    } else if e.is_body() || e.is_decode() {
        FetchError::Body
    } else {
        FetchError::Request
    }
}

/// HTTP validators from a previous static response, sent back as `If-None-Match` and
/// `If-Modified-Since`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    /// The `ETag` response header.
    pub etag: Option<String>,
    /// The `Last-Modified` response header.
    pub last_modified: Option<String>,
}

/// The answer to a conditional static request.
#[derive(Debug)]
pub enum StaticResponse {
    /// HTTP 304: the server's copy has not changed.
    NotModified,
    /// A full body.
    Body {
        /// The zip bytes.
        bytes: Vec<u8>,
        /// The validators that came with it.
        validators: Validators,
    },
}

/// The HTTP client: generic `User-Agent`, 10 s connect and 30 s total timeouts, same-origin
/// redirects only.
#[derive(Debug, Clone)]
pub struct Fetcher {
    client: Client,
}

impl Fetcher {
    /// Builds the client. TLS uses rustls with the `ring` provider and the compiled-in Mozilla
    /// roots, so it does not depend on the host's certificate store.
    ///
    /// # Errors
    ///
    /// Returns [`FetchError::Client`] if TLS or the client cannot be set up.
    pub fn new(user_agent: &str) -> Result<Fetcher, FetchError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| FetchError::Client)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];

        let client = Client::builder()
            .user_agent(user_agent)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(redirect::Policy::custom(same_origin_redirects))
            .tls_backend_preconfigured(tls)
            .build()
            .map_err(|_| FetchError::Client)?;
        Ok(Fetcher { client })
    }

    /// Fetches the tracker JSON (one request).
    ///
    /// # Errors
    ///
    /// Returns a [`FetchError`] for a transport failure, a non-2xx status, or a body over
    /// [`TRACKER_BODY_LIMIT`].
    pub async fn tracker(&self, url: &Url) -> Result<Vec<u8>, FetchError> {
        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| classify(&e))?;
        let response = success(response)?;
        read_capped(response, TRACKER_BODY_LIMIT).await
    }

    /// Fetches the static zip, conditionally on `validators`.
    ///
    /// # Errors
    ///
    /// Returns a [`FetchError`] for a transport failure, a status other than 2xx or 304, or a
    /// body over [`STATIC_BODY_LIMIT`].
    pub async fn static_zip(
        &self,
        url: &Url,
        validators: &Validators,
    ) -> Result<StaticResponse, FetchError> {
        let mut request = self.client.get(url.clone());
        if let Some(v) = validators.etag.as_deref().and_then(header_value) {
            request = request.header(IF_NONE_MATCH, v);
        }
        if let Some(v) = validators.last_modified.as_deref().and_then(header_value) {
            request = request.header(IF_MODIFIED_SINCE, v);
        }
        let response = request.send().await.map_err(|e| classify(&e))?;
        if response.status() == StatusCode::NOT_MODIFIED {
            return Ok(StaticResponse::NotModified);
        }
        let response = success(response)?;
        let validators = Validators {
            etag: validator(&response, ETAG),
            last_modified: validator(&response, LAST_MODIFIED),
        };
        let bytes = read_capped(response, STATIC_BODY_LIMIT).await?;
        Ok(StaticResponse::Body { bytes, validators })
    }
}

/// Follows a redirect only within the first request's origin, at most [`MAX_REDIRECTS`] times.
/// A refused redirect stops, so the caller sees the 3xx status.
fn same_origin_redirects(attempt: redirect::Attempt<'_>) -> redirect::Action {
    let Some(first) = attempt.previous().first() else {
        return attempt.stop();
    };
    if attempt.previous().len() > MAX_REDIRECTS || attempt.url().origin() != first.origin() {
        attempt.stop()
    } else {
        attempt.follow()
    }
}

fn success(response: Response) -> Result<Response, FetchError> {
    let status = response.status();
    if status.is_success() {
        Ok(response)
    } else {
        Err(FetchError::Status(status.as_u16()))
    }
}

fn header_value(s: &str) -> Option<HeaderValue> {
    HeaderValue::from_str(s).ok()
}

fn validator(response: &Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= MAX_VALIDATOR_LEN)
        .map(str::to_owned)
}

/// Reads the body chunk by chunk, failing as soon as it exceeds `limit`.
async fn read_capped(mut response: Response, limit: usize) -> Result<Vec<u8>, FetchError> {
    let too_large = FetchError::TooLarge { limit };
    let declared = response.content_length();
    if declared.is_some_and(|n| usize::try_from(n).map_or(true, |n| n > limit)) {
        return Err(too_large);
    }
    let initial = declared
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
        .min(limit);
    let mut body = Vec::with_capacity(initial);
    while let Some(chunk) = response.chunk().await.map_err(|e| classify(&e))? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(too_large);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
