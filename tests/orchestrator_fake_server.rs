//! The orchestrator's engine against a local fake VIA server.
//!
//! The fake server (axum on `127.0.0.1:0`) serves the committed fixtures and can be switched to
//! misbehave per request. Every test pins `now` to the latest `poll` in the tracker fixture and
//! passes `today` explicitly, so nothing depends on the clock. Nothing here calls VIA Rail.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::header::{
    ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION, USER_AGENT,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use jiff::Timestamp;
use jiff::civil::{Date, date};
use prost::Message;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use via_rail_gtfs_rt::build::FeedBundle;
use via_rail_gtfs_rt::config::Config;
use via_rail_gtfs_rt::gtfs_rt::{FeedEntity, FeedHeader, FeedMessage};
use via_rail_gtfs_rt::orchestrator::{
    Engine, FetchError, PollOutcome, StaticOutcome, StoreLoad, TRACKER_BODY_LIMIT,
};
use via_rail_gtfs_rt::static_feed::StaticError;
use via_rail_gtfs_rt::store::{FileKind, Store};
use via_rail_gtfs_rt::tracker::parse_tracker;

const TRACKER: &[u8] = include_bytes!("fixtures/allData.json");
const ZIP: &[u8] = include_bytes!("fixtures/viarail.zip");
const LAST_MODIFIED_VALUE: &str = "Tue, 24 Nov 2026 17:10:00 GMT";

/// A day inside the static fixture's validity (2026-11-02 to 2027-03-03).
const TODAY: Date = date(2026, 11, 24);

fn now() -> Timestamp {
    let snap = parse_tracker(TRACKER).unwrap();
    snap.trains.iter().filter_map(|t| t.poll).max().unwrap()
}

