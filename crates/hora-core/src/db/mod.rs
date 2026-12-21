//! `SQLite` persistence layer (sqlx). All timestamps are unix epoch seconds (UTC).
//!
//! Connection and backup live here; the queries are grouped by table family in
//! the submodules and re-exported, so callers keep using `db::insert_check`,
//! `db::recent_incidents`, ...
//!
//! # The storage seam
//!
//! Every caller - the scheduler, the web layer, the CLI - holds a [`Store`] and
//! goes through the functions of this module; none of them sees sqlx or a
//! `SqlitePool`. Errors surface as [`Error`] / [`Result`]. That boundary is
//! where a second backend (a columnar "scale" mode for very large histories)
//! would plug in. `SQLite` stays the default and the reference: a second
//! backend would have to provide, with the same semantics (UTC epoch seconds,
//! `status` 0 down / 1 up / 2 degraded, newest-first orderings):
//!
//! - lifecycle: [`connect`] (schema creation and migrations), [`backup_into`],
//!   [`check_writable`], [`Store::ping`], and the maintenance surface of
//!   `hora compact` ([`Store::size`], [`size_report`], [`apply_retention`],
//!   [`vacuum_swap`] - the lock, [`lock_exclusive`], is a file beside the
//!   database and backend-neutral);
//! - the time series: [`insert_check`], [`insert_push`],
//!   [`insert_heartbeat_miss`], [`recent_checks`], [`check_samples`],
//!   [`last_heartbeat`];
//! - the aggregates the status page reads: [`window_stats_all`] and the
//!   [`WindowCache`] / [`DailyCache`] / [`SparklineCache`] fills,
//!   [`availability_all`], [`daily_all`], [`latency_series`],
//!   [`latency_hourly`], [`latency_percentiles_all`],
//!   [`latency_sparkline_all`];
//! - the roll-ups and retention: [`roll_up_recent`], [`downsample_hourly`],
//!   [`downsample_daily`], the prune of raw rows and orphans;
//! - the small relational tables: incidents, events, announcements,
//!   silences, planned maintenance windows, pushed alerts, certificates,
//!   domain expiry, release watch and
//!   the `meta` key/value store.
//!
//! The query functions take `&Store`, so a second implementation means turning
//! `Store` into an enum (or a trait object) over the backends, not touching
//! the callers. The conformance tests in `db/tests.rs` run against a
//! [`Store`], so they are the suite a second backend would have to pass.

#[macro_use]
mod sql;
mod aggregates;
mod annotations;
mod certs;
mod checks;
mod compact;
mod incidents;
mod maintenance;
mod push_updates;
mod release;
mod retention;
#[cfg(test)]
mod tests;
mod window;

pub use aggregates::{
    DayRow, Point, availability, availability_all, daily_all, latency_hourly,
    latency_percentiles_all, latency_series, latency_sparkline_all,
};
#[cfg(any(test, feature = "test-support"))]
pub use annotations::insert_silence;
pub(crate) use annotations::meta_delete;
pub use annotations::{
    Announcement, EventMarker, PushedAlert, Silence, active_announcements, active_silences,
    announcements_since, clear_announcements, clear_silences, events_since, insert_announcement,
    insert_event, insert_pushed_alert, insert_silences, instance_id, is_silenced,
    latest_event_before, meta_get, meta_set, pushed_alerts_since, recent_events,
    recent_pushed_alerts, silences_since,
};
pub use certs::{
    cert_all, cert_pin_fingerprint, domain_expiry, upsert_cert, upsert_cert_pin,
    upsert_domain_expiry,
};
pub use checks::{
    CheckSample, Heartbeat, Latest, check_samples, derive_confirmed_status, derive_status,
    derive_status_by_threshold, insert_check, insert_heartbeat_miss, insert_push, last_check_time,
    last_check_times, last_heartbeat, last_heartbeat_time, recent_checks,
};
pub use compact::{
    Compacted, DbLock, LockError, ObjectSize, SizeReport, StoreSize, apply_retention,
    check_not_lost, free_disk_bytes, lock_exclusive, lock_writers, real_path, size_report,
    vacuum_swap,
};
#[cfg(any(test, feature = "test-support"))]
pub use incidents::update_incident_end;
pub use incidents::{
    Incident, IncidentMarks, IncidentMarksCache, end_open_incidents, find_open_incident,
    forget_recovery, incident_by_id, incident_folded, incident_local_only, incident_marks,
    incident_notified, incident_owing_recovery, incidents_between, incidents_since,
    insert_incident_start, latest_incident_id, mark_incident_folded, mark_incident_notified,
    mark_incident_taken, mark_incident_unannounced, mark_recovery_taken, monitor_incidents,
    recent_incidents, recovery_owed, set_incident_local_only, set_incident_note,
    update_incident_vantage,
};
pub use maintenance::{
    MaintenanceWindow, NewMaintenanceWindow, delete_maintenance_window, end_maintenance_window,
    insert_maintenance_window, maintenance_window, maintenance_windows_between,
    maintenance_windows_since, pending_maintenance_windows,
};
pub(crate) use push_updates::PushSubscription;
pub use release::{StoredRelease, mark_release_notified, release_watch, upsert_release_watch};
pub(crate) use retention::prune;
pub use retention::{
    AGGREGATE_RETENTION_DAYS, downsample_daily, downsample_hourly, fill_latency_histograms,
    prune_daily, roll_up_recent,
};
pub use window::{DailyCache, SparklineCache, WindowCache, WindowStats, window_stats_all};

