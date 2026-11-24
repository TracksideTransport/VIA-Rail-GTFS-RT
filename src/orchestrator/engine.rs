//! One tracker cycle and one static refresh, as methods on [`Engine`].
//!
//! Invariant: the store's current generation only ever moves forward through a successful
//! [`Engine::poll_tracker_once`], and only to a bundle built from a snapshot that [`decide`]
//! accepted against a static feed that passed [`StaticFeed::from_zip`]. Every failure leaves
//! the current generation and the static state as they were. A promotion, once started, runs to
//! completion on a blocking thread even if the cycle awaiting it is dropped, and
//! [`Engine::wait_for_promotions`] waits for it.
//!
//! Locks are std locks around `Arc`s and are never held across an `.await`.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use prost::Message as _;
use tracing::debug;
use url::Url;

use super::fetch::{FetchError, Fetcher, StaticResponse, Validators};
use super::{Decision, RunError, decide};
use crate::build::{BuildParams, Counters, FeedBundle, build_bundle};
use crate::config::Config;
use crate::gtfs_rt::FeedMessage;
use crate::static_feed::{StaticError, StaticFeed};
use crate::store::{FileKind, GenerationId, Store, StoreError};
use crate::tracker::{TrackerError, parse_tracker};

/// The static feed in use: the parsed index and the zip it came from (stored with every
/// generation built against it).
#[derive(Debug)]
pub struct StaticState {
    /// The parsed feed.
    pub feed: StaticFeed,
    /// The zip bytes.
    pub zip: Vec<u8>,
}

/// Entity counts of a published bundle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntityCounts {
    /// TripUpdates entities.
    pub trip_updates: usize,
    /// VehiclePositions entities.
    pub vehicle_positions: usize,
    /// Alerts entities.
    pub alerts: usize,
}

/// A successful tracker cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The new current generation.
    pub id: GenerationId,
    /// Trains in the snapshot.
    pub trains: usize,
    /// Why trains were or were not published.
    pub counters: Counters,
    /// Entities in each feed.
    pub entities: EntityCounts,
}

/// The result of one tracker cycle. Only `Published` changes the store.
#[derive(Debug)]
pub enum PollOutcome {
    /// A new generation is current.
    Published(Published),
    /// No static feed is loaded yet, so the tracker was not fetched.
    NoStatic,
    /// The tracker could not be fetched.
    FetchFailed(FetchError),
    /// The tracker response is not a JSON object.
    RejectedParse(TrackerError),
    /// The snapshot has no trains although the last published one had many.
    RejectedEmpty {
        /// Trains in the last published snapshot (a lower bound if recovered from the store).
        previous_trains: usize,
    },
    /// The generation could not be written.
    PromoteFailed(PromoteError),
}

/// Why a promotion failed.
#[derive(Debug)]
pub enum PromoteError {
    /// The store rejected the write.
    Store(StoreError),
    /// The blocking task did not complete (it panicked).
    Task,
}

impl fmt::Display for PromoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => write!(f, "promote failed: {e}"),
            Self::Task => f.write_str("promote task did not complete"),
        }
    }
}

impl std::error::Error for PromoteError {}

/// The result of one static refresh. Only `Changed` replaces the static state.
#[derive(Debug)]
pub enum StaticOutcome {
    /// A new feed is in use.
    Changed {
        /// Trips in the new feed.
        trips: usize,
        /// Its last day.
        feed_end_date: Date,
    },
    /// The server answered 304.
    NotModified,
    /// The body is byte-identical to the zip in use.
    Identical,
    /// The new zip failed validation; the previous static stays.
    Rejected(StaticError),
    /// The zip could not be fetched.
    FetchFailed(FetchError),
    /// The parsing task did not complete (it panicked).
    TaskFailed,
}

/// The result of loading the static feed of the store's current generation.
#[derive(Debug)]
pub enum StoreLoad {
    /// The static zip of this generation is in use.
    Loaded(GenerationId),
    /// The store has no current generation.
    NoGeneration,
    /// The zip could not be read.
    ReadFailed(StoreError),
    /// The stored zip failed validation (for example it has expired).
    Rejected(StaticError),
    /// The loading task did not complete (it panicked).
    TaskFailed,
}