/// The fixture zip with an archive comment appended: different bytes, same content.
fn zip_variant() -> Vec<u8> {
    let mut bytes = ZIP.to_vec();
    let eocd = bytes.len() - 22;
    assert_eq!(&bytes[eocd..eocd + 4], b"PK\x05\x06");
    assert_eq!(
        &bytes[bytes.len() - 2..],
        &[0, 0],
        "fixture has no zip comment"
    );
    let comment = b"variant";
    let len = bytes.len();
    bytes[len - 2..].copy_from_slice(&u16::try_from(comment.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(comment);
    bytes
}

#[derive(Clone, Copy, Debug)]
enum TrackerMode {
    Good,
    EmptyObject,
    Truncated,
    Html,
    Error500,
    Oversized,
    RedirectSameOrigin,
    RedirectOtherHost,
}

struct Fake {
    tracker: Mutex<TrackerMode>,
    static_body: Mutex<Vec<u8>>,
    honor_validators: Mutex<bool>,
    tracker_hits: AtomicUsize,
    static_hits: AtomicUsize,
    /// `(If-None-Match, If-Modified-Since)` of every static request.
    static_conditions: Mutex<Vec<(Option<String>, Option<String>)>>,
    user_agents: Mutex<Vec<String>>,
    other_origin: Mutex<String>,
}

fn header(h: &HeaderMap, name: axum::http::HeaderName) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

fn etag_for(body: &[u8]) -> String {
    format!("\"len-{}\"", body.len())
}

async fn tracker_handler(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> Response {
    fake.tracker_hits.fetch_add(1, Ordering::SeqCst);
    if let Some(ua) = header(&headers, USER_AGENT) {
        fake.user_agents.lock().unwrap().push(ua);
    }
    let mode = *fake.tracker.lock().unwrap();
    match mode {
        TrackerMode::Good => TRACKER.into_response(),
        TrackerMode::EmptyObject => "{}".into_response(),
        TrackerMode::Truncated => TRACKER[..TRACKER.len() / 2].to_vec().into_response(),
        TrackerMode::Html => "<!doctype html><html><body>Maintenance</body></html>".into_response(),
        TrackerMode::Error500 => (StatusCode::INTERNAL_SERVER_ERROR, "oops").into_response(),
        TrackerMode::Oversized => vec![b' '; TRACKER_BODY_LIMIT + 1].into_response(),
        TrackerMode::RedirectSameOrigin => {
            (StatusCode::FOUND, [(LOCATION, "/data/allData-moved.json")]).into_response()
        }
        TrackerMode::RedirectOtherHost => {
            let to = format!("{}/data/allData.json", fake.other_origin.lock().unwrap());
            (StatusCode::FOUND, [(LOCATION, to)]).into_response()
        }
    }
}

async fn moved_handler() -> Response {
    TRACKER.into_response()
}

async fn static_handler(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> Response {
    fake.static_hits.fetch_add(1, Ordering::SeqCst);
    let inm = header(&headers, IF_NONE_MATCH);
    let ims = header(&headers, IF_MODIFIED_SINCE);
    fake.static_conditions
        .lock()
        .unwrap()
        .push((inm.clone(), ims));
    let body = fake.static_body.lock().unwrap().clone();
    let etag = etag_for(&body);
    if *fake.honor_validators.lock().unwrap() && inm.as_deref() == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, [(ETAG, etag)]).into_response();
    }
    (
        [
            (ETAG, etag),
            (LAST_MODIFIED, LAST_MODIFIED_VALUE.to_owned()),
        ],
        body,
    )
        .into_response()
}

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A second server, standing in for a different host; counts the requests it gets.
async fn other_server() -> (SocketAddr, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = Router::new().fallback(move || {
        let counter = Arc::clone(&counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            TRACKER
        }
    });
    (serve(app).await, hits)
}

async fn fake_server() -> (Arc<Fake>, SocketAddr) {
    let fake = Arc::new(Fake {
        tracker: Mutex::new(TrackerMode::Good),
        static_body: Mutex::new(ZIP.to_vec()),
        honor_validators: Mutex::new(true),
        tracker_hits: AtomicUsize::new(0),
        static_hits: AtomicUsize::new(0),
        static_conditions: Mutex::new(Vec::new()),
        user_agents: Mutex::new(Vec::new()),
        other_origin: Mutex::new(String::new()),
    });
    let app = Router::new()
        .route("/data/allData.json", get(tracker_handler))
        .route("/data/allData-moved.json", get(moved_handler))
        .route("/gtfs/viarail.zip", get(static_handler))
        .with_state(Arc::clone(&fake));
    let addr = serve(app).await;
    (fake, addr)
}

fn config(dir: &Path, tracker: &str, static_url: &str) -> Config {
    let vars: HashMap<&str, String> = HashMap::from([
        ("VIA_DATA_DIR", dir.display().to_string()),
        ("VIA_TRACKER_URL", tracker.to_owned()),
        ("VIA_STATIC_URL", static_url.to_owned()),
        ("VIA_USER_AGENT", "via-rail-gtfs-rt-test".to_owned()),
    ]);
    Config::from_env(&|k| vars.get(k).cloned()).unwrap()
}

struct Setup {
    _dir: TempDir,
    fake: Arc<Fake>,
    addr: SocketAddr,
    store: Arc<Store>,
    engine: Engine,
}

fn engine_for(dir: &Path, addr: SocketAddr) -> (Arc<Store>, Engine) {
    let cfg = config(
        dir,
        &format!("http://{addr}/data/allData.json"),
        &format!("http://{addr}/gtfs/viarail.zip"),
    );
    let store = Arc::new(Store::open(dir, cfg.keep_generations).unwrap());
    let engine = Engine::new(&cfg, Arc::clone(&store)).unwrap();
    (store, engine)
}

async fn setup() -> Setup {
    let (fake, addr) = fake_server().await;
    let dir = TempDir::new().unwrap();
    let (store, engine) = engine_for(dir.path(), addr);
    Setup {
        _dir: dir,
        fake,
        addr,
        store,
        engine,
    }
}

/// Loads the static fixture over the fake server.
async fn with_static() -> Setup {
    let s = setup().await;
    let outcome = s.engine.refresh_static_once(TODAY).await;
    assert!(
        matches!(outcome, StaticOutcome::Changed { .. }),
        "{outcome:?}"
    );
    s
}

fn set_tracker(s: &Setup, mode: TrackerMode) {
    *s.fake.tracker.lock().unwrap() = mode;
}

fn published_id(outcome: &PollOutcome) -> String {
    match outcome {
        PollOutcome::Published(p) => p.id.0.clone(),
        other => panic!("expected a published generation, got {other:?}"),
    }
}

fn tmp_is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir.join(".tmp"))
        .unwrap()
        .next()
        .is_none()
}

