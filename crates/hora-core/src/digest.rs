//! The periodic digest: a recap of the last seven days through the
//! notification channels - "this week: 99.97 %, 2 incidents, budget 18 min of
//! 43 min left". All the data already exists (checks, incidents, SLOs); this
//! just words it. By construction it never alerts, so it carries zero
//! false-positive risk - the one notification that is allowed to be routine.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use crate::db::Store;
use hora_notify::Event;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::SECONDS_PER_DAY;
use crate::config::Config;
use crate::notifications::Notifiers;
use crate::{db, fmt, slo};

/// Where the last-sent timestamp persists, so a restart neither double-sends
/// nor forgets - and a send missed while the daemon was down catches up.
const META_KEY: &str = "digest_last_sent";

/// The window the digest covers.
const DIGEST_DAYS: i64 = 7;

/// Cap on the rendered summary, comfortably under the strictest channel
/// limit (Discord embeds: 4096 chars).
const MAX_SUMMARY_CHARS: usize = 3500;

/// Spawn the digest task. It self-gates on the `[digest]` config section and
/// re-reads it on every wake-up, so adding (or editing) the section on a live
/// reload takes effect without a restart. A shutdown signal stops it between
/// ticks.
#[must_use]
pub fn spawn(
    store: Store,
    config: watch::Receiver<Arc<Config>>,
    notifier: Notifiers,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut sent = None;
        loop {
            let snapshot = config.borrow().clone();
            let sleep_secs = match &snapshot.digest {
                Some(digest) => tick(&store, &snapshot, digest, &notifier, &mut sent).await,
                // No [digest] yet: check back occasionally for a live reload.
                None => 300,
            };
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(sleep_secs)) => {}
                _ = shutdown.changed() => break,
            }
        }
    })
}

/// How long a digest that reached nobody is tried again, every hour. Past
/// that the week's is given up: a day-old recap is stale, and a channel that
/// is broken for good is the watchdog's business.
const RETRY_FOR_SECS: i64 = SECONDS_PER_DAY;

/// One evaluation: send if a scheduled occurrence has passed since the last
/// send, and return how long to sleep. Sleeps are capped at an hour so a
/// reloaded schedule applies reasonably soon. `sent` is the last send as this
/// process knows it: with a database that cannot be written, the stored one
/// stays in the past and the digest would go out at every look.
async fn tick(
    store: &Store,
    config: &Config,
    digest: &crate::config::Digest,
    notifier: &Notifiers,
    sent: &mut Option<i64>,
) -> u64 {
    // Validated at config load; a parse failure here is defensive only.
    let Ok(cron) = crate::config::parse_cron(&digest.schedule) else {
        warn!("invalid digest schedule {:?}", digest.schedule);
        return 3600;
    };
    let now = jiff::Timestamp::now().as_second();

    // First run ever: baseline now, so enabling the digest mid-week waits for
    // the next scheduled slot instead of firing immediately.
    let stored = match db::meta_get(store, META_KEY).await {
        Ok(value) => value.and_then(|value| value.parse().ok()),
        // Taken for "never sent", it would skip the digest that is due.
        Err(err) if sent.is_none() => {
            warn!("failed to read digest state, trying again: {err:#}");
            return 60;
        }
        Err(_) => None,
    };
    let last_sent = if let Some(last_sent) = stored.max(*sent) {
        last_sent
    } else {
        *sent = Some(now);
        store_last_sent(store, now).await;
        now
    };

    let Some(due) = next_occurrence(&cron, last_sent) else {
        warn!(
            "digest schedule {:?} has no next occurrence",
            digest.schedule
        );
        return 3600;
    };
    if due > now {
        return u64::try_from(due - now).unwrap_or(3600).clamp(1, 3600);
    }

    // Due (or missed while the daemon was down): send one digest, however
    // many occurrences were missed, and move the baseline to now.
    let delivered = match build_summary(store, config, now).await {
        Ok((period, summary)) => {
            info!(%period, "sending digest");
            crate::alert_once::dispatch(
                notifier,
                Event::Digest {
                    period: &period,
                    summary: &summary,
                },
                digest.notify.as_deref(),
                "digest",
            )
            .await
        }
        Err(err) => {
            warn!("failed to build the digest: {err:#}");
            false
        }
    };
    // One that reached nobody stays due for a day: a relay down on Monday
    // morning must not cost the week's recap.
    if !delivered && now - due < RETRY_FOR_SECS {
        return 3600;
    }
    *sent = Some(now);
    store_last_sent(store, now).await;
    60
}

