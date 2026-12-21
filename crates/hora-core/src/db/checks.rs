//! Raw check rows: probe results, push heartbeats and missed heartbeats.

use super::{LAST_HEARTBEAT_META_PREFIX, Store};

use crate::probe::{FailureKind, Outcome};
use crate::status::{CheckStatus, MonitorState};

/// Latest stored check for a monitor.
#[derive(Debug, sqlx::FromRow)]
pub struct Latest {
    pub time: i64,
    pub latency_ms: Option<i64>,
    pub status: CheckStatus,
    /// Failure reason (or response snippet) when the check was not up.
    pub error: Option<String>,
    /// What kind of failure `error` describes; `None` on rows written before
    /// the kind was stored.
    pub reason: Option<FailureKind>,
}

/// Where a check row came from (the `checks.source` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckSource {
    /// The scheduler probed (or ran) the monitor.
    Probe,
    /// An explicit heartbeat on `/api/push/{id}`.
    Push,
    /// The scheduler recorded an overdue heartbeat as down.
    Miss,
}

impl CheckSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Push => "push",
            Self::Miss => "miss",
        }
    }
}

/// One row of `checks`, as written by the scheduler or the push endpoint.
struct CheckRow<'a> {
    time: i64,
    monitor_id: &'a str,
    status: CheckStatus,
    latency_ms: Option<i64>,
    status_code: Option<i64>,
    error: Option<&'a str>,
    reason: Option<FailureKind>,
    source: CheckSource,
}

/// The single `checks` insert. `UNIQUE(monitor_id, time)` makes same-second
/// writes collide, and who wins depends on the source: an explicit push
/// overwrites whatever holds its second (a `status=up` then `status=down`
/// within one second keeps the failure; a push landing in the second of a
/// recorded miss replaces the miss, so the heartbeat that ends the streak is
/// not lost). Probes and misses never overwrite: a same-second duplicate probe
/// is a no-op, and a miss must not erase the push it raced with.
async fn insert_check_row(
    db: impl sqlx::SqliteExecutor<'_>,
    row: CheckRow<'_>,
) -> sqlx::Result<()> {
    let sql = if row.source == CheckSource::Push {
        "INSERT INTO checks \
            (time, monitor_id, status, latency_ms, status_code, error, reason, source) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(monitor_id, time) DO UPDATE SET \
            status = excluded.status, latency_ms = excluded.latency_ms, \
            status_code = excluded.status_code, error = excluded.error, \
            reason = excluded.reason, source = excluded.source"
    } else {
        // Never over a heartbeat. Over anything else: the row in its place is
        // one a clock that ran ahead left there.
        "INSERT INTO checks \
            (time, monitor_id, status, latency_ms, status_code, error, reason, source) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(monitor_id, time) DO UPDATE SET \
            status = excluded.status, latency_ms = excluded.latency_ms, \
            status_code = excluded.status_code, error = excluded.error, \
            reason = excluded.reason, source = excluded.source \
         WHERE checks.source != 'push'"
    };
    sqlx::query(sql)
        .bind(row.time)
        .bind(row.monitor_id)
        .bind(row.status)
        .bind(row.latency_ms)
        .bind(row.status_code)
        .bind(row.error)
        .bind(row.reason.map(FailureKind::code))
        .bind(row.source.as_str())
        .execute(db)
        .await?;
    Ok(())
}

/// Insert one probe result.
///
/// # Errors
///
/// Returns an error if the insert fails.
pub async fn insert_check(store: &Store, monitor_id: &str, outcome: &Outcome) -> sqlx::Result<()> {
    insert_check_row(
        store.sqlx(),
        CheckRow {
            time: jiff::Timestamp::now().as_second(),
            monitor_id,
            status: outcome.status,
            latency_ms: outcome.latency_ms,
            status_code: outcome.status_code,
            error: outcome.error.as_deref(),
            reason: outcome.reason,
            source: CheckSource::Probe,
        },
    )
    .await
}

/// Record an overdue heartbeat (push monitor or watched peer) as a down check,
/// marked as a miss so it is never mistaken for an explicit `status=down` push
/// (see [`last_heartbeat`]). A push already holding this second wins.
///
/// # Errors
///
/// Returns an error if the insert fails.
pub async fn insert_heartbeat_miss(
    store: &Store,
    monitor_id: &str,
    kind: FailureKind,
    reason: &str,
) -> sqlx::Result<()> {
    insert_heartbeat_miss_at(
        store,
        monitor_id,
        kind,
        reason,
        jiff::Timestamp::now().as_second(),
    )
    .await
}

