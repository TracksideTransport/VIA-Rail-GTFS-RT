//! The service: startup, the tracker poll loop, the static refresh loop, and shutdown.
//!
//! Invariant: a bad poll never replaces a good generation. A poll is published only if it
//! parses and [`decide`] accepts it (a zero-train snapshot right after one with at least
//! [`MANY_TRAINS`] trains is a failed poll), and a new static zip is used only after
//! [`StaticFeed::from_zip`](crate::static_feed::StaticFeed::from_zip) accepted it for the
//! agency's current day. No tracker request is made before a static feed is loaded, and the
//! tracker is fetched once per cycle by one loop. Shutdown interrupts waits and fetches but
//! never a promotion: [`run`] waits for an in-flight promotion before stopping the server.
//!
//! The pieces are split for testing: [`Engine`] does one cycle or one refresh for an explicit
//! `now`, and [`run`] is a thin loop around it with the backoff from [`backoff_delay`].

mod engine;
mod fetch;

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};

pub use engine::{
    Engine, EntityCounts, PollOutcome, PromoteError, Published, StaticOutcome, StaticState,
    StoreLoad,
};
pub use fetch::{
    FetchError, Fetcher, MAX_REDIRECTS, STATIC_BODY_LIMIT, StaticResponse, TRACKER_BODY_LIMIT,
    Validators,
};

use crate::config::Config;
use crate::http::{router, system_clock};
use crate::store::{Store, StoreError};
use crate::tracker::{TrackerError, TrackerSnapshot};

/// A previous snapshot with at least this many trains makes an empty one a failed poll.
pub const MANY_TRAINS: usize = 10;
/// The agency zone used before any static feed is loaded (VIA Rail's `agency_timezone`).
pub const DEFAULT_AGENCY_ZONE: &str = "America/Toronto";
/// Longest wait between tracker attempts after failures.
pub const TRACKER_BACKOFF_CAP: Duration = Duration::from_secs(5 * 60);
/// Longest wait between static refresh attempts after failures.
pub const STATIC_BACKOFF_CAP: Duration = Duration::from_secs(60 * 60);
/// How long the HTTP server may take to finish open requests at shutdown.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// What to do with a tracker poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Build and promote a generation.
    Publish,
    /// Zero trains after a snapshot with many: treat as a failed poll.
    RejectEmpty,
    /// The response did not parse.
    RejectParse,
}

/// Decides whether a parsed poll may be published, given the train count of the last
/// published snapshot, recovered from the store's current generation after a restart (as a
/// lower bound from entity counts); `None` if it is unknown.
#[must_use]
pub fn decide(
    prev_count: Option<usize>,
    parsed: &Result<TrackerSnapshot, TrackerError>,
) -> Decision {
    match parsed {
        Err(_) => Decision::RejectParse,
        Ok(snap) if snap.trains.is_empty() && prev_count >= Some(MANY_TRAINS) => {
            Decision::RejectEmpty
        }
        Ok(_) => Decision::Publish,
    }
}

/// The wait before the next attempt after `failures` consecutive failures.
///
/// Zero failures is `interval` itself. Otherwise it is `min(interval * 2^failures, cap)`
/// scaled by a jitter of -20 % to +20 % derived from `jitter_seed` (the sub-second nanoseconds
/// of the current time, say). For a fixed seed the result never decreases as `failures` grows.
#[must_use]
pub fn backoff_delay(
    interval: Duration,
    cap: Duration,
    failures: u32,
    jitter_seed: u32,
) -> Duration {
    if failures == 0 {
        return interval;
    }
    let nominal = 1u32
        .checked_shl(failures)
        .and_then(|factor| interval.checked_mul(factor))
        .map_or(cap, |d| d.min(cap));
    // -200..=200 per mille.
    let permille = i128::from(jitter_seed % 401) - 200;
    let nanos = i128::try_from(nominal.as_nanos()).unwrap_or(i128::MAX / 2000);
    let jittered = nanos.saturating_mul(1000 + permille) / 1000;
    u64::try_from(jittered).map_or(cap, Duration::from_nanos)
}

