//! Monthly SLA reports: uptime per monitor and group, incidents, MTTR and
//! error-budget consumption over a calendar month (UTC). Everything is
//! computed from data that already exists - daily check counts (raw and
//! downsampled) and the incident log - so a report works as far back as the
//! one-year aggregate retention.
//!
//! Served as a printable page (`/report/2026-05`) and as text
//! (`hora report 2026-05`) - the "here is your May report, 99.95 %" feature
//! for operators hosting other people's services.

use crate::db::Store;
use jiff::ToSpan as _;

use crate::SECONDS_PER_DAY;
use crate::config::{Config, Monitor};
use crate::{db, fmt, slo};

/// One monitor's month.
#[derive(Debug)]
pub struct MonitorMonth {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    /// Whether the monitor is publicly visible (the web report filters on it).
    pub public: bool,
    /// Check counts over the month: up / down / degraded.
    pub up: i64,
    pub down: i64,
    pub degraded: i64,
    /// Availability in basis points (9 997 = 99.97%), rounded down; `None`
    /// without checks.
    pub uptime_bp: Option<i64>,
    /// Outages that overlapped the month. A down only this node saw is not
    /// one: it counts in [`Self::local_incidents`] and nowhere else.
    pub incidents: usize,
    /// Downs that overlapped the month and that only this node saw (see
    /// [`db::Incident::seen_here_only`]). Their failed checks are in the
    /// uptime all the same.
    pub local_incidents: usize,
    /// Confirmed-down time within the month, seconds (incident spans clipped
    /// to the month's bounds; an open incident counts up to `now`).
    pub downtime_secs: i64,
    /// Mean time to repair: average duration of the incidents that *ended*
    /// inside the month. `None` when none did.
    pub mttr_secs: Option<i64>,
    /// How many incidents that average is over, and their total length: what
    /// an average over several monitors is made from.
    pub repairs: usize,
    pub repair_secs: i64,
    /// The availability SLO in basis points, when configured.
    pub slo_bp: Option<u32>,
    /// Whether the month met the SLO target (only when both are known),
    /// decided on the counts, not on the rounded `uptime_bp`.
    pub slo_met: Option<bool>,
    /// The month's error budget at the SLO, minutes.
    pub budget_minutes: Option<i64>,
    /// Minutes of that budget consumed (conservative: the covered part of the
    /// month is assumed fully monitored).
    pub budget_consumed_minutes: Option<i64>,
    /// Each day of the month so far, first day first: its check counts (all
    /// zero for a day without data), for the report's day strip.
    pub days: Vec<DayTally>,
}

/// One monitor-day's check counts in a [`MonitorMonth`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DayTally {
    pub up: i64,
    pub down: i64,
    pub degraded: i64,
}

/// A calendar month's report, monitors in configuration order.
#[derive(Debug)]
pub struct MonthReport {
    /// `"2026-05"`.
    pub month: String,
    /// `"May 2026"`.
    pub label: String,
    pub rows: Vec<MonitorMonth>,
    /// The maintenance windows that touched the month, from every source
    /// (see [`crate::planned`]): they mark its days.
    pub maintenance: Vec<crate::planned::Window>,
}