use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

/// `meta` key prefix recording since when a push monitor or watched peer has
/// been expecting its first heartbeat (`heartbeat_expected_since:<id>`).
pub(crate) const HEARTBEAT_EXPECTED_META_PREFIX: &str = "heartbeat_expected_since:";
/// `meta` key prefix recording the `cert_pin` the stored `cert_pins` key was
/// last checked against (`cert_pin_against:<id>` = the configured pin), so a
/// reported mismatch is not taken as reported against a *different* pin.
pub(crate) const CERT_PIN_AGAINST_META_PREFIX: &str = "cert_pin_against:";
/// `meta` key prefix holding a push monitor's or watched peer's latest
/// heartbeat (`last_heartbeat:<id>` = `[time, status, latency_ms, message]`,
/// or `null` when it is known never to have sent one). See
/// [`last_heartbeat`].
pub(crate) const LAST_HEARTBEAT_META_PREFIX: &str = "last_heartbeat:";

/// A storage error. Today the sqlx error itself; a second backend would make
/// this an enum over the backends' errors.
pub type Error = sqlx::Error;
/// A storage result.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The handle on the database every caller holds: cheap to clone (a shared
/// connection pool underneath), safe to use from any task. See the module
/// documentation for the seam it draws.
#[derive(Clone, Debug)]
pub struct Store {
    pool: SqlitePool,
    /// A second pool on the same file, for the status pages' reads (see
    /// [`Store::pages`]). `None` where one pool is all there is: an
    /// in-memory database, a one-shot command.
    pages: Option<SqlitePool>,
    /// Wakes a push monitor's task when one of its heartbeats is stored
    /// (see [`Store::subscribe_push`]); shared by every clone.
    push_updates: std::sync::Arc<push_updates::PushUpdates>,
    /// When [`Store::ping`] last got the write lock; shared by every clone.
    pinged: std::sync::Arc<tokio::sync::Mutex<Option<tokio::time::Instant>>>,
    /// How often a push monitor's latest heartbeat was read, for the tests
    /// that count what an evaluation strategy costs.
    #[cfg(test)]
    pub(crate) heartbeat_reads: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Store {
    fn from_pools(pool: SqlitePool, pages: Option<SqlitePool>) -> Self {
        Self {
            pool,
            pages,
            push_updates: std::sync::Arc::default(),
            pinged: std::sync::Arc::default(),
            #[cfg(test)]
            heartbeat_reads: std::sync::Arc::default(),
        }
    }

    /// A wakeup for every heartbeat stored for `id` from now on (by the push
    /// endpoint, a peer). It carries nothing: the
    /// database stays the record, the task reads it when woken.
    pub(crate) fn subscribe_push(&self, id: &str) -> PushSubscription {
        self.push_updates.subscribe(id)
    }

    /// The sqlx pool, for the query functions of this module only.
    pub(crate) fn sqlx(&self) -> &SqlitePool {
        &self.pool
    }

    /// Take the write lock and give it back, to tell a locked, read-only or
    /// wedged database from a live one. A `SELECT 1` never touches the file,
    /// and under WAL no read waits for a writer: both answer while not one
    /// check can be stored.
    ///
    /// `/healthz` pings on every request, from anyone: a success stands for
    /// [`PING_FRESH`], and callers take turns, so they cannot crowd the
    /// checks out of the lock.
    ///
    /// # Errors
    ///
    /// Whatever the database returns.
    pub async fn ping(&self) -> Result<()> {
        let mut pinged = self.pinged.lock().await;
        if pinged.is_some_and(|at| at.elapsed() < PING_FRESH) {
            return Ok(());
        }
        // `begin_with`, not a hand-written BEGIN: a caller that gives up
        // waiting must not leave the transaction open on a pooled connection.
        self.pool
            .begin_with("BEGIN IMMEDIATE")
            .await?
            .rollback()
            .await?;
        *pinged = Some(tokio::time::Instant::now());
        Ok(())
    }

    /// The handle the status pages read through: the same database, on
    /// connections of their own.
    ///
    /// The pages' queries are the slow ones (a month of history, a year of
    /// incidents) and anyone may ask for them. On the daemon's own pool,
    /// enough visitors at once made every check insert, every heartbeat and
    /// every step of an alert's delivery queue behind them: a busy page
    /// delayed the alerts it was there to show.
    #[must_use]
    pub fn pages(&self) -> Self {
        Self {
            pool: self.pages.clone().unwrap_or_else(|| self.pool.clone()),
            pages: None,
            push_updates: std::sync::Arc::clone(&self.push_updates),
            pinged: std::sync::Arc::clone(&self.pinged),
            #[cfg(test)]
            heartbeat_reads: std::sync::Arc::clone(&self.heartbeat_reads),
        }
    }

    /// Close every connection, waiting for in-flight queries to finish.
    pub async fn close(&self) {
        if let Some(pages) = &self.pages {
            pages.close().await;
        }
        self.pool.close().await;
    }

    /// A fresh, migrated in-memory database on a single connection (an
    /// in-memory `SQLite` database lives and dies with its connection, so a
    /// pool of several would see several databases). For tests.
    ///
    /// # Panics
    ///
    /// When the in-memory database cannot be opened or migrated.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn in_memory() -> Self {
        let options = SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("open in-memory database");
        migrator()
            .run(&pool)
            .await
            .expect("migrate in-memory database");
        Self::from_pools(pool, None)
    }

