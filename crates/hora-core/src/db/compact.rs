//! Offline maintenance behind `hora compact`: the exclusive lock the daemon
//! holds, the size report, retention on demand, and the `VACUUM INTO` + swap
//! that gives the free pages back to the filesystem.
//!
//! SQLite never shrinks its file on its own: rows deleted by retention leave
//! free pages that later inserts reuse, but the file keeps its high-water
//! mark. Rewriting it needs the database to itself, so the daemon holds an
//! advisory lock on `<db>.lock` for as long as it runs, and compaction takes
//! the same lock or refuses. CLI commands hold `<db>.writers.lock` shared
//! while they have the database open, and compaction takes it exclusive, so
//! a command never writes into a file that is being replaced.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqliteLockingMode, SqlitePoolOptions,
};
use sqlx::{ConnectOptions as _, Connection as _};

use super::Store;
use crate::config::Config;

/// The file `database_path` names, symbolic links followed: what the locks
/// and a compaction's files sit beside, so that every spelling of the path
/// agrees on them. Works for a database that does not exist yet.
#[must_use]
pub fn real_path(database_path: &str) -> PathBuf {
    let mut path = PathBuf::from(database_path);
    // As many links as the kernel follows.
    for _ in 0..40 {
        if let Ok(real) = path.canonicalize() {
            return real;
        }
        // A link to a file that is missing: go on from its target.
        let Ok(target) = std::fs::read_link(&path) else {
            break;
        };
        path = path.parent().unwrap_or(Path::new("")).join(target);
    }
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match (dir.canonicalize(), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => path,
    }
}

/// Refuse a database that is missing while a compaction's `.bak` or
/// `.compact` sits beside its path: the history is in one of them, and
/// creating an empty database at the path would hide that. (A compaction no
/// longer leaves this behind; one of an older version could, and so can a
/// file moved by hand.)
///
/// # Errors
///
/// When the database is missing and one of the two exists.
pub fn check_not_lost(database_path: &str) -> anyhow::Result<()> {
    if in_memory_or_uri(database_path) {
        return Ok(());
    }
    let path = real_path(database_path);
    if path.exists() {
        return Ok(());
    }
    for (suffix, what) in [
        ("bak", "the original an interrupted hora compact set aside"),
        ("compact", "the copy an interrupted hora compact wrote"),
    ] {
        let left = sibling(&path, suffix);
        anyhow::ensure!(
            !left.exists(),
            "{} is missing, but {} is there: {what}. Rename it to {} to get the history back, \
             or move it elsewhere to start with an empty database",
            path.display(),
            left.display(),
            path.display()
        );
    }
    Ok(())
}

/// A database no path on disk stands for, or none Hora can tell.
fn in_memory_or_uri(database_path: &str) -> bool {
    database_path == ":memory:" || database_path.starts_with("file:")
}

/// The exclusive advisory lock on `<db>.lock`: held by the daemon for its
/// whole life and by `hora compact` while it rewrites the file. Released when
/// dropped, and by the kernel if the process dies.
#[derive(Debug)]
pub struct DbLock {
    _file: std::fs::File,
    path: PathBuf,
}

impl DbLock {
    /// The lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Why the lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another process holds it: a running daemon, or a compaction.
    Busy(PathBuf),
    /// The lock file could not be opened.
    Io(PathBuf, std::io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(path) => write!(
                f,
                "{} is held by another Hora process (the daemon, or a running hora compact)",
                path.display()
            ),
            Self::Io(path, err) => write!(f, "cannot open {}: {err}", path.display()),
        }
    }
}

impl std::error::Error for LockError {}

/// Take the exclusive lock on `<database_path>.lock`, without waiting.
/// `Ok(None)` for an in-memory database or a `file:` URI, which no other
/// process can share.
///
/// # Errors
///
/// [`LockError::Busy`] when another process holds it; [`LockError::Io`] when
/// the lock file cannot be created.
pub fn lock_exclusive(database_path: &str) -> Result<Option<DbLock>, LockError> {
    take_lock(database_path, "lock", true)
}