/// Parse `"YYYY-MM"` into `(month_start, month_end)` unix seconds (UTC).
/// Rejects anything else - including a start in the future.
#[must_use]
pub fn month_bounds(month: &str) -> Option<(i64, i64)> {
    let (year, month_no) = month.split_once('-')?;
    // Digits only: `parse` also takes a sign, and `2026-+5` would be a
    // second spelling (a second cache entry) of `2026-05`.
    let digits = |part: &str, len: usize| {
        part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !digits(year, 4) || !digits(month_no, 2) {
        return None;
    }
    let year: i16 = year.parse().ok()?;
    let month_no: i8 = month_no.parse().ok()?;
    let start = jiff::civil::Date::new(year, month_no, 1).ok()?;
    let end = start.checked_add(1.month()).ok()?;
    let start = crate::clock::unix(start.at(0, 0, 0, 0))?;
    (start <= jiff::Timestamp::now().as_second())
        .then_some((start, crate::clock::unix(end.at(0, 0, 0, 0))?))
}

/// The previous calendar month as `"YYYY-MM"` - `hora report`'s default:
/// "here is your report for last month".
#[must_use]
pub fn previous_month(now: i64) -> String {
    let today = crate::clock::at(now).map_or_default(crate::clock::date);
    let first = today.first_of_month();
    let previous = first.checked_sub(1.month()).unwrap_or(first);
    previous.strftime("%Y-%m").to_string()
}

/// Build the report for `month` (`"YYYY-MM"`).
///
/// # Errors
///
/// Returns an error if the month is malformed or a database read fails.
pub async fn build(store: &Store, config: &Config, month: &str) -> anyhow::Result<MonthReport> {
    let (start, end) = month_bounds(month)
        .ok_or_else(|| anyhow::anyhow!("month must be YYYY-MM and not in the future"))?;
    let now = jiff::Timestamp::now().as_second();
    // For the running month, judge against what has elapsed, not the future.
    let covered_end = end.min(now);

    // Daily counts from raw checks and the downsampled buckets over the
    // covered part of the month only, keyed by day string - the month prefix
    // filter below drops a bucket straddling the end.
    let daily = db::daily_all(store, start, covered_end).await?;
    // Every incident overlapping the month, however many came after it.
    let incidents = db::incidents_between(store, start, covered_end).await?;

    // The days elapsed so far (all of them for a past month).
    let day_count =
        usize::try_from((covered_end - start + SECONDS_PER_DAY - 1) / SECONDS_PER_DAY).unwrap_or(0);

    let mut rows = Vec::with_capacity(config.monitors.len());
    for monitor in &config.monitors {
        let (mut up, mut down, mut degraded) = (0_i64, 0_i64, 0_i64);
        let mut tallies = vec![DayTally::default(); day_count];
        if let Some(days) = daily.get(&monitor.id) {
            for day in days.iter().filter(|day| day.day.starts_with(month)) {
                up += day.up;
                down += day.down;
                degraded += day.degraded;
                // "2026-05-07" is the 7th: index 6.
                let index = day
                    .day
                    .get(8..10)
                    .and_then(|dd| dd.parse::<usize>().ok())
                    .and_then(|dd| dd.checked_sub(1));
                if let Some(tally) = index.and_then(|index| tallies.get_mut(index)) {
                    tally.up += day.up;
                    tally.down += day.down;
                    tally.degraded += day.degraded;
                }
            }
        }
        let total = up + down + degraded;
        let available = up + degraded;
        let uptime_bp = fmt::basis_points(available, total);

        let mut count = 0_usize;
        let mut local_incidents = 0_usize;
        let mut downtime_secs = 0_i64;
        let (mut repairs, mut repair_secs) = (0_usize, 0_i64);
        for incident in incidents
            .iter()
            .filter(|incident| incident.monitor_id == monitor.id)
        {
            let incident_end = incident.ended_at.unwrap_or(now);
            let overlap = incident_end.min(covered_end) - incident.started_at.max(start);
            if overlap <= 0 {
                continue;
            }
            if incident.seen_here_only() {
                local_incidents += 1;
                continue;
            }
            count += 1;
            downtime_secs += overlap;
            if let (Some(ended), Some(duration)) = (incident.ended_at, incident.duration_s)
                && ended >= start
                && ended < end
            {
                repairs += 1;
                repair_secs += duration;
            }
        }
        let mttr_secs =
            (repairs > 0).then(|| repair_secs / i64::try_from(repairs).unwrap_or(i64::MAX));

        let (slo_met, budget_minutes, budget_consumed_minutes) =
            slo_columns(monitor, available, total, start, covered_end);

        rows.push(MonitorMonth {
            id: monitor.id.clone(),
            name: monitor.name.clone(),
            group: monitor.group.clone(),
            public: monitor.public,
            up,
            down,
            degraded,
            uptime_bp,
            incidents: count,
            local_incidents,
            downtime_secs,
            mttr_secs,
            repairs,
            repair_secs,
            slo_bp: monitor.slo_uptime,
            slo_met,
            budget_minutes,
            budget_consumed_minutes,
            days: tallies,
        });
    }

    // Every window that touched the month: the config's, and the ones
    // planned at runtime or announced by a peer that overlap it.
    let maintenance = crate::planned::schedule_between(store, config, start, end - 1)
        .await
        .windows()
        .to_vec();

    Ok(MonthReport {
        month: month.to_owned(),
        label: month_label(start),
        rows,
        maintenance,
    })
}

/// The SLO columns for one monitor: target met, the month's budget, and the
/// consumed share. The budget is the *month's* allowance at the SLO (the SLO
/// window setting governs alerting, not the calendar report).
fn slo_columns(
    monitor: &Monitor,
    available: i64,
    total: i64,
    start: i64,
    covered_end: i64,
) -> (Option<bool>, Option<i64>, Option<i64>) {
    let Some(slo_bp) = monitor.slo_uptime else {
        return (None, None, None);
    };
    let month_days =
        u16::try_from(((covered_end - start) + SECONDS_PER_DAY - 1) / SECONDS_PER_DAY).unwrap_or(0);
    let budget = slo::budget_minutes(month_days, slo_bp);
    let covered_minutes = (covered_end - start) / 60;
    let consumed = (total > 0).then(|| slo::consumed_minutes(available, total, covered_minutes));
    // Exact: 99.895 % does not meet 99.9 %, however it is displayed.
    let met = (total > 0)
        .then(|| i128::from(available) * 10_000 >= i128::from(slo_bp) * i128::from(total));
    (met, Some(budget), consumed)
}

/// `"May 2026"` from the month's start timestamp.
fn month_label(start: i64) -> String {
    crate::clock::at(start).map_or_else(String::new, |at| at.strftime("%B %Y").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_bounds_parse_and_reject() {
        let (start, end) = month_bounds("2026-05").expect("valid month");
        assert_eq!(end - start, 31 * SECONDS_PER_DAY);
        // Leap February.
        let (start, end) = month_bounds("2024-02").expect("leap month");
        assert_eq!(end - start, 29 * SECONDS_PER_DAY);

        for bad in [
            "2026-13",
            "2026-5",
            "2026-+5",
            "+026-05",
            "may",
            "2026-05-01",
            "9999-01",
        ] {
            assert!(month_bounds(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn previous_month_wraps_the_year() {
        let mid_january = crate::clock::parse_rfc3339("2026-01-15T10:00:00Z").unwrap();
        assert_eq!(previous_month(mid_january), "2025-12");
        let mid_june = crate::clock::parse_rfc3339("2026-06-12T10:00:00Z").unwrap();
        assert_eq!(previous_month(mid_june), "2026-05");
    }

    #[test]
    fn a_target_is_met_or_missed_without_rounding() {
        let config = crate::config::parse(
            "[page]\n[server]\n[[monitors]]\nid = \"m\"\nname = \"M\"\n\
             target = \"https://example.com\"\ninterval_secs = 60\nslo_uptime = 99.9\n",
        )
        .expect("config");
        let met = |available, total| {
            slo_columns(
                &config.monitors[0],
                available,
                total,
                0,
                31 * SECONDS_PER_DAY,
            )
            .0
        };
        assert_eq!(met(9990, 10_000), Some(true));
        // 99.895 % and 99.8999 %: both once read "99.90 %, met".
        assert_eq!(met(19_979, 20_000), Some(false));
        assert_eq!(met(99_899, 100_000), Some(false));
        assert_eq!(met(0, 0), None);
    }

    /// A down only this node saw is counted apart; once the peers confirmed
    /// it, it is an outage like any other.
    #[tokio::test]
    async fn a_down_seen_from_here_only_is_no_outage_of_the_month() {
        let store = crate::db::Store::in_memory().await;
        let (start, _) = month_bounds("2021-01").unwrap();
        for (at, length, local_only) in [
            (0, 600, Some(true)),
            (7200, 120, Some(false)),
            (9000, 60, None),
        ] {
            sqlx::query(
                "INSERT INTO incidents \
                    (monitor_id, started_at, ended_at, duration_s, local_only, created_at) \
                 VALUES ('m', ?1, ?1 + ?2, ?2, ?3, ?1)",
            )
            .bind(start + at)
            .bind(length)
            .bind(local_only)
            .execute(store.sqlx())
            .await
            .unwrap();
        }
        let config = crate::config::parse(
            "[page]\n[server]\n[[monitors]]\nid = \"m\"\nname = \"M\"\n\
             target = \"https://example.com\"\ninterval_secs = 60\n",
        )
        .expect("config");
        let report = build(&store, &config, "2021-01").await.expect("report");
        let row = &report.rows[0];
        assert_eq!((row.incidents, row.local_incidents), (2, 1));
        assert_eq!(row.downtime_secs, 180);
        assert_eq!((row.repairs, row.mttr_secs), (2, Some(90)));
    }

    #[tokio::test]
    async fn report_counts_checks_incidents_and_budget() {
        let store = crate::db::Store::in_memory().await;

        let (start, _end) = month_bounds("2021-01").unwrap();
        // Nine up checks and one down inside January; one up check in February
        // that must not count.
        for i in 0..9_i64 {
            sqlx::query("INSERT INTO checks (time, monitor_id, status) VALUES (?, 'm', 1)")
                .bind(start + i * 3600)
                .execute(store.sqlx())
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO checks (time, monitor_id, status) VALUES (?, 'm', 0)")
            .bind(start + 10 * 3600)
            .execute(store.sqlx())
            .await
            .unwrap();
        sqlx::query("INSERT INTO checks (time, monitor_id, status) VALUES (?, 'm', 1)")
            .bind(start + 35 * SECONDS_PER_DAY)
            .execute(store.sqlx())
            .await
            .unwrap();
        // A live database would long since have rolled 2021 checks into hourly
        // buckets (daily_all only scans raw over the recent window); mirror it.
        db::downsample_hourly(&store, start + 40 * SECONDS_PER_DAY)
            .await
            .unwrap();
        // One resolved incident fully inside the month (10 minutes).
        sqlx::query(
            "INSERT INTO incidents (monitor_id, started_at, ended_at, duration_s, created_at) \
             VALUES ('m', ?, ?, 600, ?)",
        )
        .bind(start + 10 * 3600)
        .bind(start + 10 * 3600 + 600)
        .bind(start)
        .execute(store.sqlx())
        .await
        .unwrap();

        let config: Config = toml::from_str(
            r#"
            [page]
            [server]
            [[monitors]]
            id = "m"
            name = "M"
            target = "https://example.com"
            interval_secs = 60
            slo_uptime = 99.9
        "#,
        )
        .unwrap();

        let report = build(&store, &config, "2021-01").await.expect("report");
        assert_eq!(report.label, "January 2021");
        let row = &report.rows[0];
        assert_eq!((row.up, row.down), (9, 1));
        assert_eq!(row.uptime_bp, Some(9000)); // 9/10
        assert_eq!(row.incidents, 1);
        assert_eq!(row.downtime_secs, 600);
        assert_eq!(row.mttr_secs, Some(600));
        assert_eq!(row.slo_met, Some(false)); // 90% < 99.9%
        // 31 days at 99.9% ≈ 44 minutes of budget; 10% of the month consumed
        // is far past it.
        assert_eq!(row.budget_minutes, Some(44));
        assert!(row.budget_consumed_minutes.unwrap() > 44);
        // The day strip: every January day, all of the checks on the 1st.
        assert_eq!(row.days.len(), 31);
        assert_eq!(
            row.days[0],
            DayTally {
                up: 9,
                down: 1,
                degraded: 0
            }
        );
        assert!(row.days[1..].iter().all(|day| *day == DayTally::default()));

        // A busy February (more incidents than any "latest N" read would
        // fetch) must not push January's incident out of its own report.
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 1500) \
             INSERT INTO incidents (monitor_id, started_at, ended_at, duration_s, created_at) \
             SELECT 'm', ?1 + i * 60, ?1 + i * 60 + 30, 30, ?1 FROM n",
        )
        .bind(start + 35 * SECONDS_PER_DAY)
        .execute(store.sqlx())
        .await
        .unwrap();
        let report = build(&store, &config, "2021-01").await.expect("report");
        assert_eq!(report.rows[0].incidents, 1);
        assert_eq!(report.rows[0].downtime_secs, 600);

        // A malformed or future month is rejected.
        assert!(build(&store, &config, "garbage").await.is_err());
        assert!(build(&store, &config, "2999-01").await.is_err());
    }
}