/// The shared state of the service: the store, the HTTP client, and the static feed in use.
///
/// Methods take `&self`, so the tracker and static loops share one `Arc<Engine>`.
#[derive(Debug)]
pub struct Engine {
    store: Arc<Store>,
    fetcher: Fetcher,
    tracker_url: Url,
    static_url: Url,
    stale_after: SignedDuration,
    drift_threshold: SignedDuration,
    current_static: RwLock<Option<Arc<StaticState>>>,
    /// Validators of the zip in `current_static`, when it came from the network.
    validators: Mutex<Validators>,
    /// Trains in the last published snapshot, recovered from the store's current generation
    /// after a restart (as a lower bound from entity counts).
    prev_train_count: Mutex<Option<usize>>,
    /// Held by a running promotion until it returns.
    promotions: Arc<tokio::sync::Mutex<()>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn signed(d: std::time::Duration, field: &'static str) -> Result<SignedDuration, RunError> {
    SignedDuration::try_from(d).map_err(|_| RunError::Duration(field))
}

fn entity_count(bytes: &[u8]) -> usize {
    FeedMessage::decode(bytes).map_or(0, |m| m.entity.len())
}

/// A lower bound on the train count of a stored generation: the larger of its TripUpdates and
/// VehiclePositions entity counts (each entity is one train). Blocking. `None` if either file
/// cannot be read or decoded, so a damaged generation never raises the guard.
fn stored_train_lower_bound(store: &Store, id: &GenerationId) -> Option<usize> {
    let mut bound = 0;
    for kind in [FileKind::TripUpdates, FileKind::VehiclePositions] {
        let entities = store
            .read(id, kind)
            .ok()
            .and_then(|bytes| FeedMessage::decode(bytes.as_slice()).ok())
            .map(|m| m.entity.len());
        let Some(entities) = entities else {
            debug!(
                generation = %id,
                file = kind.file_name(),
                "stored feed unreadable; previous train count stays unknown"
            );
            return None;
        };
        bound = bound.max(entities);
    }
    Some(bound)
}

impl Engine {
    /// Creates an engine with no static feed loaded.
    ///
    /// # Errors
    ///
    /// Returns [`RunError::Client`] if the HTTP client cannot be built, or
    /// [`RunError::Duration`] if a configured duration does not fit a signed duration.
    pub fn new(cfg: &Config, store: Arc<Store>) -> Result<Engine, RunError> {
        Ok(Engine {
            store,
            fetcher: Fetcher::new(&cfg.user_agent).map_err(RunError::Client)?,
            tracker_url: cfg.tracker_url.clone(),
            static_url: cfg.static_url.clone(),
            stale_after: signed(cfg.stale_after, "stale_after")?,
            drift_threshold: signed(cfg.drift_threshold, "drift_threshold")?,
            current_static: RwLock::new(None),
            validators: Mutex::new(Validators::default()),
            prev_train_count: Mutex::new(None),
            promotions: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// The static feed in use, if any.
    #[must_use]
    pub fn static_state(&self) -> Option<Arc<StaticState>> {
        self.current_static
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_static(&self, state: StaticState, validators: Validators) {
        *self
            .current_static
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
        *lock(&self.validators) = validators;
    }

    /// The train count [`decide`] compares an empty poll against: that of the last published
    /// snapshot, recovered from the store's current generation after a restart (as a lower
    /// bound from entity counts). `None` while unknown.
    #[must_use]
    pub fn previous_train_count(&self) -> Option<usize> {
        *lock(&self.prev_train_count)
    }

    /// The service day in the agency's zone (the default zone before a feed is loaded).
    #[must_use]
    pub fn today(&self, now: Timestamp) -> Date {
        match self.static_state() {
            Some(state) => super::service_today(now, state.feed.agency_timezone()),
            None => super::service_today(now, super::DEFAULT_AGENCY_ZONE),
        }
    }

    /// Whether the feed in use ended before `today` (it expired while running).
    #[must_use]
    pub fn static_expired(&self, today: Date) -> bool {
        self.static_state()
            .is_some_and(|s| s.feed.feed_end_date() < today)
    }

    /// Loads the static zip of the store's current generation, validated against `today`. No
    /// network request is made.
    ///
    /// While the previous train count is unknown, it is also recovered from that generation
    /// (see [`Engine::previous_train_count`]), whether or not its static zip is still usable,
    /// so the zero-train guard of [`decide`] survives a restart.
    pub async fn load_static_from_store(&self, today: Date) -> StoreLoad {
        let Some(current) = self.store.current() else {
            return StoreLoad::NoGeneration;
        };
        let store = Arc::clone(&self.store);
        let id = current.id.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let seed = stored_train_lower_bound(&store, &id);
            let state = store
                .read(&id, FileKind::StaticZip)
                .map_err(StoreLoad::ReadFailed)
                .and_then(|zip| {
                    StaticFeed::from_zip(&zip, today)
                        .map(|feed| StaticState { feed, zip })
                        .map_err(StoreLoad::Rejected)
                });
            (seed, state)
        })
        .await;
        let Ok((seed, state)) = loaded else {
            return StoreLoad::TaskFailed;
        };
        if let Some(seed) = seed {
            lock(&self.prev_train_count).get_or_insert(seed);
        }
        match state {
            Ok(state) => {
                self.set_static(state, Validators::default());
                StoreLoad::Loaded(current.id)
            }
            Err(failure) => failure,
        }
    }

    /// Fetches the static zip conditionally and, if it changed and validates against `today`,
    /// puts it in use. Nothing is promoted: the next tracker cycle builds against it.
    pub async fn refresh_static_once(&self, today: Date) -> StaticOutcome {
        let current = self.static_state();
        let validators = if current.is_some() {
            lock(&self.validators).clone()
        } else {
            Validators::default()
        };
        let (bytes, validators) = match self.fetcher.static_zip(&self.static_url, &validators).await
        {
            Err(e) => return StaticOutcome::FetchFailed(e),
            Ok(StaticResponse::NotModified) => return StaticOutcome::NotModified,
            Ok(StaticResponse::Body { bytes, validators }) => (bytes, validators),
        };
        if let Some(current) = &current
            && current.zip == bytes
        {
            *lock(&self.validators) = validators;
            return StaticOutcome::Identical;
        }
        let parsed = tokio::task::spawn_blocking(move || {
            StaticFeed::from_zip(&bytes, today).map(|feed| StaticState { feed, zip: bytes })
        })
        .await;
        match parsed {
            Ok(Ok(state)) => {
                let outcome = StaticOutcome::Changed {
                    trips: state.feed.trip_count(),
                    feed_end_date: state.feed.feed_end_date(),
                };
                self.set_static(state, validators);
                outcome
            }
            Ok(Err(e)) => StaticOutcome::Rejected(e),
            Err(_) => StaticOutcome::TaskFailed,
        }
    }

    /// One tracker cycle: fetch, parse, [`decide`], build against the static in use, promote.
    ///
    /// `now` is the header timestamp, the staleness reference and the generation's id time.
    pub async fn poll_tracker_once(&self, now: Timestamp) -> PollOutcome {
        let Some(state) = self.static_state() else {
            return PollOutcome::NoStatic;
        };
        let body = match self.fetcher.tracker(&self.tracker_url).await {
            Ok(body) => body,
            Err(e) => return PollOutcome::FetchFailed(e),
        };
        let parsed = parse_tracker(&body);
        let previous = *lock(&self.prev_train_count);
        let snapshot = match (decide(previous, &parsed), parsed) {
            (Decision::Publish, Ok(snapshot)) => snapshot,
            (_, Err(e)) => return PollOutcome::RejectedParse(e),
            (_, Ok(_)) => {
                return PollOutcome::RejectedEmpty {
                    previous_trains: previous.unwrap_or(0),
                };
            }
        };
        let params = BuildParams {
            now,
            stale_after: self.stale_after,
            drift_threshold: self.drift_threshold,
        };
        let (bundle, counters) = build_bundle(&state.feed, &snapshot, &params);
        let entities = EntityCounts {
            trip_updates: entity_count(&bundle.trip_updates),
            vehicle_positions: entity_count(&bundle.vehicle_positions),
            alerts: entity_count(&bundle.alerts),
        };
        match self.promote(state, bundle, now).await {
            Ok(id) => {
                *lock(&self.prev_train_count) = Some(snapshot.trains.len());
                PollOutcome::Published(Published {
                    id,
                    trains: snapshot.trains.len(),
                    counters,
                    entities,
                })
            }
            Err(e) => PollOutcome::PromoteFailed(e),
        }
    }

    async fn promote(
        &self,
        state: Arc<StaticState>,
        bundle: FeedBundle,
        now: Timestamp,
    ) -> Result<GenerationId, PromoteError> {
        let store = Arc::clone(&self.store);
        run_to_completion(&self.promotions, move || {
            store.promote(&state.zip, &bundle, now)
        })
        .await
        .map_err(|_| PromoteError::Task)?
        .map_err(PromoteError::Store)
    }

    /// Waits until no promotion is running. Used at shutdown, after the loops have stopped.
    pub async fn wait_for_promotions(&self) {
        drop(self.promotions.lock().await);
    }
}

/// The blocking task did not complete.
#[derive(Debug)]
pub(super) struct TaskFailed;

/// Runs `f` on a blocking thread while holding `gate`, and returns its result.
///
/// The gate is released only when `f` returns, so dropping the returned future does not cut
/// `f` short, and locking `gate` waits for it to finish.
pub(super) async fn run_to_completion<T, F>(
    gate: &Arc<tokio::sync::Mutex<()>>,
    f: F,
) -> Result<T, TaskFailed>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let guard = Arc::clone(gate).lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let result = f();
        drop(guard);
        result
    })
    .await
    .map_err(|_| TaskFailed)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn shutdown_waits_for_an_inflight_promote_even_if_its_cycle_is_dropped() {
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&finished);

        let cycle = run_to_completion(&gate, move || {
            let _ = started_tx.send(());
            // Blocks until the test releases it, standing in for a slow promote.
            let _ = release_rx.recv();
            done.store(true, Ordering::SeqCst);
        });
        // Drive the cycle until the blocking work has started, then drop it, as a shutdown
        // that races the cycle would.
        let mut cycle = Box::pin(cycle);
        tokio::select! {
            _ = &mut cycle => panic!("finished before release"),
            _ = started_rx => {}
        }
        drop(cycle);

        let waiter = {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move { drop(gate.lock().await) })
        };
        // The waiter cannot get the gate while the work is blocked.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        assert!(!finished.load(Ordering::SeqCst));

        release_tx.send(()).unwrap();
        waiter.await.unwrap();
        assert!(
            finished.load(Ordering::SeqCst),
            "waiter returned before the work finished"
        );
    }

    #[tokio::test]
    async fn run_to_completion_returns_the_result() {
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        assert_eq!(run_to_completion(&gate, || 7).await.unwrap(), 7);
        // The gate is free again.
        assert!(gate.try_lock().is_ok());
    }
}