/// Take the lock on `<database_path>.writers.lock`, without waiting: shared
/// for every CLI command that opens the database (several run at once, next
/// to the daemon), exclusive for `hora compact` while it rewrites the file.
/// The daemon's own lock keeps the daemon out of a compaction; this one keeps
/// out the commands that write beside it (`announce`, `event`, `silence`...),
/// whose rows would otherwise land in the file about to be swapped away.
///
/// # Errors
///
/// [`LockError::Busy`] when the other mode is held (a compaction runs, or a
/// command still has the database open); [`LockError::Io`] when the lock file
/// cannot be created.
pub fn lock_writers(database_path: &str, exclusive: bool) -> Result<Option<DbLock>, LockError> {
    take_lock(database_path, "writers.lock", exclusive)
}

fn take_lock(
    database_path: &str,
    suffix: &str,
    exclusive: bool,
) -> Result<Option<DbLock>, LockError> {
    if in_memory_or_uri(database_path) {
        return Ok(None);
    }
    let database = real_path(database_path);
    let path = sibling(&database, suffix);
    let mut options = std::fs::OpenOptions::new();
    // Never truncated nor removed: deleting a lock file another process has
    // open is how two holders end up locking two different files.
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        // A read-only mount (a backup container): a shared lock only needs
        // the file open, and without one to open no compaction has run here,
        // nor could.
        Err(err)
            if !exclusive
                && matches!(
                    err.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
        {
            match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(LockError::Io(path, err)),
            }
        }
        Err(err) => return Err(LockError::Io(path, err)),
    };
    share_ownership(&file, &database);
    let taken = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match taken {
        Ok(()) => Ok(Some(DbLock { _file: file, path })),
        Err(std::fs::TryLockError::WouldBlock) => Err(LockError::Busy(path)),
        Err(std::fs::TryLockError::Error(err)) => Err(LockError::Io(path, err)),
    }
}

/// Give a lock file the database's owner: created by a command run with
/// `sudo`, it was root's alone (0600), and the daemon could not open it at its
/// next start. Best effort: only root can, and only root needs to.
fn share_ownership(lock: &std::fs::File, database: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (Ok(ours), Ok(theirs)) = (lock.metadata(), std::fs::metadata(database)) else {
            return;
        };
        if (ours.uid(), ours.gid()) != (theirs.uid(), theirs.gid()) {
            let _ = std::os::unix::fs::fchown(lock, Some(theirs.uid()), Some(theirs.gid()));
        }
    }
    #[cfg(not(unix))]
    let _ = (lock, database);
}

/// The database's size from its header counters: O(1), cheap enough for an
/// operator endpoint refreshed every few seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreSize {
    /// Pages in use plus free pages, in bytes (the file, without its WAL).
    pub db_bytes: u64,
    /// Free pages, in bytes: what `hora compact` gives back at the least.
    pub free_bytes: u64,
}

impl Store {
    /// The size of the database file and of its free pages.
    ///
    /// # Errors
    ///
    /// Whatever the pragmas return.
    pub async fn size(&self) -> super::Result<StoreSize> {
        let (page_size, page_count, freelist): (i64, i64, i64) = sqlx::query_as(
            "SELECT page_size, page_count, freelist_count \
             FROM pragma_page_size, pragma_page_count, pragma_freelist_count",
        )
        .fetch_one(self.sqlx())
        .await?;
        let bytes = |pages: i64| u64::try_from(pages.saturating_mul(page_size)).unwrap_or(0);
        Ok(StoreSize {
            db_bytes: bytes(page_count),
            free_bytes: bytes(freelist),
        })
    }
}

/// One table or index, as `dbstat` measures it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectSize {
    pub name: String,
    /// The table it belongs to (itself for a table).
    pub table: String,
    pub index: bool,
    /// Bytes of the pages it occupies.
    pub bytes: u64,
    /// Bytes of those pages holding nothing (fragmentation).
    pub unused_bytes: u64,
}