pub(super) async fn insert_heartbeat_miss_at(
    store: &Store,
    monitor_id: &str,
    kind: FailureKind,
    reason: &str,
    time: i64,
) -> sqlx::Result<()> {
    insert_check_row(
        store.sqlx(),
        CheckRow {
            time,
            monitor_id,
            status: CheckStatus::Down,
            latency_ms: None,
            status_code: None,
            error: Some(reason),
            reason: Some(kind),
            source: CheckSource::Miss,
        },
    )
    .await
}

/// Record a heartbeat pushed via the API.
/// The last push within a second wins over whatever held that second.
///
/// # Errors
///
/// Returns an error if the insert fails.
pub async fn insert_push(
    store: &Store,
    monitor_id: &str,
    status: CheckStatus,
    latency_ms: Option<i64>,
    message: Option<&str>,
) -> sqlx::Result<()> {
    insert_push_at(
        store,
        monitor_id,
        status,
        latency_ms,
        message,
        jiff::Timestamp::now().as_second(),
    )
    .await
}

pub(super) async fn insert_push_at(
    store: &Store,
    monitor_id: &str,
    status: CheckStatus,
    latency_ms: Option<i64>,
    message: Option<&str>,
    time: i64,
) -> sqlx::Result<()> {
    let mut tx = store.sqlx().begin().await?;
    insert_check_row(
        &mut *tx,
        CheckRow {
            time,
            monitor_id,
            status,
            latency_ms,
            status_code: None,
            error: message,
            // The job's own words: free text, never shown publicly.
            reason: message.map(|_| FailureKind::Pushed),
            source: CheckSource::Push,
        },
    )
    .await?;
    // With the row, so the two never disagree (see `last_heartbeat`).
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, json_array(?, ?, ?, ?)) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(format!("{LAST_HEARTBEAT_META_PREFIX}{monitor_id}"))
    .bind(time)
    .bind(status)
    .bind(latency_ms)
    .bind(message)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // Only once it is stored, so the woken task reads it.
    store.push_updates.notify(monitor_id);
    Ok(())
}

/// How far ahead of the clock a check may be stamped and still count as
/// recent: a small step back of the clock, not one that ran a day ahead.
const RECENT_AHEAD_SECS: i64 = 60;

/// The last `limit` checks for a monitor, newest first. One query serves both the
/// current status (from the statuses) and the latest sample (the first row).
/// Checks stamped in the future - recorded while the clock ran ahead - are
/// left out: they would stay "the latest" until the clock caught up with them.
///
/// # Errors
///
/// Returns an error if the query fails.
pub async fn recent_checks(
    store: &Store,
    monitor_id: &str,
    limit: i64,
) -> sqlx::Result<Vec<Latest>> {
    sqlx::query_as::<_, Latest>(
        "SELECT time, latency_ms, status, error, reason FROM checks \
         WHERE monitor_id = ? AND time <= ? ORDER BY time DESC LIMIT ?",
    )
    .bind(monitor_id)
    .bind(jiff::Timestamp::now().as_second() + RECENT_AHEAD_SECS)
    .bind(limit)
    .fetch_all(store.sqlx())
    .await
}

/// A stored check reduced to what `hora tune` replays: when it ran, its status,
/// the latency sample, if any, and whether it is a heartbeat that did not come.
#[derive(Debug, sqlx::FromRow)]
pub struct CheckSample {
    pub time: i64,
    pub status: CheckStatus,
    pub latency_ms: Option<i64>,
    pub missed: bool,
}

/// Every stored check for a monitor since `since`, oldest first - the raw
/// material [`crate::tune`] replays against alternative thresholds. Raw rows
/// survive the monitor's full retention window (default 90 days): the hourly
/// roll-up only *copies* them into `checks_hourly`, so this reaches as far
/// back as retention.
///
/// # Errors
///
/// Returns an error if the query fails.
pub async fn check_samples(
    store: &Store,
    monitor_id: &str,
    since: i64,
) -> sqlx::Result<Vec<CheckSample>> {
    sqlx::query_as::<_, CheckSample>(
        "SELECT time, status, latency_ms, source = 'miss' AS missed FROM checks \
         WHERE monitor_id = ? AND time >= ? ORDER BY time ASC",
    )
    .bind(monitor_id)
    .bind(since)
    .fetch_all(store.sqlx())
    .await
}