    /// The raw pool, for test fixtures that insert rows no public function
    /// writes (an old-format row, a forged timestamp). Never for product code.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fixture_pool(&self) -> &SqlitePool {
        &self.pool
    }
}

/// The embedded database migrations.
fn migrator() -> sqlx::migrate::Migrator {
    sqlx::migrate!("./migrations")
}

/// How long a successful [`Store::ping`] is taken as still true.
const PING_FRESH: Duration = Duration::from_secs(1);

/// Update the planner statistics (`sqlite_stat1`) of the tables that lack
/// them or changed size tenfold since. The default mask (a bare
/// `PRAGMA optimize`) only looks at the tables this very connection has
/// queried, so on a pool just opened it never ran anything; `0x10000` looks
/// at all of them, `0x10` caps what each ANALYZE reads (it stays in the
/// milliseconds however large `checks` is), `0x02` runs them.
pub(super) const OPTIMIZE: &str = "PRAGMA optimize = 0x10012";

/// Connections of the daemon's own pool.
const CORE_CONNECTIONS: u32 = 3;
/// Connections of the status pages' pool. With the page cache at 4 MiB a
/// connection, the two pools bound the daemon's cache memory at 36 MiB.
const PAGE_CONNECTIONS: u32 = 6;
/// The page cache of each connection, KiB.
const CACHE_KIB: u32 = 4000;

/// How big the two pools are, and the page cache of each connection: what
/// bounds the daemon's cache memory (`cache_kib` x every connection).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolSizing {
    /// Page cache per connection, KiB.
    pub cache_kib: u32,
    /// Connections of the daemon's own pool.
    pub core: u32,
    /// Connections of the status pages' pool.
    pub pages: u32,
}

impl Default for PoolSizing {
    fn default() -> Self {
        Self {
            cache_kib: CACHE_KIB,
            core: CORE_CONNECTIONS,
            pages: PAGE_CONNECTIONS,
        }
    }
}

impl PoolSizing {
    /// The sizing `[server] database` asks for: `cache_kib` for every
    /// connection, `max_connections` shared out a third (rounded up) to the
    /// daemon's pool and the rest to the pages', at least one each - 9 is
    /// the default 3 + 6, 4 is 2 + 2. Whatever it leaves out stays default.
    #[must_use]
    pub fn from_settings(settings: Option<&crate::config::DatabaseSettings>) -> Self {
        let mut sizing = Self::default();
        let Some(settings) = settings else {
            return sizing;
        };
        if let Some(cache_kib) = settings.cache_kib {
            sizing.cache_kib = cache_kib;
        }
        if let Some(total) = settings.max_connections {
            sizing.core = total.div_ceil(3).max(1);
            sizing.pages = total.saturating_sub(sizing.core).max(1);
        }
        sizing
    }
}