/// The wait until the next tick of a fixed `interval` schedule, given how long the cycle took.
/// A cycle that overran skips the ticks it missed instead of running them back to back.
#[must_use]
pub fn next_wait(interval: Duration, elapsed: Duration) -> Duration {
    let period = interval.as_nanos();
    if period == 0 {
        return interval;
    }
    let into_period = u64::try_from(elapsed.as_nanos() % period).unwrap_or(0);
    interval.saturating_sub(Duration::from_nanos(into_period))
}

/// The civil date of `now` in `zone`, falling back to [`DEFAULT_AGENCY_ZONE`] (then UTC) for
/// an unknown zone.
#[must_use]
pub fn service_today(now: Timestamp, zone: &str) -> Date {
    let tz = TimeZone::get(zone)
        .or_else(|_| TimeZone::get(DEFAULT_AGENCY_ZONE))
        .unwrap_or(TimeZone::UTC);
    now.to_zoned_datetime(tz).date()
}

/// Why the service could not run.
#[derive(Debug)]
pub enum RunError {
    /// The store could not be opened.
    Store(StoreError),
    /// The HTTP client could not be built.
    Client(FetchError),
    /// A configured duration is out of range.
    Duration(&'static str),
    /// The listen address could not be bound.
    Bind {
        /// The address.
        addr: SocketAddr,
        /// The failure.
        source: std::io::Error,
    },
    /// The HTTP server failed.
    Serve(std::io::Error),
    /// A startup task did not complete (it panicked).
    Task(&'static str),
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => write!(f, "cannot open the store: {e}"),
            Self::Client(e) => write!(f, "{e}"),
            Self::Duration(field) => write!(f, "{field} is out of range"),
            Self::Bind { addr, source } => write!(f, "cannot listen on {addr}: {source}"),
            Self::Serve(e) => write!(f, "HTTP server failed: {e}"),
            Self::Task(what) => write!(f, "{what} did not complete"),
        }
    }
}

impl std::error::Error for RunError {}

/// Resolves once shutdown was requested (or its sender is gone).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|requested| *requested).await;
}