/// The timestamp of a monitor's most recent check, if any (push staleness).
///
/// # Errors
///
/// Returns an error if the query fails.
pub async fn last_check_time(store: &Store, monitor_id: &str) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MAX(time) FROM checks WHERE monitor_id = ? AND time <= unixepoch() + 60",
    )
    .bind(monitor_id)
    .fetch_one(store.sqlx())
    .await
}

/// [`last_check_time`] of several monitors in one statement: one primary-key
/// seek per id, without a round trip per monitor through the pool. Monitors
/// with no check are absent from the result.
///
/// # Errors
///
/// Returns an error if the query fails.
pub async fn last_check_times(
    store: &Store,
    monitor_ids: &[&str],
) -> sqlx::Result<std::collections::HashMap<String, i64>> {
    if monitor_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let ids =
        serde_json::to_string(monitor_ids).map_err(|err| sqlx::Error::Encode(Box::new(err)))?;
    let rows: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT ids.value, (SELECT time FROM checks WHERE monitor_id = ids.value \
         AND time <= unixepoch() + 60 ORDER BY time DESC LIMIT 1) FROM json_each(?) AS ids",
    )
    .bind(ids)
    .fetch_all(store.sqlx())
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, time)| time.map(|time| (id, time)))
        .collect())
}

/// The most recent heartbeat of a push monitor or watched peer: an explicit
/// push of any status (an `up`, a `degraded`, or a `down` carrying the job's
/// own message), never a recorded miss.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Heartbeat {
    pub time: i64,
    /// As pushed.
    pub status: CheckStatus,
    pub latency_ms: Option<i64>,
    /// The pushed `msg`, if any.
    pub error: Option<String>,
}

/// The columns of a `meta` heartbeat copy: all null for a monitor known never
/// to have sent one.
type HeartbeatCopy = (
    Option<i64>,
    Option<CheckStatus>,
    Option<i64>,
    Option<String>,
);

/// A monitor's most recent heartbeat, ignoring recorded misses. Heartbeat
/// staleness must be measured from this, not from [`last_check_time`]: a
/// recorded miss has a fresh timestamp, so using the latter would reset the
/// staleness clock every tick and mask a continuing outage (the monitor would
/// flap down/up and never confirm down).
///
/// An explicit `status=down` push *is* a heartbeat - the job ran and said it
/// failed - so it keeps the clock fresh and its status and message drive the
/// alert. Rows written before the `source` column existed are read as they
/// always were: positive statuses are heartbeats, downs are misses.
///
/// It is read from `meta`, where every push leaves a copy, not from the
/// checks: finding it there means walking back over every miss recorded since
/// (months of them for a dead job, on each evaluation), and it is gone once
/// retention has pruned it - a yearly job was then overdue with its last run
/// on time. A monitor without a copy yet (its last push predates the copies)
/// is looked up in its checks; the first prune then makes the copy
/// ([`copy_last_heartbeats`]).
///
/// # Errors
///
/// Returns an error if the query fails.
pub async fn last_heartbeat(store: &Store, monitor_id: &str) -> sqlx::Result<Option<Heartbeat>> {
    #[cfg(test)]
    store
        .heartbeat_reads
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let copy: Option<HeartbeatCopy> = sqlx::query_as(
        "SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'), \
                json_extract(value, '$[2]'), json_extract(value, '$[3]') \
             FROM meta WHERE key = ?",
    )
    .bind(format!("{LAST_HEARTBEAT_META_PREFIX}{monitor_id}"))
    .fetch_optional(store.sqlx())
    .await?;
    if let Some((time, status, latency_ms, error)) = copy {
        return Ok(time.zip(status).map(|(time, status)| Heartbeat {
            time,
            status,
            latency_ms,
            error,
        }));
    }
    sqlx::query_as::<_, Heartbeat>(
        "SELECT time, status, latency_ms, error FROM checks \
         WHERE monitor_id = ? AND (source = 'push' OR (source = 'probe' AND status != 0)) \
         ORDER BY time DESC LIMIT 1",
    )
    .bind(monitor_id)
    .fetch_optional(store.sqlx())
    .await
}