/// What `hora compact --dry-run` reports.
#[derive(Debug, Clone)]
pub struct SizeReport {
    pub size: StoreSize,
    /// Per table and index, largest first; `None` when this SQLite has no
    /// `dbstat` (the estimate then counts the free pages only).
    pub objects: Option<Vec<ObjectSize>>,
    /// The file size a rewrite should come out at: the pages in use minus
    /// their unused space.
    pub estimated_bytes_after: u64,
}

impl SizeReport {
    /// What a rewrite should give back.
    #[must_use]
    pub fn estimated_gain(&self) -> u64 {
        self.size
            .db_bytes
            .saturating_sub(self.estimated_bytes_after)
    }
}

/// Measure every table and index with `dbstat`. Reads every page of the
/// file, so it takes a while on a large database (it is a read: the daemon
/// is not slowed beyond the I/O).
///
/// # Errors
///
/// Whatever the queries return.
pub async fn size_report(store: &Store) -> super::Result<SizeReport> {
    /// One `dbstat` row per b-tree, with its schema entry.
    #[derive(sqlx::FromRow)]
    struct Row {
        name: String,
        tbl_name: String,
        kind: String,
        pgsize: i64,
        unused: i64,
    }
    let size = store.size().await?;
    let rows: super::Result<Vec<Row>> = sqlx::query_as(
        "SELECT s.name AS name, COALESCE(m.tbl_name, s.name) AS tbl_name, \
                COALESCE(m.type, 'table') AS kind, s.pgsize AS pgsize, s.unused AS unused \
         FROM dbstat AS s LEFT JOIN sqlite_schema AS m ON m.name = s.name \
         WHERE s.aggregate = TRUE \
         ORDER BY s.pgsize DESC",
    )
    .fetch_all(store.sqlx())
    .await;
    let bytes = |n: i64| u64::try_from(n).unwrap_or(0);
    let objects = match rows {
        Ok(rows) => Some(
            rows.into_iter()
                .map(|row| ObjectSize {
                    name: row.name,
                    table: row.tbl_name,
                    index: row.kind == "index",
                    bytes: bytes(row.pgsize),
                    unused_bytes: bytes(row.unused),
                })
                .collect::<Vec<_>>(),
        ),
        // A SQLite built without SQLITE_ENABLE_DBSTAT_VTAB.
        Err(sqlx::Error::Database(err)) if err.message().contains("dbstat") => None,
        Err(err) => return Err(err),
    };
    let unused: u64 = objects
        .iter()
        .flatten()
        .map(|object| object.unused_bytes)
        .sum();
    Ok(SizeReport {
        size,
        estimated_bytes_after: size
            .db_bytes
            .saturating_sub(size.free_bytes)
            .saturating_sub(unused),
        objects,
    })
}

/// Free space on the filesystem holding `path`, when the platform can tell.
#[must_use]
#[allow(
    clippy::useless_conversion,
    reason = "the statvfs fields are 32-bit on some targets"
)]
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stats = nix::sys::statvfs::statvfs(dir).ok()?;
        Some(u64::from(stats.blocks_available()).saturating_mul(u64::from(stats.fragment_size())))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Apply the retention now instead of at the next maintenance tick: roll the
/// ended hours and days up, prune every table to its window, and sweep the
/// rows of monitors removed from the config - after their 7-day grace, or
/// right away with `purge_removed`. Returns the roll-up and clean-up steps that
/// failed; the raw checks a failed roll-up left out are kept.
///
/// # Errors
///
/// Returns an error if a query fails.
pub async fn apply_retention(
    store: &Store,
    config: &Config,
    purge_removed: bool,
) -> anyhow::Result<Vec<String>> {
    // Offline (the daemon is stopped): nothing waits on the write lock, so
    // the delete slices run back to back.
    super::retention::prune_with(
        store,
        config,
        purge_removed,
        &super::retention::Pace::offline(),
    )
    .await
}