#[tokio::test]
async fn first_cycle_publishes_a_generation() {
    let s = with_static().await;
    let now = now();
    let outcome = s.engine.poll_tracker_once(now).await;
    let PollOutcome::Published(p) = &outcome else {
        panic!("expected a published generation, got {outcome:?}");
    };
    assert_eq!(p.trains, 64);
    assert_eq!(p.counters.matched, 60);
    assert_eq!(p.counters.stale, 2);
    assert_eq!(p.counters.no_candidate, 2);
    // As in the build module's fixture test: 23 trains in service plus two that have not
    // departed get trip updates; 21 trains report a position.
    assert_eq!(p.entities.trip_updates, 25);
    assert_eq!(p.entities.vehicle_positions, 21);

    let current = s.store.current().unwrap();
    assert_eq!(current.id, p.id);
    assert_eq!(current.created_at, now);
    assert_eq!(s.store.read(&p.id, FileKind::StaticZip).unwrap(), ZIP);
    let mut counts = Vec::new();
    for kind in [
        FileKind::TripUpdates,
        FileKind::VehiclePositions,
        FileKind::Alerts,
    ] {
        let bytes = s.store.read(&p.id, kind).unwrap();
        assert!(!bytes.is_empty(), "{kind:?} is empty");
        let message = FeedMessage::decode(bytes.as_slice()).unwrap();
        assert_eq!(
            message.header.timestamp,
            Some(u64::try_from(now.as_second()).unwrap())
        );
        counts.push(message.entity.len());
    }
    assert_eq!(
        counts,
        [
            p.entities.trip_updates,
            p.entities.vehicle_positions,
            p.entities.alerts
        ]
    );
    assert!(p.entities.vehicle_positions > 0);
    assert!(p.entities.alerts > 0);

    // One tracker request per cycle, with the configured User-Agent.
    assert_eq!(s.fake.tracker_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        *s.fake.user_agents.lock().unwrap(),
        ["via-rail-gtfs-rt-test"]
    );
    assert!(tmp_is_empty(s._dir.path()));
}

