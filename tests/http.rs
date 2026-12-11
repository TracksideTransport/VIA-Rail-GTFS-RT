//! HTTP API tests, driven through `tower::ServiceExt::oneshot` against real stores.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use jiff::Timestamp;
use tempfile::TempDir;
use tower::ServiceExt as _;
use via_rail_gtfs_rt::build::FeedBundle;
use via_rail_gtfs_rt::http::{Clock, router};
use via_rail_gtfs_rt::store::{FileKind, Store};

const ATTRIBUTION: &str = "Contains information licensed under the Open Government Licence - Canada v2.0 (VIA Rail Canada)";
const LIMIT: Duration = Duration::from_secs(300);

fn at(secs: i64) -> Timestamp {
    Timestamp::from_second(secs).unwrap()
}

fn clock(secs: i64) -> Clock {
    Arc::new(move || at(secs))
}

fn bundle(tag: u8) -> FeedBundle {
    FeedBundle {
        trip_updates: vec![tag, 1],
        vehicle_positions: vec![tag, 2],
        alerts: vec![tag, 3],
    }
}

fn setup(keep: usize) -> (TempDir, Arc<Store>) {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(Store::open(dir.path(), keep).unwrap());
    (dir, store)
}

fn app(store: &Arc<Store>, now: i64) -> Router {
    router(Arc::clone(store), LIMIT, clock(now))
}

async fn send(app: &Router, method: Method, uri: &str) -> Response<Body> {
    send_with(app, method, uri, &[]).await
}

async fn send_with(
    app: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> Response<Body> {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn get(app: &Router, uri: &str) -> Response<Body> {
    send(app, Method::GET, uri).await
}

async fn body(r: Response<Body>) -> Vec<u8> {
    axum::body::to_bytes(r.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

fn header<'a>(r: &'a Response<Body>, name: &str) -> &'a str {
    r.headers()
        .get(name)
        .unwrap_or_else(|| panic!("missing {name}"))
        .to_str()
        .unwrap()
}

async fn json(r: Response<Body>) -> serde_json::Value {
    serde_json::from_slice(&body(r).await).unwrap()
}

#[tokio::test]
async fn readyz_503_with_no_generation() {
    let (_d, store) = setup(3);
    let r = get(&app(&store, 1000), "/readyz").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header(&r, "content-type"), "application/json");
    assert_eq!(header(&r, "cache-control"), "no-store");
    let j = json(r).await;
    assert_eq!(j["status"], "starting");
    assert!(j["generation"].is_null());
    assert!(j["age_seconds"].is_null());
}

#[tokio::test]
async fn readyz_200_when_fresh() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let r = get(&app(&store, 1010), "/readyz").await;
    assert_eq!(r.status(), StatusCode::OK);
    let j = json(r).await;
    assert_eq!(j["status"], "ready");
    assert_eq!(j["generation"], id.0);
    assert_eq!(j["age_seconds"], 10);
}

#[tokio::test]
async fn readyz_503_when_older_than_limit() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let r = get(&app(&store, 1400), "/readyz").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let j = json(r).await;
    assert_eq!(j["status"], "stale");
    assert_eq!(j["generation"], id.0);
    assert_eq!(j["age_seconds"], 400);
}

#[tokio::test]
async fn readyz_boundary_is_exclusive() {
    let (_d, store) = setup(3);
    store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    // Age exactly equal to the limit is stale.
    let r = get(&app(&store, 1300), "/readyz").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(r).await["status"], "stale");
    // One nanosecond under is ready.
    let just_under: Clock = Arc::new(|| Timestamp::from_nanosecond(1_300_000_000_000 - 1).unwrap());
    let r = get(&router(Arc::clone(&store), LIMIT, just_under), "/readyz").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(json(r).await["age_seconds"], 299);
}

#[tokio::test]
async fn readyz_future_created_at_is_age_zero() {
    let (_d, store) = setup(3);
    store.promote(b"zip", &bundle(1), at(2000)).unwrap();
    let r = get(&app(&store, 1000), "/readyz").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(json(r).await["age_seconds"], 0);
}

#[tokio::test]
async fn current_file_has_generation_header() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(5), at(1000)).unwrap();
    let r = get(&app(&store, 1000), "/v1/current/trip-updates.pb").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header(&r, "x-generation-id"), id.0);
    assert_eq!(header(&r, "cache-control"), "no-cache");
    assert_eq!(header(&r, "etag"), format!("\"{}-trip-updates.pb\"", id.0));
    assert_eq!(body(r).await, vec![5, 1]);
}