/// How a compaction went.
#[derive(Debug, Clone)]
pub struct Compacted {
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Where the previous file was kept, with `--keep`.
    pub backup: Option<PathBuf>,
    pub elapsed: Duration,
}

/// Rewrite the database into a sibling file with `VACUUM INTO` and swap it in
/// place of the original (an atomic rename), keeping the original as
/// `<db>.bak` when `keep` is set. The caller must hold the [`DbLock`] (proof
/// that no daemon has the file open) and hands over the store, which is
/// closed first.
///
/// The database's path names a complete database at every step: a failure (a
/// full disk, a crash) leaves the original there as it was, plus at worst a
/// stale `<db>.compact` that the next run removes. A symbolic link is
/// followed, the file it points to replaced. The new file has the owner and
/// the mode of the old one.
///
/// # Errors
///
/// When `<db>.bak` already exists with `keep`, another process has the
/// database open, the new file cannot be given the original's owner, or a
/// step fails.
pub async fn vacuum_swap(
    _lock: &DbLock,
    store: Store,
    database_path: &str,
    keep: bool,
) -> anyhow::Result<Compacted> {
    let started = std::time::Instant::now();
    let path = real_path(database_path);
    let tmp = sibling(&path, "compact");
    let backup = keep.then(|| sibling(&path, "bak"));
    if let Some(backup) = &backup {
        // A second name of the database itself: a run that stopped between
        // its two last steps. Nothing is lost with it.
        if same_file(&path, backup) {
            std::fs::remove_file(backup)
                .with_context(|| format!("removing stale {}", backup.display()))?;
        }
        anyhow::ensure!(
            backup.symlink_metadata().is_err(),
            "{} already exists; move it away first",
            backup.display()
        );
    }
    let bytes_before = store.size().await?.db_bytes;
    store.close().await;

    // Held until the swap is done: nobody writes to the original once it is
    // being copied.
    let mut original = open_alone(&path).await?;
    let swapped = match write_copy(&mut original, &path, &tmp).await {
        Ok(()) => swap(&path, &tmp, backup.as_deref()),
        Err(err) => Err(err),
    };
    let _ = original.close().await;
    if let Err(err) = swapped {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    let bytes_after = std::fs::metadata(&path).map_or(0, |meta| meta.len());
    Ok(Compacted {
        bytes_before,
        bytes_after,
        backup,
        elapsed: started.elapsed(),
    })
}

/// `<path>.<suffix>`, next to the database.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Whether both paths are names (hard links) of one file.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let id = |path: &Path| {
            path.symlink_metadata()
                .ok()
                .map(|meta| (meta.dev(), meta.ino()))
        };
        id(a).is_some_and(|a| id(b) == Some(a))
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// Open the database on one connection that has it to itself. Leaving the
/// WAL mode does both things the swap needs, or fails: it takes the
/// exclusive lock, which any other open connection refuses (a daemon started
/// through another path, a `sqlite3` shell), and it moves the whole WAL into
/// the main file and deletes it - one left beside the new file would be
/// replayed into it. The daemon sets the mode again when it opens the file.
async fn open_alone(path: &Path) -> anyhow::Result<SqliteConnection> {
    let in_use = || {
        format!(
            "{} cannot be opened exclusively (is another process using it?)",
            path.display()
        )
    };
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .locking_mode(SqliteLockingMode::Exclusive)
        .journal_mode(SqliteJournalMode::Delete)
        .busy_timeout(Duration::from_secs(5))
        .connect()
        .await
        .with_context(in_use)?;
    // In the exclusive locking mode the lock outlives the transaction.
    sqlx::raw_sql("BEGIN EXCLUSIVE; COMMIT;")
        .execute(&mut conn)
        .await
        .with_context(in_use)?;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut conn)
        .await?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    anyhow::ensure!(
        mode == "delete" && !Path::new(&wal).exists(),
        "{} still has a write-ahead log; the database is untouched",
        path.display()
    );
    Ok(conn)
}