#[tokio::test]
async fn bad_poll_keeps_previous_generation() {
    let s = with_static().await;
    let now = now();
    let good = published_id(&s.engine.poll_tracker_once(now).await);

    set_tracker(&s, TrackerMode::EmptyObject);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(
        matches!(
            outcome,
            PollOutcome::RejectedEmpty {
                previous_trains: 64
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(s.store.current().unwrap().id.0, good);

    set_tracker(&s, TrackerMode::Truncated);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(
        matches!(outcome, PollOutcome::RejectedParse(_)),
        "{outcome:?}"
    );
    assert_eq!(s.store.current().unwrap().id.0, good);

    set_tracker(&s, TrackerMode::Html);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(
        matches!(outcome, PollOutcome::RejectedParse(_)),
        "{outcome:?}"
    );
    assert_eq!(s.store.current().unwrap().id.0, good);

    set_tracker(&s, TrackerMode::Error500);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(
        matches!(outcome, PollOutcome::FetchFailed(FetchError::Status(500))),
        "{outcome:?}"
    );
    assert_eq!(s.store.current().unwrap().id.0, good);

    // Still rejected after the failures: the previous count is that of the last publish.
    set_tracker(&s, TrackerMode::EmptyObject);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(
        matches!(
            outcome,
            PollOutcome::RejectedEmpty {
                previous_trains: 64
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(s.store.current().unwrap().id.0, good);

    // And a good poll publishes again.
    set_tracker(&s, TrackerMode::Good);
    let next = published_id(&s.engine.poll_tracker_once(now).await);
    assert_ne!(next, good);
    assert_eq!(s.store.current().unwrap().id.0, next);
}

#[tokio::test]
async fn static_refresh_not_modified_keeps_index() {
    let s = with_static().await;
    let before = s.engine.static_state().unwrap();

    let outcome = s.engine.refresh_static_once(TODAY).await;
    assert!(matches!(outcome, StaticOutcome::NotModified), "{outcome:?}");

    let conditions = s.fake.static_conditions.lock().unwrap().clone();
    assert_eq!(conditions.len(), 2);
    assert_eq!(
        conditions[0],
        (None, None),
        "first request is unconditional"
    );
    assert_eq!(
        conditions[1],
        (Some(etag_for(ZIP)), Some(LAST_MODIFIED_VALUE.to_owned()))
    );
    let after = s.engine.static_state().unwrap();
    assert!(Arc::ptr_eq(&before, &after), "static state was replaced");
}

#[tokio::test]
async fn static_refresh_identical_body_is_unchanged() {
    let s = with_static().await;
    let before = s.engine.static_state().unwrap();
    *s.fake.honor_validators.lock().unwrap() = false;

    let outcome = s.engine.refresh_static_once(TODAY).await;
    assert!(matches!(outcome, StaticOutcome::Identical), "{outcome:?}");
    assert!(Arc::ptr_eq(&before, &s.engine.static_state().unwrap()));
}

#[tokio::test]
async fn static_refresh_swaps_in_a_changed_zip() {
    let s = with_static().await;
    let variant = zip_variant();
    *s.fake.static_body.lock().unwrap() = variant.clone();

    let outcome = s.engine.refresh_static_once(TODAY).await;
    assert!(
        matches!(outcome, StaticOutcome::Changed { trips, feed_end_date } if trips > 0 && feed_end_date == date(2027, 3, 3)),
        "{outcome:?}"
    );
    assert_eq!(s.engine.static_state().unwrap().zip, variant);
    // The next generation is built against, and stores, the new zip.
    let id = published_id(&s.engine.poll_tracker_once(now()).await);
    let id = via_rail_gtfs_rt::store::GenerationId(id);
    assert_eq!(s.store.read(&id, FileKind::StaticZip).unwrap(), variant);
}

#[tokio::test]
async fn expired_static_zip_not_promoted() {
    let s = with_static().await;
    let now = now();
    let good = published_id(&s.engine.poll_tracker_once(now).await);
    let before = s.engine.static_state().unwrap();

    // A changed zip arrives, but it is past its end date on the day it is loaded.
    *s.fake.static_body.lock().unwrap() = zip_variant();
    let outcome = s.engine.refresh_static_once(date(2027, 3, 4)).await;
    assert!(
        matches!(
            outcome,
            StaticOutcome::Rejected(StaticError::Expired { feed_end_date, today })
                if feed_end_date == date(2027, 3, 3) && today == date(2027, 3, 4)
        ),
        "{outcome:?}"
    );
    let after = s.engine.static_state().unwrap();
    assert!(Arc::ptr_eq(&before, &after), "previous static was replaced");
    assert_eq!(after.zip, ZIP);
    // Nothing was promoted by the refresh.
    assert_eq!(s.store.current().unwrap().id.0, good);

    // The rejected zip's validators were not kept: the next refresh asks with the old ones.
    let _ = s.engine.refresh_static_once(date(2027, 3, 4)).await;
    let conditions = s.fake.static_conditions.lock().unwrap().clone();
    assert_eq!(conditions.last().unwrap().0, Some(etag_for(ZIP)));

    // The next poll still publishes against the previous static.
    let next =
        via_rail_gtfs_rt::store::GenerationId(published_id(&s.engine.poll_tracker_once(now).await));
    assert_eq!(s.store.read(&next, FileKind::StaticZip).unwrap(), ZIP);
}

#[tokio::test]
async fn oversized_body_is_a_failure_not_a_crash() {
    let s = with_static().await;
    let now = now();
    let good = published_id(&s.engine.poll_tracker_once(now).await);

    // A body that declares its length.
    set_tracker(&s, TrackerMode::Oversized);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(
        matches!(
            outcome,
            PollOutcome::FetchFailed(FetchError::TooLarge { limit }) if limit == TRACKER_BODY_LIMIT
        ),
        "{outcome:?}"
    );
    assert_eq!(s.store.current().unwrap().id.0, good);

    // A body without a length, read until the connection closes.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .await;
        let chunk = vec![b' '; 64 * 1024];
        for _ in 0..(TRACKER_BODY_LIMIT / chunk.len() + 2) {
            if sock.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });
    let dir = TempDir::new().unwrap();
    let cfg = config(
        dir.path(),
        &format!("http://{addr}/data/allData.json"),
        &format!("http://{}/gtfs/viarail.zip", s.addr),
    );
    let store = Arc::new(Store::open(dir.path(), 2).unwrap());
    let engine = Engine::new(&cfg, Arc::clone(&store)).unwrap();
    assert!(matches!(
        engine.refresh_static_once(TODAY).await,
        StaticOutcome::Changed { .. }
    ));
    let outcome = engine.poll_tracker_once(now).await;
    assert!(
        matches!(
            outcome,
            PollOutcome::FetchFailed(FetchError::TooLarge { limit }) if limit == TRACKER_BODY_LIMIT
        ),
        "{outcome:?}"
    );
    assert!(store.current().is_none());
}

#[tokio::test]
async fn redirect_to_other_host_not_followed() {
    let s = with_static().await;
    let now = now();
    let (other, other_hits) = other_server().await;
    *s.fake.other_origin.lock().unwrap() = format!("http://localhost:{}", other.port());

    set_tracker(&s, TrackerMode::RedirectOtherHost);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(
        matches!(outcome, PollOutcome::FetchFailed(FetchError::Status(302))),
        "{outcome:?}"
    );
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);
    assert!(s.store.current().is_none());

    // A redirect within the same origin is followed.
    set_tracker(&s, TrackerMode::RedirectSameOrigin);
    let outcome = s.engine.poll_tracker_once(now).await;
    assert!(matches!(outcome, PollOutcome::Published(_)), "{outcome:?}");
}

#[tokio::test]
async fn poll_without_static_reports_no_static_and_publishes_nothing() {
    let s = setup().await;
    let outcome = s.engine.poll_tracker_once(now()).await;
    assert!(matches!(outcome, PollOutcome::NoStatic), "{outcome:?}");
    assert!(s.store.current().is_none());
    // No request is spent on a poll that cannot be used.
    assert_eq!(s.fake.tracker_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restart_recovers_static_from_store() {
    let (fake, addr) = fake_server().await;
    let dir = TempDir::new().unwrap();
    let id = {
        let (_store, engine) = engine_for(dir.path(), addr);
        assert!(matches!(
            engine.refresh_static_once(TODAY).await,
            StaticOutcome::Changed { .. }
        ));
        published_id(&engine.poll_tracker_once(now()).await)
    };
    assert_eq!(fake.static_hits.load(Ordering::SeqCst), 1);

    let (store, engine) = engine_for(dir.path(), addr);
    assert!(engine.static_state().is_none());
    let loaded = engine.load_static_from_store(TODAY).await;
    assert!(
        matches!(&loaded, StoreLoad::Loaded(got) if got.0 == id),
        "{loaded:?}"
    );
    assert_eq!(engine.static_state().unwrap().zip, ZIP);
    assert_eq!(
        fake.static_hits.load(Ordering::SeqCst),
        1,
        "used the network"
    );

    // The zero-train guard survives the restart: the stored generation has 25 trip updates
    // (a lower bound on its train count), so an empty poll is a failed poll.
    assert_eq!(engine.previous_train_count(), Some(25));
    set_tracker_mode(&fake, TrackerMode::EmptyObject);
    let outcome = engine
        .poll_tracker_once(now() + jiff::SignedDuration::from_secs(15))
        .await;
    assert!(
        matches!(
            outcome,
            PollOutcome::RejectedEmpty {
                previous_trains: 25
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(store.current().unwrap().id.0, id);

    // A later cycle (the generation ids of a fresh process restart their counter, so a
    // second promotion at the very same `now` would collide).
    set_tracker_mode(&fake, TrackerMode::Good);
    let later = now() + jiff::SignedDuration::from_secs(30);
    let next = published_id(&engine.poll_tracker_once(later).await);
    assert_ne!(next, id);
    assert_eq!(store.current().unwrap().id.0, next);
    assert_eq!(engine.previous_train_count(), Some(64));
}

fn set_tracker_mode(fake: &Fake, mode: TrackerMode) {
    *fake.tracker.lock().unwrap() = mode;
}

/// An encoded `FeedMessage` with `n` bare entities.
fn feed_with(n: usize) -> Vec<u8> {
    FeedMessage {
        header: FeedHeader {
            gtfs_realtime_version: "2.0".to_owned(),
            ..FeedHeader::default()
        },
        entity: (0..n)
            .map(|i| FeedEntity {
                id: format!("e{i}"),
                ..FeedEntity::default()
            })
            .collect(),
    }
    .encode_to_vec()
}

/// A store left behind by an earlier process: one generation with the fixture zip and the
/// given feeds.
fn stored_generation(dir: &Path, trip_updates: Vec<u8>, vehicle_positions: Vec<u8>) {
    let store = Store::open(dir, 20).unwrap();
    let bundle = FeedBundle {
        trip_updates,
        vehicle_positions,
        alerts: feed_with(0),
    };
    store.promote(ZIP, &bundle, now()).unwrap();
}

#[tokio::test]
async fn restart_seeds_only_the_lower_bound_from_a_small_generation() {
    let (fake, addr) = fake_server().await;
    let dir = TempDir::new().unwrap();
    // 3 trip updates and 7 vehicle positions: at least 7 trains, below the threshold.
    stored_generation(dir.path(), feed_with(3), feed_with(7));

    let (store, engine) = engine_for(dir.path(), addr);
    assert!(matches!(
        engine.load_static_from_store(TODAY).await,
        StoreLoad::Loaded(_)
    ));
    assert_eq!(engine.previous_train_count(), Some(7));

    // Under 10, so an empty poll is published, as `decide` intends.
    set_tracker_mode(&fake, TrackerMode::EmptyObject);
    let later = now() + jiff::SignedDuration::from_secs(30);
    let outcome = engine.poll_tracker_once(later).await;
    let PollOutcome::Published(p) = &outcome else {
        panic!("expected a published generation, got {outcome:?}");
    };
    assert_eq!(p.trains, 0);
    assert_eq!(store.current().unwrap().id, p.id);
}

#[tokio::test]
async fn restart_with_garbage_stored_feed_leaves_the_count_unknown() {
    let (fake, addr) = fake_server().await;
    let dir = TempDir::new().unwrap();
    // Not a protobuf message (field 31, wire type 7); the vehicle positions alone would say 15.
    stored_generation(dir.path(), vec![0xff; 8], feed_with(15));

    let (store, engine) = engine_for(dir.path(), addr);
    assert!(matches!(
        engine.load_static_from_store(TODAY).await,
        StoreLoad::Loaded(_)
    ));
    assert_eq!(engine.previous_train_count(), None);

    // The engine still works: a good poll publishes.
    set_tracker_mode(&fake, TrackerMode::Good);
    let later = now() + jiff::SignedDuration::from_secs(30);
    let id = published_id(&engine.poll_tracker_once(later).await);
    assert_eq!(store.current().unwrap().id.0, id);
}

#[tokio::test]
async fn restart_with_expired_stored_static_is_unusable() {
    let (_fake, addr) = fake_server().await;
    let dir = TempDir::new().unwrap();
    {
        let (_store, engine) = engine_for(dir.path(), addr);
        let _ = engine.refresh_static_once(TODAY).await;
        let _ = published_id(&engine.poll_tracker_once(now()).await);
    }
    let (_store, engine) = engine_for(dir.path(), addr);
    let loaded = engine.load_static_from_store(date(2027, 3, 4)).await;
    assert!(
        matches!(loaded, StoreLoad::Rejected(StaticError::Expired { .. })),
        "{loaded:?}"
    );
    assert!(engine.static_state().is_none());
}

#[tokio::test]
async fn empty_store_has_no_generation_to_load() {
    let s = setup().await;
    let loaded = s.engine.load_static_from_store(TODAY).await;
    assert!(matches!(loaded, StoreLoad::NoGeneration), "{loaded:?}");
}