#[tokio::test]
async fn generation_file_served_exact_bytes() {
    let (_d, store) = setup(3);
    let id = store.promote(b"the-zip", &bundle(9), at(1000)).unwrap();
    let app = app(&store, 1000);
    let expect: [(&str, Vec<u8>); 4] = [
        ("static.zip", b"the-zip".to_vec()),
        ("trip-updates.pb", vec![9, 1]),
        ("vehicle-positions.pb", vec![9, 2]),
        ("alerts.pb", vec![9, 3]),
    ];
    for (name, bytes) in expect {
        let r = get(&app, &format!("/v1/generations/{id}/{name}")).await;
        assert_eq!(r.status(), StatusCode::OK, "{name}");
        assert_eq!(header(&r, "content-length"), bytes.len().to_string());
        assert_eq!(
            header(&r, "cache-control"),
            "public, max-age=31536000, immutable"
        );
        assert!(r.headers().get("x-generation-id").is_none());
        assert_eq!(body(r).await, bytes, "{name}");
    }
}

#[tokio::test]
async fn large_file_intact() {
    let (_d, store) = setup(3);
    let big: Vec<u8> = (0..(1usize << 20))
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let id = store.promote(&big, &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    let r = get(&app, &format!("/v1/generations/{id}/static.zip")).await;
    assert_eq!(header(&r, "content-length"), (1usize << 20).to_string());
    assert_eq!(body(r).await, big);
    let r = get(&app, "/v1/current/static.zip").await;
    assert_eq!(body(r).await, big);
}

const NOT_FOUND_BODY: &[u8] = b"not found\n";

/// Asserts the exact constant 404 every unresolvable request gets.
async fn assert_plain_404(r: Response<Body>, what: &str) {
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "{what}");
    assert_eq!(
        header(&r, "content-type"),
        "text/plain; charset=utf-8",
        "{what}"
    );
    assert!(r.headers().get("x-generation-id").is_none(), "{what}");
    assert_eq!(body(r).await, NOT_FOUND_BODY, "{what}");
}

#[tokio::test]
async fn unknown_generation_404() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    let r = get(&app, "/v1/generations/0000000000000000001-000001/alerts.pb").await;
    assert_plain_404(r, "unknown generation").await;
    // Positive control: the same route serves a real generation.
    let r = get(&app, &format!("/v1/generations/{id}/alerts.pb")).await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn traversal_id_404() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    for uri in [
        "/v1/generations/../alerts.pb",
        "/v1/generations/%2e%2e/alerts.pb",
        "/v1/generations/a%2Fb/alerts.pb",
        "/v1/generations//alerts.pb",
        "/v1/generations/..%2f..%2fetc/alerts.pb",
        "/v1/generations/%00/alerts.pb",
    ] {
        assert_plain_404(get(&app, uri).await, uri).await;
    }
    let r = get(&app, &format!("/v1/generations/{id}/alerts.pb")).await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn undecodable_path_params_404() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    for bad in ["%ff", "%c0%af", "%", "%zz", "%00"] {
        for uri in [
            format!("/v1/generations/{bad}/alerts.pb"),
            format!("/v1/generations/{id}/{bad}"),
            format!("/v1/current/{bad}"),
        ] {
            assert_plain_404(get(&app, &uri).await, &uri).await;
        }
    }
    // Positive controls: the same routes answer 200 for valid parameters.
    let r = get(&app, &format!("/v1/generations/{id}/alerts.pb")).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = get(&app, "/v1/current/alerts.pb").await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn unknown_file_404() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    for uri in [
        "/v1/current/nope.pb".to_string(),
        "/v1/current/static.zip.bak".to_string(),
        format!("/v1/generations/{id}/passwd"),
        "/v1/current".to_string(),
        "/".to_string(),
    ] {
        let r = get(&app, &uri).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{uri}");
        let text = String::from_utf8(body(r).await).unwrap();
        assert!(
            !text.contains("nope") && !text.contains("passwd"),
            "{uri}: {text}"
        );
    }
}

#[tokio::test]
async fn attribution_header_present() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    for kind in FileKind::ALL {
        let name = kind.file_name();
        for uri in [
            format!("/v1/current/{name}"),
            format!("/v1/generations/{id}/{name}"),
        ] {
            let r = get(&app, &uri).await;
            assert_eq!(header(&r, "x-data-attribution"), ATTRIBUTION, "{uri}");
            assert_eq!(header(&r, "x-content-type-options"), "nosniff", "{uri}");
        }
    }
}