/// Copy the database `original` is open on into `tmp`, complete, checked, on
/// disk, and with the owner and mode of `path`.
async fn write_copy(
    original: &mut SqliteConnection,
    path: &Path,
    tmp: &Path,
) -> anyhow::Result<()> {
    // Ours: a previous run that died mid-copy (the lock proves none runs now).
    if tmp.symlink_metadata().is_ok() {
        std::fs::remove_file(tmp).with_context(|| format!("removing stale {}", tmp.display()))?;
    }
    let tmp_text = tmp
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", tmp.display()))?;
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    super::create_private(tmp_text).with_context(|| format!("creating {}", tmp.display()))?;
    // Before the copy, which can take long: this is the step that depends on
    // who runs the command.
    match_owner(&meta, path, tmp)?;
    sqlx::query("VACUUM INTO ?")
        .bind(tmp_text)
        .execute(original)
        .await
        .with_context(|| format!("copying into {}", tmp.display()))?;
    check_copy(tmp_text).await?;
    std::fs::set_permissions(tmp, meta.permissions())
        .with_context(|| format!("setting the mode of {}", tmp.display()))?;
    std::fs::File::open(tmp)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("syncing {}", tmp.display()))
}

/// Give `tmp` the owner and group of the database: a compaction run with
/// `sudo` otherwise left a file the daemon could no longer open.
fn match_owner(meta: &std::fs::Metadata, path: &Path, tmp: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (uid, gid) = (meta.uid(), meta.gid());
        let ours = std::fs::metadata(tmp)?;
        if (ours.uid(), ours.gid()) != (uid, gid) {
            std::os::unix::fs::chown(tmp, Some(uid), Some(gid)).with_context(|| {
                format!(
                    "{} belongs to user {uid}, group {gid}, and the rewritten file cannot be \
                     given to them: run hora compact as that user, or as root. The database is \
                     untouched",
                    path.display()
                )
            })?;
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, path, tmp);
    Ok(())
}

/// Put `tmp` in place of `path`, keeping the original as `backup` if asked.
/// The backup is a second name for the original, made first: between the two
/// steps the database's path still names the original. (Renaming it away
/// left an instant without a database at the path, and a daemon started then
/// created an empty one.)
fn swap(path: &Path, tmp: &Path, backup: Option<&Path>) -> anyhow::Result<()> {
    // The copy's own directory entry, before anything relies on it.
    sync_dir(path);
    if let Some(backup) = backup {
        std::fs::hard_link(path, backup).with_context(|| {
            format!(
                "keeping the original as {} (a filesystem without hard links cannot: run hora \
                 backup, then hora compact without --keep). The database is untouched",
                backup.display()
            )
        })?;
        sync_dir(path);
    }
    if let Err(err) = std::fs::rename(tmp, path) {
        if let Some(backup) = backup {
            let _ = std::fs::remove_file(backup);
        }
        return Err(err).with_context(|| format!("replacing {}", path.display()));
    }
    sync_dir(path);
    Ok(())
}

/// A cheap sanity check of the copy before it replaces the original: it
/// opens, and holds the same schema.
async fn check_copy(path: &str) -> anyhow::Result<()> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| format!("opening the copy {path}"))?;
    let tables: super::Result<i64> =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE name = 'checks'")
            .fetch_one(&pool)
            .await;
    pool.close().await;
    anyhow::ensure!(
        tables.with_context(|| format!("reading the copy {path}"))? == 1,
        "the copy {path} has no checks table; the original is untouched"
    );
    Ok(())
}