fn jitter_seed() -> u32 {
    Timestamp::now().subsec_nanosecond().unsigned_abs()
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Logs a tracker cycle; returns whether it succeeded.
fn log_poll(outcome: &PollOutcome, elapsed: Duration) -> bool {
    let duration_ms = millis(elapsed);
    match outcome {
        PollOutcome::Published(p) => {
            let c = &p.counters;
            info!(
                generation = %p.id,
                trains = p.trains,
                matched = c.matched,
                no_candidate = c.no_candidate,
                inactive = c.inactive,
                ambiguous = c.ambiguous,
                stale = c.stale,
                unresolved_stops = c.unresolved_stops,
                schedule_drift = c.schedule_drift,
                non_monotonic_stops = c.non_monotonic_stops,
                trip_updates = p.entities.trip_updates,
                vehicle_positions = p.entities.vehicle_positions,
                alerts = p.entities.alerts,
                duration_ms,
                "published generation"
            );
            true
        }
        PollOutcome::NoStatic => {
            warn!(duration_ms, "tracker poll skipped: no static feed loaded");
            false
        }
        PollOutcome::FetchFailed(e) => {
            warn!(reason = %e, duration_ms, "tracker fetch failed; keeping the previous generation");
            false
        }
        PollOutcome::RejectedParse(e) => {
            warn!(reason = %e, duration_ms, "tracker poll rejected; keeping the previous generation");
            false
        }
        PollOutcome::RejectedEmpty { previous_trains } => {
            warn!(
                previous_trains,
                duration_ms, "tracker poll has no trains; keeping the previous generation"
            );
            false
        }
        PollOutcome::PromoteFailed(e) => {
            warn!(reason = %e, duration_ms, "promote failed; keeping the previous generation");
            false
        }
    }
}

/// Logs a static refresh; returns whether it succeeded (changed or unchanged).
fn log_static(outcome: &StaticOutcome) -> bool {
    match outcome {
        StaticOutcome::Changed {
            trips,
            feed_end_date,
        } => {
            info!(trips, %feed_end_date, "static feed changed");
            true
        }
        StaticOutcome::NotModified => {
            info!("static feed unchanged (not modified)");
            true
        }
        StaticOutcome::Identical => {
            info!("static feed unchanged (identical body)");
            true
        }
        StaticOutcome::Rejected(e) => {
            warn!(reason = %e, "static feed rejected; keeping the previous one");
            false
        }
        StaticOutcome::FetchFailed(e) => {
            warn!(reason = %e, "static fetch failed; keeping the previous feed");
            false
        }
        StaticOutcome::TaskFailed => {
            warn!("static parse task did not complete; keeping the previous feed");
            false
        }
    }
}

/// Puts a static feed in use before the first poll: the store's, else the network's, retried
/// with backoff. Returns `None` if shutdown came first, else whether it came from the store.
async fn initial_static(
    engine: &Engine,
    retry_base: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Option<bool> {
    let today = engine.today(Timestamp::now());
    match engine.load_static_from_store(today).await {
        StoreLoad::Loaded(id) => {
            info!(generation = %id, "static feed loaded from the store");
            return Some(true);
        }
        StoreLoad::NoGeneration => info!("no stored generation; fetching the static feed"),
        StoreLoad::ReadFailed(e) => warn!(reason = %e, "stored static feed unreadable"),
        StoreLoad::Rejected(e) => warn!(reason = %e, "stored static feed rejected"),
        StoreLoad::TaskFailed => warn!("stored static feed load did not complete"),
    }
    let mut failures = 0u32;
    loop {
        let today = engine.today(Timestamp::now());
        let outcome = tokio::select! {
            biased;
            () = stopped(stop) => return None,
            outcome = engine.refresh_static_once(today) => outcome,
        };
        log_static(&outcome);
        if engine.static_state().is_some() {
            return Some(false);
        }
        failures = failures.saturating_add(1);
        let wait = backoff_delay(retry_base, TRACKER_BACKOFF_CAP, failures, jitter_seed());
        tokio::select! {
            biased;
            () = stopped(stop) => return None,
            () = tokio::time::sleep(wait) => {}
        }
    }
}

async fn static_loop(
    engine: Arc<Engine>,
    interval: Duration,
    refresh_first: bool,
    mut stop: watch::Receiver<bool>,
) {
    let mut failures = 0u32;
    let mut wait = if refresh_first {
        Duration::ZERO
    } else {
        interval
    };
    loop {
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = tokio::time::sleep(wait) => {}
        }
        let today = engine.today(Timestamp::now());
        let outcome = tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            outcome = engine.refresh_static_once(today) => outcome,
        };
        failures = if log_static(&outcome) {
            0
        } else {
            failures.saturating_add(1)
        };
        if engine.static_expired(today) {
            warn!(%today, "the static feed in use has expired; still serving it");
        }
        wait = backoff_delay(interval, STATIC_BACKOFF_CAP, failures, jitter_seed());
    }
}