/// Open the pool (creating the file if needed, WAL mode) and run migrations,
/// sized as by default (see [`connect_sized`]).
///
/// # Errors
///
/// Returns an error if the database cannot be opened or migrations fail.
pub async fn connect(database_path: &str) -> anyhow::Result<Store> {
    connect_sized(database_path, PoolSizing::default()).await
}

/// [`connect`] with pools and page caches of the given size.
///
/// # Errors
///
/// Returns an error if the database cannot be opened or migrations fail.
///
/// Refuses to create a database where an interrupted compaction left the real
/// one under another name (see [`check_not_lost`]).
pub async fn connect_sized(database_path: &str, sizing: PoolSizing) -> anyhow::Result<Store> {
    // The database holds failure snippets, push payloads and incident detail, so
    // create it private (0600) rather than at the process umask. SQLite then
    // mirrors that mode onto the -wal/-shm sidecars it spawns.
    let path = database_path.to_owned();
    tokio::task::spawn_blocking(move || {
        check_not_lost(&path)?;
        precreate_private(&path)
    })
    .await??;
    let store = open_pools(
        options(database_path, sizing).create_if_missing(true),
        sizing,
    )
    .await?;
    migrator().run(&store.pool).await?;
    // Give the planner statistics before the first page builds. Without
    // `sqlite_stat1` it favors a full scan of the monitor-led index for the
    // 24h aggregates (seconds on a seasoned database); with stats it skip-scans
    // (`ANY(monitor_id) AND time>?`), milliseconds. A no-op on most boots
    // (see `OPTIMIZE`).
    sqlx::query(OPTIMIZE).execute(&store.pool).await?;
    Ok(store)
}

/// Open the database at `database_path` as it is, for a one-shot command:
/// never creates it, never migrates it. A daemon of an older version may be
/// running on it, and a migration would pull the schema from under its
/// queries. Check [`schema_state`] before relying on the current schema.
///
/// # Errors
///
/// Returns an error if the database is missing or cannot be opened.
pub async fn connect_existing(database_path: &str, sizing: PoolSizing) -> anyhow::Result<Store> {
    // The journal mode too: setting it writes to the file.
    let options = settings(database_path, sizing);
    Ok(open_pools(options, sizing).await?)
}

/// How a database's schema compares with the one this build works with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaState {
    /// Every migration is applied, and no other.
    Current,
    /// Migrations are pending: an older version wrote it last.
    Behind,
    /// It has migrations this build does not know: a newer version's.
    Ahead,
}

/// Compare the migrations applied to the database with this build's.
///
/// # Errors
///
/// Returns an error if a query fails.
pub async fn schema_state(store: &Store) -> Result<SchemaState> {
    let migrated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = '_sqlx_migrations')",
    )
    .fetch_one(&store.pool)
    .await?;
    if !migrated {
        return Ok(SchemaState::Behind);
    }
    let applied: std::collections::HashSet<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success")
            .fetch_all(&store.pool)
            .await?
            .into_iter()
            .collect();
    let known: std::collections::HashSet<i64> = migrator()
        .iter()
        .map(|migration| migration.version)
        .collect();
    Ok(if !applied.is_subset(&known) {
        SchemaState::Ahead
    } else if applied.len() < known.len() {
        SchemaState::Behind
    } else {
        SchemaState::Current
    })
}

/// The settings the daemon's connections open with.
fn options(database_path: &str, sizing: PoolSizing) -> SqliteConnectOptions {
    settings(database_path, sizing).journal_mode(SqliteJournalMode::Wal)
}

/// The settings every connection opens with, none of which changes the file.
fn settings(database_path: &str, sizing: PoolSizing) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(database_path)
        // NORMAL is the recommended durability level under WAL: writes fsync only
        // at checkpoint, not on every probe insert. Safe for this time series -
        // at worst a power loss drops the last few checks.
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        // Keep the hot pages resident across the 5s summary rebuilds
        // (negative = KiB: 4 MiB rather than the 2 MiB default). The cache is
        // per connection and the two pools hold nine, so this is also the
        // ceiling of the daemon's page-cache memory: 36 MiB, where the
        // previous 16 MiB each allowed 128 MiB once the database outgrew it.
        // What falls out is still in the OS page cache, a copy away.
        // `[server] database` sizes both (see `PoolSizing`).
        .pragma("cache_size", format!("-{}", sizing.cache_kib))
        // A checkpoint rewinds the WAL but leaves the file at its high-water
        // mark, so one burst (long reads pinning a snapshot while the prune
        // writes) kept 100 MB+ on disk. Truncate it back to 64 MiB after a
        // checkpoint instead.
        .pragma("journal_size_limit", "67108864")
}