/// Make the renames durable (best effort: not every platform syncs a
/// directory).
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        if let Ok(handle) = std::fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh on-disk database in its own temp directory.
    fn temp_db(tag: &str) -> (PathBuf, String) {
        let dir = std::env::temp_dir().join(format!(
            "hora-compact-{tag}-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hora.db").to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn the_lock_is_exclusive_until_dropped() {
        let (dir, path) = temp_db("lock");
        let held = lock_exclusive(&path)
            .unwrap()
            .expect("a file database locks");
        assert!(matches!(lock_exclusive(&path), Err(LockError::Busy(_))));
        drop(held);
        assert!(lock_exclusive(&path).unwrap().is_some());
        assert!(lock_exclusive(":memory:").unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn commands_share_the_writers_lock_and_compaction_excludes_them() {
        let (dir, path) = temp_db("writers");
        // Two commands at once (an announce while an event is recorded).
        let first = lock_writers(&path, false).unwrap().unwrap();
        let second = lock_writers(&path, false).unwrap().unwrap();
        // A compaction waits for both to finish.
        assert!(matches!(lock_writers(&path, true), Err(LockError::Busy(_))));
        drop((first, second));
        let compacting = lock_writers(&path, true).unwrap().unwrap();
        // A command started during the rewrite refuses.
        assert!(matches!(
            lock_writers(&path, false),
            Err(LockError::Busy(_))
        ));
        // The daemon's lock is a different file: commands never wait for it.
        let daemon = lock_exclusive(&path).unwrap().unwrap();
        drop(compacting);
        assert!(lock_writers(&path, false).unwrap().is_some());
        drop(daemon);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn compaction_shrinks_the_file_and_keeps_every_row() {
        let (dir, path) = temp_db("vacuum");
        let store = super::super::connect(&path).await.unwrap();
        // Bulky rows, most then deleted: free pages the file keeps.
        sqlx::query(
            "WITH RECURSIVE n(value) AS (SELECT 1 UNION ALL SELECT value + 1 FROM n \
                                         WHERE value < 4000) \
             INSERT INTO checks (time, monitor_id, status, error) \
             SELECT value, 'm', 0, printf('%.500c', 'x') FROM n",
        )
        .execute(store.sqlx())
        .await
        .unwrap();
        sqlx::query("DELETE FROM checks WHERE time > 100")
            .execute(store.sqlx())
            .await
            .unwrap();
        let report = size_report(&store).await.unwrap();
        assert!(report.size.free_bytes > 1_000_000, "{report:?}");
        assert!(report.objects.as_ref().is_some_and(|objects| {
            objects
                .iter()
                .any(|object| object.name == "checks" && !object.index)
        }));
        assert!(report.estimated_gain() >= report.size.free_bytes);

        let lock = lock_exclusive(&path).unwrap().unwrap();
        let done = vacuum_swap(&lock, store, &path, true).await.unwrap();
        assert!(done.bytes_after < done.bytes_before / 2, "{done:?}");
        let backup = done.backup.expect("--keep keeps the original");
        assert!(backup.exists());
        assert!(!PathBuf::from(format!("{path}.compact")).exists());
        assert!(!PathBuf::from(format!("{path}-wal")).exists());

        // The swapped-in file is the database, rows and schema intact.
        let store = super::super::connect(&path).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM checks")
            .fetch_one(store.sqlx())
            .await
            .unwrap();
        assert_eq!(rows, 100);
        assert_eq!(store.size().await.unwrap().free_bytes, 0);
        store.close().await;
        // A second --keep would overwrite the first backup: refused.
        let again = super::super::connect(&path).await.unwrap();
        let error = vacuum_swap(&lock, again, &path, true).await.unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    async fn database(path: &str) {
        let store = super::super::connect(path).await.unwrap();
        store.close().await;
    }

    /// The original gets a second name before the new file takes its path:
    /// whichever step fails, the path names a whole database.
    #[test]
    fn the_path_names_a_database_at_every_step_of_the_swap() {
        let (dir, path) = temp_db("steps");
        let path = PathBuf::from(path);
        let (tmp, backup) = (sibling(&path, "compact"), sibling(&path, "bak"));
        std::fs::write(&path, "original").unwrap();

        // No copy to put in place: the backup's name goes again.
        assert!(swap(&path, &tmp, Some(&backup)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert!(!backup.exists());

        // A backup already there is never overwritten.
        std::fs::write(&tmp, "copy").unwrap();
        std::fs::write(&backup, "older").unwrap();
        assert!(swap(&path, &tmp, Some(&backup)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert_eq!(std::fs::read(&backup).unwrap(), b"older");

        std::fs::remove_file(&backup).unwrap();
        swap(&path, &tmp, Some(&backup)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"copy");
        assert_eq!(std::fs::read(&backup).unwrap(), b"original");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An older version could stop between its two renames; the daemon then
    /// started on an empty database.
    #[tokio::test]
    async fn a_missing_database_with_its_backup_beside_it_is_not_created_anew() {
        let (dir, path) = temp_db("lost");
        database(&path).await;
        for left in ["bak", "compact"] {
            let left = format!("{path}.{left}");
            std::fs::rename(&path, &left).unwrap();
            let error = super::super::connect(&path).await.unwrap_err();
            assert!(error.to_string().contains(&*left), "{error}");
            assert!(!Path::new(&path).exists());
            std::fs::rename(&left, &path).unwrap();
        }
        // The database there, a kept backup is no trouble.
        std::fs::copy(&path, format!("{path}.bak")).unwrap();
        database(&path).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn compaction_follows_a_link_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, path) = temp_db("link");
        let link = dir.join("elsewhere").join("link.db");
        std::fs::create_dir(dir.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink("../hora.db", &link).unwrap();
        let link = link.to_str().unwrap();
        // Dangling still: both spellings already agree.
        assert_eq!(real_path(link), real_path(&path));
        database(&path).await;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        // One lock, whichever way the path is written.
        let lock = lock_exclusive(link).unwrap().unwrap();
        assert!(matches!(lock_exclusive(&path), Err(LockError::Busy(_))));
        let store = super::super::connect(link).await.unwrap();
        let done = vacuum_swap(&lock, store, link, true).await.unwrap();
        assert!(Path::new(link).symlink_metadata().unwrap().is_symlink());
        assert!(Path::new(&path).symlink_metadata().unwrap().is_file());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640, "{mode:o}");
        assert_eq!(done.backup, Some(sibling(&real_path(&path), "bak")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Whoever has the file open without the lock (a `sqlite3` shell, a
    /// daemon that knows it under another name) would go on writing into the
    /// replaced file.
    #[tokio::test]
    async fn compaction_refuses_a_database_open_elsewhere() {
        let (dir, path) = temp_db("open");
        let store = super::super::connect(&path).await.unwrap();
        let other = super::super::connect(&path).await.unwrap();
        let lock = lock_exclusive(&path).unwrap().unwrap();
        let error = vacuum_swap(&lock, store, &path, true).await.unwrap_err();
        assert!(error.to_string().contains("exclusively"), "{error:#}");
        assert!(!sibling(&real_path(&path), "bak").exists());
        assert!(!sibling(&real_path(&path), "compact").exists());

        other.close().await;
        let store = super::super::connect(&path).await.unwrap();
        vacuum_swap(&lock, store, &path, false).await.unwrap();
        // Nothing left over, and the daemon opens it in WAL mode as before.
        let store = super::super::connect(&path).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(store.sqlx())
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        store.close().await;
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["hora.db", "hora.db.lock"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A crash between the last two steps leaves the backup as a second name
    /// of the database: the next run is not stopped by it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_backup_that_is_the_database_itself_is_made_again() {
        let (dir, path) = temp_db("again");
        let store = super::super::connect(&path).await.unwrap();
        std::fs::hard_link(&path, format!("{path}.bak")).unwrap();
        std::fs::write(format!("{path}.compact"), "half a copy").unwrap();
        let lock = lock_exclusive(&path).unwrap().unwrap();
        let done = vacuum_swap(&lock, store, &path, true).await.unwrap();
        let backup = done.backup.unwrap();
        assert!(backup.exists() && !same_file(&real_path(&path), &backup));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