#[tokio::test]
async fn content_types() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    for kind in FileKind::ALL {
        let name = kind.file_name();
        let want = if name.ends_with(".zip") {
            "application/zip"
        } else {
            "application/x-protobuf"
        };
        for uri in [
            format!("/v1/current/{name}"),
            format!("/v1/generations/{id}/{name}"),
        ] {
            let r = get(&app, &uri).await;
            assert_eq!(header(&r, "content-type"), want, "{uri}");
        }
    }
}

#[tokio::test]
async fn post_is_405_with_allow() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    for uri in [
        "/readyz".to_string(),
        "/v1/current/alerts.pb".to_string(),
        format!("/v1/generations/{id}/alerts.pb"),
    ] {
        for m in [Method::POST, Method::PUT, Method::DELETE] {
            let r = send(&app, m, &uri).await;
            assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED, "{uri}");
            assert_eq!(header(&r, "allow"), "GET, HEAD", "{uri}");
        }
    }
}

#[tokio::test]
async fn head_has_headers_and_empty_body() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    let r = send(&app, Method::HEAD, "/v1/current/alerts.pb").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(header(&r, "x-generation-id"), id.0);
    assert_eq!(header(&r, "content-type"), "application/x-protobuf");
    assert!(body(r).await.is_empty());
    let r = send(&app, Method::HEAD, "/readyz").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(body(r).await.is_empty());
}

#[tokio::test]
async fn current_503_with_retry_after_when_empty() {
    let (_d, store) = setup(3);
    let r = get(&app(&store, 1000), "/v1/current/alerts.pb").await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(header(&r, "retry-after"), "5");
}

#[tokio::test]
async fn etag_and_if_none_match() {
    let (_d, store) = setup(3);
    let id = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    let tag = format!("\"{}-alerts.pb\"", id.0);
    for inm in [
        tag.as_str(),
        "*",
        &format!("\"other\", {tag}"),
        &format!("W/{tag}"),
    ] {
        let r = send_with(
            &app,
            Method::GET,
            "/v1/current/alerts.pb",
            &[("if-none-match", inm)],
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_MODIFIED, "{inm}");
        assert_eq!(header(&r, "etag"), tag);
        assert_eq!(header(&r, "cache-control"), "no-cache");
        assert_eq!(header(&r, "x-generation-id"), id.0);
        assert!(body(r).await.is_empty());
    }
    let r = send_with(
        &app,
        Method::GET,
        "/v1/current/alerts.pb",
        &[("if-none-match", "\"nope\"")],
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let uri = format!("/v1/generations/{id}/alerts.pb");
    let r = send_with(&app, Method::GET, &uri, &[("if-none-match", &tag)]).await;
    assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        header(&r, "cache-control"),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(header(&r, "x-data-attribution"), ATTRIBUTION);
}

#[tokio::test]
async fn etag_changes_after_promotion() {
    let (_d, store) = setup(3);
    let a = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let app = app(&store, 1000);
    let r = get(&app, "/v1/current/alerts.pb").await;
    let old = header(&r, "etag").to_string();
    let b = store.promote(b"zip", &bundle(2), at(1001)).unwrap();
    let r = send_with(
        &app,
        Method::GET,
        "/v1/current/alerts.pb",
        &[("if-none-match", &old)],
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_ne!(header(&r, "etag"), old);
    assert_eq!(header(&r, "x-generation-id"), b.0);
    assert_ne!(a, b);
    assert_eq!(body(r).await, vec![2, 3]);
}

#[test]
fn current_retries_once_when_generation_pruned_between_current_and_read() {
    use std::cell::Cell;
    use via_rail_gtfs_rt::http::read_current_with;
    let (_d, store) = setup(1);
    let a = store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let raced = Cell::new(false);
    let (info, bytes) = read_current_with(
        || store.current(),
        |id| {
            if !raced.replace(true) {
                // A promotion lands after `current()` returned `a`; keep=1 prunes `a`.
                store.promote(b"zip", &bundle(2), at(1001)).unwrap();
            }
            store.read(id, FileKind::Alerts)
        },
    )
    .unwrap();
    assert_ne!(info.id, a);
    assert_eq!(bytes, vec![2, 3]);
}

#[test]
fn current_gives_up_after_one_retry() {
    use std::cell::Cell;
    use via_rail_gtfs_rt::http::{CurrentError, read_current_with};
    use via_rail_gtfs_rt::store::StoreError;
    let (_d, store) = setup(3);
    store.promote(b"zip", &bundle(1), at(1000)).unwrap();
    let calls = Cell::new(0);
    let r = read_current_with(
        || store.current(),
        |id| {
            calls.set(calls.get() + 1);
            Err(StoreError::NotFound(id.clone()))
        },
    );
    assert!(matches!(r, Err(CurrentError::Unavailable)));
    assert_eq!(calls.get(), 2);
}