/// The first scheduled occurrence strictly after `last_sent`.
fn next_occurrence(cron: &croner::Cron, last_sent: i64) -> Option<i64> {
    let from = crate::clock::CronTime(last_sent);
    Some(cron.find_next_occurrence(&from, false).ok()?.0)
}

async fn store_last_sent(store: &Store, now: i64) {
    if let Err(err) = db::meta_set(store, META_KEY, &now.to_string()).await {
        warn!("failed to store digest state: {err:#}");
    }
}

/// Build the digest for the seven days ending at `now`: `(period, summary)`.
/// One line per monitor in configuration order - uptime, incidents in the
/// window, error budget when an SLO is configured.
///
/// # Errors
///
/// Returns an error if a database read fails.
pub async fn build_summary(
    store: &Store,
    config: &Config,
    now: i64,
) -> anyhow::Result<(String, String)> {
    let since = now - DIGEST_DAYS * SECONDS_PER_DAY;
    let period = format!(
        "{} \u{2192} {}",
        fmt::short_date(since),
        fmt::short_date(now)
    );

    // A week of checks: the hourly roll-ups plus the raw edges, not a scan
    // of every raw row in the window.
    let availability: std::collections::HashMap<String, (i64, i64)> =
        db::window_stats_all(store, since)
            .await?
            .into_iter()
            .map(|(id, stats)| (id, (stats.available, stats.total)))
            .collect();
    // Incidents that overlapped the window: still open, ended inside it, or
    // started inside it. Selected in SQL, so a busy week is never truncated.
    // Only of the monitors listed below: one removed since keeps its incidents
    // for a while, and a total no line explains reads as a mistake.
    let mut incidents = db::incidents_between(store, since, now).await?;
    incidents.retain(|incident| config.find_monitor(&incident.monitor_id).is_some());
    let ongoing = incidents.iter().filter(|i| i.ended_at.is_none()).count();

    // The error budgets read the daily counts, as the page does: the raw
    // checks may be kept for less than an SLO window.
    let slo_days = config
        .monitors
        .iter()
        .filter(|monitor| monitor.slo_uptime.is_some())
        .map(crate::config::Monitor::slo_window_days)
        .max();
    let daily = match slo_days {
        Some(days) => db::daily_all(store, slo::window_start(days, now), now).await?,
        None => std::collections::HashMap::new(),
    };

    let (mut up_sum, mut total_sum) = (0_i64, 0_i64);
    let mut lines = Vec::with_capacity(config.monitors.len());
    for monitor in &config.monitors {
        let (up, total) = availability.get(&monitor.id).copied().unwrap_or((0, 0));
        up_sum += up;
        total_sum += total;

        let mut line = format!("- {}: {}", monitor.name, fmt::pct(up, total));
        let count = incidents
            .iter()
            .filter(|incident| incident.monitor_id == monitor.id)
            .count();
        if count > 0 {
            let plural = if count > 1 { "s" } else { "" };
            let _ = write!(line, ", {count} incident{plural}");
        }
        if let Some(slo_bp) = monitor.slo_uptime {
            let days = daily.get(&monitor.id).map_or_default(Vec::as_slice);
            line.push_str(&budget_phrase(monitor, days, slo_bp, now));
        }
        lines.push(line);
    }

    let incident_count = incidents.len();
    let plural = if incident_count == 1 { "" } else { "s" };
    let mut summary = format!(
        "{} overall, {incident_count} incident{plural}",
        fmt::pct(up_sum, total_sum)
    );
    if ongoing > 0 {
        let _ = write!(summary, " ({ongoing} ongoing)");
    }
    for line in lines {
        // Bound the whole text under the strictest channel limit; the page
        // has the full picture, the digest is the headline.
        if summary.len() + line.len() + 1 > MAX_SUMMARY_CHARS {
            summary.push_str("\n(more monitors omitted)");
            break;
        }
        summary.push('\n');
        summary.push_str(&line);
    }
    Ok((period, summary))
}

