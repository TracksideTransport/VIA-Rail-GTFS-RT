//! Immutable generations on disk.
//!
//! Invariant: a generation directory is complete (all four files) the moment it appears under
//! `generations/`, and none of its files is ever modified afterwards; only whole generations are
//! added or pruned. `current` names exactly one complete generation.
//!
//! Layout under the store directory:
//!
//! ```text
//! generations/<id>/{static.zip,trip-updates.pb,vehicle-positions.pb,alerts.pb}
//! current            the id of the current generation, replaced atomically
//! .tmp/              scratch space, same filesystem as generations/, emptied on open
//! ```
//!
//! A generation is written under `.tmp`, fsynced, renamed into `generations/` (atomic within one
//! filesystem), and only then does `current` move. A crash at any point leaves the previous
//! `current` intact. `current` is a pointer file rather than a symlink so it works on every
//! filesystem.
//!
//! "Complete" means all four files exist; files are fsynced before the rename, so a generation
//! that appears is whole. On reopen a valid pointer wins even if a newer complete generation
//! exists (an orphan from a crash between rename and pointer write); the orphan is left for
//! pruning, never served as current.
//!
//! Concurrency: one process owns a store directory (no cross-process locking). `promote_lock`
//! serialises promotions and is held across I/O so the pointer moves in promotion order;
//! `current()` only reads an in-memory `RwLock` and never touches `promote_lock` or the disk.
//!
//! The file reads are blocking `std::fs`; async callers should use `spawn_blocking`.

use std::fmt;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, RwLock};

use jiff::Timestamp;

use crate::build::FeedBundle;

const GENERATIONS: &str = "generations";
const TMP: &str = ".tmp";
const POINTER: &str = "current";

/// A generation id, `"{unix_nanos:019}-{counter:06}"`.
///
/// The padding makes string order equal creation order, but ordering decisions inside the store
/// compare the parsed numbers, so a counter past 999999 cannot misorder generations.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GenerationId(pub String);

impl fmt::Display for GenerationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The files of one generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// The static GTFS zip the feeds were built against.
    StaticZip,
    /// The encoded TripUpdates feed.
    TripUpdates,
    /// The encoded VehiclePositions feed.
    VehiclePositions,
    /// The encoded Alerts feed.
    Alerts,
}

impl FileKind {
    /// Every kind, in the order a generation is written.
    pub const ALL: [FileKind; 4] = [
        FileKind::StaticZip,
        FileKind::TripUpdates,
        FileKind::VehiclePositions,
        FileKind::Alerts,
    ];

    /// The file name inside a generation directory.
    #[must_use]
    pub fn file_name(self) -> &'static str {
        match self {
            Self::StaticZip => "static.zip",
            Self::TripUpdates => "trip-updates.pb",
            Self::VehiclePositions => "vehicle-positions.pb",
            Self::Alerts => "alerts.pb",
        }
    }
}

/// The current generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentInfo {
    /// Its id.
    pub id: GenerationId,
    /// The `now` it was promoted with (taken from the id).
    pub created_at: Timestamp,
}