/// Make the `meta` copy [`last_heartbeat`] reads for each of `monitor_ids`
/// that has none, before retention can prune the check it is made from. Once
/// per monitor; every later push keeps the copy current.
pub(super) async fn copy_last_heartbeats(store: &Store, monitor_ids: &[&str]) -> sqlx::Result<()> {
    let ids =
        serde_json::to_string(monitor_ids).map_err(|err| sqlx::Error::Encode(Box::new(err)))?;
    // OR IGNORE: a push stored meanwhile is fresher.
    sqlx::query(
        "INSERT OR IGNORE INTO meta (key, value) \
         SELECT ?1 || ids.value, COALESCE(( \
            SELECT json_array(time, status, latency_ms, error) FROM checks \
            WHERE monitor_id = ids.value \
              AND (source = 'push' OR (source = 'probe' AND status != 0)) \
            ORDER BY time DESC LIMIT 1), 'null') \
         FROM json_each(?2) AS ids \
         WHERE NOT EXISTS (SELECT 1 FROM meta WHERE key = ?1 || ids.value)",
    )
    .bind(LAST_HEARTBEAT_META_PREFIX)
    .bind(ids)
    .execute(store.sqlx())
    .await?;
    Ok(())
}

/// The timestamp of a monitor's most recent heartbeat (see [`last_heartbeat`]).
///
/// # Errors
///
/// Returns an error if the query fails.
pub async fn last_heartbeat_time(store: &Store, monitor_id: &str) -> sqlx::Result<Option<i64>> {
    Ok(last_heartbeat(store, monitor_id)
        .await?
        .map(|beat| beat.time))
}

/// A monitor's current status from its recent checks (newest first): a single
/// failure only counts as `degraded` until `threshold` consecutive failures
/// confirm `down` - except a missed heartbeat, which is down at once, as the
/// scheduler alerts on it at once (see `FailureKind::is_missed_heartbeat`).
#[must_use]
pub fn derive_status(recent: &[Latest], threshold: i64) -> MonitorState {
    let missed = recent.first().is_some_and(|latest| {
        latest.status == CheckStatus::Down
            && latest.reason.is_some_and(FailureKind::is_missed_heartbeat)
    });
    if missed {
        MonitorState::Down
    } else {
        derive_status_by_threshold(recent, threshold)
    }
}

/// [`derive_status`] for a monitor whose open incident is known: an incident
/// is opened when the outage is confirmed and closed by the first check that
/// passes, so with one open a failing monitor is down however few failures
/// are stored. The scheduler counts looks, the history counts rows, and a
/// job that pushed `status=down` once is looked at several times: it alerted
/// while the page still said "degraded".
#[must_use]
pub fn derive_confirmed_status(
    recent: &[Latest],
    threshold: i64,
    incident_open: bool,
) -> MonitorState {
    let failing = recent
        .first()
        .is_some_and(|latest| latest.status == CheckStatus::Down);
    if incident_open && failing {
        MonitorState::Down
    } else {
        derive_status(recent, threshold)
    }
}

/// [`derive_status`] without the missed-heartbeat rule: every failure, a
/// miss included, needs `threshold` in a row. A watched peer's status: its
/// alert keeps the threshold (a peer's silence is weighed with the mesh).
#[must_use]
pub fn derive_status_by_threshold(recent: &[Latest], threshold: i64) -> MonitorState {
    let Some(latest) = recent.first() else {
        return MonitorState::Unknown;
    };
    match latest.status {
        CheckStatus::Up => MonitorState::Up,
        CheckStatus::Degraded => MonitorState::Degraded,
        CheckStatus::Down => {
            let needed = usize::try_from(threshold).unwrap_or(usize::MAX);
            // Only the `threshold` newest count: a caller that read more
            // rows than that must not have an older success undo a
            // confirmed down.
            if recent.len() >= needed
                && recent
                    .iter()
                    .take(needed)
                    .all(|check| check.status == CheckStatus::Down)
            {
                MonitorState::Down
            } else {
                MonitorState::Degraded
            }
        }
    }
}