async fn open_pools(options: SqliteConnectOptions, sizing: PoolSizing) -> Result<Store> {
    // Two pools on the one file (see `Store::pages`). The daemon's own:
    // one writer at a time is all SQLite allows, so a few connections cover
    // the scheduler's inserts and the reads an alert needs.
    let pool = SqlitePoolOptions::new()
        .max_connections(sizing.core)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options.clone())
        .await?;

    // The pages': WAL lets readers run beside the writer, so a roomy pool
    // keeps the parallel summary queries from queueing. Opened lazily: a
    // one-shot command (`hora silence`, `hora tune`) never touches it.
    let pages = SqlitePoolOptions::new()
        .max_connections(sizing.pages)
        .min_connections(0)
        // Fail fast under contention instead of the 30s default; a slow monitor
        // query then degrades just that card, not the whole page.
        .acquire_timeout(Duration::from_secs(10))
        .connect_lazy_with(options);
    Ok(Store::from_pools(pool, Some(pages)))
}

/// Create the database file with owner-only (0600) permissions before sqlx opens
/// it, so secrets in the time series aren't world-readable. A no-op for an
/// in-memory database, an existing file, or a non-Unix platform (where file
/// modes don't apply).
#[cfg(unix)]
fn precreate_private(database_path: &str) -> anyhow::Result<()> {
    use anyhow::Context as _;

    // `file:` URIs are skipped wholesale: parsing them (query params, mode=memory)
    // isn't worth it for a spelling Hora never documents. An operator who points a
    // `file:` URI at a real on-disk database owns its permissions.
    if database_path == ":memory:" || database_path.starts_with("file:") {
        return Ok(());
    }
    match create_private(database_path) {
        Ok(()) => Ok(()),
        // Already there (or another opener won the race): keep its mode.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err).with_context(|| format!("creating database file {database_path}")),
    }
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn precreate_private(_database_path: &str) -> anyhow::Result<()> {
    Ok(())
}

/// Create `path` as a new, empty file - owner-only (0600) on Unix. Fails with
/// `AlreadyExists` when anything is already there, atomically (no
/// check-then-create window).
fn create_private(path: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path).map(drop)
}

/// Whether the existing database at `database_path` opens and takes the
/// write lock, without writing anything: `BEGIN IMMEDIATE` takes the reserved
/// lock (it fails on a read-only mount), `ROLLBACK` releases it. Never creates
/// nor migrates a database (`hora doctor`).
///
/// # Errors
///
/// The open or lock error, as text.
pub async fn check_writable(database_path: &str) -> std::result::Result<(), String> {
    let options = SqliteConnectOptions::new()
        .filename(database_path)
        .busy_timeout(Duration::from_secs(2));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|err| err.to_string())?;
    let writable = sqlx::raw_sql("BEGIN IMMEDIATE; ROLLBACK;")
        .execute(&pool)
        .await;
    pool.close().await;
    writable
        .map(drop)
        .map_err(|err| format!("not writable: {err}"))
}

/// Copy the database into `dest` with `VACUUM INTO`: a consistent, compacted
/// snapshot taken through `SQLite` itself, safe while the daemon is writing
/// (a WAL reader does not block the writer). The source is opened read-only,
/// so a backup never creates or migrates a database.
///
/// # Errors
///
/// Returns an error if `dest` already exists, the source cannot be opened, or
/// the copy fails.
pub async fn backup_into(database_path: &str, dest: &str) -> anyhow::Result<()> {
    use anyhow::Context as _;

    // Claim the destination first, empty and owner-only (0600) like the live
    // database: VACUUM INTO accepts an empty file and keeps its mode, so the
    // snapshot is never readable at the process umask, not even briefly.
    // `create_new` also makes the "never overwrite a backup" check atomic.
    let target = dest.to_owned();
    match tokio::task::spawn_blocking(move || create_private(&target)).await? {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            anyhow::bail!("destination {dest} already exists; refusing to overwrite a backup")
        }
        Err(err) => return Err(err).with_context(|| format!("creating {dest}")),
    }

    let copied = vacuum_into(database_path, dest).await;
    if copied.is_err() {
        // Don't leave the empty placeholder behind: it would block a retry.
        let target = dest.to_owned();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(target)).await;
    }
    copied
}

async fn vacuum_into(database_path: &str, dest: &str) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let options = SqliteConnectOptions::new()
        .filename(database_path)
        .read_only(true)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| format!("opening {database_path} read-only"))?;
    let copied = sqlx::query("VACUUM INTO ?")
        .bind(dest)
        .execute(&pool)
        .await
        .with_context(|| format!("copying into {dest}"));
    pool.close().await;
    copied.map(|_| ())
}