/// Why a store operation failed.
#[derive(Debug)]
pub enum StoreError {
    /// A filesystem operation failed.
    Io {
        /// What the store was doing.
        stage: &'static str,
        /// The path involved.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The id is not `digits-digits`, so it is never turned into a path.
    InvalidId(String),
    /// No such generation (never promoted, or pruned).
    NotFound(GenerationId),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                stage,
                path,
                source,
            } => write!(f, "store: {stage} {}: {source}", path.display()),
            Self::InvalidId(id) => write!(f, "store: invalid generation id {id:?}"),
            Self::NotFound(id) => write!(f, "store: generation {id} not found"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_err(stage: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> StoreError {
    let path = path.to_path_buf();
    move |source| StoreError::Io {
        stage,
        path,
        source,
    }
}

/// The on-disk generation store. Share it behind an `Arc`.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    keep: usize,
    counter: AtomicU64,
    /// Serialises promotions so the pointer moves in promotion order. Held across I/O.
    promote_lock: Mutex<()>,
    /// The in-memory current generation. Never held across I/O.
    current: RwLock<Option<CurrentInfo>>,
}

impl Store {
    /// Opens (creating if needed) the store in `dir`, keeping the newest `keep` generations
    /// (`0` is treated as `1`).
    ///
    /// Leftover `.tmp` content from a crashed run is removed. `current` is recovered from the
    /// pointer file; if that is missing, garbage, or names a missing or incomplete generation,
    /// the newest complete generation by id order is used, else there is no current generation.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if the directories cannot be created or listed.
    pub fn open(dir: &Path, keep: usize) -> Result<Store, StoreError> {
        let gens = dir.join(GENERATIONS);
        let tmp = dir.join(TMP);
        fs::create_dir_all(&gens).map_err(io_err("create generations dir", &gens))?;
        if tmp.exists() {
            fs::remove_dir_all(&tmp).map_err(io_err("clear tmp dir", &tmp))?;
        }
        fs::create_dir_all(&tmp).map_err(io_err("create tmp dir", &tmp))?;

        let complete = list_complete(&gens)?;
        let pointed = fs::read(dir.join(POINTER))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| s.trim().to_owned())
            .and_then(|s| parse_id(&s).map(|key| (key, s)))
            .filter(|(key, _)| complete.contains(key));
        let current = pointed
            .map(|(key, s)| (key, GenerationId(s)))
            .or_else(|| {
                complete
                    .iter()
                    .max()
                    .map(|key| (*key, format_id(key.0, key.1)))
            })
            .and_then(|(key, id)| current_info(id, key));

        Ok(Store {
            dir: dir.to_path_buf(),
            keep: keep.max(1),
            counter: AtomicU64::new(0),
            promote_lock: Mutex::new(()),
            current: RwLock::new(current),
        })
    }

    /// Writes a complete new generation, makes it current, and prunes old ones.
    ///
    /// Promotions are serialised by a separate lock held across the I/O, so the pointer moves in
    /// promotion order; [`Store::current`] never waits on it.
    ///
    /// `now` supplies the id's timestamp; a per-process counter keeps ids unique when two
    /// promotions share a `now`. Pruning never fails the promotion and never removes the current
    /// generation.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if any write, fsync, or rename fails. Until the final pointer
    /// update succeeds the previous current generation stays current.
    pub fn promote(
        &self,
        static_zip: &[u8],
        bundle: &FeedBundle,
        now: Timestamp,
    ) -> Result<GenerationId, StoreError> {
        let _guard = self
            .promote_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let nanos = now.as_nanosecond().max(0);
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        let id = format_id(nanos.cast_unsigned(), counter);
        let key = (nanos.cast_unsigned(), counter);

        let gens = self.dir.join(GENERATIONS);
        let tmp = self
            .dir
            .join(TMP)
            .join(format!("{id}-{}", std::process::id()));
        let result = self.write_generation(&tmp, &gens, &id, static_zip, bundle);
        if result.is_err() {
            let _ = fs::remove_dir_all(&tmp);
        }
        result?;

        let info =
            current_info(id.clone(), key).ok_or_else(|| StoreError::InvalidId(id.0.clone()))?;
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Some(info);
        self.prune(&gens, &id);
        Ok(id)
    }

    fn write_generation(
        &self,
        tmp: &Path,
        gens: &Path,
        id: &GenerationId,
        static_zip: &[u8],
        bundle: &FeedBundle,
    ) -> Result<(), StoreError> {
        fs::create_dir_all(tmp).map_err(io_err("create generation tmp dir", tmp))?;
        for kind in FileKind::ALL {
            let bytes = match kind {
                FileKind::StaticZip => static_zip,
                FileKind::TripUpdates => &bundle.trip_updates,
                FileKind::VehiclePositions => &bundle.vehicle_positions,
                FileKind::Alerts => &bundle.alerts,
            };
            let path = tmp.join(kind.file_name());
            let mut file = File::create_new(&path).map_err(io_err("create file", &path))?;
            file.write_all(bytes).map_err(io_err("write file", &path))?;
            file.sync_all().map_err(io_err("sync file", &path))?;
        }
        sync_dir(tmp)?;
        let dest = gens.join(&id.0);
        fs::rename(tmp, &dest).map_err(io_err("rename generation into place", &dest))?;
        sync_dir(gens)?;
        self.write_pointer(id)
    }

    /// Replaces the pointer file atomically: temp file, fsync, rename, fsync the directory.
    fn write_pointer(&self, id: &GenerationId) -> Result<(), StoreError> {
        let tmp = self
            .dir
            .join(TMP)
            .join(format!("pointer-{id}-{}", std::process::id()));
        let dest = self.dir.join(POINTER);
        let mut file = File::create(&tmp).map_err(io_err("create pointer", &tmp))?;
        file.write_all(id.0.as_bytes())
            .map_err(io_err("write pointer", &tmp))?;
        file.sync_all().map_err(io_err("sync pointer", &tmp))?;
        fs::rename(&tmp, &dest).map_err(io_err("replace pointer", &dest))?;
        sync_dir(&self.dir)
    }

    /// Deletes everything but the newest `keep` generations and the current one. Failures are
    /// skipped: a leftover generation is harmless and the next promotion retries.
    fn prune(&self, gens: &Path, current: &GenerationId) {
        let Ok(mut all) = list_complete(gens) else {
            return;
        };
        all.sort_unstable_by(|a, b| b.cmp(a));
        for key in all.into_iter().skip(self.keep) {
            let id = format_id(key.0, key.1);
            if id != *current {
                let _ = fs::remove_dir_all(gens.join(id.0));
            }
        }
    }

    /// The current generation, from memory (no disk I/O).
    #[must_use]
    pub fn current(&self) -> Option<CurrentInfo> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Reads one file of a generation. Blocking; async callers should use `spawn_blocking`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidId`] for an id that is not `digits-digits` (before touching
    /// the filesystem), [`StoreError::NotFound`] if the file does not exist, and
    /// [`StoreError::Io`] for other read failures.
    pub fn read(&self, id: &GenerationId, kind: FileKind) -> Result<Vec<u8>, StoreError> {
        if parse_id(&id.0).is_none() {
            return Err(StoreError::InvalidId(id.0.clone()));
        }
        let path = self
            .dir
            .join(GENERATIONS)
            .join(&id.0)
            .join(kind.file_name());
        fs::read(&path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                StoreError::NotFound(id.clone())
            } else {
                StoreError::Io {
                    stage: "read file",
                    path,
                    source,
                }
            }
        })
    }
}

/// `(nanos, counter)`, ordered by creation.
type IdKey = (u128, u64);

fn format_id(nanos: u128, counter: u64) -> GenerationId {
    GenerationId(format!("{nanos:019}-{counter:06}"))
}

/// Parses `[0-9]+-[0-9]+`; anything else (including values too large) is `None`.
fn parse_id(s: &str) -> Option<IdKey> {
    let (a, b) = s.split_once('-')?;
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit());
    if !digits(a) || !digits(b) {
        return None;
    }
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn current_info(id: GenerationId, key: IdKey) -> Option<CurrentInfo> {
    let created_at = Timestamp::from_nanosecond(i128::try_from(key.0).ok()?).ok()?;
    Some(CurrentInfo { id, created_at })
}

/// Keys of the generations under `gens` that have all four files. Anything else in the directory
/// (stray files, odd names, incomplete directories) is ignored.
fn list_complete(gens: &Path) -> Result<Vec<IdKey>, StoreError> {
    let mut out = Vec::new();
    for entry in fs::read_dir(gens).map_err(io_err("list generations", gens))? {
        let entry = entry.map_err(io_err("list generations", gens))?;
        let Some(key) = entry.file_name().to_str().and_then(parse_id) else {
            continue;
        };
        let dir = entry.path();
        if FileKind::ALL
            .iter()
            .all(|k| dir.join(k.file_name()).is_file())
        {
            out.push(key);
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_err("sync directory", dir))
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<(), StoreError> {
    // Windows cannot open a directory as a file; rename durability there is up to the OS.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn at(n: i128) -> Timestamp {
        Timestamp::from_nanosecond(n).unwrap()
    }

    fn bundle(tag: u8) -> FeedBundle {
        FeedBundle {
            trip_updates: vec![tag, 1],
            vehicle_positions: vec![tag, 2],
            alerts: vec![tag, 3],
        }
    }

    fn open(dir: &Path, keep: usize) -> Store {
        Store::open(dir, keep).unwrap()
    }

    fn read_all(s: &Store, id: &GenerationId) -> Vec<Vec<u8>> {
        FileKind::ALL
            .iter()
            .map(|k| s.read(id, *k).unwrap())
            .collect()
    }

    #[test]
    fn file_names() {
        let names: Vec<_> = FileKind::ALL.iter().map(|k| k.file_name()).collect();
        assert_eq!(
            names,
            [
                "static.zip",
                "trip-updates.pb",
                "vehicle-positions.pb",
                "alerts.pb"
            ]
        );
    }

    #[test]
    fn empty_store_has_no_current() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(open(d.path(), 3).current(), None);
    }

    #[test]
    fn promote_then_read_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 3);
        let id = s.promote(b"zip", &bundle(7), at(1_000)).unwrap();
        assert_eq!(s.read(&id, FileKind::StaticZip).unwrap(), b"zip");
        assert_eq!(s.read(&id, FileKind::TripUpdates).unwrap(), [7, 1]);
        assert_eq!(s.read(&id, FileKind::VehiclePositions).unwrap(), [7, 2]);
        assert_eq!(s.read(&id, FileKind::Alerts).unwrap(), [7, 3]);
    }

    #[test]
    fn generation_files_never_change_after_promote() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 5);
        let a = s.promote(b"zip-a", &bundle(1), at(1_000)).unwrap();
        let before = read_all(&s, &a);
        let b = s.promote(b"zip-b", &bundle(2), at(1_000)).unwrap();
        assert_ne!(a, b);
        assert_eq!(read_all(&s, &a), before);
        assert_eq!(s.read(&b, FileKind::StaticZip).unwrap(), b"zip-b");
    }

    #[test]
    fn current_points_at_latest() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 5);
        let _a = s.promote(b"a", &bundle(1), at(1_000)).unwrap();
        let b = s.promote(b"b", &bundle(2), at(2_000)).unwrap();
        let cur = s.current().unwrap();
        assert_eq!(cur.id, b);
        assert_eq!(cur.created_at, at(2_000));
    }

    #[test]
    fn crash_mid_write_leaves_previous_current() {
        let d = tempfile::tempdir().unwrap();
        let good = {
            let s = open(d.path(), 5);
            s.promote(b"good", &bundle(1), at(1_000)).unwrap()
        };
        let tmp = d.path().join(".tmp").join("x");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("static.zip"), b"partial").unwrap();
        fs::write(d.path().join("current"), "0000000000000009999-000001").unwrap();
        let s = open(d.path(), 5);
        assert_eq!(s.current().unwrap().id, good);
        assert_eq!(s.read(&good, FileKind::StaticZip).unwrap(), b"good");
        assert!(!tmp.exists());
    }

    #[test]
    fn garbage_pointer_and_incomplete_generation_are_ignored() {
        let d = tempfile::tempdir().unwrap();
        let good = {
            let s = open(d.path(), 5);
            s.promote(b"good", &bundle(1), at(1_000)).unwrap()
        };
        let incomplete = d.path().join("generations").join(format_id(9_999, 0).0);
        fs::create_dir_all(&incomplete).unwrap();
        fs::write(incomplete.join("static.zip"), b"x").unwrap();
        fs::create_dir_all(d.path().join("generations").join("not-an-id")).unwrap();
        fs::write(d.path().join("current"), [0xff, 0xfe, b'/']).unwrap();
        let s = open(d.path(), 5);
        assert_eq!(s.current().unwrap().id, good);
    }

    #[test]
    fn path_traversal_id_rejected() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 3);
        s.promote(b"a", &bundle(1), at(1)).unwrap();
        for bad in [
            "../x", "a/b", "", "1-2/..", "..", "1-", "-1", "1-2-3", "1_2",
        ] {
            let r = s.read(&GenerationId(bad.to_string()), FileKind::Alerts);
            assert!(matches!(r, Err(StoreError::InvalidId(_))), "{bad:?}: {r:?}");
        }
    }

    #[test]
    fn missing_generation_is_not_found() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 3);
        let r = s.read(&GenerationId("1-2".into()), FileKind::Alerts);
        assert!(matches!(r, Err(StoreError::NotFound(_))), "{r:?}");
    }

    #[test]
    fn prune_keeps_n() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 2);
        let ids: Vec<_> = (0..5)
            .map(|i| {
                s.promote(b"z", &bundle(i), at(1_000 + i128::from(i)))
                    .unwrap()
            })
            .collect();
        for id in &ids[..3] {
            assert!(matches!(
                s.read(id, FileKind::Alerts),
                Err(StoreError::NotFound(_))
            ));
        }
        for id in &ids[3..] {
            assert!(s.read(id, FileKind::Alerts).is_ok());
        }
        assert_eq!(
            fs::read_dir(d.path().join("generations")).unwrap().count(),
            2
        );
    }

    #[test]
    fn keep_one_never_deletes_current() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 1);
        for i in 0..4 {
            let id = s.promote(b"z", &bundle(i), at(i128::from(i) + 1)).unwrap();
            assert_eq!(s.current().unwrap().id, id);
            assert!(s.read(&id, FileKind::StaticZip).is_ok());
        }
        // keep = 0 is treated as 1.
        let s0 = open(d.path(), 0);
        let id = s0.promote(b"z", &bundle(9), at(50)).unwrap();
        assert!(s0.read(&id, FileKind::StaticZip).is_ok());
    }

    #[test]
    fn current_survives_even_if_older_by_clock() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 1);
        s.promote(b"z", &bundle(1), at(5_000)).unwrap();
        let id = s.promote(b"z", &bundle(2), at(1_000)).unwrap();
        assert_eq!(s.current().unwrap().id, id);
        assert!(s.read(&id, FileKind::StaticZip).is_ok());
    }

    #[test]
    fn reopen_recovers_current() {
        let d = tempfile::tempdir().unwrap();
        let id = {
            let s = open(d.path(), 3);
            s.promote(b"a", &bundle(1), at(1_000)).unwrap();
            s.promote(b"b", &bundle(2), at(2_000)).unwrap()
        };
        let s = open(d.path(), 3);
        let cur = s.current().unwrap();
        assert_eq!(cur.id, id);
        assert_eq!(cur.created_at, at(2_000));
        let next = s.promote(b"c", &bundle(3), at(2_000)).unwrap();
        assert_eq!(s.current().unwrap().id, next);
    }

    #[test]
    fn reopen_without_pointer_uses_newest_complete() {
        let d = tempfile::tempdir().unwrap();
        let id = {
            let s = open(d.path(), 3);
            s.promote(b"a", &bundle(1), at(1_000)).unwrap();
            s.promote(b"b", &bundle(2), at(2_000)).unwrap()
        };
        fs::remove_file(d.path().join("current")).unwrap();
        assert_eq!(open(d.path(), 3).current().unwrap().id, id);
    }

    #[test]
    fn ids_sort_in_creation_order() {
        let samples = [
            (0_u128, 0_u64),
            (0, 1),
            (9, 999_999),
            (10, 0),
            (999_999_999_999_999_999, 5),
            (1_000_000_000_000_000_000, 0),
            (9_999_999_999_999_999_999, 0),
        ];
        let ids: Vec<_> = samples.iter().map(|(n, c)| format_id(*n, *c).0).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
        assert_eq!(format_id(5, 7).0, "0000000000000000005-000007");
    }

    #[test]
    fn concurrent_promote_and_read() {
        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 1000);
        std::thread::scope(|scope| {
            for t in 0..4_u8 {
                let s = &s;
                scope.spawn(move || {
                    for i in 0..10_u8 {
                        let id = s.promote(&[t, i], &bundle(t), at(42)).unwrap();
                        assert_eq!(s.read(&id, FileKind::StaticZip).unwrap(), [t, i]);
                        let cur = s.current().unwrap();
                        for k in FileKind::ALL {
                            assert!(s.read(&cur.id, k).is_ok());
                        }
                    }
                });
            }
        });
        let ids: std::collections::HashSet<_> = fs::read_dir(d.path().join("generations"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(ids.len(), 40);
    }

    #[test]
    fn valid_pointer_wins_over_newer_orphan() {
        let d = tempfile::tempdir().unwrap();
        let a = {
            let s = open(d.path(), 5);
            s.promote(b"a", &bundle(1), at(1_000)).unwrap()
        };
        // A newer complete generation whose pointer update never happened.
        let b = format_id(9_000, 0);
        let b_dir = d.path().join("generations").join(&b.0);
        fs::create_dir_all(&b_dir).unwrap();
        for k in FileKind::ALL {
            fs::write(b_dir.join(k.file_name()), b"orphan").unwrap();
        }
        let pointer_before = fs::read(d.path().join("current")).unwrap();
        let s = open(d.path(), 5);
        assert_eq!(s.current().unwrap().id, a);
        assert_ne!(s.current().unwrap().id, b);
        assert_eq!(fs::read(d.path().join("current")).unwrap(), pointer_before);
        // The orphan is still readable by id, but not current.
        assert_eq!(s.read(&b, FileKind::Alerts).unwrap(), b"orphan");
    }

    #[cfg(unix)]
    #[test]
    fn failed_promote_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;

        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 5);
        let a = s.promote(b"a", &bundle(1), at(1_000)).unwrap();
        let before = read_all(&s, &a);
        let pointer_before = fs::read(d.path().join("current")).unwrap();

        let gens = d.path().join("generations");
        let set_mode = |mode| fs::set_permissions(&gens, fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o555);
        // As root the mode is not enforced; skip then.
        if fs::write(gens.join("probe"), b"x").is_ok() {
            set_mode(0o755);
            return;
        }
        let failed = s.promote(b"b", &bundle(2), at(2_000));
        set_mode(0o755);

        assert!(matches!(failed, Err(StoreError::Io { .. })), "{failed:?}");
        assert_eq!(s.current().unwrap().id, a);
        assert_eq!(fs::read(d.path().join("current")).unwrap(), pointer_before);
        assert_eq!(read_all(&s, &a), before);
        assert_eq!(fs::read_dir(&gens).unwrap().count(), 1);

        let c = s.promote(b"c", &bundle(3), at(3_000)).unwrap();
        assert_eq!(s.current().unwrap().id, c);
        assert_eq!(s.read(&c, FileKind::StaticZip).unwrap(), b"c");
    }

    #[test]
    fn concurrent_promote_and_read_with_pruning() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let d = tempfile::tempdir().unwrap();
        let s = open(d.path(), 2);
        let done = AtomicBool::new(false);
        let promoted = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..3_u8)
                .map(|t| {
                    let (s, promoted) = (&s, &promoted);
                    scope.spawn(move || {
                        for i in 0..15_u8 {
                            let id = s.promote(&[t, i], &bundle(t), at(42)).unwrap();
                            promoted.lock().unwrap().push(id);
                        }
                    })
                })
                .collect();
            for _ in 0..3 {
                let (s, done) = (&s, &done);
                scope.spawn(move || {
                    let mut last: Option<GenerationId> = None;
                    while !done.load(Ordering::Acquire) {
                        let Some(cur) = s.current() else { continue };
                        if let Some(prev) = &last {
                            // Padded ids: string order is creation order.
                            assert!(cur.id.0 >= prev.0, "current regressed");
                        }
                        for k in FileKind::ALL {
                            match s.read(&cur.id, k) {
                                Ok(_) | Err(StoreError::NotFound(_)) => {}
                                Err(e) => panic!("unexpected read error: {e}"),
                            }
                        }
                        last = Some(cur.id);
                    }
                });
            }
            for w in writers {
                w.join().unwrap();
            }
            done.store(true, Ordering::Release);
        });
        let newest = promoted
            .lock()
            .unwrap()
            .iter()
            .max_by(|a, b| a.0.cmp(&b.0))
            .cloned();
        let newest = newest.unwrap();
        assert_eq!(s.current().unwrap().id, newest);
        let pointer = fs::read_to_string(d.path().join("current")).unwrap();
        assert_eq!(pointer, newest.0);
        assert_eq!(
            fs::read_dir(d.path().join("generations")).unwrap().count(),
            2
        );
        assert_eq!(fs::read_dir(d.path().join(".tmp")).unwrap().count(), 0);
    }
}