async fn tracker_loop(engine: &Engine, interval: Duration, stop: &mut watch::Receiver<bool>) {
    let mut failures = 0u32;
    loop {
        let started = Instant::now();
        // Dropping a cycle here at shutdown cuts a fetch short; a promotion it started keeps
        // running and `run` waits for it.
        let outcome = tokio::select! {
            biased;
            () = stopped(stop) => return,
            outcome = engine.poll_tracker_once(Timestamp::now()) => outcome,
        };
        let elapsed = started.elapsed();
        let wait = if log_poll(&outcome, elapsed) {
            failures = 0;
            next_wait(interval, elapsed)
        } else {
            failures = failures.saturating_add(1);
            backoff_delay(interval, TRACKER_BACKOFF_CAP, failures, jitter_seed())
        };
        tokio::select! {
            biased;
            () = stopped(stop) => return,
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Runs the service until `shutdown` resolves.
///
/// Opens the store, starts the HTTP server (so `/readyz` answers 503 while starting), puts a
/// static feed in use (from the store's current generation, else from the network, retrying),
/// then polls the tracker every `poll_interval` and refreshes the static feed every
/// `static_interval`, both backing off after failures. On shutdown the loops stop, an in-flight
/// promotion finishes, and the server gets [`SHUTDOWN_GRACE`] to finish open requests.
///
/// # Errors
///
/// Returns a [`RunError`] if the store cannot be opened, the HTTP client cannot be built, the
/// listen address cannot be bound, or the server fails.
pub async fn run(
    cfg: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RunError> {
    info!(config = %cfg.summary(), "starting");
    let (stop_tx, mut stop) = watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop_tx.send(true);
    });

    let dir = cfg.data_dir.clone();
    let keep = cfg.keep_generations;
    let store = tokio::task::spawn_blocking(move || Store::open(&dir, keep))
        .await
        .map_err(|_| RunError::Task("opening the store"))?
        .map_err(RunError::Store)?;
    let store = Arc::new(store);
    let engine = Arc::new(Engine::new(&cfg, Arc::clone(&store))?);

    let listener = TcpListener::bind(cfg.bind_addr)
        .await
        .map_err(|source| RunError::Bind {
            addr: cfg.bind_addr,
            source,
        })?;
    info!(addr = %cfg.bind_addr, "listening");
    let app = router(store, cfg.ready_max_age, system_clock());
    let mut server_stop = stop.clone();
    let mut server = tokio::spawn(
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { stopped(&mut server_stop).await })
            .into_future(),
    );

    if let Some(from_store) = initial_static(&engine, cfg.poll_interval, &mut stop).await {
        let static_task = tokio::spawn(static_loop(
            Arc::clone(&engine),
            cfg.static_interval,
            from_store,
            stop.clone(),
        ));
        tracker_loop(&engine, cfg.poll_interval, &mut stop).await;
        if static_task.await.is_err() {
            warn!("static refresh loop did not stop cleanly");
        }
    }

    info!("shutting down");
    engine.wait_for_promotions().await;
    match tokio::time::timeout(SHUTDOWN_GRACE, &mut server).await {
        Ok(Ok(Ok(()))) => {
            info!("stopped");
            Ok(())
        }
        Ok(Ok(Err(e))) => Err(RunError::Serve(e)),
        Ok(Err(_)) => Err(RunError::Task("the HTTP server")),
        Err(_) => {
            server.abort();
            warn!(
                grace_secs = SHUTDOWN_GRACE.as_secs(),
                "open requests did not finish in time; stopped anyway"
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::tracker::parse_tracker;

    const TRACKER: &[u8] = include_bytes!("../../tests/fixtures/allData.json");

    fn snapshot_with(trains: usize) -> Result<TrackerSnapshot, TrackerError> {
        let mut snap = parse_tracker(TRACKER).unwrap();
        snap.trains.truncate(trains);
        assert_eq!(snap.trains.len(), trains);
        Ok(snap)
    }

    #[test]
    fn decide_publishes_normal_poll() {
        assert_eq!(decide(None, &snapshot_with(40)), Decision::Publish);
        assert_eq!(decide(Some(40), &snapshot_with(40)), Decision::Publish);
        assert_eq!(decide(Some(0), &snapshot_with(3)), Decision::Publish);
    }

    #[test]
    fn decide_rejects_empty_after_many() {
        assert_eq!(decide(Some(10), &snapshot_with(0)), Decision::RejectEmpty);
        assert_eq!(decide(Some(64), &snapshot_with(0)), Decision::RejectEmpty);
    }

    #[test]
    fn decide_allows_empty_when_previously_small() {
        assert_eq!(decide(Some(9), &snapshot_with(0)), Decision::Publish);
        assert_eq!(decide(Some(0), &snapshot_with(0)), Decision::Publish);
        assert_eq!(decide(None, &snapshot_with(0)), Decision::Publish);
    }

    #[test]
    fn decide_rejects_unparseable() {
        for body in [&b"{\"1\": "[..], b"<html></html>", b"[]", b""] {
            let parsed = parse_tracker(body);
            assert!(parsed.is_err());
            assert_eq!(decide(None, &parsed), Decision::RejectParse);
            assert_eq!(decide(Some(64), &parsed), Decision::RejectParse);
        }
    }

    const BASE: Duration = Duration::from_secs(30);
    const CAP: Duration = Duration::from_secs(300);

    #[test]
    fn backoff_doubles_until_the_cap() {
        // 200 is the middle of the jitter range: no jitter.
        let mid = 200;
        let delays: Vec<Duration> = (1..=8).map(|k| backoff_delay(BASE, CAP, k, mid)).collect();
        assert_eq!(
            delays,
            [60, 120, 240, 300, 300, 300, 300, 300].map(Duration::from_secs)
        );
        for jitter in [0, 1, 199, 200, 400, 999_999_999] {
            let mut previous = Duration::ZERO;
            for k in 1..40 {
                let d = backoff_delay(BASE, CAP, k, jitter);
                assert!(d >= previous, "k={k} jitter={jitter}");
                previous = d;
            }
        }
    }

    #[test]
    fn backoff_jitter_stays_within_twenty_percent() {
        for k in [1, 2, 3, 4, 10, 31, 32, 33, u32::MAX] {
            let nominal = BASE
                .checked_mul(1u32.checked_shl(k).unwrap_or(u32::MAX))
                .map_or(CAP, |d| d.min(CAP));
            let low = nominal * 4 / 5;
            let high = nominal * 6 / 5;
            let mut seen_low = false;
            let mut seen_high = false;
            for nanos in (0..1_000_000_000).step_by(7_919) {
                let d = backoff_delay(BASE, CAP, k, nanos);
                assert!(d >= low && d <= high, "k={k} nanos={nanos} d={d:?}");
                seen_low |= d < nominal;
                seen_high |= d > nominal;
            }
            assert!(seen_low && seen_high, "jitter goes both ways for k={k}");
        }
    }

    #[test]
    fn backoff_resets_after_success() {
        // Zero consecutive failures is the plain interval, without jitter.
        for nanos in [0, 123, 999_999_999] {
            assert_eq!(backoff_delay(BASE, CAP, 0, nanos), BASE);
        }
        // An interval above the cap is not stretched, only capped.
        let hour = Duration::from_secs(3600);
        assert_eq!(
            backoff_delay(Duration::from_secs(6 * 3600), hour, 1, 200),
            hour
        );
    }

    #[test]
    fn next_wait_skips_missed_ticks() {
        assert_eq!(
            next_wait(BASE, Duration::from_secs(2)),
            Duration::from_secs(28)
        );
        assert_eq!(next_wait(BASE, Duration::ZERO), BASE);
        // A cycle that overran waits for the next tick boundary; it does not burst.
        assert_eq!(
            next_wait(BASE, Duration::from_secs(31)),
            Duration::from_secs(29)
        );
        assert_eq!(next_wait(BASE, Duration::from_secs(60)), BASE);
    }

    #[test]
    fn service_today_uses_the_agency_zone() {
        let late = "2026-11-25T03:30:00Z".parse().unwrap();
        assert_eq!(
            service_today(late, "America/Toronto"),
            jiff::civil::date(2026, 11, 24)
        );
        assert_eq!(service_today(late, "UTC"), jiff::civil::date(2026, 11, 25));
        // An unknown zone falls back to the default agency zone instead of failing.
        assert_eq!(
            service_today(late, "Nowhere/Else"),
            jiff::civil::date(2026, 11, 24)
        );
    }
}