/// `", budget 18 min of 43 min left (30 d)"` for a monitor with an SLO - or how far
/// over budget it is.
fn budget_phrase(
    monitor: &crate::config::Monitor,
    days: &[db::DayRow],
    slo_bp: u32,
    now: i64,
) -> String {
    let window_days = monitor.slo_window_days();
    let budget = slo::budget_minutes(window_days, slo_bp);
    let remaining = slo::remaining_from_days(days, window_days, slo_bp, monitor.interval_secs, now);
    if remaining >= 0 {
        format!(
            ", budget {} of {} left ({window_days} d)",
            fmt::duration(remaining.saturating_mul(60)),
            fmt::duration(budget.saturating_mul(60))
        )
    } else {
        format!(
            ", budget exhausted ({} over, {window_days} d)",
            fmt::duration(remaining.saturating_neg().saturating_mul(60))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_occurrence_is_strictly_after_last_sent() {
        let cron: croner::Cron = "0 8 * * 1".parse().unwrap(); // Mondays 08:00
        // 2026-06-08 was a Monday; sent exactly at 08:00 UTC.
        let sent = crate::clock::parse_rfc3339("2026-06-08T08:00:00Z").unwrap();
        let next = next_occurrence(&cron, sent).unwrap();
        let expected = crate::clock::parse_rfc3339("2026-06-15T08:00:00Z").unwrap();
        assert_eq!(next, expected);
    }

    fn config(url: &str) -> Config {
        crate::config::parse(&format!(
            r#"
            [page]
            [server]
            [digest]
            schedule = "* * * * *"
            [[channels]]
            name = "hook"
            type = "webhook"
            url = "{url}"
            [[monitors]]
            id = "api"
            name = "API"
            target = "https://example.com"
            interval_secs = 60
            slo_uptime = 99.0
            slo_window_days = 2
            "#
        ))
        .expect("config")
    }

    fn notifier(config: &Config) -> Notifiers {
        crate::notifications::shared(config, &crate::http::client(None).unwrap())
    }

    /// The database takes no write any more: the digest goes out once, not at
    /// every look.
    #[tokio::test]
    async fn a_read_only_database_does_not_repeat_the_digest() {
        let (url, posts) = crate::testing::webhook_sink().await;
        let (config, store) = (config(&url), Store::in_memory().await);
        let notifier = notifier(&config);
        let digest = config.digest.as_ref().expect("a digest");
        let long_ago = jiff::Timestamp::now().as_second() - 3600;
        store_last_sent(&store, long_ago).await;
        sqlx::query("PRAGMA query_only = 1")
            .execute(store.sqlx())
            .await
            .unwrap();
        let mut sent = None;
        for _ in 0..3 {
            tick(&store, &config, digest, &notifier, &mut sent).await;
        }
        assert_eq!(crate::testing::events(&posts), ["digest"]);
        assert_eq!(last_sent(&store).await, Some(long_ago));
    }

    async fn last_sent(store: &Store) -> Option<i64> {
        let value = db::meta_get(store, META_KEY).await.expect("readable");
        value.and_then(|value| value.parse().ok())
    }

    /// A digest no channel took stays due, hour after hour, for a day.
    #[tokio::test]
    async fn a_digest_nobody_took_stays_due_for_a_day() {
        let config = config(&crate::testing::webhook_refusing().await);
        let store = Store::in_memory().await;
        let notifier = notifier(&config);
        let digest = config.digest.as_ref().expect("a digest");
        let now = jiff::Timestamp::now().as_second();
        let mut sent = None;
        store_last_sent(&store, now - 7200).await;
        assert_eq!(
            tick(&store, &config, digest, &notifier, &mut sent).await,
            3600
        );
        assert_eq!(sent, None);
        assert_eq!(last_sent(&store).await, Some(now - 7200));

        store_last_sent(&store, now - 2 * SECONDS_PER_DAY).await;
        tick(&store, &config, digest, &notifier, &mut sent).await;
        assert!(sent.is_some(), "given up after a day");
    }

    /// Incidents of a monitor no longer listed are not in the total, and the
    /// budget counts what the raw checks no longer hold.
    #[tokio::test]
    async fn the_summary_counts_what_its_lines_show() {
        let (config, store) = (config("http://127.0.0.1:1/"), Store::in_memory().await);
        for id in ["api", "gone"] {
            db::insert_incident_start(&store, id, None, None, None, &[], None, None)
                .await
                .unwrap();
        }
        let now = jiff::Timestamp::now().as_second();
        // Yesterday, rolled up and pruned: half of it down.
        let yesterday = (now / SECONDS_PER_DAY - 1) * SECONDS_PER_DAY;
        sqlx::query(
            "INSERT INTO checks_daily (monitor_id, day, up_count, down_count, degraded_count) \
             VALUES ('api', ?, 720, 720, 0)",
        )
        .bind(yesterday)
        .execute(store.sqlx())
        .await
        .unwrap();
        let (_, summary) = build_summary(&store, &config, now + 1).await.unwrap();
        assert!(
            summary.contains("overall, 1 incident (1 ongoing)"),
            "{summary}"
        );
        assert!(summary.contains("budget exhausted (11 h"), "{summary}");
    }
}
